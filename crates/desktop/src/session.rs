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
    proto::{valid_grid, Msg, PlayerNet},
    Grid,
};
use jamjar_play::{ca_config, open_device, pick_config, unix_secs, AudioState};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

#[derive(Default)]
pub struct Snap {
    pub status: AtomicU8,
    pub err: Mutex<Option<String>>,
    pub players: Mutex<Vec<Card>>,
    /// rolling own-RTT as f64 bits (NaN before first pong)
    pub own_rtt: AtomicU64,
    pub clock: Mutex<Option<Clock>>,
    pub joined_at: Mutex<Option<Instant>>,
}

pub struct Handle {
    pub snap: Arc<Snap>,
    audio: Arc<Mutex<Option<Arc<Mutex<AudioState>>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    /// Spawn the session thread; returns immediately. Watch `status`.
    pub fn join(opts: JoinOpts) -> Arc<Handle> {
        let snap: Arc<Snap> = Arc::new(Snap::default());
        let audio: Arc<Mutex<Option<Arc<Mutex<AudioState>>>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        snap.status.store(ST_CONNECTING, Ordering::SeqCst);
        let (s2, a2, st2) = (snap.clone(), audio.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let r = rt.block_on(run_session(&opts, &s2, &a2, &st2));
            let stopping = st2.load(Ordering::SeqCst);
            s2.status
                .store(if stopping { ST_IDLE } else { ST_ERROR }, Ordering::SeqCst);
            if !stopping {
                let msg = match r {
                    Ok(()) => "session closed".to_string(),
                    Err(e) => e,
                };
                *s2.err.lock().unwrap() = Some(msg);
            }
            s2.players.lock().unwrap().clear();
            *s2.clock.lock().unwrap() = None;
            *s2.joined_at.lock().unwrap() = None;
            *a2.lock().unwrap() = None;
        });
        Arc::new(Handle {
            snap,
            audio,
            stop,
            thread: Some(thread),
        })
    }

    pub fn status(&self) -> u8 {
        self.snap.status.load(Ordering::SeqCst)
    }

    /// Live audio state (None until devices opened).
    pub fn audio(&self) -> Option<Arc<Mutex<AudioState>>> {
        self.audio.lock().unwrap().clone()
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
    stop: &Arc<AtomicBool>,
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
                                *snap.players.lock().unwrap() =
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
    *snap.clock.lock().unwrap() = Some(Clock {
        anchor: Instant::now(),
        hub_secs: unix_secs() + sync.offset,
        t0_millis,
        grid,
    });
    *snap.joined_at.lock().unwrap() = Some(Instant::now());
    snap.own_rtt
        .store(sync.delay.max(0.0).to_bits(), Ordering::Relaxed);
    snap.status.store(ST_CONNECTED, Ordering::SeqCst);

    // ---------- audio ----------
    let (up_tx, mut up_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Vec<f32>)>();
    let now_frame =
        |base: f64| -> u64 { ((base * 1000.0 - t0_millis as f64).max(0.0) * 48.0) as u64 };
    let hub_secs = unix_secs() + sync.offset;
    let mut st = AudioState::new(grid, up_tx);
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
    *audio_slot.lock().unwrap() = Some(audio.clone());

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
                        s_in.lock().unwrap().capture(&mono);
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
                        s_in.lock().unwrap().capture(&mono);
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
            cpal::SampleFormat::I16 => out_dev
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
        audio.lock().unwrap().muted.store(true, Ordering::Relaxed);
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
    let mut down_seen: u64 = 0;
    let loop_res: Result<(), String> = loop {
        tokio::select! {
            _ = stop_ticker.tick() => {
                if stop.load(Ordering::SeqCst) { break Ok(()); }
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
                                down_seen += 1;
                                if let Some(other) = f.player {
                                    if other != name {
                                        let fpi = grid.frames_per_interval() as usize;
                                        match codec.decode_interval(&f.payload, fpi) {
                                            Ok(pcm) => {
                                                audio.lock().unwrap().received.insert((other.to_string(), f.n), pcm);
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
                                        audio.lock().unwrap().counters();
                                    *snap.players.lock().unwrap() =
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
                let (sent, heard, dropouts) = audio.lock().unwrap().counters();
                eprintln!(
                    "jj: tick sent={sent} heard={heard} drops={dropouts} recv={} down_seen={}",
                    audio.lock().unwrap().received.len(),
                    down_seen
                );
                {
                    let g = audio.lock().unwrap();
                    let mut keys: Vec<(String, u64)> = g.received.keys().cloned().collect();
                    keys.sort();
                    eprintln!(
                        "jj: clocks in_anchor={} out_next={} out_started={} keys={:?}",
                        g.in_anchor,
                        g.out_next,
                        g.out_started,
                        keys
                    );
                }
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
