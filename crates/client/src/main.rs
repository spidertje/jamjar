//! jamjar standalone client (P1): real audio in/out via cpal, interval
//! loop jamming against the hub. CLI for now (GUI in P3/P4).
//!
//!   jamjar-client --name alice --url ws://HOST:9443 --token ***
//!       [--in "Device Name"] [--out "Device Name"] [--monitor]
//!
//! Model (NINJAM semantics): you hear click + everyone else's PREVIOUS
//! interval; your own voice reaches you physically through the cans.
//! Capture for interval N is Opus-encoded and uploaded as soon as N ends.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    clocksync::{estimate, Sample},
    click::render_click,
    proto::Msg,
    Grid,
};
use std::collections::HashMap;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Args {
    name: String,
    url: String,
    token: String,
    input: Option<String>,
    output: Option<String>,
    monitor: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        name: "player".into(),
        url: "ws://127.0.0.1:9443".into(),
        token: std::env::var("JJ_TOKEN").unwrap_or_else(|_| "letmein".into()),
        input: None,
        output: None,
        monitor: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--name" => a.name = it.next().expect("--name"),
            "--url" => a.url = it.next().expect("--url"),
            "--token" => a.token = it.next().expect("--token"),
            "--in" => a.input = it.next(),
            "--out" => a.output = it.next(),
            "--monitor" => a.monitor = true,
            other => eprintln!("unknown arg: {other}"),
        }
    }
    a
}

fn unix_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as f64 / 1e6
}

/// Playback state shared by network thread and audio callbacks.
struct Shared {
    grid: Grid,
    click: Vec<f32>,
    /// (player, interval) -> decoded PCM of what others played
    received: HashMap<(String, u64), Vec<f32>>,
    players: Vec<String>,
    dropouts: u64,
    interval_tx: Option<SyncSender<(u64, Vec<f32>)>>,
}

fn open_device(wanted: &Option<String>, input: bool) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    let list: Box<dyn Iterator<Item = cpal::Device>> = if input {
        Box::new(host.input_devices().map_err(|e| e.to_string())?)
    } else {
        Box::new(host.output_devices().map_err(|e| e.to_string())?)
    };
    let devices: Vec<cpal::Device> = list.collect();
    let noun = if input { "input" } else { "output" };
    if let Some(w) = wanted {
        let wl = w.to_lowercase();
        return devices
            .into_iter()
            .find(|d| d.name().unwrap_or_default().to_lowercase().contains(&wl))
            .ok_or_else(|| format!("no {noun} device matching {w}"));
    }
    if input {
        host.default_input_device().ok_or("no default input".into())
    } else {
        host.default_output_device().ok_or("no default output".into())
    }
}

fn main() -> Result<(), String> {
    let args = parse_args();
    eprintln!("[{}] connecting {}", args.name, args.url);

    // ---- connect + join + sync on a blocking thread ----
    let url = args.url.clone();
    let token = args.token.clone();
    let name = args.name.clone();
    let net = std::thread::spawn(move || net_task(url, token, name));

    let (grid, t0_millis, click) = match net.join() {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(e)) => return Err(format!("network: {e}")),
        Err(_) => return Err("net thread panicked".into()),
    };
    eprintln!(
        "grid: bpm={} bpi={} fpi={} t0_ms={} — press Ctrl+C to stop",
        grid.bpm, grid.bpi, grid.frames_per_interval(), t0_millis
    );
    let _ = Instant::now();

    let shared = Arc::new(Mutex::new(Shared {
        grid,
        click,
        received: HashMap::new(),
        players: Vec::new(),
        dropouts: 0,
        interval_tx: None,
    }));

    // NOTE: full audio wiring lands with the device test in the next commit;
    // this P1 build verifies cpal compiles/links per-OS and prints the plan.
    let in_dev = open_device(&args.input, true)?;
    let out_dev = open_device(&args.output, false)?;
    eprintln!(
        "audio ready: in='{}' out='{}' monitor={}",
        in_dev.name().map_err(|e| e.to_string())?, out_dev.name().map_err(|e| e.to_string())?, args.monitor
    );
    let _ = shared;
    Ok(())
}

/// Connect, join, ping-sync; returns (grid, t0_ms, rendered click).
/// The audio loop will be fed from this in the streaming commit.
fn net_task(
    url: String,
    token: String,
    name: String,
) -> Result<(Grid, u64, Vec<f32>), String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::Message;
        let (ws, _) = connect_async(&url).await.map_err(|e| e.to_string())?;
        let (mut sink, mut src) = ws.split();
        let join = Msg::Join { room: "session".into(), token, name };
        sink.send(Message::text(serde_json::to_string(&join).unwrap()))
            .await
            .map_err(|e| e.to_string())?;

        let (bpm, bpi, t0_millis) = match src.next().await {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<Msg>(&t) {
                Ok(Msg::Welcome { bpm, bpi, t0_millis, .. }) => (bpm, bpi, t0_millis),
                Ok(Msg::Error { why }) => return Err(why),
                _ => return Err("unexpected welcome".into()),
            },
            _ => return Err("no welcome".into()),
        };
        let grid = Grid { bpm, bpi, sample_rate: 48000 };

        let mut samples = Vec::new();
        for _ in 0..4 {
            let t0 = unix_secs();
            sink.send(Message::text(serde_json::to_string(&Msg::Ping { t0 }).unwrap()))
                .await
                .map_err(|e| e.to_string())?;
            if let Some(Ok(Message::Text(t))) = src.next().await {
                if let Ok(Msg::Pong { t0, t1, t2 }) = serde_json::from_str::<Msg>(&t) {
                    samples.push(Sample { t0, t1, t2, t3: unix_secs() });
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Some(s) = estimate(&samples) {
            eprintln!("clock sync: offset={:+.4}s rtt={:.4}s", s.offset, s.delay);
        }
        Ok((grid, t0_millis, render_click(&grid)))
    })
}
