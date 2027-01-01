//! Desktop session: runs the same protocol as jamjar-client on its own
//! thread (dedicated tokio runtime + cpal streams, which are !Send and
//! therefore live and die inside that thread). The GUI never blocks on
//! it: it polls the atomics in `Snap` and the counters behind the audio
//! mutex, and toggles mute through `AudioState::muted`.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    clocksync::{estimate, Sample as PingSample},
    codec::Codec,
    frame,
    proto::{valid_grid, LiveTape, Msg, PlayerNet},
    tape, Grid,
};
use jamjar_live::{Opener, Seal, HDR, TAG, V};
use jamjar_play::{
    ca_config, live::LiveAudio, open_device, pick_config, unix_secs, AudioState, PeerMix,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
/// Poison-tolerant lock (audit M3): the TUI must degrade, not crash. A
/// panic on another thread leaves that slot's data as-is; showing stale
/// state beats killing the app — and the panic still reaches stderr via
/// the default hook.
pub(crate) fn lk<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub const ST_IDLE: u8 = 0;
pub const ST_CONNECTING: u8 = 1;
pub const ST_CONNECTED: u8 = 2;
pub const ST_ERROR: u8 = 3;

/// One player card for the room strip (mirrors the hub's PlayerNet).
#[derive(Clone, Debug)]
pub struct Card {
    pub name: String,
    pub rtt_ms: f64,
    pub sent: u64,
    pub heard: u64,
    pub dropouts: u64,
    pub you: bool,
}

pub struct JoinOpts {
    pub url: String,
    pub token: String,
    pub name: String,
    pub input: Option<String>,
    pub output: Option<String>,
    pub ca: Option<String>,
    /// the app's per-player mix (shared Arc: sliders act immediately)
    pub mix: Arc<PeerMix>,
    /// input noise gate threshold dBFS (None = off)
    pub gate_db: Option<f64>,
}

/// UI -> session thread commands (chat send, deck fire, soundcheck).
pub enum UiCmd {
    Chat(String),
    Deck(u8),
    /// soundcheck window in mono ms; 0 = stop now
    Check(u64),
}

/// Hub-clock anchor: snapshot hub time ONCE at sync (same monotonic rule
/// as the TUI — an NTP step must never jump the grid mid-jam).
pub struct Clock {
    pub anchor: Instant,
    pub hub_secs: f64,
    pub t0_millis: u64,
    pub grid: Grid,
}

impl Clock {
    pub fn frame_now(&self) -> u64 {
        let hub_secs = self.hub_secs + self.anchor.elapsed().as_secs_f64();
        ((hub_secs * 1000.0 - self.t0_millis as f64).max(0.0) * 48.0) as u64
    }
    /// (take index, 0..1 phase within the take) — drives the pulse.
    pub fn take_phase(&self) -> (u64, f32) {
        let f = self.frame_now();
        let take = self.grid.interval_at(f);
        let phase = self.grid.phase_at(f) as f32 / self.grid.frames_per_interval() as f32;
        (take, phase)
    }
}

/// LiveAudio behind the one lock the audio callbacks need (same pattern
/// as the TUI; UI reads are short-lock snapshots).
pub type LiveCell = Arc<Mutex<LiveAudio>>;

/// One fold source for the LIVE panel (peeks are passive, 1 s cadence).
#[derive(Clone, Debug)]
pub struct FoldRow {
    pub name: String,
    pub fill_ms: u32,
    pub jit_ms: f64,
    pub bloomed: bool,
}

#[derive(Default)]
pub struct Snap {
    pub status: AtomicU8,
    pub err: Mutex<Option<String>>,
    pub players: Mutex<Vec<Card>>,
    /// rolling own-RTT as f64 bits (NaN before first pong)
    pub own_rtt: AtomicU64,
    pub clock: Mutex<Option<Clock>>,
    pub joined_at: Mutex<Option<Instant>>,
    pub fold: Mutex<Vec<FoldRow>>,
    pub bloom: AtomicBool,
    /// hub keeps a rehearsal tape (REC banner)
    pub tape: Mutex<bool>,
    /// room chat tail (from, text) - transient, like the hub's
    pub chat: Mutex<Vec<(String, String)>>,
    /// tape deck board: slot labels + slot on the lane (255 = idle)
    pub deck: Mutex<(Vec<Option<String>>, u8)>,
}

pub struct Handle {
    pub snap: Arc<Snap>,
    audio: Arc<Mutex<Option<Arc<Mutex<AudioState>>>>>,
    live: Arc<Mutex<Option<LiveCell>>>,
    stop: Arc<AtomicBool>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<UiCmd>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    /// Spawn the session thread; returns immediately. Watch `status`.
    pub fn join(opts: JoinOpts) -> Arc<Handle> {
        let snap: Arc<Snap> = Arc::new(Snap::default());
        let audio: Arc<Mutex<Option<Arc<Mutex<AudioState>>>>> = Arc::new(Mutex::new(None));
        let live: Arc<Mutex<Option<LiveCell>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCmd>();
        snap.status.store(ST_CONNECTING, Ordering::SeqCst);
        let (s2, a2, l2, st2) = (snap.clone(), audio.clone(), live.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let r = rt.block_on(run_session(&opts, &s2, &a2, &l2, &st2, cmd_rx));
            let stopping = st2.load(Ordering::SeqCst);
            s2.status
                .store(if stopping { ST_IDLE } else { ST_ERROR }, Ordering::SeqCst);
            if !stopping {
                let msg = match r {
                    Ok(()) => "session closed".to_string(),
                    Err(e) => e,
                };
                *lk(&s2.err) = Some(msg);
            }
            lk(&s2.players).clear();
            *lk(&s2.clock) = None;
            *lk(&s2.joined_at) = None;
            *lk(&a2) = None;
            *lk(&l2) = None;
            lk(&s2.fold).clear();
            s2.bloom.store(false, Ordering::SeqCst);
        });
        Arc::new(Handle {
            snap,
            audio,
            live,
            stop,
            cmd_tx,
            thread: Some(thread),
        })
    }

    /// fire a UI command at the session (chat/deck/check); no-op once gone
    fn cmd(&self, c: UiCmd) {
        self.cmd_tx.send(c).ok();
    }

    pub fn send_chat(&self, text: &str) {
        let t = text.trim();
        if !t.is_empty() {
            self.cmd(UiCmd::Chat(t.to_string()));
        }
    }

    pub fn deck(&self, slot: u8) {
        self.cmd(UiCmd::Deck(slot));
    }

    /// "hear myself": grid plays own uploads for 8 s, fold asks the hub
    /// to echo (8 s window, stop with false)
    pub fn check(&self, on: bool) {
        self.cmd(UiCmd::Check(if on { mono_ms() + 8000 } else { 0 }));
    }

    pub fn status(&self) -> u8 {
        self.snap.status.load(Ordering::SeqCst)
    }

    /// Live fold state (None unless we are in a jam room).
    pub fn live(&self) -> Option<LiveCell> {
        lk(&self.live).clone()
    }

    /// Live audio state (None until devices opened).
    pub fn audio(&self) -> Option<Arc<Mutex<AudioState>>> {
        lk(&self.audio).clone()
    }

    /// Ask the session to stop; the net loop notices within ~200 ms and
    /// the thread tears the cpal streams down on its way out.
    pub fn leave(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }
}

