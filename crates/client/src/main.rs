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

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    click::render_click,
    clocksync::{estimate, Sample as PingSample},
    codec::Codec,
    frame,
    proto::{valid_grid, Msg},
    Grid,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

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
}

/// A rustls client config trusting ONLY the CA file given by --ca/JAMJAR_CA
/// (jamjar's self-signed hub: private ca + leaf, verified chain, pinned
/// roots — not a verification bypass).
fn ca_config(path: &str) -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let mut roots = rustls::RootCertStore::empty();
    let mut n = 0;
    for c in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots
            .add(c.map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    if n == 0 {
        return Err(format!("{path}: no certificates"));
    }
    Ok(std::sync::Arc::new(
        // ring provider, matching what tungstenite's webpki-roots
        // feature resolves in this graph (single provider: ring).
        #[allow(deprecated)] // ring provider: mingw-portable, deliberate
        rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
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
    a
}

fn unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as f64
        / 1e6
}

/// Session audio state, shared between the two cpal threads and the
/// net loop. One mutex; blocks are small (P1 correctness first).
struct AudioState {
    grid: Grid,
    click: Vec<f32>,
    uploads: Option<UnboundedSender<(u64, Vec<f32>)>>,

    // capture side
    in_anchor: u64, // global grid frame at first input sample
    in_counter: u64,
    cap_n: u64, // interval index the current buffer belongs to
    cap_buf: Vec<f32>,
    sent: u64,

    // playback side
    out_anchor: u64, // global grid frame at first output sample
    out_next: u64,   // next global frame to render
    out_started: bool,
    render: Vec<f32>,
    render_pos: usize,
    heard: u64,
    dropouts: u64,

    received: HashMap<(String, u64), Vec<f32>>,
    gate: Option<jamjar_engine::gate::Gate>,
}

impl AudioState {
    fn capture(&mut self, mono: &[f32]) {
        let mut gated;
        let mono = if let Some(g) = &mut self.gate {
            gated = mono.to_vec();
            g.process(&mut gated);
            gated.as_slice()
        } else {
            mono
        };
        let fpi = self.grid.frames_per_interval();
        for &s in mono {
            let n = self.grid.interval_at(self.in_anchor + self.in_counter);
            self.in_counter += 1;
            if self.cap_buf.is_empty() {
                self.cap_n = n;
                self.cap_buf.reserve(fpi as usize);
            } else if n != self.cap_n {
                if self.cap_buf.len() as u64 == fpi {
                    if let Some(tx) = &self.uploads {
                        let _ = tx.send((self.cap_n, std::mem::take(&mut self.cap_buf)));
                        self.sent += 1;
                    }
                }
                // else: partial interval (session edge) — dropped
                self.cap_n = n;
                self.cap_buf.clear();
                self.cap_buf.reserve(fpi as usize);
            }
            self.cap_buf.push(s);
        }
    }

    fn play(&mut self, out: &mut [f32]) {
        let mut i = 0;
        while i < out.len() {
            if self.render_pos >= self.render.len() {
                self.build_render();
            }
            let take = (self.render.len() - self.render_pos).min(out.len() - i);
            out[i..i + take].copy_from_slice(&self.render[self.render_pos..self.render_pos + take]);
            self.render_pos += take;
            i += take;
        }
    }

    fn build_render(&mut self) {
        let m = self.grid.interval_at(self.out_next);

        if !self.out_started {
            // FIRST render after start: continue the in-progress interval's
            // click from its current phase, then align to grid boundaries.
            self.out_started = true;
            let phase = self.grid.phase_at(self.out_next) as usize;
            self.render = self.click[phase..].to_vec();
            self.out_next = self.grid.start_frame(m + 1);
            self.render_pos = 0;
            return;
        }

        self.out_next = self.grid.start_frame(m + 1);
        self.render = self.click.clone();
        self.render_pos = 0;
        if m == 0 {
            return; // session start: nothing precedes interval 0
        }
        let prev = m - 1;
        let keys: Vec<(String, u64)> = self.received.keys().cloned().collect();
        let mut any = false;
        for (player, n) in keys {
            if n != prev {
                continue;
            }
            if let Some(pcm) = self.received.remove(&(player, n)) {
                for (a, b) in self.render.iter_mut().zip(pcm.iter()) {
                    *a += b;
                }
                any = true;
            }
        }
        if any {
            self.heard += 1;
        } else {
            self.dropouts += 1;
        }
        // drop late arrivals we will never play (bounded memory)
        self.received.retain(|key, _| key.1 + 2 >= m);
        for s in self.render.iter_mut() {
            *s = s.clamp(-0.99, 0.99);
        }
    }
}

fn pick_config(
    device: &cpal::Device,
    input: bool,
) -> Result<(cpal::SupportedStreamConfig, SampleFormat), String> {
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_input_configs()
        .map_err(|e| e.to_string())?
        .collect();
    let ranges2: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map_err(|e| e.to_string())?
        .collect();
    let mut ranges = if input { ranges } else { ranges2 };
    // 48 kHz must be inside the range; prefer F32/I16 with 1-2 channels
    let fits = |r: &cpal::SupportedStreamConfigRange| {
        r.min_sample_rate().0 <= 48000 && r.max_sample_rate().0 >= 48000
    };
    let mut best: Option<(usize, u16)> = None; // (index, channels)
    for (i, r) in ranges.iter().enumerate() {
        if !fits(r) {
            continue;
        }
        let fmt = r.sample_format();
        let ch = r.channels();
        let good_fmt = fmt == SampleFormat::F32 || fmt == SampleFormat::I16;
        if !(good_fmt && (ch == 1 || ch == 2)) {
            continue;
        }
        if best.map(|(_, bc)| ch > bc).unwrap_or(true) {
            best = Some((i, ch));
        }
    }
    let idx = match best {
        Some((i, _)) => i,
        None => ranges
            .iter()
            .enumerate()
            .filter(|(_, r)| fits(r))
            .max_by_key(|(_, r)| r.channels())
            .map(|(i, _)| i)
            .ok_or_else(|| {
                format!(
                    "{} device offers no 48 kHz config — jamjar P1 requires 48 kHz",
                    if input { "input" } else { "output" }
                )
            })?,
    };
    let fmt = ranges[idx].sample_format();
    let cfg = ranges
        .remove(idx)
        .try_with_sample_rate(cpal::SampleRate(48000))
        .ok_or("failed to pin 48 kHz")?;
    Ok((cfg, fmt))
}

fn device_list(input: bool) -> Result<Vec<cpal::Device>, String> {
    let host = cpal::default_host();
    let list: Box<dyn Iterator<Item = cpal::Device>> = if input {
        Box::new(host.input_devices().map_err(|e| e.to_string())?)
    } else {
        Box::new(host.output_devices().map_err(|e| e.to_string())?)
    };
    Ok(list.collect())
}

fn default_name(input: bool) -> Option<String> {
    let host = cpal::default_host();
    let d = if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    d.and_then(|d| d.name().ok())
}

fn device_name(d: &cpal::Device, i: usize) -> String {
    d.name().unwrap_or_else(|_| format!("device #{}", i + 1))
}

/// Print numbered device list (`--devices`); same numbering the picker
/// and `--in 2` use, so what you see is what you type.
fn print_devices() -> Result<(), String> {
    for input in [true, false] {
        let noun = if input { "inputs" } else { "outputs" };
        println!("{noun}:");
        let dflt = default_name(input);
        let devices = device_list(input)?;
        if devices.is_empty() {
            println!("  (none found)");
        }
        for (i, d) in devices.iter().enumerate() {
            let name = device_name(d, i);
            let mark = if Some(&name) == dflt.as_ref() {
                "*"
            } else {
                " "
            };
            println!("  {mark}[{}] {name}", i + 1);
        }
    }
    Ok(())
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

fn open_device(wanted: &Option<String>, input: bool) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    let devices = device_list(input)?;
    let noun = if input { "input" } else { "output" };
    if let Some(w) = wanted {
        if let Ok(n) = w.trim().parse::<usize>() {
            return devices
                .into_iter()
                .nth(n.saturating_sub(1))
                .ok_or_else(|| format!("no {noun} device #{n} (see --devices)"));
        }
        let wl = w.to_lowercase();
        return devices
            .into_iter()
            .find(|d| d.name().unwrap_or_default().to_lowercase().contains(&wl))
            .ok_or_else(|| format!("no {noun} device matching {w} (see --devices)"));
    }
    if input {
        host.default_input_device().ok_or("no default input".into())
    } else {
        host.default_output_device()
            .ok_or("no default output".into())
    }
}

/// downmix device frames -> mono
fn downmix<T>(data: &[T], ch: usize) -> Vec<f32>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    data.chunks(ch)
        .map(|f| {
            let sum: f32 = f
                .iter()
                .map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s))
                .sum();
            sum / ch as f32
        })
        .collect()
}

