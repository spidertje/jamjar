//! jamjar hub (P0 skeleton): single room, relays intervals one behind,
//! records a stem per player per interval. P1 adds rooms, tokens,
//! session params negotiation, dropouts, and the session bundle.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    proto::{b64_decode_pcm, Msg},
    stems::StemWriter,
    Grid,
};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::accept_async;

const GRID: Grid = Grid {
    bpm: 120.0,
    bpi: 4, // short intervals keep the P0 demo snappy (1 s @ 120 bpm)
    sample_rate: 48000,
};

struct Room {
    players: Vec<String>,
    tx: broadcast::Sender<String>, // serialized Msg for every client
}

pub async fn run(addr: &str, session_dir: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("jamjar-hub listening on ws://{addr} session_dir={session_dir}");
    let (btx, _) = broadcast::channel::<String>(64);
    let room = Arc::new(Mutex::new(Room {
        players: Vec::new(),
        tx: btx.clone(),
    }));
    let stems = Arc::new(StemWriter::new(session_dir)?);

    while let Ok((stream, _)) = listener.accept().await {
        let room = room.clone();
        let stems = stems.clone();
        tokio::spawn(async move {
            handle_conn(stream, room, stems).await;
        });
    }
    Ok(())
}

async fn handle_conn(
    stream: tokio::net::TcpStream,
    room: Arc<Mutex<Room>>,
    stems: Arc<StemWriter>,
) {
    let ws = match accept_async(stream).await {
        Ok(w) => w,
        Err(e) => return eprintln!("ws handshake: {e}"),
    };
    let (mut sink, mut src) = ws.split();
    let mut rx = room.lock().await.tx.subscribe();
    let name: Option<String> = None;

    // join: first frame must be Join
    let first = match src.next().await {
        Some(Ok(t)) => t,
        _ => return,
    };
    let join = match serde_json::from_str::<Msg>(&first.to_string()).unwrap_or_else(|e| {
        eprintln!("bad first frame: {e}");
        Msg::Chat {
            player: "?".into(),
            text: String::new(),
        }
    }) {
        Msg::Join { name, .. } => name,
        _ => return,
    };

    {
        let mut r = room.lock().await;
        r.players.push(join.clone());
        let others: Vec<String> = r.players.clone();
        let welcome = Msg::Welcome {
            session_id: "p0".into(),
            players: others,
            bpm: GRID.bpm,
            bpi: GRID.bpi,
        };
        let _ = sink
            .send(tungstenite_text(&serde_json::to_string(&welcome).unwrap()))
            .await;
        let notice = serde_json::to_string(&Msg::PlayerJoined { player: join.clone() }).unwrap();
        let _ = r.tx.send(notice);
    }
    println!("player joined: {join}");

    loop {
        tokio::select! {
            msg = src.next() => {
                let txt = match msg {
                    Some(Ok(t)) => t.to_string(),
                    _ => break,
                };
                if let Ok(Msg::IntervalUp { n, pcm }) = serde_json::from_str::<Msg>(&txt) {
                    let samples = b64_decode_pcm(&pcm);
                    if let Err(e) = stems.write_interval(&join, &GRID, n, &samples) {
                        eprintln!("stem write: {e}");
                        continue;
                    }
                    let down = Msg::IntervalDown { n, player: join.clone(), pcm };
                    let txt = serde_json::to_string(&down).unwrap();
                    room.lock().await.tx.send(txt).ok();
                }
            }
            relay = rx.recv() => {
                if let Ok(txt) = relay {
                    if sink.send(tungstenite_text(&txt)).await.is_err() { break; }
                }
            }
        }
    }

    let mut r = room.lock().await;
    r.players.retain(|p| p != &join);
    let _ = r.tx.send(serde_json::to_string(&Msg::PlayerLeft { player: join.clone() }).unwrap());
    println!("player left: {join}");
}

fn tungstenite_text(s: &str) -> tokio_tungstenite::tungstenite::Message {
    tokio_tungstenite::tungstenite::Message::Text(s.to_string().into())
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    run("127.0.0.1:9443", "/tmp/jamjar-session").await
}
