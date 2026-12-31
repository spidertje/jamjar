//! jamjar as a CLAP plugin: your DAW becomes the jam instrument.
//!
//! v0 config is read from environment variables before launching the DAW:
//!   JAMJAR_URL   ws://host:9443          (default ws://127.0.0.1:9443)
//!   JAMJAR_TOKEN session token
//!   JAMJAR_NAME  player name             (default "daw")
//!   JAMJAR_NO_CLICK=1  omit hub click from output (host click monitors)
//!
//! Model: the plugin's INPUT is your track audio — captured, encoded and
//! uploaded per grid interval. The plugin's OUTPUT is the hub click +
//! everyone else's previous interval, grid-aligned. Record the plugin's
//! output track and that stem is aligned by construction.
//!
//! v0 keeps the hub tempo authoritative (match your DAW tempo to the
//! session bpm); host-tempo re-anchoring is the next P2 step. Audio
//! assumes a realtime host (live playback), not offline bounce renders.
use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts,
    PluginAudioPortsImpl,
};
use clack_extensions::params::{
    ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, PluginAudioProcessorParams,
    PluginMainThreadParams, PluginParams,
};
use clack_plugin::events::event_types::{ParamValueEvent, TransportEvent, TransportFlags};
use clack_plugin::prelude::*;
use jamjar_engine::{
    click::render_click,
    clock::Grid,
    clocksync::{estimate, Sample},
    codec::Codec,
    frame,
    proto::{valid_grid, Msg},
};
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{connect, stream::MaybeTlsStream, Error as WsError, Message as WsMsg};

const FRAMES_PER_MS: f64 = 48.0; // 48 kHz

// CLAP parameter ids (stable; never reuse once shipped)
pub const PID_CLICK_LEVEL: u32 = 1;
pub const PID_OTHERS_LEVEL: u32 = 2;

pub struct JamJarPlugin;

impl Plugin for JamJarPlugin {
    type AudioProcessor<'a> = JamJarAudio;
    type Shared<'a> = SharedCfg;
    type MainThread<'a> = MainSess;

    fn declare_extensions(
        builder: &mut PluginExtensions<Self>,
        _shared: Option<&Self::Shared<'_>>,
    ) {
        builder.register::<PluginParams>();
        builder.register::<PluginAudioPorts>();
    }
}

impl DefaultPluginFactory for JamJarPlugin {
    fn get_descriptor() -> PluginDescriptor {
        PluginDescriptor::new("com.jamjar.jamjar", "jamjar")
    }

    fn new_shared(_host: HostSharedHandle<'_>) -> Result<Self::Shared<'_>, PluginError> {
        Ok(SharedCfg(Arc::new(Config::from_env())))
    }

    fn new_main_thread<'a>(
        _host: HostMainThreadHandle<'a>,
        shared: &'a Self::Shared<'a>,
    ) -> Result<Self::MainThread<'a>, PluginError> {
        let session = Session::spawn(Arc::clone(&shared.0));
        Ok(MainSess(session))
    }
}

// Audio port layout: REAPER (and every proper CLAP host) only wires ports the
// plugin explicitly declares, and only feeds the MAIN pair with track audio.
// Without this declaration the plugin receives zero-channel buffers: process()
// runs but reads and writes nothing (silent in REAPER, invisible to a
// self-written harness that hands out buffers unconditionally).
const N_AUDIO_INPUTS: u32 = 24;

impl PluginAudioPortsImpl for MainSess {
    fn count(&self, is_input: bool) -> u32 {
        if is_input {
            N_AUDIO_INPUTS
        } else {
            1
        }
    }

    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        if is_input {
            if index == 0 {
                writer.set(&AudioPortInfo {
                    id: ClapId::new(100),
                    name: b"Main In",
                    channel_count: 2,
                    flags: AudioPortFlags::IS_MAIN,
                    port_type: Some(AudioPortType::STEREO),
                    in_place_pair: None,
                });
            } else {
                writer.set(&AudioPortInfo {
                    id: ClapId::new(100 + index),
                    name: b"Lane",
                    channel_count: 1,
                    flags: AudioPortFlags::empty(),
                    port_type: Some(AudioPortType::MONO),
                    in_place_pair: None,
                });
            }
        } else {
            writer.set(&AudioPortInfo {
                id: ClapId::new(200),
                name: b"Main Out",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            });
        }
    }
}

pub struct Config {
    url: String,
    token: String,
    name: String,
    no_click: bool,
}

// clack marker traits (newtypes to satisfy the orphan rule).
pub struct SharedCfg(pub Arc<Config>);
pub struct MainSess(pub Arc<Session>);
impl PluginShared<'_> for SharedCfg {}
impl<'a> PluginMainThread<'a, SharedCfg> for MainSess {}

impl PluginMainThreadParams for MainSess {
    fn count(&self) -> u32 {
        2
    }

    fn get_info(&self, param_index: u32, info: &mut ParamInfoWriter) {
        let flags = ParamInfoFlags::IS_AUTOMATABLE;
        let (id, name, module, def): (ClapId, &[u8], &[u8], f64) = match param_index {
            0 => (ClapId::new(PID_CLICK_LEVEL), b"Click Level", b"jamjar", 1.0),
            1 => (
                ClapId::new(PID_OTHERS_LEVEL),
                b"Others Level",
                b"jamjar",
                1.0,
            ),
            _ => return,
        };
        info.set(&ParamInfo {
            id,
            flags,
            cookie: Default::default(),
            name,
            module,
            min_value: 0.0,
            max_value: 1.0,
            default_value: def,
        });
    }

