//! jamjar standalone client (P1): live interval loop jamming, NINJAM
//! semantics over cpal audio.
//!
//!   jamjar-client --name alice --url ws://HOST:9443 --token ***
//!       [--in "dev name|#N"] [--out "dev name|#N"] [--devices]
//!
//! You hear click + everyone else's PREVIOUS interval; your own playing
//! reaches you physically through the cans. Capture for interval N is
//! uploaded the moment N ends; the hub relays it and records the stem.
//! P1 requires 48 kHz devices (resampling is a later phase).
//!
//! Input/output selection without opening OS settings:
//!   * `--devices`  — print numbered input and output devices, exit.
//!   * running in a terminal with no `--in`/`--out` → interactive
//!     numbered picker (Enter keeps the system default).
//!   * `--in`/`--out` accept a device number from `--devices` ("2") or a
//!     case-insensitive name substring ("Focusrite").
//!
//! Scripts (piped stdin) never see a prompt; behavior is unchanged.

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::SampleFormat;
use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    clocksync::{estimate, Sample as PingSample},
    codec::Codec,
    frame,
    proto::{valid_grid, LiveTape, Msg},
    tape, Grid,
};
use jamjar_live::{Opener, Seal, FRAME_SAMPLES, HDR, TAG, V};
use jamjar_play::{
    ca_config, default_name, device_list, device_name, downmix, live::LiveAudio, open_device,
    pick_config, unix_secs, AudioState,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Args {
    name: String,
    url: String,
    token: String,
    input: Option<String>,
    output: Option<String>,
    devices: bool,
    /// PEM file whose CA chain alone is trusted (jamjar self-signed hubs)
    ca: Option<String>,
    /// noise-gate threshold in dBFS for the capture path (None = off)
    gate: Option<f64>,
    /// live fold: ask the hub for the fold room (a jam room takes
    /// you anyway; a both-room hub only folds those who ask)
    live: bool,
    /// live fold: ride the WS instead of UDP (NAT-hostile networks; the
    /// browser client always rides the WS)
    live_ws: bool,
    /// live fold receiver buffer in ms (20..200)
    live_buf: u32,
}

fn parse_args() -> Args {
    let mut a = Args {
        name: "player".into(),
        url: "ws://127.0.0.1:9443".into(),
        token: std::env::var("JJ_TOKEN").unwrap_or_else(|_| "letmein".into()),
        input: None,
        output: None,
        devices: false,
        ca: std::env::var("JAMJAR_CA")
            .or_else(|_| std::env::var("JJ_CA"))
            .ok()
            .filter(|s| !s.is_empty()),
        gate: std::env::var("JAMJAR_GATE")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|db: &f64| (-90.0..=-20.0).contains(db)),
        live: std::env::var("JAMJAR_LIVE").is_ok(),
        live_ws: std::env::var("JAMJAR_LIVE_WS").is_ok(),
        live_buf: std::env::var("JAMJAR_LIVE_BUF")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60)
            .clamp(20, 200),
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--name" => a.name = it.next().expect("--name"),
            "--url" => a.url = it.next().expect("--url"),
            "--token" => a.token = it.next().expect("--token"),
            "--in" => a.input = it.next(),
            "--out" => a.output = it.next(),
            "--devices" => a.devices = true,
            "--live" => a.live = true,
            "--live-ws" => a.live_ws = true,
            "--live-buffer" => {
                a.live_buf = it
                    .next()
                    .expect("--live-buffer")
                    .parse::<u32>()
                    .expect("--live-buffer takes ms (20..200)")
                    .clamp(20, 200)
            }
            "--ca" => a.ca = Some(it.next().expect("--ca")),
            "--gate" => {
                a.gate = Some(
                    it.next()
                        .expect("--gate")
                        .parse::<f64>()
                        .expect("--gate takes a dBFS number, e.g. -50"),
                )
            }
            "--help" | "-h" => {
                println!(
                    r#"usage: jamjar-client [--name NAME] [--url ws://HOST:PORT]
                       [--in "dev name|#N"] [--out "dev name|#N"] [--devices]
                       [--ca CA.pem] [--gate -50]

  --gate DBFS mute the mic below that level (e.g. -50) so room bleed
              and talkback never reach the stems (env JAMJAR_GATE)

  --devices   list numbered audio devices and exit
  --in/--out  device number from --devices, or a name substring
              (no flag + running in a terminal = interactive picker)

  session key: --token or JAMJAR_TOKEN environment"#
                );
                std::process::exit(0);
            }
            other => eprintln!("unknown arg: {other}"),
        }
    }
    // fail loud, not open (audit M1): the built-in demo key only ever rides
    // a loopback target or an explicit JJ_DEMO=1 opt-in
    if a.token == "letmein"
        && std::env::var("JJ_DEMO").is_err()
        && !(a.url.contains("127.0.0.1") || a.url.contains("localhost") || a.url.contains("[::1]"))
    {
        eprintln!(
            "jamjar-client: refusing the built-in demo key against {} — set JJ_TOKEN \
             (or --token) to the session key, or JJ_DEMO=1 to opt in",
            a.url
        );
        std::process::exit(2);
    }
    a
}

