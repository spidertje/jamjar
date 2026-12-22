//! P0 end-to-end demo: two simulated players (sine "instruments") trade
//! intervals with a live hub over a real WebSocket; hub records stems.
//! Run the hub first (cargo run -p jamjar-hub), then this.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    proto::{b64_encode_pcm, Msg, SR},
    stems::StemWriter,
    Grid,
};
use tokio_tungstenite::connect_async;

const GRID: Grid = Grid {
    bpm: 120.0,
    bpi: 4,
    sample_rate: 48000,
};

fn tone(freq: f32, phase_beats_start: f32, n: u64) -> Vec<f32> {
    let fpi = GRID.frames_per_interval() as usize;
    let start = n as f32 * GRID.beat_frames() as f32 * (GRID.bpi as f32).floor(); // beats elapsed
    (0..fpi)
        .map(|i| {
            let t = (start + i as f32) / SR as f32;
            0.4 * (2.0 * std::f32::consts::PI * freq * t + phase_beats_start).sin()
        })
        .collect()
}

async fn player(name: String, freq: f32, intervals: u64) {
    let url = "ws://127.0.0.1:9443";
    let (ws, _) = connect_async(url).await.expect("connect");
    let (mut sink, mut src) = ws.split();
    let join = Msg::Join {
        room: "demo".into(),
        token: "letmein".into(),
        name: name.clone(),
    };
    sink
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&join).unwrap().into(),
        ))
        .await
        .unwrap();

    let welcome = match src.next().await {
        Some(Ok(t)) => t.to_string(),
        _ => panic!("no welcome"),
    };
    println!("[{name}] {welcome}");

    let local = StemWriter::new(format!("/tmp/jamjar-local-{name}")).unwrap();
    for n in 0..intervals {
        let s = tone(freq, 0.0, n);
        // local capture of our OWN interval (what the hub will also store)
        local.write_interval(&name, &GRID, n, &s).unwrap();
        let up = Msg::IntervalUp {
            n,
            pcm: b64_encode_pcm(&s),
        };
        sink
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&up).unwrap().into(),
            ))
            .await
            .unwrap();
        println!("[{name}] uploaded interval {n} ({} frames)", s.len());
    }

    // drain everything the hub relayed (other players' intervals)
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    while let Ok(Some(Ok(t))) = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        src.next(),
    )
    .await
    {
        if let Ok(Msg::IntervalDown { n, player, pcm }) =
            serde_json::from_str::<Msg>(&t.to_string())
        {
            if player != name {
                local.write_interval(&player, &GRID, n, &jamjar_engine::proto::b64_decode_pcm(&pcm))
                    .unwrap();
                println!("[{name}] heard {player} interval {n}");
            }
        }
    }
}

#[tokio::main]
async fn main() {
    // both players concurrently, 3 intervals each
    tokio::join!(
        player("alice".into(), 440.0, 3),
        player("bob".into(), 330.0, 3)
    );
    println!("demo done — check /tmp/jamjar-session (hub) and /tmp/jamjar-local-* (players)");
}