    fn get_value(&self, param_id: ClapId) -> Option<f64> {
        self.0.level(param_id.get())
    }

    fn value_to_text(
        &self,
        _param_id: ClapId,
        value: f64,
        writer: &mut ParamDisplayWriter,
    ) -> core::fmt::Result {
        use std::fmt::Write as _;
        write!(writer, "{:.0}%", value * 100.0)
    }

    fn text_to_value(&self, param_id: ClapId, text: &CStr) -> Option<f64> {
        let s = text.to_str().ok()?.trim().trim_end_matches('%');
        let v: f64 = s.parse().ok()?;
        let v = if s.ends_with('%') || v > 1.0 {
            v / 100.0
        } else {
            v
        };
        if self.0.level(param_id.get()).is_some() {
            Some(v.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    fn flush(
        &self,
        input_parameter_changes: &clack_plugin::events::io::InputEvents,
        _output_parameter_changes: &mut clack_plugin::events::io::OutputEvents,
    ) {
        self.0.apply_param_events(input_parameter_changes);
    }
}

impl Config {
    pub fn from_env() -> Config {
        let file = file_config();
        let get = |k: &str, d: &str| {
            std::env::var(k)
                .ok()
                .or_else(|| file.get(k).cloned())
                .unwrap_or_else(|| d.to_string())
        };
        Config {
            url: get("JAMJAR_URL", "ws://127.0.0.1:9443"),
            token: get("JAMJAR_TOKEN", "letmein"),
            name: get("JAMJAR_NAME", "daw"),
            no_click: std::env::var("JAMJAR_NO_CLICK").is_ok()
                || file.contains_key("JAMJAR_NO_CLICK"),
        }
    }
    /// layered build with explicit lookup — testable without touching the env
    #[cfg(test)]
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Config {
        Config {
            url: lookup("JAMJAR_URL").unwrap_or_else(|| "ws://127.0.0.1:9443".into()),
            token: lookup("JAMJAR_TOKEN").unwrap_or_else(|| "letmein".into()),
            name: lookup("JAMJAR_NAME").unwrap_or_else(|| "daw".into()),
            no_click: lookup("JAMJAR_NO_CLICK").is_some(),
        }
    }
}

/// ~/.jamjar/config.env — written by the jamjar:// join handler so a plain
/// double-clicked REAPER knows the session (explicit env vars still win).
/// Override the path with JAMJAR_CONFIG_FILE.
fn config_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("JAMJAR_CONFIG_FILE") {
        return Some(p.into());
    }
    std::env::var("HOME")
        .ok()
        .map(|h| std::path::Path::new(&h).join(".jamjar/config.env"))
}

fn parse_kv(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(v);
            out.insert(k.trim().to_string(), v.to_string());
        }
    }
    out
}

fn file_config() -> std::collections::HashMap<String, String> {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse_kv(&t))
        .unwrap_or_default()
}

fn unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// User-visible heartbeat: REAPER-side proof that the plugin actually
/// loaded and connected. Written by the net thread to ~/.jamjar/status.json
/// (override with JAMJAR_STATE_FILE); check with `tools/macos/jamjar status`.
fn state_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("JAMJAR_STATE_FILE") {
        return Some(p.into());
    }
    std::env::var("HOME")
        .ok()
        .map(|h| std::path::Path::new(&h).join(".jamjar/status.json"))
}

fn write_state(path: &Option<std::path::PathBuf>, fields: serde_json::Value) {
    let Some(p) = path else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, fields.to_string());
}

/// State shared between the audio thread and the net thread.
pub struct Session {
    cfg: Arc<Config>,
    inner: Mutex<Inner>,
    // net-thread lifecycle: set when the plugin instance goes away
    shutdown: AtomicBool,
    /// Set by net_loop when it has left its loop; module-unloading wrappers
    /// (VST3 shells) poll this before dlclose can happen.
    stopped: AtomicBool,
    // CLAP parameter values as f64 bit patterns (audio<->main thread safe)
    click_level: AtomicU64,
    others_level: AtomicU64,
    /// host sample rate (f64 bits) from the CLAP audio config, 0 = unknown
    host_sr_bits: AtomicU64,
}

impl Session {
    pub fn level(&self, pid: u32) -> Option<f64> {
        let bits = match pid {
            PID_CLICK_LEVEL => self.click_level.load(Ordering::Relaxed),
            PID_OTHERS_LEVEL => self.others_level.load(Ordering::Relaxed),
            _ => return None,
        };
        Some(f64::from_bits(bits))
    }
    /// Host callback rate, captured by the wrapper at activation (AU:
    /// `ProcessSpec.sample_rate`). The grid stays at 48 kHz; the audio core
    /// bridges when these differ.
    pub fn set_host_sr(&self, sr: f64) {
        self.host_sr_bits.store(sr.to_bits(), Ordering::Relaxed);
    }

    /// Transport snapshot API for non-CLAP wrappers (VST3 shell); mirrors
    /// what the CLAP glue feeds through apply_transport_fields. flags_bits
    /// uses the CLAP bit layout for the shared diagnostics: 1 tempo,
    /// 2 beats-timeline, 4 time-timeline, 8 song-pos, 16 playing.
    pub fn set_transport(&self, t: &HostTransport, flags_bits: u32) {
        let mut st = self.inner.lock().unwrap();
        apply_transport_fields(&mut st, t, flags_bits);
    }

