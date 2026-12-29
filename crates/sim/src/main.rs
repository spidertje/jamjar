//! P1 end-to-end demo: three simulated players sync their clocks via
//! ping/pong, trade Opus-compressed intervals as binary WS frames, and
//! the hub records a stem per player. Run the hub first, then this.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    clocksync::{estimate, Sample},
    codec::Codec,
    frame,
    proto::Msg,
    stems::StemWriter,
    Grid,
};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const GRID: Grid = Grid {
    bpm: 120.0,
    bpi: 4,
    sample_rate: 48000,
};

fn tone(freq: f32, n: u64) -> Vec<f32> {
    let fpi = GRID.frames_per_interval() as usize;
    let start = n as f64 * GRID.beat_frames() * GRID.bpi as f64;
    (0..fpi)
        .map(|i| {
            let t = (start + i as f64) / GRID.sample_rate as f64;
            0.4 * (2.0 * std::f64::consts::PI * freq as f64 * t).sin() as f32
        })
        .collect()
}

fn unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as f64
        / 1e6
}

async fn player(name: String, freq: f32, intervals: u64) {
    let url = std::env::var("JJ_URL").unwrap_or_else(|_| "ws://127.0.0.1:9443".into());
    let ca = std::env::var("JAMJAR_CA")
        .or_else(|_| std::env::var("JJ_CA"))
        .ok()
        .filter(|s| !s.is_empty());
    let (ws, _) = match &ca {
        Some(path) => {
            let pem = std::fs::read(path).expect("read ca");
            let mut roots = rustls::RootCertStore::empty();
            for c in rustls_pemfile::certs(&mut pem.as_slice()) {
                roots.add(c.expect("parse ca")).expect("add ca");
            }
            let cfg = std::sync::Arc::new(
                #[allow(deprecated)] // ring provider is deliberate: mingw-portable
                rustls::ClientConfig::builder_with_provider(
                    rustls::crypto::ring::default_provider().into(),
                )
                .with_safe_default_protocol_versions()
                .expect("tls version")
                .with_root_certificates(roots)
                .with_no_client_auth(),
            );
            tokio_tungstenite::connect_async_tls_with_config(
                &url,
                None,
                false,
                Some(tokio_tungstenite::Connector::Rustls(cfg)),
            )
            .await
            .expect("connect (ca)")
        }
        None => connect_async(&url).await.expect("connect"),
    };
    let (mut sink, mut src) = ws.split();
    let token = std::env::var("JJ_TOKEN").unwrap_or_else(|_| "letmein".into());
    let join = Msg::Join {
        room: "session".into(),
        token,
        name: name.clone(),
        live: false,
    };
    sink.send(Message::text(serde_json::to_string(&join).unwrap()))
        .await
        .unwrap();

    let welcome = match src.next().await {
        Some(Ok(Message::Text(t))) => t.to_string(),
        _ => panic!("no welcome"),
    };
    println!("[{name}] {welcome}");
    // grid anchor from the hub: uploads must carry ABSOLUTE interval numbers
    let t0_ms: f64 = serde_json::from_str::<serde_json::Value>(&welcome)
        .ok()
        .and_then(|v| v.get("t0_millis").and_then(|x| x.as_f64()))
        .unwrap_or(0.0);

    // --- clock sync: 4 pings, keep lowest-delay estimate ---
    let mut samples = Vec::new();
    for _ in 0..4 {
        let t0 = unix_secs();
        let ping = serde_json::to_string(&Msg::Ping { t0 }).unwrap();
        sink.send(Message::text(ping)).await.unwrap();
        if let Some(Ok(Message::Text(t))) = src.next().await {
            if let Ok(Msg::Pong { t0, t1, t2 }) = serde_json::from_str::<Msg>(&t) {
                let t3 = unix_secs();
                samples.push(Sample { t0, t1, t2, t3 });
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let mut offset = 0.0f64;
    if let Some(sync) = estimate(&samples) {
        offset = sync.offset;
        println!(
            "[{name}] clock sync: offset={:+.4}s rtt={:.4}s (hub grid t0 known)",
            sync.offset, sync.delay
        );
    }

    // --- upload intervals (Opus, binary frames), keyed to the ABSOLUTE grid ---
    let interval_secs = GRID.frames_per_interval() as f64 / GRID.sample_rate as f64;
    let base =
        ((((unix_secs() + offset) - t0_ms / 1000.0) / interval_secs).floor() as i64).max(0) as u64;
    let mut codec = Codec::new().unwrap();
    let local = StemWriter::new(format!("/tmp/jamjar-local-{name}")).unwrap();
    // real clients report a network card; do the same so gates (and docs
    // screenshots) see a full room_stats board, not a lonely "me" row
    let rtt_ms = samples
        .iter()
        .map(|s| (s.t3 - s.t0) * 1000.0)
        .fold(f64::INFINITY, f64::min)
        .min(f64::from(u32::MAX));
    let rtt_ms = if rtt_ms.is_finite() { rtt_ms } else { 1.0 };
    let mut heard_live: u64 = 0;
    let mut last_stats = unix_secs();
    for k in 0..intervals {
        // honour a host kick even while pacing uploads
        while let Ok(Some(Ok(m))) =
            tokio::time::timeout(std::time::Duration::ZERO, src.next()).await
        {
            match m {
                Message::Text(t) => {
                    if let Ok(Msg::Kick { why }) = serde_json::from_str::<Msg>(&t) {
                        println!("[{name}] {why}");
                        return;
                    }
                }
                Message::Binary(b) => {
                    if let Ok(f) = frame::parse(&b) {
                        if f.player.is_some_and(|p| p != name) {
                            heard_live += 1;
                        }
                    }
                }
                Message::Close(_) => {
                    println!("[{name}] connection gone");
                    return;
                }
                _ => {}
            }
        }
        let n = base + k;
        // realistic pacing: an interval can only be uploaded once the grid
        // moment it ENDS has passed (live relay, no burst ahead of the wall clock)
        let due = t0_ms / 1000.0 + (n as f64 + 1.0) * interval_secs;
        let wait = due - (unix_secs() + offset);
        if wait > 0.0 {
            tokio::time::sleep(std::time::Duration::from_secs_f64(wait)).await;
        }
        let s = tone(freq, n);
        local.write_interval(&name, &GRID, n, &s).unwrap(); // our raw capture
        let payload = codec.encode_interval(&s).unwrap();
        let bytes = frame::build_up(n, &payload);
        let ratio = payload.len() as f64 / (s.len() * 4) as f64;
        sink.send(Message::binary(bytes)).await.unwrap();
        if unix_secs() - last_stats >= 2.0 {
            let st = Msg::Stats {
                sent: k + 1,
                heard: heard_live,
                dropouts: 0,
                rtt_ms,
            };
            sink.send(Message::text(serde_json::to_string(&st).unwrap()))
                .await
                .unwrap();
            last_stats = unix_secs();
        }
        println!(
            "[{name}] uploaded interval {n}: {} KB PCM -> {} KB Opus ({:.1}%)",
            s.len() * 4 / 1024,
            payload.len() / 1024,
            ratio * 100.0
        );
    }

    // --- drain relays, decode, store what we "heard" ---
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let mut heard = 0usize;
    while let Ok(Some(Ok(m))) =
        tokio::time::timeout(std::time::Duration::from_millis(300), src.next()).await
    {
        if let Message::Binary(b) = m {
            if let Ok(f) = frame::parse(&b) {
                if let Some(other) = f.player {
                    if other != name {
                        let samples = codec
                            .decode_interval(&f.payload, GRID.frames_per_interval() as usize)
                            .unwrap();
                        local.write_interval(other, &GRID, f.n, &samples).unwrap();
                        heard += 1;
                    }
                }
            }
        }
    }
    println!("[{name}] heard {heard} intervals from others");
}

#[tokio::main]
async fn main() {
    // JJ_NAME=bob jamjar-sim runs one player (for invite/token round-trips);
    // without it, the classic three-player demo.
    if let Ok(name) = std::env::var("JJ_NAME") {
        let n = std::env::var("JJ_INTERVALS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        player(name, 440.0, n).await;
        return;
    }
    tokio::join!(
        player("alice".into(), 440.0, 24),
        player("bob".into(), 330.0, 24),
        player("carol".into(), 220.0, 24)
    );
    println!("demo done — /tmp/jamjar-session (hub stems), /tmp/jamjar-local-* (players)");
}