async fn run_session(
    opts: &JoinOpts,
    snap: &Arc<Snap>,
    audio_slot: &Arc<Mutex<Option<Arc<Mutex<AudioState>>>>>,
    live_slot: &Arc<Mutex<Option<LiveCell>>>,
    stop: &Arc<AtomicBool>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<UiCmd>,
) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::Message;
    // ---------- connect + join + clock-sync ----------
    let (ws, _) = match &opts.ca {
        Some(ca) => {
            let cfg = ca_config(ca)?;
            tokio_tungstenite::connect_async_tls_with_config(
                &opts.url,
                None,
                false,
                Some(tokio_tungstenite::Connector::Rustls(cfg)),
            )
            .await
            .map_err(|e| e.to_string())?
        }
        None => tokio_tungstenite::connect_async(&opts.url)
            .await
            .map_err(|e| e.to_string())?,
    };
    let (mut sink, mut src) = ws.split();
    let join = Msg::Join {
        room: "session".into(),
        token: opts.token.clone(),
        name: opts.name.clone(),
        // the desktop is the recording rig by default; JAMJAR_LIVE=1 asks
        // for the fold on a both-mode hub (a jam room folds everyone
        // regardless) — Welcome.mode stays the truth either way
        live: std::env::var("JAMJAR_LIVE").is_ok(),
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
    if mode == "jam" {
        let key = parse_hex_key(&live_key)?;
        return run_live_session(
            opts, sink, src, snap, live_slot, stop, cmd_rx, key, bitrate, live_tape,
        )
        .await;
    }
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
        // A busy room interleaves roster/room chatter between Ping and
        // Pong; taking exactly one message per ping deadlocks sync in
        // real rooms. Drain everything until our Pong (2 s grace),
        // applying room lists we happen to see.
        let until = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match tokio::time::timeout_at(until, src.next()).await {
                Err(_) | Ok(None) | Ok(Some(Err(_))) => break,
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Ok(msg) = serde_json::from_str::<Msg>(&t) {
                        match msg {
                            Msg::Pong { t0, t1, t2 } => {
                                samples.push(PingSample {
                                    t0,
                                    t1,
                                    t2,
                                    t3: unix_secs(),
                                });
                                break;
                            }
                            Msg::RoomStats { players } => {
                                *lk(&snap.players) =
                                    build_cards(&opts.name, 0.0, (0, 0, 0), players);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Some(_)) => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sync = estimate(&samples).ok_or("no pong samples")?;

    let grid = Grid {
        bpm,
        bpi,
        sample_rate: 48000,
    };
    // monotonic anchor for the UI pulse
    *lk(&snap.clock) = Some(Clock {
        anchor: Instant::now(),
        hub_secs: unix_secs() + sync.offset,
        t0_millis,
        grid,
    });
    *lk(&snap.joined_at) = Some(Instant::now());
    snap.own_rtt
        .store(sync.delay.max(0.0).to_bits(), Ordering::Relaxed);
    snap.status.store(ST_CONNECTED, Ordering::SeqCst);

    // ---------- audio ----------
    let (up_tx, mut up_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Vec<f32>)>();
    let now_frame =
        |base: f64| -> u64 { ((base * 1000.0 - t0_millis as f64).max(0.0) * 48.0) as u64 };
    let hub_secs = unix_secs() + sync.offset;
    let mut st = AudioState::new(grid, up_tx);
    st.mix = opts.mix.clone();
    st.gate = opts
        .gate_db
        .map(|d| jamjar_engine::gate::Gate::new(d, 48_000));
    st.in_anchor = now_frame(hub_secs);
    st.out_anchor = st.in_anchor;
    // Play one interval behind the hub clock. The TUI can afford zero
    // lead; a GUI shares its process with a renderer, and the network
    // loop then lands a beat late — without lead every arrival misses
    // its window and counts as a dropout.
    st.out_next = st.in_anchor.saturating_sub(
        i64::try_from(grid.frames_per_interval())
            .unwrap_or(0)
            .max(0) as u64,
    );
    st.cap_n = grid.interval_at(st.in_anchor);
    let audio = Arc::new(Mutex::new(st));
    *lk(audio_slot) = Some(audio.clone());

    let err_fn = |e| eprintln!("audio stream error: {e}");
    use cpal::traits::{DeviceTrait, StreamTrait};
    let input_stream = (|| -> Result<cpal::Stream, String> {
        let in_dev = open_device(&opts.input, true)?;
        let (in_cfg, in_fmt) = pick_config(&in_dev, true)?;
        let s_in = audio.clone();
        let in_ch = in_cfg.channels() as usize;
        let in_stream = match in_fmt {
            cpal::SampleFormat::F32 => in_dev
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
                        lk(&s_in).capture(&mono);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())?,
            cpal::SampleFormat::I16 => in_dev
                .build_input_stream(
                    &in_cfg.config(),
                    move |data: &[i16], _| {
                        let mono = jamjar_play::downmix(data, in_ch);
                        lk(&s_in).capture(&mono);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())?,
            f => return Err(format!("input sample format {f:?} unsupported")),
        };
        in_stream.play().map_err(|e| e.to_string())?;
        Ok(in_stream)
    })();
    let output_stream = (|| -> Result<cpal::Stream, String> {
        let out_dev = open_device(&opts.output, false)?;
        let (out_cfg, out_fmt) = pick_config(&out_dev, false)?;
        let s_out = audio.clone();
        let out_ch = out_cfg.channels() as usize;
        let out_stream = match out_fmt {
            cpal::SampleFormat::F32 => out_dev
                .build_output_stream(
                    &out_cfg.config(),
                    move |data: &mut [f32], _| {
                        let mut st = lk(&s_out);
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
            cpal::SampleFormat::I16 => out_dev
                .build_output_stream(
                    &out_cfg.config(),
                    move |data: &mut [i16], _| {
                        let mut st = lk(&s_out);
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
        out_stream.play().map_err(|e| e.to_string())?;
        Ok(out_stream)
    })();
    // One broken half must never drop the jam: macOS TCC can deny the mic
    // outright and headless bandmates have no output. Keep whatever works,
    // mute when there is no input, and stay in the room.
    if let Err(e) = &input_stream {
        eprintln!("jamjar: no input ({e}); staying as listener");
    }
    if let Err(e) = &output_stream {
        eprintln!("jamjar: no output ({e}); you will not hear the room");
    }
    if input_stream.is_err() {
        lk(&audio).muted.store(true, Ordering::Relaxed);
    }
    let mut streams: Vec<cpal::Stream> = Vec::new();
    if let Ok(s) = output_stream {
        streams.push(s);
    }
    if let Ok(s) = input_stream {
        streams.push(s);
    }

    // ---------- net loop ----------
    let mut codec = Codec::with_bitrate(bitrate as i32).map_err(|e| e.to_string())?;
    let mut net_ticker = tokio::time::interval(Duration::from_secs(5));
    net_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stop_ticker = tokio::time::interval(Duration::from_millis(200));
    let mut rtt_ms: f64 = sync.delay.max(0.0);
    let name = opts.name.clone();
    // soundcheck: own previous interval plays back as "you" until here
    let mut check_until = 0u64;
    let loop_res: Result<(), String> = loop {
        tokio::select! {
            _ = stop_ticker.tick() => {
                if stop.load(Ordering::SeqCst) { break Ok(()); }
            }
            c = cmd_rx.recv() => {
                match c {
                    Some(UiCmd::Chat(text)) => {
                        let m = Msg::Chat { from: String::new(), text };
                        sink.send(Message::text(serde_json::to_string(&m).unwrap())).await.ok();
                    }
                    Some(UiCmd::Deck(slot)) => {
                        let m = Msg::DeckPlay { slot };
                        sink.send(Message::text(serde_json::to_string(&m).unwrap())).await.ok();
                    }
                    Some(UiCmd::Check(until)) => check_until = until,
                    None => {}
                }
            }
            up = up_rx.recv() => {
                if let Some((n, pcm)) = up {
                    match codec.encode_interval(&pcm) {
                        Ok(payload) => {
                            let bytes = frame::build_up(n, &payload);
                            if sink.send(Message::binary(bytes)).await.is_err() {
                                break Err("connection closed during upload".into());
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
                                    // soundcheck lets our own upload back
                                    // in (one interval of honest delay -
                                    // exactly what the others hear)
                                    let who = if other == name {
                                        if mono_ms() < check_until {
                                            Some("you".to_string())
                                        } else {
                                            None
                                        }
                                    } else {
                                        Some(other.to_string())
                                    };
                                    if let Some(who) = who {
                                        let fpi = grid.frames_per_interval() as usize;
                                        match codec.decode_interval(&f.payload, fpi) {
                                            Ok(pcm) => {
                                                lk(&audio).received.insert((who, f.n), pcm);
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
                                Msg::RoomStats { players } => {
                                    let (sent, heard, dropouts) =
                                        lk(&audio).counters();
                                    *lk(&snap.players) =
                                        build_cards(&name, rtt_ms, (sent, heard, dropouts), players);
                                }
                                Msg::Pong { t0, .. } => {
                                    let r = (unix_secs() - t0) * 1000.0;
                                    if (0.0..30_000.0).contains(&r) {
                                        rtt_ms = r;
                                        snap.own_rtt.store(r.to_bits(), Ordering::Relaxed);
                                    }
                                }
                                Msg::Kick { why } => break Err(why),
                                Msg::Chat { from, text } => {
                                    let mut c = lk(&snap.chat);
                                    c.push((from, text));
                                    if c.len() > 60 {
                                        c.remove(0);
                                    }
                                }
                                Msg::DeckState { slots, playing } => {
                                    *lk(&snap.deck) = (slots, playing);
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Err(e)) => break Err(format!("ws: {e}")),
                    None => break Err("hub closed the connection".into()),
                    _ => {}
                }
            }
            _ = net_ticker.tick() => {
                let (sent, heard, dropouts) = lk(&audio).counters();
                let stats = serde_json::to_string(&Msg::Stats {
                    sent,
                    heard,
                    dropouts,
                    rtt_ms,
                })
                .unwrap();
                sink.send(Message::text(stats)).await.ok();
                let t0 = unix_secs();
                sink.send(Message::text(serde_json::to_string(&Msg::Ping { t0 }).unwrap()))
                    .await
                    .ok();
            }
        }
    };
    drop(streams);
    loop_res
}

/// Build the room-strip cards: our own card first, then the hub's list
/// (our hub-side entry filtered out — we render fresher local counters).
fn build_cards(
    name: &str,
    rtt_ms: f64,
    own: (u64, u64, u64),
    players: Vec<PlayerNet>,
) -> Vec<Card> {
    let (sent, heard, dropouts) = own;
    let mut cards: Vec<Card> = players
        .into_iter()
        .filter(|p| p.name != name)
        .map(|p| Card {
            name: p.name,
            rtt_ms: p.rtt_ms,
            sent: p.sent,
            heard: p.heard,
            dropouts: p.dropouts,
            you: false,
        })
        .collect();
    cards.insert(
        0,
        Card {
            name: name.to_string(),
            rtt_ms,
            sent,
            heard,
            dropouts,
            you: true,
        },
    );
    cards
}

// ================= LIVE FOLD =================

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

/// Open one wire packet into the fold lines. Anything that fails the
/// envelope dies silently: a fold must not stutter on garbage.
#[allow(clippy::too_many_arguments)]
fn ingest_live(
    b: &[u8],
    own_salt: [u8; 4],
    key: &[u8; 32],
    openers: &mut std::collections::HashMap<[u8; 4], Opener>,
    dec: &mut opus::Decoder,
    decode_buf: &mut [f32],
    la: &LiveCell,
    echo: bool,
) {
    if b.len() < HDR + TAG || b[0] != V {
        return;
    }
    let salt: [u8; 4] = b[1..5].try_into().unwrap();
    if salt == own_salt && !echo {
        return; // the fold is not a monitor - unless soundcheck armed it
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
        lk(la).push_pcm(salt, &decode_buf[..n], mono_ms());
    }
}

/// The desktop fold: same ephemeral contract as the TUI (docs/LIVE-WIRE.md),
/// GUI plumbing on top — passive snapshots in `Snap::fold`, bloom flag for
/// the banner, mute through `LiveHandles`.
#[allow(clippy::too_many_arguments)]
async fn run_live_session<S, R>(
    opts: &JoinOpts,
    mut sink: S,
    mut src: R,
    snap: &Arc<Snap>,
    live_slot: &Arc<Mutex<Option<LiveCell>>>,
    stop: &Arc<AtomicBool>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<UiCmd>,
    key: [u8; 32],
    bitrate: u32,
    tape_claim: Option<LiveTape>,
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
    use cpal::traits::{DeviceTrait, StreamTrait};
    use tokio_tungstenite::tungstenite::Message;

    let la: LiveCell = Arc::new(Mutex::new(LiveAudio::new(60, 200)));
    {
        let mut l = la.lock().unwrap();
        l.mix = opts.mix.clone();
        l.set_gate(opts.gate_db);
    }
    *lk(live_slot) = Some(la.clone());
    let handles = lk(&la).handles();
    let err_fn = |e| eprintln!("audio stream error: {e}");

    let input_stream = (|| -> Result<cpal::Stream, String> {
        let in_dev = open_device(&opts.input, true)?;
        let (in_cfg, in_fmt) = pick_config(&in_dev, true)?;
        let s_in = la.clone();
        let in_ch = in_cfg.channels() as usize;
        let in_stream = match in_fmt {
            cpal::SampleFormat::F32 => in_dev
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
                        lk(&s_in).capture(&mono);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())?,
            cpal::SampleFormat::I16 => in_dev
                .build_input_stream(
                    &in_cfg.config(),
                    move |data: &[i16], _| {
                        let mono = jamjar_play::downmix(data, in_ch);
                        lk(&s_in).capture(&mono);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| e.to_string())?,
            f => return Err(format!("input sample format {f:?} unsupported")),
        };
        in_stream.play().map_err(|e| e.to_string())?;
        Ok(in_stream)
    })();
    let output_stream = (|| -> Result<cpal::Stream, String> {
        let out_dev = open_device(&opts.output, false)?;
        let (out_cfg, out_fmt) = pick_config(&out_dev, false)?;
        let s_out = la.clone();
        let out_ch = out_cfg.channels() as usize;
        let out_stream = match out_fmt {
            cpal::SampleFormat::F32 => out_dev
                .build_output_stream(
                    &out_cfg.config(),
                    move |data: &mut [f32], _| {
                        let n = data.len() / out_ch;
                        let mut mono = vec![0.0f32; n];
                        lk(&s_out).play(&mut mono);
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
            cpal::SampleFormat::I16 => out_dev
                .build_output_stream(
                    &out_cfg.config(),
                    move |data: &mut [i16], _| {
                        let n = data.len() / out_ch;
                        let mut mono = vec![0.0f32; n];
                        lk(&s_out).play(&mut mono);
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
        out_stream.play().map_err(|e| e.to_string())?;
        Ok(out_stream)
    })();
    if input_stream.is_err() || output_stream.is_err() {
        // fold degrades like the grid: keep whatever halves exist
        handles
            .muted
            .store(input_stream.is_err(), Ordering::Relaxed);
    }
    let mut streams: Vec<cpal::Stream> = Vec::new();
    if let Ok(x) = output_stream {
        streams.push(x);
    }
    if let Ok(x) = input_stream {
        streams.push(x);
    }

    // soundcheck window (mono ms): hub echoes our packets back as "you"
    let mut check_until = 0u64;

    // ---------- identity + carriers ----------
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

    let udp = match hub_hostport(&opts.url).await {
        Ok(hp) => match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            Ok(u) if u.connect(hp).await.is_ok() => Some(u),
            _ => None,
        },
        Err(_) => None,
    };
    if udp.is_none() {
        eprintln!("live fold: UDP unavailable, riding the websocket");
    }
    sink.send(Message::text(
        serde_json::to_string(&Msg::LiveSalt { salt }).unwrap(),
    ))
    .await
    .map_err(|e| e.to_string())?;
    *lk(&snap.joined_at) = Some(Instant::now());
    snap.status.store(ST_CONNECTED, Ordering::SeqCst);

    // rehearsal tape: our own capture rides this same socket as JTP1
    // chunks, stamped on the hub clock (re-anchored on every Pong)
    let mut tape_open = false;
    let mut tape_ready = false;
    let mut tape_log: Vec<tape::Rec> = Vec::new();
    let mut tape_anchor = (Instant::now(), unix_secs());
    if let Some(tp) = &tape_claim {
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
    let mut sent_total = 0u64;
    let mut heard_total = 0u64;
    let mut drop_total = 0u64;
    let mut rtt_ms: f64 = f64::NAN;
    let mut decode_buf = vec![0.0f32; 960];
    let mut rbuf = vec![0u8; 2048];
    let mut encbuf = vec![0u8; 1275];

    let mut feed = tokio::time::interval(Duration::from_millis(20));
    feed.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keep = tokio::time::interval(Duration::from_secs(2));
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut net_ticker = tokio::time::interval(Duration::from_secs(5));
    net_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fold_ticker = tokio::time::interval(Duration::from_secs(1));
    fold_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stop_ticker = tokio::time::interval(Duration::from_millis(200));
    let name = opts.name.clone();

    let loop_res: Result<(), String> = loop {
        tokio::select! {
            _ = stop_ticker.tick() => {
                if stop.load(Ordering::SeqCst) { break Ok(()); }
            }
            c = cmd_rx.recv() => {
                let m = match c {
                    Some(UiCmd::Chat(text)) => Some(Msg::Chat { from: String::new(), text }),
                    Some(UiCmd::Deck(slot)) => Some(Msg::DeckPlay { slot }),
                    Some(UiCmd::Check(until)) => {
                        if until > 0 {
                            check_until = until;
                            lk(&la).set_echo(Some(salt));
                            Some(Msg::LiveEcho { on: true })
                        } else {
                            check_until = 0;
                            lk(&la).set_echo(None);
                            Some(Msg::LiveEcho { on: false })
                        }
                    }
                    None => None,
                };
                if let Some(m) = m {
                    sink.send(Message::text(serde_json::to_string(&m).unwrap())).await.ok();
                }
            }
            _ = feed.tick() => {
                let frames = lk(&la).take_capture();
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
                    let ok = match &udp {
                        Some(u) => u.send(&pkt).await.is_ok(),
                        None => sink.send(Message::binary(pkt)).await.is_ok(),
                    };
                    if ok {
                        sent_total += 1;
                        handles.sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            _ = keep.tick() => {
                if let Some(u) = &udp {
                    // sealed hello: binds/keeps our address in the hub even
                    // while we only listen (NAT)
                    let hello = seal.seal(b"");
                    u.send(&hello).await.ok();
                }
            }
            r = async { match &udp { Some(u) => u.recv(&mut rbuf).await, None => std::future::pending().await } }, if udp.is_some() => {
                if let Ok(n) = r {
                    let pkt: Vec<u8> = rbuf[..n].to_vec();
                    let echo_now = check_until > mono_ms();
                    ingest_live(&pkt, salt, &key, &mut openers, &mut dec, &mut decode_buf, &la, echo_now);
                }
            }
            msg = src.next() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        let echo_now = check_until > mono_ms();
                        ingest_live(&b, salt, &key, &mut openers, &mut dec, &mut decode_buf, &la, echo_now);
                    }
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                            match m {
                                Msg::Chat { from, text } => {
                                    let mut c = lk(&snap.chat);
                                    c.push((from, text));
                                    if c.len() > 60 {
                                        c.remove(0);
                                    }
                                }
                                Msg::DeckState { slots, playing } => {
                                    *lk(&snap.deck) = (slots, playing);
                                }
                                Msg::LiveRoster { peers } => {
                                    let named: Vec<(String, [u8; 4])> = peers.iter()
                                        .filter(|p| p.salt != salt)
                                        .map(|p| (p.name.clone(), p.salt))
                                        .collect();
                                    for p in &peers {
                                        openers.entry(p.salt).or_insert_with(|| Opener::new(&key, p.salt));
                                    }
                                    lk(&la).apply_roster(&named);
                                }
                                Msg::RoomStats { players } => {
                                    *lk(&snap.players) = build_cards(
                                        &name,
                                        if rtt_ms.is_finite() { rtt_ms } else { 0.0 },
                                        (sent_total, heard_total, drop_total),
                                        players,
                                    );
                                }
                                Msg::Pong { t0, t1, .. } => {
                                    let r = (unix_secs() - t0) * 1000.0;
                                    if (0.0..30_000.0).contains(&r) {
                                        rtt_ms = r;
                                        snap.own_rtt.store(r.to_bits(), Ordering::Relaxed);
                                    }
                                    tape_anchor = (Instant::now(), t1 + r / 2000.0);
                                }
                                Msg::TapeReady { .. } => {
                                    tape_ready = true;
                                    *lk(&snap.tape) = true;
                                    eprintln!("REC: this hub keeps a rehearsal tape");
                                }
                                Msg::TapeError { why } => {
                                    tape_open = false;
                                    tape_ready = false;
                                    tape_log.clear();
                                    eprintln!("tape refused: {why}");
                                }
                                Msg::Kick { why } => break Err(why),
                                _ => {}
                            }
                        }
                    }
                    Some(Err(e)) => break Err(format!("ws: {e}")),
                    None => break Err("hub closed the connection".into()),
                    _ => {}
                }
            }
            _ = net_ticker.tick() => {
                let st = lk(&la).stats();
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
                sink.send(Message::text(serde_json::to_string(&Msg::Ping { t0 }).unwrap()))
                    .await
                    .ok();
                if tape_open && tape_ready && !tape_log.is_empty() {
                    let recs = std::mem::take(&mut tape_log);
                    sink.send(Message::binary(tape::write_chunk(&recs)))
                        .await
                        .ok();
                }
            }
            _ = fold_ticker.tick() => {
                if check_until > 0 && mono_ms() > check_until {
                    check_until = 0;
                    lk(&la).set_echo(None);
                    sink.send(Message::text(
                        serde_json::to_string(&Msg::LiveEcho { on: false }).unwrap(),
                    )).await.ok();
                }
                let (rows, st) = {
                    let g = lk(&la);
                    let rows: Vec<FoldRow> = g
                        .fold_rows()
                        .into_iter()
                        .map(|(name, fill_ms, jit_ms, bloomed)| FoldRow {
                            name,
                            fill_ms,
                            jit_ms,
                            bloomed,
                        })
                        .collect();
                    (rows, g.stats())
                };
                heard_total += st.heard;
                drop_total += st.dropouts;
                let bloom = rows.iter().any(|r| r.bloomed);
                snap.bloom.store(bloom, Ordering::Relaxed);
                *lk(&snap.fold) = rows;
            }
        }
    };
    drop(streams);
    loop_res
}