    /// Debug aid for wrappers without stderr (VST3 shells in closed DAWs):
    /// the last heartbeat JSON exactly as written to ~/.jamjar/status.json.
    pub fn status_json(&self) -> String {
        state_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
    }

    /// Ask the net thread to stop (wrapper instance dropped).
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    /// True once the network thread has left its loop.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn set_level(&self, pid: u32, v: f64) {
        let v = v.clamp(0.0, 1.0);
        let bits = v.to_bits();
        match pid {
            PID_CLICK_LEVEL => self.click_level.store(bits, Ordering::Relaxed),
            PID_OTHERS_LEVEL => self.others_level.store(bits, Ordering::Relaxed),
            _ => {}
        }
    }
    fn apply_param_events(&self, input: &clack_plugin::events::io::InputEvents) {
        for ev in input.iter() {
            if let Some(pv) = ev.as_event::<ParamValueEvent>() {
                if let Some(id) = pv.param_id() {
                    self.set_level(id.get(), pv.value());
                }
            }
        }
    }
    /// Snapshot the host transport; start edges and bar jumps re-anchor the
    /// grid so interval cuts (and click downbeats) land on DAW bar lines.
    fn apply_transport_events(&self, input: &clack_plugin::events::io::InputEvents) {
        let mut st = self.inner.lock().unwrap();
        for ev in input.iter() {
            if let Some(t) = ev.as_event::<TransportEvent>() {
                apply_transport(&mut st, t);
            }
        }
    }
}

/// cached JJ_DEBUG flag (`env::var` allocates: never on the audio thread)
pub fn jj_dbg() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("JJ_DEBUG").is_ok())
}

/// Format-agnostic host transport snapshot (AU, standalone; CLAP maps its
/// event flags onto this).
#[derive(Clone, Copy, Debug)]
pub struct HostTransport {
    pub beats: Option<f64>,
    pub bar: Option<f64>,
    pub tempo: Option<f64>,
    pub playing: bool,
}

/// Shared transport state machine, plain fields so every host wrapper can
/// feed it; CLAP additionally passes its availability flags.
fn apply_transport_fields(st: &mut Inner, t: &HostTransport, flags_bits: u32) {
    let play_edge = t.playing && !st.host_was_playing;
    let mut bar_jump = false;
    // only trust beat fields when the host actually provides them
    if let Some(beats) = t.beats {
        let bar = t.bar.unwrap_or(st.host_bar);
        bar_jump = st.host_seen && (bar - st.host_bar).abs() > 2.0;
        st.host_beats = beats;
        st.host_bar = bar;
    }
    if let Some(tempo) = t.tempo {
        st.host_tempo = tempo;
    }
    st.host_playing = t.playing;
    st.host_seen = true;
    st.host_flags = flags_bits;
    if st.anchored && (bar_jump || play_edge) {
        st.anchored = false; // re-anchor at the next block
    }
    if st.ready
        && t.tempo.is_some()
        && (st.host_tempo - st.grid.bpm).abs() > 0.5
        && st.consumed_out > st.host_warn_frame
    {
        eprintln!(
            "[jamjar-clap] WARNING: DAW tempo {:.1} != session bpm {:.1} — set the DAW to the session tempo",
            st.host_tempo, st.grid.bpm
        );
        st.host_warn_frame = st.consumed_out + st.grid.frames_per_interval();
    }
    st.host_was_playing = t.playing;
}

/// Apply one transport snapshot to the grid state. CLAP hosts may deliver
/// transport as main-thread events, as the per-block `Process` snapshot, or
/// both — REAPER is snapshot-only, so every path must funnel through here
/// (reading only the event queue leaves the plugin transport-blind in REAPER:
/// no click, no capture, sent stays 0 while reception keeps working).
fn apply_transport(st: &mut Inner, t: &TransportEvent) {
    let has_beats = t.flags.contains(TransportFlags::HAS_BEATS_TIMELINE);
    apply_transport_fields(
        st,
        &HostTransport {
            beats: has_beats.then(|| t.song_pos_beats.to_float()),
            bar: has_beats.then(|| t.bar_start.to_float()),
            tempo: t
                .flags
                .contains(TransportFlags::HAS_TEMPO)
                .then_some(t.tempo),
            playing: t.flags.contains(TransportFlags::IS_PLAYING),
        },
        t.flags.bits(),
    );
}

struct Inner {
    ready: bool, // welcome + clock sync done
    /// host<->grid sample-rate bridge, built lazily on first process block
    bridge: Option<jamjar_engine::resample::RateBridge>,
    /// fractional carry for host->grid frame accounting when bridged
    rx_acc: f64,
    anchored: bool, // audio counters tied to the grid
    grid: Grid,
    click: Vec<f32>,
    t0_ms: f64,
    // grid clock: (monotonic instant, hub seconds at that instant) — set at
    // sync and re-anchored by small pong corrections, never re-read from the
    // wall clock per block (NTP steps must not jump the grid)
    clock: (Instant, f64),
    // capture side (counters in samples since anchor)
    consumed_in: u64,
    boundary_n: u64, // grid interval ending at the next capture boundary
    cap_buf: Vec<f32>,
    to_send: Vec<(u64, Vec<f32>)>,
    // interval buffers returned by the network thread: the render path
    // stages into a recycled Vec instead of allocating (audit M5)
    spares: Vec<Vec<f32>>,
    // playback side
    consumed_out: u64,
    out_next: u64, // next interval to build render for
    render: Vec<f32>,
    render_pos: usize,
    others: HashMap<u64, Vec<f32>>, // interval n -> summed audio of others
    sent: u64,
    heard: u64,
    dropouts: u64,
    // host (DAW) transport snapshot from CLAP transport events
    host_beats: f64,
    host_bar: f64,
    host_tempo: f64,
    host_playing: bool,
    host_was_playing: bool,
    host_seen: bool,
    host_flags: u32,
    // audio-callback liveness diagnostics (blocks processed by the host)
    proc_blocks: u64,
    // one-shot render phase offset (frames) applied after the first rebuild
    init_pos: usize,
    init_pending: bool,
    host_warn_frame: u64,
}