/// Terminal picker: numbered list, Enter = system default, digits pick a
/// number, anything else is treated as a name substring. Skipped when a
/// flag already decided, when stdin isn't a terminal (scripts/gates), or
/// when the machine has no devices of that kind.
fn choose_device(wanted: &Option<String>, input: bool) -> Result<Option<String>, String> {
    use std::io::{IsTerminal, Write};
    if wanted.is_some() || !std::io::stdin().is_terminal() {
        return Ok(wanted.clone());
    }
    let devices = device_list(input)?;
    if devices.is_empty() {
        return Ok(None);
    }
    let noun = if input { "input" } else { "output" };
    let dflt = default_name(input);
    println!("{noun} devices:");
    for (i, d) in devices.iter().enumerate() {
        let name = device_name(d, i);
        let mark = if Some(&name) == dflt.as_ref() {
            "*"
        } else {
            " "
        };
        println!("  {mark}[{}] {name}", i + 1);
    }
    match &dflt {
        Some(d) => write!(
            std::io::stdout(),
            "choose {noun} [enter = {d}, or number/name part]: "
        )
        .map_err(|e| e.to_string())?,
        None => write!(std::io::stdout(), "choose {noun} [number or name part]: ")
            .map_err(|e| e.to_string())?,
    }
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let s = line.trim().to_string();
    Ok((!s.is_empty()).then_some(s))
}

