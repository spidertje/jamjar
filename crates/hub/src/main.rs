//! jamjar hub v2.1: token auth (constant-time compare, no silent default),
//! hub-authoritative grid clock, Opus binary interval frames, per-player
//! stem recording on a dedicated writer thread, NTP-style ping/pong clock
//! sync, session.json manifest.
//!
//! P1 scope: one room ("session") per hub process; rooms map for later.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    codec::Codec,
    frame::{self, KIND_UP},
    names::valid_name,
    proto::{valid_grid, Msg},
    stems::StemWriter,
    Grid,
};
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, WebSocketStream};

type Sink = futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>;
type StemJob = (String, Grid, u64, Vec<f32>);

/// Hard cap so one actor cannot exhaust fds or the players list.
const MAX_PLAYERS: usize = 16;

struct Room {
    token: String,
    grid: Grid,
    t0_millis: u64,
    players: Vec<String>,
    tx: broadcast::Sender<Message>,
}

struct Hub {
    room: Mutex<Room>,
    stems_tx: std::sync::mpsc::Sender<StemJob>,
    dir: String,
}

/// Length-constant-time string equality: never leaks the session key
/// prefix through early-exit timing (length itself is not secret).
fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Stem writes are plain blocking file I/O: keep them off the async
/// executor on a dedicated writer thread.
fn spawn_stem_writer(dir: &str) -> std::io::Result<std::sync::mpsc::Sender<StemJob>> {
    let sw = StemWriter::new(dir)?;
    let (tx, rx) = std::sync::mpsc::channel::<StemJob>();
    std::thread::spawn(move || {
        while let Ok((player, grid, n, samples)) = rx.recv() {
            if let Err(e) = sw.write_interval(&player, &grid, n, &samples) {
                eprintln!("stem write: {e}");
            }
        }
    });
    Ok(tx)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
fn unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as f64
        / 1e6
}

fn write_manifest(hub: &Hub) {
    if let Ok(r) = hub.room.try_lock() {
        let manifest = serde_json::json!({
            "app": "jamjar", "version": 2,
            "bpm": r.grid.bpm, "bpi": r.grid.bpi,
            "sample_rate": r.grid.sample_rate,
            "frames_per_interval": r.grid.frames_per_interval(),
            "t0_millis": r.t0_millis,
            "players": r.players,
        });
        std::fs::write(
            format!("{}/session.json", hub.dir),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .ok();
    }
}

async fn send(sink: &mut Sink, m: Message) -> bool {
    sink.send(m).await.is_ok()
}

async fn send_err(sink: &mut Sink, why: &str) {
    let err = serde_json::to_string(&Msg::Error {
        why: why.to_string(),
    })
    .unwrap();
    send(sink, Message::text(err)).await;
}

pub async fn run(addr: &str, dir: &str, token: &str, bpm: f64, bpi: u32) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    run_with(listener, dir, token, bpm, bpi).await
}

pub async fn run_with(
    listener: TcpListener,
    dir: &str,
    token: &str,
    bpm: f64,
    bpi: u32,
) -> std::io::Result<()> {
    let addr = listener.local_addr()?;
    std::fs::create_dir_all(dir)?;
    // grid starts at the next whole second after hub start
    let start = now_millis() + 1000;
    let t0_millis = start - (start % 1000);
    let (tx, _) = broadcast::channel::<Message>(256);
    let hub = Arc::new(Hub {
        room: Mutex::new(Room {
            token: token.to_string(),
            grid: Grid {
                bpm,
                bpi,
                sample_rate: 48000,
            },
            t0_millis,
            players: Vec::new(),
            tx,
        }),
        stems_tx: spawn_stem_writer(dir)?,
        dir: dir.to_string(),
    });
    println!("jamjar-hub v2 ws://{addr} dir={dir} bpm={bpm} bpi={bpi} t0={t0_millis}");

    while let Ok((stream, _)) = listener.accept().await {
        let hub = hub.clone();
        tokio::spawn(async move { handle_conn(stream, hub).await });
    }
    Ok(())
}

