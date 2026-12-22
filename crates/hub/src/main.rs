//! jamjar hub v2: token auth, hub-authoritative grid clock, Opus binary
//! interval frames, per-player stem recording, NTP-style ping/pong clock
//! sync, session.json manifest.
//!
//! P1 scope: one room ("session") per hub process; rooms map for later.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    codec::Codec,
    frame::{self, KIND_UP},
    proto::Msg,
    stems::StemWriter,
    Grid,
};
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, WebSocketStream};

type Sink = futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>;

struct Room {
    token: String,
    grid: Grid,
    t0_millis: u64,
    players: Vec<String>,
    tx: broadcast::Sender<Message>,
}

struct Hub {
    room: Mutex<Room>,
    stems: StemWriter,
    dir: String,
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}
fn unix_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as f64 / 1e6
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

pub async fn run(addr: &str, dir: &str, token: &str, bpm: f64, bpi: u32) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    std::fs::create_dir_all(dir)?;
    // grid starts at the next whole second after hub start
    let start = now_millis() + 1000;
    let t0_millis = start - (start % 1000);
    let (tx, _) = broadcast::channel::<Message>(256);
    let hub = Arc::new(Hub {
        room: Mutex::new(Room {
            token: token.to_string(),
            grid: Grid { bpm, bpi, sample_rate: 48000 },
            t0_millis,
            players: Vec::new(),
            tx,
        }),
        stems: StemWriter::new(dir)?,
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
    {
        let r = hub.room.lock().await;
        if room_name != "session" || tok != r.token {
            let err = serde_json::to_string(&Msg::Error { why: "bad room or token".into() }).unwrap();
            send(&mut sink, Message::text(err)).await;
            return;
        }
    }

    let welcome = {
        let mut r = hub.room.lock().await;
        r.players.retain(|p| p != &name);
        r.players.push(name.clone());
        let notice = serde_json::to_string(&Msg::PlayerJoined { player: name.clone() }).unwrap();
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
                        if let Err(e) = hub.stems.write_interval(&name, &grid, f.n, &samples) {
                            eprintln!("stem write: {e}");
                            continue;
                        }
                        let down = frame::build_down(f.n, &name, &f.payload);
                        hub.room.lock().await.tx.send(Message::binary(down)).ok();
                    }
                    _ => break,
                }
            }
            relay = rx.recv() => {
                if let Ok(m) = relay {
                    if !send(&mut sink, m).await { break; }
                }
            }
        }
    }

    {
        let mut r = hub.room.lock().await;
        r.players.retain(|p| p != &name);
        let n = serde_json::to_string(&Msg::PlayerLeft { player: name.clone() }).unwrap();
        r.tx.send(Message::text(n)).ok();
    }
    write_manifest(&hub);
    println!("player left: {name}");
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:9443".to_string();
    let mut dir = "/tmp/jamjar-session".to_string();
    let mut token = "letmein".to_string();
    let mut bpm = 120.0f64;
    let mut bpi = 4u32;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--addr" => addr = args.next().unwrap(),
            "--dir" => dir = args.next().unwrap(),
            "--token" => token = args.next().unwrap(),
            "--bpm" => bpm = args.next().unwrap().parse().unwrap(),
            "--bpi" => bpi = args.next().unwrap().parse().unwrap(),
            _ => {}
        }
    }
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run(&addr, &dir, &token, bpm, bpi))
}