fn main() -> Result<(), String> {
    let args = parse_args();
    if args.devices {
        return print_devices();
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
    let (bpm, bpi, t0_millis, bitrate, sync, mut sink, mut src) = rt.block_on(async {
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
        };
        sink.send(Message::text(serde_json::to_string(&join).unwrap()))
            .await
            .map_err(|e| e.to_string())?;
        let (bpm, bpi, t0_millis, bitrate) = match src.next().await {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<Msg>(&t) {
                Ok(Msg::Welcome {
                    bpm,
                    bpi,
                    t0_millis,
                    bitrate,
                    ..
                }) => (bpm, bpi, t0_millis, bitrate),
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
        Ok::<_, String>((bpm, bpi, t0_millis, bitrate, sync, sink, src))
    })?;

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
    let shared = Arc::new(Mutex::new(AudioState {
        grid,
        click: render_click(&grid),
        uploads: Some(up_tx),
        in_anchor: now_frame(),
        in_counter: 0,
        cap_n: u64::MAX,
        cap_buf: Vec::new(),
        sent: 0,
        out_anchor: now_frame(),
        out_next: 0,
        out_started: false,
        render: Vec::new(),
        render_pos: 0,
        heard: 0,
        dropouts: 0,
        received: HashMap::new(),
        gate: args
            .gate
            .map(|db| jamjar_engine::gate::Gate::new(db, in_cfg.sample_rate().0)),
    }));
    // init playback cursor
    {
        let mut st = shared.lock().unwrap();
        st.out_next = st.out_anchor;
        if st.cap_n == u64::MAX {
            st.cap_n = st.grid.interval_at(st.in_anchor);
        }
    }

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
