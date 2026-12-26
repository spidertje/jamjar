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
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, WebSocketStream};

mod http;

type Sink<S> = futures_util::stream::SplitSink<WebSocketStream<S>, Message>;
type StemJob = (String, Grid, u64, Vec<f32>);

/// Front-end stream handed to the WS handshake: plain TCP or TLS. Keeps one
/// connection handler for `ws://` (LAN demo) and `wss://` (internet).
enum Front {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl tokio::io::AsyncRead for Front {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Front::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Front::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Front {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Front::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Front::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Front::Plain(s) => Pin::new(s).poll_flush(cx),
            Front::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Front::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Front::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// TLS acceptor from PEM files (Let's Encrypt fullchain.pem + privkey.pem,
/// or a private CA for a LAN domain).
fn make_acceptor(cert_pem: &str, key_pem: &str) -> io::Result<tokio_rustls::TlsAcceptor> {
    let mut c = io::BufReader::new(std::fs::File::open(cert_pem)?);
    let certs: Result<Vec<_>, _> = rustls_pemfile::certs(&mut c).collect();
    let certs = certs.map_err(|e| io::Error::other(format!("{cert_pem}: {e}")))?;
    if certs.is_empty() {
        return Err(io::Error::other(format!("{cert_pem}: no certificates")));
    }
    let mut k = io::BufReader::new(std::fs::File::open(key_pem)?);
    let key = rustls_pemfile::private_key(&mut k)?
        .ok_or_else(|| io::Error::other(format!("{key_pem}: no private key")))?;
    // ring provider: aws-lc (the PQ-capable default) needs cmake; ring is
    // the portable choice here and TLS 1.2/1.3 is fully sufficient for us.
    #[allow(deprecated)]
    let cfg = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| io::Error::other(e.to_string()))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
}

/// Hard cap so one actor cannot exhaust fds or the players list.
const MAX_PLAYERS: usize = 16;

struct Room {
    token: String,
    grid: Grid,
    t0_millis: u64,
    players: Vec<String>,
    tx: broadcast::Sender<Message>,
    /// single-use invite codes: code -> (player, expiry ms). Any invite is
    /// accepted where the master token is, but only for its own player name.
    invites: std::collections::HashMap<String, (String, u64)>,
    kick_tx: broadcast::Sender<(String, String)>,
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

async fn send<S>(sink: &mut Sink<S>, m: Message) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    sink.send(m).await.is_ok()
}

async fn send_err<S>(sink: &mut Sink<S>, why: &str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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
    let hub = build_hub(dir, token, bpm, bpi)?;
    serve_ws(listener, hub, None).await
}

/// Same hub over TLS: internet-facing join (`wss://`).
pub async fn run_with_tls(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    dir: &str,
    token: &str,
    bpm: f64,
    bpi: u32,
) -> std::io::Result<()> {
    let hub = build_hub(dir, token, bpm, bpi)?;
    serve_ws(listener, hub, Some(acceptor)).await
}

/// Accept loop shared by ws:// and wss://; also used by the --http wiring.
async fn serve_ws(
    listener: TcpListener,
    hub: Arc<Hub>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    let addr = listener.local_addr()?;
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    let (t0, bpm0, bpi0) = {
        let r = hub.room.lock().await;
        (r.t0_millis, r.grid.bpm, r.grid.bpi)
    };
    println!(
        "jamjar-hub v2 {scheme}://{addr} dir={} bpm={bpm0} bpi={bpi0} t0={t0}",
        hub.dir
    );
    while let Ok((stream, _)) = listener.accept().await {
        let hub = hub.clone();
        let acceptor = tls.clone();
        tokio::spawn(async move {
            match acceptor {
                Some(a) => match a.accept(stream).await {
                    Ok(t) => handle_conn(Front::Tls(Box::new(t)), hub).await,
                    Err(e) => eprintln!("tls handshake: {e}"),
                },
                None => handle_conn(Front::Plain(stream), hub).await,
            }
        });
    }
    Ok(())
}

fn build_hub(dir: &str, token: &str, bpm: f64, bpi: u32) -> std::io::Result<Arc<Hub>> {
    std::fs::create_dir_all(dir)?;
    // grid starts at the next whole second after hub start
    let start = now_millis() + 1000;
    let t0_millis = start - (start % 1000);
    let (tx, _) = broadcast::channel::<Message>(256);
    let (kick_tx, _) = broadcast::channel::<(String, String)>(64);
    Ok(Arc::new(Hub {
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
            invites: std::collections::HashMap::new(),
            kick_tx,
        }),
        stems_tx: spawn_stem_writer(dir)?,
        dir: dir.to_string(),
    }))
}