impl Session {
    /// Create a session and start its net thread (used by every wrapper:
    /// CLAP, AU, harness tools).
    pub fn spawn(cfg: Arc<Config>) -> Arc<Session> {
        let s = Arc::new(Session::new(cfg));
        let s2 = Arc::clone(&s);
        std::thread::spawn(move || net_loop(s2));
        s
    }

    pub fn new(cfg: Arc<Config>) -> Session {
        Session {
            click_level: AtomicU64::new(1.0f64.to_bits()),
            others_level: AtomicU64::new(1.0f64.to_bits()),
            host_sr_bits: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            cfg,
            inner: Mutex::new(Inner {
                ready: false,
                bridge: None,
                rx_acc: 0.0,
                anchored: false,
                grid: Grid {
                    bpm: 120.0,
                    bpi: 4,
                    sample_rate: 48000,
                },
                click: Vec::new(),
                t0_ms: 0.0,
                clock: (Instant::now(), 0.0),
                consumed_in: 0,
                boundary_n: 0,
                cap_buf: Vec::new(),
                to_send: Vec::new(),
                spares: Vec::new(),
                consumed_out: 0,
                out_next: 0,
                render: Vec::new(),
                render_pos: 0,
                others: HashMap::new(),
                sent: 0,
                heard: 0,
                dropouts: 0,
                host_beats: 0.0,
                host_bar: 0.0,
                host_tempo: 0.0,
                host_playing: false,
                host_was_playing: false,
                host_seen: false,
                host_flags: 0,
                proc_blocks: 0,
                init_pos: 0,
                init_pending: false,
                host_warn_frame: 0,
            }),
        }
    }

    fn hub_frame_locked(&self, st: &Inner) -> u64 {
        // monotonic grid clock: hub seconds = anchor + elapsed since anchor
        let hub_secs = st.clock.1 + st.clock.0.elapsed().as_secs_f64();
        ((hub_secs * 1000.0 - st.t0_ms).max(0.0) * FRAMES_PER_MS) as u64
    }
}