fn main() -> Result<(), String> {
    let args = parse_args();
    if args.devices {
        return jamjar_play::print_devices();
    }
    // pick devices BEFORE connecting: no point joining a jam you can't
    // hear or be heard from. (No-op for scripts and explicit flags.)
    let in_sel = choose_device(&args.input, true)?;
    let out_sel = choose_device(&args.output, false)?;
    let in_dev = open_device(&in_sel, true)?;
    let out_dev = open_device(&out_sel, false)?;
    let (in_cfg, in_fmt) = pick_config(&in_dev, true)?;
    let (out_cfg, out_fmt) = pick_config(&out_dev, false)?;
    eprintln!(
        "audio: in='{}' {}Hz/{:?} ch={} | out='{}' {}Hz/{:?} ch={}",
        in_dev.name().map_err(|e| e.to_string())?,
        in_cfg.sample_rate().0,
        in_fmt,
        in_cfg.channels(),
        out_dev.name().map_err(|e| e.to_string())?,
        out_cfg.sample_rate().0,
        out_fmt,
        out_cfg.channels(),
    );
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;

    // ---------- connect + join + clock-sync ----------
    let (bpm, bpi, t0_millis, bitrate, mode, live_key, live_tape, sync, mut sink, mut src) = rt
        .block_on(async {
            use tokio_tungstenite::connect_async;
            use tokio_tungstenite::tungstenite::Message;
            let (ws, _) = match &args.ca {
                Some(ca) => {
                    let cfg = ca_config(ca)?;
                    tokio_tungstenite::connect_async_tls_with_config(
                        &args.url,
                        None,
                        false,
                        Some(tokio_tungstenite::Connector::Rustls(cfg)),
                    )
                    .await
                    .map_err(|e| e.to_string())?
                }
                None => connect_async(&args.url).await.map_err(|e| e.to_string())?,
            };
            let (mut sink, mut src) = ws.split();
            let join = Msg::Join {
                room: "session".into(),
                token: args.token.clone(),
                name: args.name.clone(),
                // want: fold only if asked (jam rooms take everyone, grid
                // rooms nobody) — Welcome.mode rules
                live: args.live,
            };
            sink.send(Message::text(serde_json::to_string(&join).unwrap()))
                .await
                .map_err(|e| e.to_string())?;
            let (bpm, bpi, t0_millis, bitrate, mode, live_key, live_tape) = match src.next().await {
                Some(Ok(Message::Text(t))) => match serde_json::from_str::<Msg>(&t) {
                    Ok(Msg::Welcome {
                        bpm,
                        bpi,
                        t0_millis,
                        bitrate,
                        mode,
                        live_key,
                        live_tape,
                        ..
                    }) => (bpm, bpi, t0_millis, bitrate, mode, live_key, live_tape),
                    Ok(Msg::Error { why }) => return Err(why),
                    _ => return Err("unexpected welcome".into()),
                },
                _ => return Err("no welcome".into()),
            };
            if !valid_grid(bpm, bpi) {
                return Err(format!("hub sent invalid grid: bpm={bpm} bpi={bpi}"));
            }
            let mut samples = Vec::new();
            for _ in 0..4 {
                let t0 = unix_secs();
                sink.send(Message::text(
                    serde_json::to_string(&Msg::Ping { t0 }).unwrap(),
                ))
                .await
                .map_err(|e| e.to_string())?;
                if let Some(Ok(Message::Text(t))) = src.next().await {
                    if let Ok(Msg::Pong { t0, t1, t2 }) = serde_json::from_str::<Msg>(&t) {
                        samples.push(PingSample {
                            t0,
                            t1,
                            t2,
                            t3: unix_secs(),
                        });
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let sync = estimate(&samples).ok_or("no pong samples")?;
            Ok::<_, String>((
                bpm, bpi, t0_millis, bitrate, mode, live_key, live_tape, sync, sink, src,
            ))
        })?;

    // ---------- LIVE fold: a different animal, a different path ----------
    if mode == "jam" {
        let key = parse_hex_key(&live_key)?;
        return rt.block_on(run_live(
            &args, key, bitrate, live_tape, sink, src, in_dev, in_cfg, in_fmt, out_dev, out_cfg,
            out_fmt,
        ));
    }

    let grid = Grid {
        bpm,
        bpi,
        sample_rate: 48000,
    };
    eprintln!(
        "[{}] joined: bpm={} bpi={} fpi={} t0_ms={} offset={:+.4}s rtt={:.4}s",
        args.name,
        bpm,
        bpi,
        grid.frames_per_interval(),
        t0_millis,
        sync.offset,
        sync.delay
    );

    // monotonic grid clock: snapshot hub time ONCE at sync (48 frames/ms).
    // Reading wall clock per use would let NTP steps jump the grid mid-jam.
    let clock0 = (Instant::now(), unix_secs() + sync.offset);
    let now_frame = || -> u64 {
        let hub_secs = clock0.1 + clock0.0.elapsed().as_secs_f64();
        ((hub_secs * 1000.0 - t0_millis as f64).max(0.0) * 48.0) as u64
    };

    let (up_tx, mut up_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Vec<f32>)>();
    let mut st0 = AudioState::new(grid, up_tx);
    st0.in_anchor = now_frame();
    st0.out_anchor = st0.in_anchor;
    st0.out_next = st0.in_anchor;
    st0.cap_n = grid.interval_at(st0.in_anchor);
    st0.gate = args
        .gate
        .map(|db| jamjar_engine::gate::Gate::new(db, in_cfg.sample_rate().0));
    let shared = Arc::new(std::sync::Mutex::new(st0));
    let err_fn = |e| eprintln!("audio stream error: {e}");

    // ---------- input ----------
    let s_in = shared.clone();
    let in_ch = in_cfg.channels() as usize;
    let _in_stream = match in_fmt {
        SampleFormat::F32 => in_dev
            .build_input_stream(
                &in_cfg.config(),
                move |data: &[f32], _| {
                    let mono = if in_ch == 1 {
                        data.to_vec()
                    } else {
                        data.chunks(in_ch)
                            .map(|f| f.iter().sum::<f32>() / in_ch as f32)
                            .collect()
                    };
                    s_in.lock().unwrap().capture(&mono);
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        SampleFormat::I16 => in_dev
            .build_input_stream(
                &in_cfg.config(),
                move |data: &[i16], _| {
                    let mono = downmix(data, in_ch);
                    s_in.lock().unwrap().capture(&mono);
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        f => return Err(format!("input sample format {f:?} unsupported in P1")),
    };

    // ---------- output ----------
    let s_out = shared.clone();
    let out_ch = out_cfg.channels() as usize;
    let _out_stream = match out_fmt {
        SampleFormat::F32 => out_dev
            .build_output_stream(
                &out_cfg.config(),
                move |data: &mut [f32], _| {
                    let mut st = s_out.lock().unwrap();
                    let n = data.len() / out_ch;
                    let mut mono = vec![0.0f32; n];
                    st.play(&mut mono);
                    for (i, m) in mono.iter().enumerate() {
                        for c in 0..out_ch {
                            data[i * out_ch + c] = *m;
                        }
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        SampleFormat::I16 => out_dev
            .build_output_stream(
                &out_cfg.config(),
                move |data: &mut [i16], _| {
                    let mut st = s_out.lock().unwrap();
                    let n = data.len() / out_ch;
                    let mut mono = vec![0.0f32; n];
                    st.play(&mut mono);
                    let mut pos = 0usize;
                    for m in mono.iter() {
                        let v = <i16 as cpal::FromSample<f32>>::from_sample_(*m);
                        for _ in 0..out_ch {
                            data[pos] = v;
                            pos += 1;
                        }
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        f => return Err(format!("output sample format {f:?} unsupported in P1")),
    };
    _in_stream.play().map_err(|e| e.to_string())?;
    _out_stream.play().map_err(|e| e.to_string())?;
    eprintln!("jamming — Ctrl+C to stop");

    // ---------- net loop ----------
    rt.block_on(async move {
        use tokio_tungstenite::tungstenite::Message;
        let mut codec = Codec::with_bitrate(bitrate as i32).expect("opus");
        let started = std::time::Instant::now();
        let mut ticker = tokio::time::interval(Duration::from_secs(10));
        // rolling RTT: ping every 5 s, report the last answer in Stats
        let mut net_ticker = tokio::time::interval(Duration::from_secs(5));
        net_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rtt_ms: f64 = f64::NAN;
        loop {
            tokio::select! {
                up = up_rx.recv() => {
                    if let Some((n, pcm)) = up {
                        match codec.encode_interval(&pcm) {
                            Ok(payload) => {
                                let bytes = frame::build_up(n, &payload);
                                if sink.send(Message::binary(bytes)).await.is_err() {
                                    eprintln!("upload failed: connection closed");
                                    return Ok(());
                                }
                            }
                            Err(e) => eprintln!("encode: {e}"),
                        }
                    }
                }
                msg = src.next() => {
                    match msg {
                        Some(Ok(Message::Binary(b))) => {
                            if let Ok(f) = frame::parse(&b) {
                                if f.kind == frame::KIND_DOWN {
                                    if let Some(other) = f.player {
                                        if other != args.name {
                                            let fpi = grid.frames_per_interval() as usize;
                                            match codec.decode_interval(&f.payload, fpi) {
                                                Ok(pcm) => {
                                                    shared.lock().unwrap().received.insert((other.to_string(), f.n), pcm);
                                                }
                                                Err(e) => eprintln!("decode: {e}"),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Text(t))) => {
                            if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                                match m {
                                    Msg::PlayerJoined { player } => eprintln!("+ {player} joined"),
                                    Msg::PlayerLeft { player } => eprintln!("- {player} left"),
                                    Msg::RoomStats { players } => {
                                        // the hub echoes everyone's cards; the
                                        // terminal stays quiet unless someone's
                                        // network story went bad
                                        let bad: Vec<String> = players
                                            .iter()
                                            .filter(|p| {
                                                p.rtt_ms > 400.0 || p.dropouts > 3
                                            })
                                            .map(|p| {
                                                format!("{} {:.0}ms {}drop", p.name, p.rtt_ms, p.dropouts)
                                            })
                                            .collect();
                                        if !bad.is_empty() {
                                            eprintln!("net trouble: {}", bad.join(", "));
                                        }
                                    }
                                    Msg::Pong { t0, .. } => {
                                        let r = (unix_secs() - t0) * 1000.0;
                                        if (0.0..30_000.0).contains(&r) {
                                            rtt_ms = r;
                                        }
                                    }
                                    Msg::Kick { why } => return Err(why),
                                    _ => {}
                                }
                            }
                        }
                        Some(Err(e)) => return Err(format!("ws: {e}")),
                        None => return Err("hub closed the connection".into()),
                        _ => {}
                    }
                }
                _ = ticker.tick() => {
                    let st = shared.lock().unwrap();
                    let rtt = if rtt_ms.is_finite() {
                        format!("{rtt_ms:.0} ms")
                    } else {
                        "n/a".to_string()
                    };
                    eprintln!(
                        "[{} {:>4.1}min] sent {} intervals, heard {}, dropouts {}, rtt {}",
                        args.name, started.elapsed().as_secs_f64() / 60.0,
                        st.sent, st.heard, st.dropouts, rtt
                    );
                }
                _ = net_ticker.tick() => {
                    // report first, then ask — the next Pong refreshes rtt
                    let (sent, heard, dropouts) = {
                        let st = shared.lock().unwrap();
                        (st.sent, st.heard, st.dropouts)
                    };
                    let stats = serde_json::to_string(&Msg::Stats {
                        sent,
                        heard,
                        dropouts,
                        rtt_ms: if rtt_ms.is_finite() { rtt_ms } else { 0.0 },
                    })
                    .unwrap();
                    sink.send(Message::text(stats)).await.ok();
                    let t0 = unix_secs();
                    sink.send(Message::text(
                        serde_json::to_string(&Msg::Ping { t0 }).unwrap(),
                    ))
                    .await
                    .ok();
                }
            }
        }
    })
}

// ================= LIVE FOLD (docs/LIVE-WIRE.md) =================

fn parse_hex_key(hex: &str) -> Result<[u8; 32], String> {
    let b = hex.as_bytes();
    if b.len() != 64 {
        return Err("hub sent no live key — hub and client versions differ".into());
    }
    let mut k = [0u8; 32];
    for (i, chunk) in b.chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk).map_err(|_| "bad key hex")?;
        k[i] = u8::from_str_radix(s, 16).map_err(|_| "bad key hex")?;
    }
    Ok(k)
}

/// hub UDP endpoint: same authority as the ws:// URL, scheme-default ports
async fn hub_hostport(url: &str) -> Result<std::net::SocketAddr, String> {
    let rest = url.split("://").nth(1).ok_or("bad url")?;
    let auth = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "bad port")?),
        None => (auth, if url.starts_with("wss") { 443 } else { 80 }),
    };
    tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("hub resolve {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("hub does not resolve: {host}:{port}"))
}

fn mono_ms() -> u64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Ephemeral fold session: hear everyone ~60 ms back, nothing recorded.
#[allow(clippy::too_many_arguments)]
async fn run_live<S, R>(
    args: &Args,
    key: [u8; 32],
    bitrate: u32,
    tape: Option<LiveTape>,
    mut sink: S,
    mut src: R,
    in_dev: cpal::Device,
    in_cfg: cpal::SupportedStreamConfig,
    in_fmt: SampleFormat,
    out_dev: cpal::Device,
    out_cfg: cpal::SupportedStreamConfig,
    out_fmt: SampleFormat,
) -> Result<(), String>
where
    S: futures_util::SinkExt<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
    R: futures_util::StreamExt<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;

    let la = Arc::new(std::sync::Mutex::new(LiveAudio::new(args.live_buf, 200)));
    let err_fn = |e| eprintln!("audio stream error: {e}");

    // ---------- audio in: meter + 20 ms FIFO (inside LiveAudio) ----------
    let s_in = la.clone();
    let in_ch = in_cfg.channels() as usize;
    let _in_stream = match in_fmt {
        SampleFormat::F32 => in_dev
            .build_input_stream(
                &in_cfg.config(),
                move |data: &[f32], _| {
                    let mono = if in_ch == 1 {
                        data.to_vec()
                    } else {
                        data.chunks(in_ch)
                            .map(|f| f.iter().sum::<f32>() / in_ch as f32)
                            .collect()
                    };
                    s_in.lock().unwrap().capture(&mono);
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        SampleFormat::I16 => in_dev
            .build_input_stream(
                &in_cfg.config(),
                move |data: &[i16], _| {
                    let mono = downmix(data, in_ch);
                    s_in.lock().unwrap().capture(&mono);
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        f => return Err(format!("input sample format {f:?} unsupported")),
    };

    // ---------- audio out: sum the fold, fold back to N channels ----------
    let s_out = la.clone();
    let out_ch = out_cfg.channels() as usize;
    let _out_stream = match out_fmt {
        SampleFormat::F32 => out_dev
            .build_output_stream(
                &out_cfg.config(),
                move |data: &mut [f32], _| {
                    let mut st = s_out.lock().unwrap();
                    let n = data.len() / out_ch;
                    let mut mono = vec![0.0f32; n];
                    st.play(&mut mono);
                    for (i, m) in mono.iter().enumerate() {
                        for c in 0..out_ch {
                            data[i * out_ch + c] = *m;
                        }
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        SampleFormat::I16 => out_dev
            .build_output_stream(
                &out_cfg.config(),
                move |data: &mut [i16], _| {
                    let mut st = s_out.lock().unwrap();
                    let n = data.len() / out_ch;
                    let mut mono = vec![0.0f32; n];
                    st.play(&mut mono);
                    let mut pos = 0usize;
                    for m in mono.iter() {
                        let v = <i16 as cpal::FromSample<f32>>::from_sample_(*m);
                        for _ in 0..out_ch {
                            data[pos] = v;
                            pos += 1;
                        }
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| e.to_string())?,
        f => return Err(format!("output sample format {f:?} unsupported")),
    };
    _in_stream.play().map_err(|e| e.to_string())?;
    _out_stream.play().map_err(|e| e.to_string())?;

    // ---------- fold identity + carriers ----------
    let mut salt = [0u8; 4];
    getrandom::getrandom(&mut salt).map_err(|e| e.to_string())?;
    let mut seal = Seal::new(&key, salt);
    let mut enc = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::LowDelay)
        .map_err(|e| e.to_string())?;
    enc.set_signal(opus::Signal::Music)
        .map_err(|e| e.to_string())?;
    enc.set_bitrate(opus::Bitrate::Bits(bitrate as i32))
        .map_err(|e| e.to_string())?;
    enc.set_vbr(false).map_err(|e| e.to_string())?;
    let mut dec = opus::Decoder::new(48_000, opus::Channels::Mono).map_err(|e| e.to_string())?;

    let hub = hub_hostport(&args.url).await?;
    let udp = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("udp bind: {e}"))?;
    // connected UDP: the fold only ever comes from the hub
    udp.connect(hub).await.map_err(|e| e.to_string())?;
    sink.send(Message::text(
        serde_json::to_string(&Msg::LiveSalt { salt }).unwrap(),
    ))
    .await
    .map_err(|e| e.to_string())?;
    eprintln!(
        "[{}] LIVE fold: buffer {} ms, opus {} kbps CBR, relay {}",
        args.name,
        args.live_buf,
        bitrate / 1000,
        if args.live_ws { "websockets" } else { "udp" }
    );

    // rehearsal tape: our own capture rides this same socket as JTP1
    // chunks, stamped on the hub clock (re-anchored on every Pong, so the
    // stamp error is bounded by RTT, not by drift)
    let mut tape_open = false; // we asked
    let mut tape_ready = false; // the hub granted the lane
    let mut tape_log: Vec<tape::Rec> = Vec::new();
    let mut tape_anchor = (Instant::now(), unix_secs());
    if let Some(tp) = &tape {
        sink.send(Message::text(
            serde_json::to_string(&Msg::TapeOpen {
                session: tp.session.clone(),
                token: tp.token.clone(),
            })
            .unwrap(),
        ))
        .await
        .ok();
        tape_open = true;
    }

    let mut openers: std::collections::HashMap<[u8; 4], Opener> = std::collections::HashMap::new();
    let started = Instant::now();
    let mut sent_total = 0u64;
    let mut heard_total = 0u64;
    let mut drop_total = 0u64;
    let mut rtt_ms: f64 = f64::NAN;
    let mut decode_buf = vec![0.0f32; FRAME_SAMPLES];
    let mut rbuf = vec![0u8; 2048];
    let mut encbuf = vec![0u8; 1275];

    let mut feed = tokio::time::interval(Duration::from_millis(20));
    feed.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keep = tokio::time::interval(Duration::from_secs(2));
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats_t = tokio::time::interval(Duration::from_secs(5));
    stats_t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut report = tokio::time::interval(Duration::from_secs(10));
    report.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = feed.tick() => {
                let frames = la.lock().unwrap().take_capture();
                for f in frames {
                    let Ok(n) = enc.encode_float(&f, &mut encbuf) else { continue };
                    if tape_open && tape_ready && tape_log.len() < 1500 {
                        tape_log.push(tape::Rec {
                            hub_ms: ((tape_anchor.1 + tape_anchor.0.elapsed().as_secs_f64())
                                * 1000.0) as u64,
                            opus: encbuf[..n].to_vec(),
                        });
                    }
                    let pkt = seal.seal(&encbuf[..n]);
                    let ok = if args.live_ws {
                        sink.send(Message::binary(pkt)).await.is_ok()
                    } else {
                        udp.send(&pkt).await.is_ok()
                    };
                    if ok {
                        sent_total += 1;
                    }
                }
            }
            // empty sealed hello: binds/keeps alive the hub's view of our
            // UDP address even while we only listen (NAT)
            _ = keep.tick() => {
                if !args.live_ws {
                    let hello = seal.seal(b"");
                    udp.send(&hello).await.ok();
                }
            }
            r = udp.recv(&mut rbuf) => {
                if let Ok(n) = r {
                    let pkt: Vec<u8> = rbuf[..n].to_vec();
                    ingest_live(&pkt, salt, &key, &mut openers, &mut dec, &mut decode_buf, &la);
                }
            }
            msg = src.next() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        ingest_live(&b, salt, &key, &mut openers, &mut dec, &mut decode_buf, &la);
                    }
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                            match m {
                                Msg::LiveRoster { peers } => {
                                    let named: Vec<(String, [u8; 4])> = peers
                                        .iter()
                                        .filter(|p| p.salt != salt)
                                        .map(|p| (p.name.clone(), p.salt))
                                        .collect();
                                    for p in &peers {
                                        openers
                                            .entry(p.salt)
                                            .or_insert_with(|| Opener::new(&key, p.salt));
                                    }
                                    la.lock().unwrap().apply_roster(&named);
                                    let who: Vec<&str> = named.iter().map(|(n, _)| n.as_str()).collect();
                                    eprintln!("fold: {} source(s): [{}]", named.len(), who.join(", "));
                                }
                                Msg::Pong { t0, t1, .. } => {
                                    let r = (unix_secs() - t0) * 1000.0;
                                    if (0.0..30_000.0).contains(&r) {
                                        rtt_ms = r;
                                    }
                                    // best local guess of the hub clock now
                                    tape_anchor = (Instant::now(), t1 + r / 2000.0);
                                }
                                Msg::TapeReady { .. } => {
                                    tape_ready = true;
                                    eprintln!(
                                        "REC: this hub keeps a rehearsal tape of the fold"
                                    );
                                }
                                Msg::TapeError { why } => {
                                    tape_open = false;
                                    tape_ready = false;
                                    tape_log.clear();
                                    eprintln!("tape refused: {why}");
                                }
                                Msg::RoomStats { players } => {
                                    let bad: Vec<String> = players
                                        .iter()
                                        .filter(|p| p.rtt_ms > 400.0 || p.dropouts > 30)
                                        .map(|p| format!("{} {:.0}ms {}drop", p.name, p.rtt_ms, p.dropouts))
                                        .collect();
                                    if !bad.is_empty() {
                                        eprintln!("net trouble: {}", bad.join(", "));
                                    }
                                }
                                Msg::Kick { why } => return Err(why),
                                _ => {}
                            }
                        }
                    }
                    Some(Err(e)) => return Err(format!("ws: {e}")),
                    None => return Err("hub closed the connection".into()),
                    _ => {}
                }
            }
            _ = stats_t.tick() => {
                let st = la.lock().unwrap().stats();
                heard_total += st.heard;
                drop_total += st.dropouts;
                let stats = serde_json::to_string(&Msg::Stats {
                    sent: sent_total,
                    heard: heard_total,
                    dropouts: drop_total,
                    rtt_ms: if rtt_ms.is_finite() { rtt_ms } else { 0.0 },
                })
                .unwrap();
                sink.send(Message::text(stats)).await.ok();
                let t0 = unix_secs();
                sink.send(Message::text(
                    serde_json::to_string(&Msg::Ping { t0 }).unwrap(),
                ))
                .await
                .ok();
                if tape_open && tape_ready && !tape_log.is_empty() {
                    let recs = std::mem::take(&mut tape_log);
                    sink.send(Message::binary(tape::write_chunk(&recs)))
                        .await
                        .ok();
                }
            }
            _ = report.tick() => {
                let (fill, jit, bloomed, sources, target) = la.lock().unwrap().peek();
                let rtt = if rtt_ms.is_finite() { format!("{rtt_ms:.0} ms") } else { "n/a".into() };
                eprintln!(
                    "[{} {:>4.1}min] LIVE sent {} heard {} drops {} | {} src, buf {} ms, jit {:.1} ms, rtt {}",
                    args.name, started.elapsed().as_secs_f64() / 60.0,
                    sent_total, heard_total, drop_total, sources, fill, jit, rtt
                );
                if bloomed {
                    eprintln!(
                        "fold buffer bloomed (jitter absorb) — target now {} ms; restart to shrink",
                        target
                    );
                }
            }
        }
    }
}

/// Open one wire packet and hand fresh audio to the delay lines. Bad
/// salt/tag/replay packets are counted invisible: live mode stays quiet.
#[allow(clippy::too_many_arguments)]
fn ingest_live(
    b: &[u8],
    own_salt: [u8; 4],
    key: &[u8; 32],
    openers: &mut std::collections::HashMap<[u8; 4], Opener>,
    dec: &mut opus::Decoder,
    decode_buf: &mut [f32],
    la: &std::sync::Arc<std::sync::Mutex<LiveAudio>>,
) {
    if b.len() < HDR + TAG || b[0] != V {
        return;
    }
    let salt: [u8; 4] = b[1..5].try_into().unwrap();
    if salt == own_salt {
        return; // hub echoes our own packets on the broadcast
    }
    let opened = {
        let op = openers
            .entry(salt)
            .or_insert_with(|| Opener::new(key, salt));
        op.open(b)
    };
    let Ok(payload) = opened else { return };
    if payload.is_empty() {
        return; // keepalive hello
    }
    if let Ok(n) = dec.decode_float(&payload, decode_buf, false) {
        la.lock()
            .unwrap()
            .push_pcm(salt, &decode_buf[..n], mono_ms());
    }
}