async fn handle_conn(stream: TcpStream, hub: Arc<Hub>) {
    let ws = match accept_async(stream).await {
        Ok(w) => w,
        Err(e) => return eprintln!("ws handshake: {e}"),
    };
    let (mut sink, mut src) = ws.split();

    // --- join handshake (text JSON): first frame must be Join ---
    let first = match src.next().await {
        Some(Ok(Message::Text(t))) => t,
        _ => return,
    };
    let (room_name, tok, name) = match serde_json::from_str::<Msg>(&first) {
        Ok(Msg::Join { room, token, name }) => (room, token, name),
        _ => return,
    };
    // names feed filesystem paths (stem dirs) and the wire: reject anything
    // that is not a plain ASCII slug before it is ever used
    if !valid_name(&name) {
        send_err(&mut sink, "invalid name (1-32 chars: A-Z a-z 0-9 _ -)").await;
        return;
    }
    {
        let r = hub.room.lock().await;
        if room_name != "session" || !ct_eq(&tok, &r.token) {
            send_err(&mut sink, "bad room or token").await;
            return;
        }
    }

    let welcome = {
        let mut r = hub.room.lock().await;
        if r.players.len() >= MAX_PLAYERS {
            drop(r);
            send_err(&mut sink, "room full").await;
            return;
        }
        if r.players.iter().any(|p| p == &name) {
            drop(r);
            // duplicate names would silently share (and clobber) one stem
            // directory and make the relay ambiguous
            send_err(&mut sink, "name taken").await;
            return;
        }
        r.players.push(name.clone());
        let notice = serde_json::to_string(&Msg::PlayerJoined {
            player: name.clone(),
        })
        .unwrap();
        r.tx.send(Message::text(notice)).ok();
        serde_json::to_string(&Msg::Welcome {
            session_id: "session".into(),
            players: r.players.clone(),
            bpm: r.grid.bpm,
            bpi: r.grid.bpi,
            t0_millis: r.t0_millis,
        })
        .unwrap()
    };
    let mut rx = hub.room.lock().await.tx.subscribe();
    if !send(&mut sink, Message::text(welcome)).await {
        return;
    }
    write_manifest(&hub);
    println!("player joined: {name}");

    let mut codec = Codec::new().expect("opus");

    loop {
        tokio::select! {
            msg = src.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(Msg::Ping { t0 }) = serde_json::from_str::<Msg>(&t) {
                            let t1 = unix_secs();
                            let t2 = unix_secs();
                            let pong = serde_json::to_string(&Msg::Pong { t0, t1, t2 }).unwrap();
                            if !send(&mut sink, Message::text(pong)).await { break; }
                        }
                    }
                    Some(Ok(Message::Binary(b))) => {
                        let f = match frame::parse(&b) { Ok(f) => f, Err(_) => continue };
                        if f.kind != KIND_UP { continue; }
                        let grid = hub.room.lock().await.grid;
                        let samples = match codec.decode_interval(&f.payload, grid.frames_per_interval() as usize) {
                            Ok(s) => s,
                            Err(e) => { eprintln!("decode {name}: {e}"); continue; }
                        };
                        // stem = exactly what the network delivered (Opus lossy)
                        if hub.stems_tx.send((name.clone(), grid, f.n, samples)).is_err() {
                            eprintln!("stem writer gone");
                            continue;
                        }
                        let down = frame::build_down(f.n, &name, &f.payload);
                        hub.room.lock().await.tx.send(Message::binary(down)).ok();
                    }
                    _ => break,
                }
            }
            relay = rx.recv() => {
                match relay {
                    Ok(m) => { if !send(&mut sink, m).await { break; } }
                    // a starving listener is worse than a clean disconnect:
                    // make the damage visible
                    Err(RecvError::Lagged(n)) => {
                        eprintln!("[hub] {name} relay lagged: {n} messages dropped");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }

    {
        let mut r = hub.room.lock().await;
        r.players.retain(|p| p != &name);
        let n = serde_json::to_string(&Msg::PlayerLeft {
            player: name.clone(),
        })
        .unwrap();
        r.tx.send(Message::text(n)).ok();
    }
    write_manifest(&hub);
    println!("player left: {name}");
}

fn die(msg: String) -> ! {
    eprintln!("jamjar-hub: {msg}");
    std::process::exit(2);
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:9443".to_string();
    let mut dir = "/tmp/jamjar-session".to_string();
    // session key: --token > JAMJAR_TOKEN env > built-in demo value
    let mut token = std::env::var("JAMJAR_TOKEN");
    let mut bpm = 120.0f64;
    let mut bpi = 4u32;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--addr" => {
                addr = args
                    .next()
                    .unwrap_or_else(|| die("--addr needs a value".into()))
            }
            "--dir" => {
                dir = args
                    .next()
                    .unwrap_or_else(|| die("--dir needs a value".into()))
            }
            "--token" => {
                token = Ok(args
                    .next()
                    .unwrap_or_else(|| die("--token needs a value".into())))
            }
            "--bpm" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| die("--bpm needs a value".into()))
                    .parse::<f64>()
                    .unwrap_or_else(|_| die("--bpm must be a number".into()));
                bpm = v;
            }
            "--bpi" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| die("--bpi needs a value".into()))
                    .parse::<u32>()
                    .unwrap_or_else(|_| die("--bpi must be an integer".into()));
                bpi = v;
            }
            other => eprintln!("jamjar-hub: unknown arg: {other}"),
        }
    }
    if !valid_grid(bpm, bpi) {
        die(format!(
            "invalid grid: bpm={bpm} bpi={bpi} (need 20..=300 bpm, 1..=64 bpi)"
        ));
    }
    let token = token.unwrap_or_else(|_| "letmein".to_string());
    if token == "letmein" {
        println!(
            "WARNING: using the built-in demo session key — set --token or JAMJAR_TOKEN \
             for anything beyond a trusted-LAN demo"
        );
    }
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run(&addr, &dir, &token, bpm, bpi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpStream as TokioTcp;
    use tokio_tungstenite::connect_async;

    type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<TokioTcp>>;

    async fn hub() -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "jjhubtest-{}-{}",
            std::process::id(),
            std::fs::read_dir(std::env::temp_dir())
                .map(|d| d.count())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let ds = dir.to_string_lossy().to_string();
        tokio::spawn(async move {
            run_with(listener, &ds, "testtok", 120.0, 4).await.unwrap();
        });
        (addr, dir)
    }

    async fn ws_join(addr: &str, name: &str, token: &str) -> (Client, Msg) {
        let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let join = serde_json::to_string(&Msg::Join {
            room: "session".into(),
            token: token.to_string(),
            name: name.to_string(),
        })
        .unwrap();
        ws.send(Message::text(join)).await.unwrap();
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                        return (ws, m);
                    }
                }
                other => panic!("no reply: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn bad_token_rejected() {
        let (addr, _d) = hub().await;
        let (_ws, m) = ws_join(&addr, "alice", "wrong").await;
        assert!(matches!(m, Msg::Error { .. }), "got {m:?}");
    }

    #[tokio::test]
    async fn invalid_name_rejected() {
        let (addr, _d) = hub().await;
        for name in ["../evil", "a/b", "", "x".repeat(40).as_str()] {
            let (_ws, m) = ws_join(&addr, name, "testtok").await;
            assert!(matches!(m, Msg::Error { .. }), "name {name:?} got {m:?}");
        }
    }

    #[tokio::test]
    async fn duplicate_name_rejected() {
        let (addr, _d) = hub().await;
        let (_a, m1) = ws_join(&addr, "alice", "testtok").await;
        assert!(matches!(m1, Msg::Welcome { .. }));
        let (_b, m2) = ws_join(&addr, "alice", "testtok").await;
        match m2 {
            Msg::Error { why } => assert_eq!(why, "name taken"),
            other => panic!("expected name taken, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn relay_and_stem_write() {
        let (addr, dir) = hub().await;
        let (_b, wb) = ws_join(&addr, "bob", "testtok").await;
        assert!(matches!(wb, Msg::Welcome { .. }));
        let (mut a, wa) = ws_join(&addr, "alice", "testtok").await;
        assert!(matches!(wa, Msg::Welcome { .. }));

        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let fpi = grid.frames_per_interval() as usize;
        let pcm: Vec<f32> = (0..fpi)
            .map(|i| 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin())
            .collect();
        let payload = Codec::new().unwrap().encode_interval(&pcm).unwrap();
        a.send(Message::binary(frame::build_up(3, &payload)))
            .await
            .unwrap();

        // bob's Welcome socket is the relay target: alice's PlayerJoined
        // notice arrives first, then the KIND_DOWN binary frame
        let mut bob = _b;
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(m)) = bob.next().await {
                if let Message::Binary(bref) = m {
                    if let Ok(f) = frame::parse(&bref) {
                        if f.kind == frame::KIND_DOWN && f.n == 3 {
                            return f.player.map(|p| p.to_string());
                        }
                    }
                }
            }
            None
        })
        .await
        .expect("relay timeout");
        assert_eq!(got.as_deref(), Some("alice"));

        // stem lands on the writer thread
        let stem = dir.join("alice").join("interval_000000003.wav");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stem.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(stem.exists(), "stem {} never written", stem.display());
    }
}