async fn handle_conn<S>(stream: S, hub: Arc<Hub>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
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
        let mut r = hub.room.lock().await;
        if room_name != "session" {
            drop(r);
            send_err(&mut sink, "bad room or token").await;
            return;
        }
        if ct_eq(&tok, &r.token) {
            // master session key: joins as any free name
        } else {
            let ok = r
                .invites
                .get(&tok)
                .map(|(p, exp)| p == &name && *exp > now_millis())
                .unwrap_or(false);
            if !ok {
                let known = r.invites.contains_key(&tok);
                drop(r);
                send_err(
                    &mut sink,
                    if known {
                        "invite is spent, expired, or for another player"
                    } else {
                        "bad room or token"
                    },
                )
                .await;
                return;
            }
            r.invites.remove(&tok); // spent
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
    let mut kx = hub.room.lock().await.kick_tx.subscribe();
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
            kick = kx.recv() => {
                if let Ok((who, why)) = kick {
                    if who == name {
                        let m = serde_json::to_string(&Msg::Kick { why }).unwrap();
                        send(&mut sink, Message::text(m)).await;
                        break;
                    }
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

/// Create a single-use invite for `player`, valid for `hours`. Returns the
/// code clients put in the usual token field.
pub(crate) async fn create_invite(hub: &Hub, player: &str, hours: f64) -> Option<String> {
    if !valid_name(player) {
        return None;
    }
    let code = gen_code();
    let mut r = hub.room.lock().await;
    let now = now_millis();
    r.invites.retain(|_, (_, exp)| *exp > now);
    if r.invites.len() >= 32 {
        return None;
    }
    r.invites.insert(
        code.clone(),
        (player.to_string(), now + (hours * 3.6e6) as u64),
    );
    Some(code)
}

pub(crate) async fn revoke_invite(hub: &Hub, code: &str) -> bool {
    hub.room.lock().await.invites.remove(code).is_some()
}

/// Ask a connected player to leave; true if that name is in the room.
/// The connection sends Kick, then unwinds through the normal leave path
/// (stem list + PlayerLeft broadcast + manifest) exactly like a disconnect.
pub(crate) async fn kick(hub: &Hub, name: &str, why: &str) -> bool {
    let r = hub.room.lock().await;
    if !r.players.iter().any(|p| p == name) {
        return false;
    }
    r.kick_tx.send((name.to_string(), why.to_string())).ok();
    true
}

/// 10-char invite code from [a-z2-9] over OS randomness.
fn gen_code() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let ok = match std::fs::File::open("/dev/urandom") {
        // read_exact 16 bytes; fs::read would try to drain the infinite file
        Ok(mut f) => f.read_exact(&mut bytes).is_ok(),
        Err(_) => false,
    };
    if !ok {
        // last-resort fallback (no /dev/urandom): weak but never silent
        let t = now_millis();
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((t >> (i % 8 * 8)) ^ (i as u64 * 31)) as u8;
        }
        eprintln!("WARNING: gen_code without /dev/urandom: invite codes are weak");
    }
    const A: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    bytes
        .iter()
        .map(|b| A[(*b as usize) % A.len()] as char)
        .take(10)
        .collect()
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
    let mut cert: Option<String> = None;
    let mut key: Option<String> = None;
    let mut http_addr: Option<String> = None;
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
            "--cert" => {
                cert = Some(
                    args.next()
                        .unwrap_or_else(|| die("--cert needs a value".into())),
                )
            }
            "--key" => {
                key = Some(
                    args.next()
                        .unwrap_or_else(|| die("--key needs a value".into())),
                )
            }
            "--http" => {
                http_addr = Some(
                    args.next()
                        .unwrap_or_else(|| die("--http needs a value".into())),
                )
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
    let tls = match (&cert, &key) {
        (Some(c), Some(k)) => Some(make_acceptor(c, k)?),
        (None, None) => None,
        _ => die("--cert and --key must be given together".into()),
    };
    if tls.is_none()
        && !(addr.starts_with("127.") || addr.starts_with("[::1]") || addr.contains("localhost"))
    {
        eprintln!(
            "WARNING: plain ws:// on a non-loopback address — session key and audio \
             travel in the clear. For internet use pass --cert/--key (wss://); see \
             docs/INTERNET.md"
        );
    }
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        let ws_hint = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| addr.clone());
        let hub = build_hub(&dir, &token, bpm, bpi)?;
        if let Some(h) = &http_addr {
            let hl = tokio::net::TcpListener::bind(h).await?;
            let hub2 = hub.clone();
            let ui_tls = tls.clone();
            tokio::spawn(async move {
                if let Err(e) = http::serve_http(hl, hub2, ui_tls, ws_hint).await {
                    eprintln!("jamjar UI: {e}");
                }
            });
            println!(
                "jamjar session browser on {}{h}",
                if tls.is_some() { "https://" } else { "http://" }
            );
        }
        serve_ws(listener, hub, tls).await
    })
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
    async fn invite_flow_and_kick() {
        // build a hub we hold a handle to (hub() hides it inside run_with)
        let dir = std::env::temp_dir().join(format!("jjinv{}", std::process::id()));
        let hub = build_hub(dir.to_str().unwrap(), "testtok", 120.0, 4).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        {
            let h = hub.clone();
            tokio::spawn(async move {
                while let Ok((s, _)) = listener.accept().await {
                    let h = h.clone();
                    tokio::spawn(async move { handle_conn(s, h).await });
                }
            });
        }
        // invite code works as the token, only for its player, only once
        let code = create_invite(&hub, "dave", 1.0).await.unwrap();
        let (mut ws, m) = ws_join(&addr, "dave", &code).await;
        assert!(matches!(m, Msg::Welcome { .. }), "got {m:?}");
        let code2 = create_invite(&hub, "dave", 1.0).await.unwrap();
        let (_ws2, m) = ws_join(&addr, "eve", &code2).await;
        assert!(matches!(m, Msg::Error { .. }), "wrong name: {m:?}");
        let (_ws3, m) = ws_join(&addr, "dave", &code).await;
        assert!(matches!(m, Msg::Error { .. }), "spent code: {m:?}");
        // master key still joins freely
        let (_ws4, m) = ws_join(&addr, "alice", "testtok").await;
        assert!(matches!(m, Msg::Welcome { .. }));
        // kick lands on dave's live socket as Msg::Kick, then closes
        assert!(kick(&hub, "dave", "bye").await);
        let mut saw_kick = false;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(t) = msg {
                if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                    if matches!(m, Msg::Kick { .. }) {
                        saw_kick = true;
                    }
                }
            }
            if saw_kick {
                break;
            }
        }
        assert!(saw_kick, "no Kick delivered");
        // after the socket unwinds, dave is out of the room
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(!hub.room.lock().await.players.iter().any(|p| p == "dave"));
        std::fs::remove_dir_all(&dir).ok();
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
    async fn wss_join_works() {
        // self-signed cert for "localhost"; the test client trusts it via a
        // custom root store — real deployments use a Let's Encrypt chain.
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let d = std::env::temp_dir().join(format!("jjtls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let cp = d.join("cert.pem");
        let kp = d.join("key.pem");
        std::fs::write(&cp, certified.cert.pem()).unwrap();
        std::fs::write(&kp, certified.key_pair.serialize_pem()).unwrap();
        let acceptor = make_acceptor(cp.to_str().unwrap(), kp.to_str().unwrap()).unwrap();

        let dir = d.join("sess");
        let ds = dir.to_string_lossy().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            run_with_tls(listener, acceptor, &ds, "testtok", 120.0, 4)
                .await
                .unwrap();
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        #[allow(deprecated)]
        let cfg = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let conn = tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(cfg));
        let (mut ws, _) = tokio_tungstenite::connect_async_tls_with_config(
            format!("wss://localhost:{port}"),
            None,
            false,
            Some(conn),
        )
        .await
        .unwrap();
        let join = serde_json::to_string(&Msg::Join {
            room: "session".into(),
            token: "testtok".into(),
            name: "tlsw".into(),
        })
        .unwrap();
        ws.send(Message::text(join)).await.unwrap();
        let reply = ws.next().await.expect("reply");
        let t = reply.expect("msg").into_text().expect("text");
        let m: Msg = serde_json::from_str(&t).unwrap();
        assert!(matches!(m, Msg::Welcome { .. }), "got {m:?}");
        // and the plain-ws path must be REFUSED on a TLS port
        assert!(
            tokio_tungstenite::connect_async(format!("ws://localhost:{port}"))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&d).ok();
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