fn net_loop(session: Arc<Session>) {
    let state = state_path();
    let mut backoff = 1u64;
    loop {
        if session.shutdown.load(Ordering::Relaxed) {
            session.stopped.store(true, Ordering::SeqCst);
            write_state(
                &state,
                serde_json::json!({"state": "stopped", "name": session.cfg.name,
                    "pid": std::process::id(), "ts": unix_secs()}),
            );
            return;
        }
        if let Err(e) = run_session(&session, &state) {
            if session.shutdown.load(Ordering::Relaxed) {
                continue; // next iteration writes "stopped"
            }
            eprintln!("[jamjar-clap] session closed: {e}");
            write_state(
                &state,
                serde_json::json!({"state": "disconnected", "why": e,
                    "name": session.cfg.name, "url": session.cfg.url,
                    "pid": std::process::id(), "ts": unix_secs()}),
            );
            {
                let mut st = session.inner.lock().unwrap();
                st.ready = false;
                st.anchored = false;
            }
            // interruptible backoff: unload-polling wrappers must not have to
            // wait out the full sleep.
            for _ in 0..(backoff * 10) {
                if session.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            backoff = (backoff * 2).min(15);
        }
    }
}

fn run_session(session: &Arc<Session>, state: &Option<std::path::PathBuf>) -> Result<(), String> {
    let cfg = &session.cfg;
    // wss:// against a jamjar hub with the built-in self-signed cert: hand
    // the band one ca.pem and start REAPER with JAMJAR_CA=/path/ca.pem — the
    // chain verifies properly (private CA), this is not a bypass.
    let ca = std::env::var("JAMJAR_CA")
        .or_else(|_| std::env::var("JJ_CA"))
        .ok()
        .filter(|s| !s.is_empty());
    let (mut ws, _) = match (&ca, cfg.url.starts_with("wss://")) {
        (Some(path), true) => {
            use tungstenite::client::IntoClientRequest;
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
            let tls = std::sync::Arc::new(
                // default provider (aws-lc-rs): the one that cross-builds
                // ring provider: matches tungstenite's webpki-roots
                // resolution in this graph (single provider, mingw-safe).
                #[allow(deprecated)]
                rustls::ClientConfig::builder_with_provider(
                    rustls::crypto::ring::default_provider().into(),
                )
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth(),
            );
            let req = cfg
                .url
                .as_str()
                .into_client_request()
                .map_err(|e| e.to_string())?;
            let host = req.uri().host().ok_or("wss url without host")?.to_string();
            let port = req.uri().port_u16().unwrap_or(443);
            let tcp = std::net::TcpStream::connect((host.as_str(), port))
                .map_err(|e| format!("{host}:{port}: {e}"))?;
            tungstenite::client_tls_with_config(
                req,
                tcp,
                None,
                Some(tungstenite::Connector::Rustls(tls)),
            )
            .map_err(|e| e.to_string())?
        }
        _ => connect(&cfg.url).map_err(|e| e.to_string())?,
    };
    if let MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(60)))
            .map_err(|e| e.to_string())?;
    }
    ws.send(WsMsg::text(
        serde_json::to_string(&Msg::Join {
            room: "session".into(),
            name: cfg.name.clone(),
            token: cfg.token.clone(),
            // the plugin stays on the grid: it records, it does not fold
            live: false,
        })
        .map_err(|e| e.to_string())?,
    ))
    .map_err(|e| e.to_string())?;

    let (bpm, bpi, t0_ms) = loop {
        match ws.read().map_err(|e| e.to_string())? {
            WsMsg::Text(t) => match serde_json::from_str::<Msg>(t.as_str()) {
                Ok(Msg::Welcome {
                    bpm,
                    bpi,
                    t0_millis,
                    ..
                }) => break (bpm, bpi, t0_millis as f64),
                Ok(Msg::Error { why }) => return Err(why),
                _ => {}
            },
            WsMsg::Close(_) => return Err("closed before welcome".into()),
            _ => {}
        }
    };
    // never let a bad hub drive divide-by-zero or nonsense frame math
    if !valid_grid(bpm, bpi) {
        return Err(format!("hub sent invalid grid: bpm={bpm} bpi={bpi}"));
    }

    let mut samples = Vec::new();
    for _ in 0..4 {
        let t0 = unix_secs();
        ws.send(WsMsg::text(
            serde_json::to_string(&Msg::Ping { t0 }).unwrap(),
        ))
        .map_err(|e| e.to_string())?;
        loop {
            if let WsMsg::Text(t) = ws.read().map_err(|e| e.to_string())? {
                if let Ok(Msg::Pong { t0: a, t1, t2 }) = serde_json::from_str(t.as_str()) {
                    samples.push(Sample {
                        t0: a,
                        t1,
                        t2,
                        t3: unix_secs(),
                    });
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let sync = estimate(&samples).ok_or("no pong samples")?;

    let grid = Grid {
        bpm,
        bpi,
        sample_rate: 48000,
    };
    {
        let mut st = session.inner.lock().unwrap();
        st.grid = grid;
        st.click = render_click(&grid);
        st.t0_ms = t0_ms;
        // anchor the monotonic grid clock (wall clock is read exactly here,
        // never per-block)
        st.clock = (Instant::now(), unix_secs() + sync.offset);
        st.ready = true;
    }
    eprintln!(
        "[jamjar-clap] joined bpm={} bpi={} fpi={} t0_ms={} offset={:+.4}s rtt={:.4}s",
        bpm,
        bpi,
        grid.frames_per_interval(),
        t0_ms,
        sync.offset,
        sync.delay
    );
    write_state(
        state,
        serde_json::json!({"state": "connected", "name": cfg.name, "url": cfg.url,
            "bpm": bpm, "bpi": bpi, "t0_millis": t0_ms,
            "rtt_ms": sync.delay * 1000.0, "offset_ms": sync.offset * 1000.0,
            "pid": std::process::id(), "ts": unix_secs()}),
    );

    let mut codec = Codec::new()?;
    let mut last_ping = Instant::now();
    let dbg = std::env::var("JJ_DEBUG").is_ok();
    loop {
        if session.shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        // drain upload queue -> encode -> send
        loop {
            let item = {
                let mut g = session.inner.lock().unwrap();
                if g.to_send.is_empty() {
                    None
                } else {
                    Some(g.to_send.remove(0))
                }
            };
            let Some((n, pcm)) = item else { break };
            let blob = codec.encode_interval(&pcm)?;
            ws.send(WsMsg::binary(frame::build_up(n, &blob)))
                .map_err(|e| e.to_string())?;
            // hand the buffer back to the render thread's staging pool
            let mut g = session.inner.lock().unwrap();
            g.sent += 1;
            if g.spares.len() < 8 {
                g.spares.push(pcm);
            }
        }
        if last_ping.elapsed() > Duration::from_secs(5) {
            last_ping = Instant::now();
            // heartbeat: prove we are alive and jamming (counters + ts)
            let (sent, heard, dropouts, playing, host_seen, host_tempo, host_flags, blocks) = {
                let st = session.inner.lock().unwrap();
                (
                    st.sent,
                    st.heard,
                    st.dropouts,
                    st.host_playing,
                    st.host_seen,
                    st.host_tempo,
                    st.host_flags,
                    st.proc_blocks,
                )
            };
            write_state(
                state,
                serde_json::json!({"state": "connected", "name": cfg.name, "url": cfg.url,
                    "bpm": grid.bpm, "bpi": grid.bpi, "t0_millis": t0_ms,
                    "sent": sent, "heard": heard, "dropouts": dropouts,
                    "playing": playing, "host_seen": host_seen, "host_tempo": host_tempo,
                    "host_flags": host_flags, "blocks": blocks,
                    "pid": std::process::id(), "ts": unix_secs()}),
            );
            let t0 = unix_secs();
            ws.send(WsMsg::text(
                serde_json::to_string(&Msg::Ping { t0 }).unwrap(),
            ))
            .map_err(|e| e.to_string())?;
        }
        match ws.read() {
            Ok(WsMsg::Binary(b)) => {
                let f = frame::parse(&b).map_err(|e| e.to_string())?;
                if f.kind == frame::KIND_DOWN && f.player != Some(cfg.name.as_str()) {
                    let fpi = grid.frames_per_interval() as usize;
                    if let Ok(pcm) = codec.decode_interval(&f.payload, fpi) {
                        let mut st = session.inner.lock().unwrap();
                        let e = st.others.entry(f.n).or_insert_with(|| vec![0.0; fpi]);
                        if e.len() == pcm.len() {
                            for (d, s) in e.iter_mut().zip(&pcm) {
                                *d += *s;
                            }
                        }
                        st.heard += 1;
                        if dbg {
                            eprintln!("[jamjar-clap] down n={} from={:?}", f.n, f.player);
                        }
                    }
                }
            }
            Ok(WsMsg::Text(t)) => {
                if let Ok(Msg::Kick { why }) = serde_json::from_str::<Msg>(t.as_str()) {
                    return Err(why);
                }
                if let Ok(Msg::Pong { t0, t1, t2 }) = serde_json::from_str(t.as_str()) {
                    let s = Sample {
                        t0,
                        t1,
                        t2,
                        t3: unix_secs(),
                    };
                    // only accept low-jitter updates (small drift tweaks):
                    // re-anchor the monotonic clock, never step it per block
                    if s.delay() < 0.02 {
                        let offset = ((s.t1 - s.t0) + (s.t2 - s.t3)) / 2.0;
                        let mut st = session.inner.lock().unwrap();
                        st.clock = (Instant::now(), unix_secs() + offset);
                    }
                }
            }
            Ok(WsMsg::Close(_)) => return Err("hub closed".into()),
            Ok(_) => {}
            Err(WsError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
        // prune received intervals far behind playback
        let keep = {
            let st = session.inner.lock().unwrap();
            st.boundary_n.saturating_sub(8)
        };
        session
            .inner
            .lock()
            .unwrap()
            .others
            .retain(|n, _| *n >= keep);
    }
}

clack_export_entry!(SinglePluginEntry<JamJarPlugin>);

impl Session {
    /// Core audio step, format-agnostic: mono host-rate input -> mono
    /// host-rate output (click + others), bridged internally when the host
    /// sample rate differs from the hub grid. CLAP and AU wrappers do their
    /// own channel up/down-mixing around this call.
    pub fn process_frames(&self, mono: &[f32], out: &mut Vec<f32>) {
        // audio-callback liveness counter (exported via status heartbeat)
        {
            let mut st = self.inner.lock().unwrap();
            st.proc_blocks += 1;
        }
        let n = out.len().min(mono.len());
        if n == 0 {
            return;
        }
        // ---- capture + interval shipping ----
        {
            let mut st = self.inner.lock().unwrap();
            if st.ready && !st.anchored {
                let fpi = st.grid.frames_per_interval();
                let now = self.hub_frame_locked(&st);
                st.anchored = true;
                // capture boundaries stay aligned to the HUB grid (so our
                // stems mix down aligned with everyone else's); only the
                // RENDER phase (click downbeats + when we hear others) follows
                // the DAW transport: init_pos shifts the first buffer so the
                // click lands on the next host bar line
                st.consumed_in = now % fpi;
                st.boundary_n = now / fpi;
                st.out_next = now / fpi;
                let host_wait = if st.host_seen && st.host_playing {
                    let (w, _) = st.grid.anchor_to_host(now, st.host_beats);
                    w
                } else {
                    0
                };
                st.init_pos = (fpi - host_wait).min(fpi - 1) as usize;
                if jj_dbg() {
                    eprintln!(
                        "[jjdbg] anchor blk={} now={now} beats={:.4} wait={host_wait} init={} playing={}",
                        st.proc_blocks,
                        st.host_beats,
                        st.init_pos,
                        st.host_seen && st.host_playing
                    );
                }
                st.init_pending = true;
                st.render.clear();
                st.render_pos = 0;
                st.cap_buf.clear();
            }
            if st.ready && st.anchored {
                let fpi = st.grid.frames_per_interval();
                if st.bridge.is_none() {
                    let hsr = f64::from_bits(self.host_sr_bits.load(Ordering::Relaxed));
                    let gsr = st.grid.sample_rate as f64;
                    if hsr.is_finite() && hsr > 1.0 && (hsr - gsr).abs() > 0.5 {
                        st.bridge = Some(jamjar_engine::resample::RateBridge::new(hsr, gsr));
                        eprintln!("[jamjar-clap] resampling host {hsr} Hz <-> grid {gsr} Hz");
                    }
                }
                let inner = &mut *st; // split-field borrow through the guard
                let cap_n = match (&mut inner.bridge, &mut inner.cap_buf) {
                    (Some(b), cap) => {
                        b.tx.push(mono);
                        let got = b.tx.drain_append(cap);
                        if jj_dbg() && inner.proc_blocks.is_multiple_of(200) {
                            eprintln!(
                                "[jjdbg] tx n={n} cap={got} txq={} consumed_in={}",
                                b.tx.available(),
                                inner.consumed_in
                            );
                        }
                        got
                    }
                    (None, cap) => {
                        cap.extend_from_slice(mono);
                        n
                    }
                };
                st.consumed_in += cap_n as u64;
                while st.consumed_in >= fpi {
                    let need = fpi as usize;
                    let have = st.cap_buf.len().min(need);
                    // recycled staging buffer: capacity survives the queue,
                    // so steady state allocates nothing on the render thread
                    let mut data: Vec<f32> = st.spares.pop().unwrap_or_default();
                    data.clear();
                    data.extend(st.cap_buf.drain(..have));
                    if data.len() < need {
                        // partial first interval: front-pad to full length
                        data.splice(0..0, std::iter::repeat_n(0.0, need - data.len()));
                    }
                    st.consumed_in -= fpi;
                    let n_abs = st.boundary_n;
                    st.boundary_n += 1;
                    if st.to_send.len() < 4 {
                        st.to_send.push((n_abs, data));
                    } else {
                        st.dropouts += 1; // backpressure: hub too slow
                    }
                }
            }
        }

        // ---- render = click + others[previous interval] ----
        out.fill(0.0);
        {
            let mut guard = self.inner.lock().unwrap();
            let st = &mut *guard;
            if st.ready && st.anchored {
                let fpi = st.grid.frames_per_interval() as usize;
                let no_click = self.cfg.no_click;
                let others_gain = self.level(PID_OTHERS_LEVEL).unwrap_or(1.0) as f32;
                let click_gain = self.level(PID_CLICK_LEVEL).unwrap_or(1.0) as f32;
                let hsr = f64::from_bits(self.host_sr_bits.load(Ordering::Relaxed));
                let gsr = st.grid.sample_rate as f64;
                let bridged = st.bridge.is_some();
                // exactly the 48 kHz frames that yield n host frames this
                // block (fraction carried across blocks); pushing any slack
                // would grow the queue and accumulate latency block after
                // block
                let target = if bridged {
                    let exact = (n as f64) * gsr / hsr + st.rx_acc;
                    let m = exact as usize;
                    st.rx_acc = exact - m as f64;
                    m
                } else {
                    n
                };
                let mut buf48 = if bridged {
                    vec![0.0f32; target]
                } else {
                    Vec::new()
                };
                let dst: &mut Vec<f32> = if bridged { &mut buf48 } else { out };
                let mut i = 0usize;
                while i < target {
                    if st.render_pos >= st.render.len() {
                        // the render edge may be DAW-phase-shifted from the
                        // hub grid: pick the latest interval actually CLOSED
                        // at this wall moment instead of incrementing a blind
                        // counter (which would outrun the live hub relay)
                        let now_f = self.hub_frame_locked(&*st);
                        let closed = now_f / st.grid.frames_per_interval();
                        st.out_next = closed;
                        let prev = closed.saturating_sub(1);
                        let mut r = vec![0.0f32; fpi];
                        // if the freshest interval hasn't landed yet (upload
                        // races the render edge by tens of ms), fall back one
                        // interval instead of rendering silence
                        let use_n = if st.others.contains_key(&prev) {
                            prev
                        } else {
                            prev.saturating_sub(1)
                        };
                        if jj_dbg() {
                            eprintln!(
                                "[jamjar-clap] rebuild prev={prev} use={use_n} others?={} others_gain={others_gain} click_gain={click_gain}",
                                st.others.contains_key(&use_n)
                            );
                        }
                        let mut got = false;
                        if let Some(src) = st.others.get(&use_n) {
                            if others_gain > 0.0 {
                                for (d, s) in r.iter_mut().zip(src) {
                                    *d += *s * others_gain;
                                }
                            }
                            got = true;
                        }
                        // exactly one dropout per degraded render (fell back
                        // to an older interval, or rendered nothing)
                        if (use_n != prev || !got) && st.out_next > 1 {
                            st.dropouts += 1;
                        }
                        if !no_click && click_gain > 0.0 && st.click.len() == fpi {
                            for (d, s) in r.iter_mut().zip(st.click.iter()) {
                                *d += *s * click_gain;
                            }
                        }
                        st.render = r;
                        st.render_pos = 0;
                        if st.init_pending {
                            // first buffer only: start the render so the click
                            // downbeat lands exactly on the anchored bar line
                            st.render_pos = st.init_pos.min(fpi.saturating_sub(1));
                            st.init_pending = false;
                        }
                    }
                    let take = (st.render.len() - st.render_pos).min(target - i);
                    dst[i..i + take]
                        .copy_from_slice(&st.render[st.render_pos..st.render_pos + take]);
                    st.render_pos += take;
                    i += take;
                }
                if bridged {
                    let b = st.bridge.as_mut().expect("bridge present");
                    b.rx.push(&buf48[..i]);
                    let got = b.rx.take(out);
                    if jj_dbg() && st.proc_blocks.is_multiple_of(200) {
                        eprintln!(
                            "[jjdbg] n={n} got={got} rxq={} consumed_out={}",
                            b.rx.available(),
                            st.consumed_out
                        );
                    }
                    if got + 16 < n {
                        st.dropouts += 1; // bridge still spinning up or starved
                    }
                }
                st.consumed_out += n as u64;
            }
        }
    }
}

pub struct JamJarAudio {
    session: Arc<Session>,
    // JJ_DEBUG cached at activate: env::var allocates and is not audio-safe
    debug: bool,
}

/// Plugin instance going away: stop the net thread so the hub connection
/// does not outlive the plugin (and never reconnect afterwards).
impl Drop for JamJarAudio {
    fn drop(&mut self) {
        self.session.shutdown.store(true, Ordering::Relaxed);
    }
}

impl Drop for MainSess {
    fn drop(&mut self) {
        self.0.shutdown.store(true, Ordering::Relaxed);
    }
}

impl PluginAudioProcessorParams for JamJarAudio {
    fn flush(
        &mut self,
        input_parameter_changes: &clack_plugin::events::io::InputEvents,
        _output_parameter_changes: &mut clack_plugin::events::io::OutputEvents,
    ) {
        self.session.apply_param_events(input_parameter_changes);
    }
}

impl<'a> PluginAudioProcessor<'a, SharedCfg, MainSess> for JamJarAudio {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        main: &MainSess,
        _shared: &'a SharedCfg,
        audio_config: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        main.0
            .host_sr_bits
            .store(audio_config.sample_rate.to_bits(), Ordering::Relaxed);
        Ok(JamJarAudio {
            session: Arc::clone(&main.0),
            debug: std::env::var("JJ_DEBUG").is_ok(),
        })
    }

    fn process(
        &mut self,
        process: Process,
        mut audio: Audio,
        events: Events,
    ) -> Result<ProcessStatus, PluginError> {
        let session = &self.session;

        // apply host automation of our parameters
        session.apply_param_events(events.input);
        // snapshot host transport (tempo sync / re-anchor on start & seeks)
        session.apply_transport_events(events.input);
        // hosts that do not push transport events still hand us the current
        // transport with every process block (REAPER does exactly this)
        if let Some(t) = process.transport {
            let mut st = session.inner.lock().unwrap();
            apply_transport(&mut st, t);
        }
        // (counter incremented inside process_frames)
        let blocks = {
            let st = session.inner.lock().unwrap();
            st.proc_blocks
        };

        // ---- pass 1: sum all input channels into a mono block ----
        // REAPER runs its engine in 64-bit float and hands the plugin f64
        // buffers; other hosts use f32. Handle both (an f32-only path is
        // silently a no-op in REAPER: no capture, no output, pure silence).
        let mut mono: Vec<f32> = Vec::new();
        let mut nports = 0usize;
        let mut npairs = 0usize;
        {
            let acc = |mono: &mut Vec<f32>, inp: &[f32]| {
                if inp.is_empty() {
                    return;
                }
                if mono.is_empty() {
                    mono.resize(inp.len(), 0.0);
                }
                for (m, s) in mono.iter_mut().zip(inp) {
                    *m += *s;
                }
            };
            for mut port in &mut audio {
                nports += 1;
                let Ok(chs) = port.channels() else { continue };
                match chs {
                    SampleType::F32(pairs) | SampleType::Both(pairs, _) => {
                        for pair in pairs {
                            npairs += 1;
                            if let Some(inp) = pair.input() {
                                acc(&mut mono, inp);
                            }
                        }
                    }
                    SampleType::F64(pairs) => {
                        for pair in pairs {
                            npairs += 1;
                            if let Some(inp) = pair.input() {
                                let conv: Vec<f32> = inp.iter().map(|s| *s as f32).collect();
                                acc(&mut mono, &conv);
                            }
                        }
                    }
                }
            }
        }
        let n = mono.len();
        if self.debug && (blocks <= 3 || blocks % 480 == 0) {
            eprintln!(
                "[jamjar-clap] process #{blocks} ports={nports} pairs={npairs} frames={n} transport={}",
                process.transport.is_some()
            );
        }
        if n == 0 {
            return Ok(ProcessStatus::Continue);
        }

        let mut out = vec![0.0f32; n];
        session.process_frames(&mono, &mut out);

        // ---- pass 2: write mono output to every output channel ----
        for mut port in &mut audio {
            let Ok(chs) = port.channels() else { continue };
            match chs {
                SampleType::F32(pairs) | SampleType::Both(pairs, _) => {
                    for mut pair in pairs {
                        let Some(buf) = pair.output_mut() else {
                            continue;
                        };
                        for (o, s) in buf.iter_mut().zip(out.iter()) {
                            *o = s.clamp(-1.0, 1.0);
                        }
                    }
                }
                SampleType::F64(pairs) => {
                    for mut pair in pairs {
                        let Some(buf) = pair.output_mut() else {
                            continue;
                        };
                        for (o, s) in buf.iter_mut().zip(out.iter()) {
                            *o = (*s as f64).clamp(-1.0, 1.0);
                        }
                    }
                }
            }
        }

        Ok(ProcessStatus::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_basics() {
        let m = parse_kv(
            "# comment\nJAMJAR_URL=ws://x:1/jj\n\n  JAMJAR_NAME = \"sax-joe\" \nJAMJAR_NO_CLICK=1\n",
        );
        assert_eq!(m.get("JAMJAR_URL").map(String::as_str), Some("ws://x:1/jj"));
        assert_eq!(m.get("JAMJAR_NAME").map(String::as_str), Some("sax-joe"));
        assert!(m.contains_key("JAMJAR_NO_CLICK"));
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn layered_config_defaults_and_overrides() {
        let c = Config::from_lookup(|_| None);
        assert_eq!(c.url, "ws://127.0.0.1:9443");
        assert_eq!(c.name, "daw");
        assert!(!c.no_click);
        let c = Config::from_lookup(|k| match k {
            "JAMJAR_URL" => Some("wss://jam.example:9443".into()),
            "JAMJAR_NAME" => Some("bob".into()),
            _ => None,
        });
        assert_eq!(c.url, "wss://jam.example:9443");
        assert_eq!(c.token, "letmein");
        assert_eq!(c.name, "bob");
    }
}
