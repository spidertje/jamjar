//! jamjar hub v2.1: token auth (constant-time compare, no silent default),
//! hub-authoritative grid clock, Opus binary interval frames, per-player
//! stem recording on a dedicated writer thread, NTP-style ping/pong clock
//! sync, session.json manifest.
//!
//! P1 scope: one room ("session") per hub process; rooms map for later.

use futures_util::{SinkExt, StreamExt};
use jamjar_engine::{
    codec::{Codec, LiveCodec},
    frame::{self, KIND_UP},
    names::valid_name,
    proto::{valid_grid, LivePeer, LiveTape, Msg, PlayerNet},
    stems::StemWriter,
    tape, Grid,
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

mod guard;
mod http;
mod tls;

type Sink<S> = futures_util::stream::SplitSink<WebSocketStream<S>, Message>;
type StemJob = (String, Grid, u64, Vec<f32>);

/// Virtual band member fed by the hub-side backing lane (docs/LIVE-MODE
/// neighbour: uploaded track, grid-aligned, recorded as a stem like any
/// player). Reserved from human joins.
pub(crate) const BACKING_NAME: &str = "backing";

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
    acceptor_from_pem(
        &std::fs::read_to_string(cert_pem)?,
        &std::fs::read_to_string(key_pem)?,
    )
}

/// Same, from PEM text (the self-signed generator keeps certs in memory).
fn acceptor_from_pem(cert_pem: &str, key_pem: &str) -> io::Result<tokio_rustls::TlsAcceptor> {
    let mut c = io::BufReader::new(cert_pem.as_bytes());
    let certs: Result<Vec<_>, _> = rustls_pemfile::certs(&mut c).collect();
    let certs = certs.map_err(|e| io::Error::other(format!("certs: {e}")))?;
    if certs.is_empty() {
        return Err(io::Error::other("no certificates in pem"));
    }
    let mut k = io::BufReader::new(key_pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut k)?
        .ok_or_else(|| io::Error::other("no private key in pem"))?;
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
    /// latest network card per player (rtt + audio counters); drives the
    /// room_stats broadcast and the host console
    stats: std::collections::HashMap<String, PlayerNet>,
    /// wire bitrate broadcast in Welcome; clients encode at this rate
    bitrate: u32,
}

struct Hub {
    room: Mutex<Room>,
    stems_tx: std::sync::mpsc::Sender<StemJob>,
    dir: String,
    /// optional Telegram notifier: every invite gets pushed to the band
    /// chat so nobody has to copy-paste links.
    tg: Option<Tg>,
    /// optional provider-API mailer: the dashboard can email invite links
    mail: Option<Mail>,
    /// absolute base URL the bandmates reach this dashboard at, e.g.
    /// https://jam.example.org — used in pushed messages. Falls back to
    /// the local bind address (LAN only).
    public_url: String,
    /// per-IP abuse defences: failed-auth lockouts + conn caps
    guard: std::sync::Arc<guard::RateGuard>,
    /// uploaded track streamed as the virtual player `backing`
    backing: Mutex<Backing>,
    /// shared tape deck: fixed slots of WAV triggers that fire the backing
    /// lane; any room member may fire them (hotkeys 1-6 in the clients)
    deck: Mutex<Vec<Option<DeckSlot>>>,
    /// slot last fired (255 = never/idle); the natural lane end does not
    /// reset it, the dashboard reads `backing.playing` for the truth
    deck_playing: std::sync::atomic::AtomicU8,
    /// latest room chat lines (time ms, from, text) for the dashboard only;
    /// transient by design, never written to disk
    chat: Mutex<std::collections::VecDeque<(u64, String, String)>>,
    /// live-fold room (docs/LIVE-WIRE.md): relay is blind, identity is salt
    jam: bool,
    /// fold or grid per join: the web page's big buttons decide (Join.live)
    both: bool,
    /// privacy gate (audit M7/M8): recordings, tape pages and the session
    /// index ride the session key (?t=), not just knowledge of the name
    private: bool,
    /// retention (audit M6): finished session dirs kept per root after a
    /// rotation; 0 = keep everything (the default until configured)
    keep_sessions: usize,
    /// jam-room membership: name -> (salt announced over WS, UDP addr learned
    /// from the first valid packet — NAT rebinds update it)
    live: Mutex<std::collections::HashMap<String, LiveMember>>,
    /// UDP side of the fold, same port as the WS (browser live rides the WS
    /// instead; None = WS-only fold). Set once by main() after bind.
    udp: std::sync::OnceLock<Arc<tokio::net::UdpSocket>>,
    /// fold room key: random per boot, handed to members in Welcome
    live_key: [u8; 32],
    /// `--live-tape`: fold rooms keep a rehearsal tape (docs/LIVE-MODE.md)
    live_tape: bool,
    /// active tape session (born with the first fold join, rotated when
    /// the room empties)
    tape: Mutex<Option<TapeState>>,
    /// writer lane (None when no tape is kept)
    tape_tx: Option<Arc<std::sync::mpsc::Sender<TapeCmd>>>,
}

#[derive(Default)]
struct LiveMember {
    salt: Option<[u8; 4]>,
    udp: Option<std::net::SocketAddr>,
    /// soundcheck: include this sender's own UDP packets in its fan-out
    /// (the WS relay already reaches everyone; the client decides what to
    /// play). Set by Msg::LiveEcho.
    echo: bool,
}

impl Hub {
    /// which room a joining connection lands in
    fn fold_for(&self, live: bool) -> bool {
        self.jam || (self.both && live)
    }

    /// Push the salt roster to everyone in the jam room (join/leave event).
    async fn broadcast_roster(&self) {
        let mut peers: Vec<LivePeer> = {
            let lv = self.live.lock().await;
            lv.iter()
                .filter_map(|(n, m)| {
                    m.salt.map(|salt| LivePeer {
                        name: n.clone(),
                        salt,
                    })
                })
                .collect()
        };
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        let msg = serde_json::to_string(&Msg::LiveRoster { peers }).unwrap();
        self.room.lock().await.tx.send(Message::text(msg)).ok();
    }
}

/// The rehearsal tape in progress (hub `--live-tape`, fold rooms only).
/// One session at a time: born when a fold member joins, rotated when the
/// room goes empty, so every jam gets its own folder like the grid does.
pub(crate) struct TapeState {
    session: String,
    started_ms: u64,
}

/// Where tape sessions live: siblings of the hub dir — exactly where the
/// session browser, /preview and /bundle already look for recordings.
/// Exception: a hub dir pinned directly under the filesystem root (Docker
/// ENTRYPOINT: /data) has no usable sibling — sessions would land OUTSIDE
/// any volume and vanish on the next container restart. They go inside the
/// hub dir then; the session browser scans there too (see session_file).
fn tape_root(hub_dir: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(hub_dir);
    match p.parent() {
        Some(pp) if !pp.as_os_str().is_empty() && pp.parent().is_some() => pp.to_path_buf(),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tape_root_tests {
    use super::tape_root;

    #[test]
    fn tape_root_never_escapes_a_volume() {
        // LAN layout: sessions beside the room the hub records into
        assert_eq!(tape_root("/x/room"), std::path::Path::new("/x"));
        assert_eq!(tape_root("/home/u/jj-hub"), std::path::Path::new("/home/u"));
        // Docker ENTRYPOINT pins --dir /data: the sibling would be / and
        // the next container restart would eat every tape -> stay inside
        assert_eq!(tape_root("/data"), std::path::Path::new("/data"));
        // relative dirs must not write next to the process cwd's root
        assert_eq!(tape_root("room"), std::path::Path::new("room"));
    }
}

/// Commands for the tape writer thread: decoding, placement and file I/O
/// live there, off the async runtime (same law as the grid stems).
pub(crate) enum TapeCmd {
    Open {
        session: String,
        started_ms: u64,
        name: String,
    },
    Chunk {
        session: String,
        name: String,
        recs: Vec<tape::Rec>,
    },
    /// one member is done: patch its wav header sizes
    Close { session: String, name: String },
    /// the room went empty: finalize every file, forget the session
    CloseSession { session: String },
}

/// per-member tape ceiling: 2 hours of slots
const TAPE_MAX_SLOTS: i64 = 2 * 3600 * 50;

/// PCM16 mono 48 kHz WAV header.
fn wav_header(data_len: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(data_len + 36).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&48000u32.to_le_bytes());
    h[28..32].copy_from_slice(&96000u32.to_le_bytes()); // byte rate
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

struct TapeFile {
    f: std::fs::File,
    max_slot: i64,
}

impl TapeFile {
    /// place one decoded 20 ms frame at its absolute slot. Gaps stay
    /// silence, half-slot collisions resolve last-write: never a
    /// left-shift, the same law the grid stems obey.
    fn put(&mut self, slot: i64, pcm: &[f32]) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        if !(0..=TAPE_MAX_SLOTS).contains(&slot) {
            return Ok(());
        }
        if slot > self.max_slot + 1 {
            // pad the hole with silence, in bounded chunks
            let mut gap = (slot - self.max_slot - 1) as u64 * 1920;
            let zeros = [0u8; 8192];
            while gap > 0 {
                let n = std::cmp::min(gap as usize, zeros.len());
                self.f.write_all(&zeros[..n])?;
                gap -= n as u64;
            }
        }
        let mut bytes = [0u8; 960 * 2];
        for (i, s) in pcm.iter().take(960).enumerate() {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        self.f.seek(SeekFrom::Start(44 + slot as u64 * 1920))?;
        self.f.write_all(&bytes)?;
        self.max_slot = std::cmp::max(self.max_slot, slot);
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let data_len = ((self.max_slot + 1).max(0) as u64 * 1920).min(u32::MAX as u64) as u32;
        self.f.seek(SeekFrom::Start(4))?;
        self.f.write_all(&(data_len + 36).to_le_bytes())?;
        self.f.seek(SeekFrom::Start(40))?;
        self.f.write_all(&data_len.to_le_bytes())?;
        self.f.flush()
    }
}

/// Capability binding a member to ITS OWN tape lane: SHA-256 over the
/// secret fold key and terminated, unambiguous fields; 128 bits travel
/// as hex in `Welcome.live_tape` and back in `TapeOpen`.
fn tape_cap(key: &[u8; 32], session: &str, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(key);
    h.update([0u8]);
    h.update(session.as_bytes());
    h.update([0u8]);
    h.update(name.as_bytes());
    h.finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Writer thread: owns the file handles and one Opus decoder per member.
fn tape_writer(rx: std::sync::mpsc::Receiver<TapeCmd>, dir: String) {
    let dir = tape_root(&dir).to_string_lossy().to_string();
    use std::collections::HashMap;
    let mut files: HashMap<(String, String), TapeFile> = HashMap::new();
    let mut started: HashMap<String, u64> = HashMap::new();
    let mut codecs: HashMap<String, LiveCodec> = HashMap::new();
    let mut pcm = [0f32; 1920];
    while let Ok(cmd) = rx.recv() {
        match cmd {
            TapeCmd::Open {
                session,
                started_ms,
                name,
            } => {
                started.insert(session.clone(), started_ms);
                if files.contains_key(&(session.clone(), name.clone())) {
                    continue; // resume: keep the handle and its slots
                }
                let path = std::path::Path::new(&dir)
                    .join(&session)
                    .join(&name)
                    .join("tape.wav");
                if let Some(p) = path.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                let open = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path);
                match open {
                    Ok(mut f) => {
                        use std::io::Write;
                        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if len < 44 {
                            let _ = f.write_all(&wav_header(0));
                        }
                        let max_slot = if len > 44 {
                            ((len - 44) / 1920) as i64 - 1
                        } else {
                            -1
                        };
                        files.insert((session, name), TapeFile { f, max_slot });
                    }
                    Err(e) => eprintln!("tape open {}: {e}", path.display()),
                }
            }
            TapeCmd::Chunk {
                session,
                name,
                recs,
            } => {
                let t0 = match started.get(&session) {
                    Some(t) => *t,
                    None => continue, // a rotated session: drop late chunks
                };
                for r in recs {
                    let slot = match tape::slot_of(r.hub_ms, t0) {
                        Some(s) => s,
                        None => continue,
                    };
                    let codec = match codecs.entry(name.clone()) {
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                        std::collections::hash_map::Entry::Vacant(v) => match LiveCodec::new() {
                            Ok(c) => v.insert(c),
                            Err(_) => continue,
                        },
                    };
                    let n = match codec.decode_frame(&r.opus, &mut pcm) {
                        Ok(n) => n,
                        Err(_) => continue,
                    };
                    if let Some(tf) = files.get_mut(&(session.clone(), name.clone())) {
                        if let Err(e) = tf.put(slot, &pcm[..n]) {
                            eprintln!("tape write {name}: {e}");
                        }
                    }
                }
            }
            TapeCmd::Close { session, name } => {
                if let Some(mut tf) = files.remove(&(session, name)) {
                    let _ = tf.finalize();
                }
            }
            TapeCmd::CloseSession { session } => {
                let keys: Vec<_> = files
                    .keys()
                    .filter(|(s, _)| s == &session)
                    .cloned()
                    .collect();
                for k in keys {
                    if let Some(mut tf) = files.remove(&k) {
                        let _ = tf.finalize();
                        println!("tape kept: {}/{}.wav", k.0, k.1);
                    }
                }
                started.remove(&session);
            }
        }
    }
}

impl Hub {
    /// Announce the tape session to a fold member (creating it when the
    /// first one joins). The token binds (session, this name): a member
    /// may stream its own capture and nothing else.
    async fn tape_begin(&self, name: &str) -> Option<LiveTape> {
        if !self.live_tape {
            return None;
        }
        let mut t = self.tape.lock().await;
        let (session, started_ms) = match t.as_ref() {
            Some(st) => (st.session.clone(), st.started_ms),
            None => {
                let st = TapeState {
                    // millis: two jams inside the same second still get
                    // distinct folders
                    session: format!("live-{}", now_millis()),
                    started_ms: now_millis(),
                };
                let out = (st.session.clone(), st.started_ms);
                *t = Some(st);
                out
            }
        };
        let sdir = tape_root(&self.dir).join(&session);
        if let Err(e) = std::fs::create_dir_all(&sdir) {
            eprintln!("tape dir: {e}");
            return None;
        }
        // session.json: the tape page reads mode "live" from here. The
        // players list is informational; tape truth is the dirs with wavs.
        let mut players: Vec<String> = std::fs::read_to_string(sdir.join("session.json"))
            .ok()
            .and_then(|s| {
                serde_json::from_str::<serde_json::Value>(&s)
                    .ok()
                    .and_then(|v| {
                        v.get("players").and_then(|p| p.as_array()).map(|a| {
                            a.iter()
                                .filter_map(|p| p.as_str().map(String::from))
                                .collect()
                        })
                    })
            })
            .unwrap_or_default();
        if !players.iter().any(|p| p == name) {
            players.push(name.to_string());
        }
        let manifest = serde_json::json!({
            "app": "jamjar", "version": 2, "mode": "live", "tape": true,
            "started_millis": started_ms, "sample_rate": 48000,
            "players": players,
        });
        std::fs::write(
            sdir.join("session.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .ok();
        if let Some(tx) = &self.tape_tx {
            tx.send(TapeCmd::Open {
                session: session.clone(),
                started_ms,
                name: name.to_string(),
            })
            .ok();
        }
        Some(LiveTape {
            token: tape_cap(&self.live_key, &session, name),
            session,
        })
    }
}

/// UDP fold relay: blind-forwards valid live packets to every other member
/// (WS broadcast channel + learned UDP addrs). Unparsable or unknown-salt
/// traffic is dropped silently — nothing here can decrypt anything.
async fn udp_relay(hub: Arc<Hub>, sock: Arc<tokio::net::UdpSocket>) {
    let mut buf = vec![0u8; 1500];
    loop {
        let (n, from) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let pkt = &buf[..n];
        if pkt.len() < jamjar_live::HDR + jamjar_live::TAG || pkt[0] != jamjar_live::V {
            continue;
        }
        let salt = [pkt[1], pkt[2], pkt[3], pkt[4]];
        {
            let mut lv = hub.live.lock().await;
            match lv.values_mut().find(|m| m.salt == Some(salt)) {
                Some(m) => m.udp = Some(from),
                None => continue, // unknown salt: not a member, stay silent
            }
        }
        hub.room
            .lock()
            .await
            .tx
            .send(Message::binary(pkt.to_vec()))
            .ok();
        if let Some(u) = hub.udp.get() {
            let lv = hub.live.lock().await;
            for m in lv.values() {
                if m.salt == Some(salt) {
                    continue; // never echo to the sender
                }
                if let Some(a) = m.udp {
                    let _ = u.send_to(pkt, a).await;
                }
            }
        }
    }
}

/// Hub-side backing lane (borrowed from SonoBus's shared backing track,
/// kept jamjar-style: the hub streams it on the grid like any player and
/// every listener still mixes it themselves at their own ears).
#[derive(Default)]
struct Backing {
    /// 48 kHz mono, resampled at upload; Arc so a running stream and the
    /// lane itself coexist (stop/start replays the same take)
    samples: std::sync::Arc<Vec<f32>>,
    /// live stream task, if any
    stream: Option<tokio::task::AbortHandle>,
}

#[derive(Clone)]
struct Tg {
    token: String,
    chat: String,
    /// API base; overridable for tests. https://api.telegram.org
    api: String,
}

/// Provider-API mailer for invites (Resend-shape JSON POST; point
/// --mail-api at any service with the same body to swap providers).
#[derive(Clone)]
struct Mail {
    from: String,
    /// bearer token for the provider; never rendered in the UI
    key: String,
    /// endpoint; overridable for tests. https://api.resend.com/emails
    api: String,
}

/// Pragmatic address check: one @, no spaces/control junk, dotted domain.
/// (Not an RFC 5322 parser — the provider is the real gatekeeper.)
pub(crate) fn valid_email(s: &str) -> bool {
    let s = s.trim();
    s.len() <= 254
        && !s
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) <= 0x20 || matches!(c, '"' | '<' | '>' | ','))
        && s.matches('@').count() == 1
        && s.split_once('@').is_some_and(|(l, d)| {
            !l.is_empty()
                && d.len() >= 3
                && d.contains('.')
                && !d.starts_with('.')
                && !d.ends_with('.')
        })
}

/// Subject + plain-text body of an invite mail. One labeled link is the
/// classic invite; two means the hub offers both rooms and the player picks.
pub(crate) fn invite_mail(name: &str, links: &[(String, String)], hours: u64) -> (String, String) {
    let many = links.len() > 1;
    let body_links = links
        .iter()
        .map(|(label, url)| format!("{label}\n{url}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    (
        format!("jamjar: one-use jam invite for {name}"),
        format!(
            "Hey {name},\n\n{}:\n\n{}\n\n\
Open {} in a browser (Chrome, Edge or Firefox), allow the microphone, \
headphones on. {} and expires in about {hours} h \
— ping me for a fresh one if it went stale.\n\n— a jamjar hub\n",
            if many {
                "Your invite — pick one, choose the same as the band"
            } else {
                "Your one-use invite for the jam"
            },
            body_links,
            if many { "either" } else { "it" },
            if many {
                "Whichever you use works exactly once"
            } else {
                "The link works exactly once"
            },
        ),
    )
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
    run_with_jam(listener, dir, token, bpm, bpi, false).await
}

/// Grid or live-fold room (`jam` = docs/LIVE-WIRE.md); binds the UDP relay
/// beside the WS when jamming, tolerating a UDP-less host.
pub async fn run_with_jam(
    listener: TcpListener,
    dir: &str,
    token: &str,
    bpm: f64,
    bpi: u32,
    jam: bool,
) -> std::io::Result<()> {
    run_with_modes(listener, dir, token, bpm, bpi, jam, false).await
}

/// `both` lets the web page pick fold or grid per join (docs/LIVE-MODE.md)
pub async fn run_with_modes(
    listener: TcpListener,
    dir: &str,
    token: &str,
    bpm: f64,
    bpi: u32,
    jam: bool,
    both: bool,
) -> std::io::Result<()> {
    let local = listener.local_addr()?;
    let hub = build_hub_tg(
        dir,
        token,
        bpm,
        bpi,
        96_000,
        None,
        None,
        String::new(),
        jam,
        both,
        false,
        false,
    )?;
    if jam || both {
        if let Ok(u) = tokio::net::UdpSocket::bind(local).await {
            let u = Arc::new(u);
            let _ = hub.udp.set(u.clone());
            tokio::spawn(udp_relay(hub.clone(), u));
        }
    }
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
    while let Ok((stream, peer)) = listener.accept().await {
        let hub = hub.clone();
        let acceptor = tls.clone();
        let ip = peer.ip().to_string();
        // per-IP slot for the whole session; blocked IPs never get a
        // handshake at all (the host itself never speaks WS)
        let Some(cg) = hub.guard.conn_open(&ip) else {
            continue;
        };
        if hub.guard.blocked(&ip).is_some() {
            continue;
        }
        tokio::spawn(async move {
            let front = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                match acceptor {
                    Some(a) => a
                        .accept(stream)
                        .await
                        .map(|t| Front::Tls(Box::new(t)))
                        .map_err(|e| e.to_string()),
                    None => Ok(Front::Plain(stream)),
                }
            })
            .await;
            match front {
                Ok(Ok(f)) => handle_conn(f, hub, ip, cg).await,
                Ok(Err(e)) => eprintln!("tls handshake: {e}"),
                Err(_) => eprintln!("tls handshake timeout from {ip}"),
            }
        });
    }
    Ok(())
}

fn build_hub(dir: &str, token: &str, bpm: f64, bpi: u32) -> std::io::Result<Arc<Hub>> {
    build_hub_tg(
        dir,
        token,
        bpm,
        bpi,
        96_000,
        None,
        None,
        String::new(),
        false,
        false,
        false,
        false,
    )
}

/// Test/dev hub builder: everything main() can configure, in one call.
/// Eight knobs is what an all-features session needs; callers are tests
/// and the CLI wrapper, both far clearer than a builder dance.
#[allow(clippy::too_many_arguments)]
fn build_hub_tg(
    dir: &str,
    token: &str,
    bpm: f64,
    bpi: u32,
    bitrate: u32,
    tg: Option<Tg>,
    mail: Option<Mail>,
    public_url: String,
    jam: bool,
    both: bool,
    live_tape: bool,
    private: bool,
) -> std::io::Result<Arc<Hub>> {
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
            stats: std::collections::HashMap::new(),
            bitrate,
        }),
        stems_tx: spawn_stem_writer(dir)?,
        dir: dir.to_string(),
        tg,
        mail,
        public_url,
        guard: std::sync::Arc::new(guard::RateGuard::new()),
        backing: Mutex::new(Backing::default()),
        deck: Mutex::new(vec![None; DECK_SLOTS]),
        deck_playing: std::sync::atomic::AtomicU8::new(255),
        chat: Mutex::new(std::collections::VecDeque::new()),
        jam,
        both,
        live: Mutex::new(std::collections::HashMap::new()),
        udp: std::sync::OnceLock::new(),
        live_key: {
            let mut k = [0u8; 32];
            getrandom::getrandom(&mut k).expect("getrandom");
            k
        },
        live_tape,
        private,
        keep_sessions: std::env::var("JAMJAR_KEEP_SESSIONS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0),
        tape: Mutex::new(None),
        tape_tx: if live_tape {
            let (tx, rx) = std::sync::mpsc::channel::<TapeCmd>();
            let wdir = dir.to_string();
            std::thread::spawn(move || tape_writer(rx, wdir));
            Some(Arc::new(tx))
        } else {
            None
        },
    }))
}

async fn handle_conn<S>(stream: S, hub: Arc<Hub>, ip: String, _cg: guard::ConnGuard)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ws = match tokio::time::timeout(std::time::Duration::from_secs(10), accept_async(stream))
        .await
    {
        Ok(Ok(w)) => w,
        Ok(Err(e)) => return eprintln!("ws handshake: {e}"),
        Err(_) => return eprintln!("ws handshake timeout from {ip}"),
    };
    let (mut sink, mut src) = ws.split();

    // --- join handshake (text JSON): first *join* frame within 15 s of
    // the last message; bare Pings are answered on the spot so a client
    // can measure the line before committing a name to the room (total
    // loitering cap: 60 s) ---
    let hs_start = std::time::Instant::now();
    let (room_name, tok, name, live) = loop {
        if hs_start.elapsed() > std::time::Duration::from_secs(60) {
            return;
        }
        let t = match tokio::time::timeout(std::time::Duration::from_secs(15), src.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t,
            _ => return,
        };
        match serde_json::from_str::<Msg>(&t) {
            Ok(Msg::Join {
                room,
                token,
                name,
                live,
            }) => break (room, token, name, live),
            Ok(Msg::Ping { t0 }) => {
                let t1 = unix_secs();
                let t2 = unix_secs();
                let pong = Msg::Pong { t0, t1, t2 };
                if !send(
                    &mut sink,
                    Message::text(serde_json::to_string(&pong).unwrap()),
                )
                .await
                {
                    return;
                }
            }
            _ => return,
        }
    };
    // names feed filesystem paths (stem dirs) and the wire: reject anything
    // that is not a plain ASCII slug before it is ever used
    if !valid_name(&name) {
        send_err(&mut sink, "invalid name (1-32 chars: A-Z a-z 0-9 _ -)").await;
        return;
    }
    if name == BACKING_NAME {
        // the hub injects the backing lane under this name; a human taking
        // it would hijack the lane's stem dir and mixer card
        send_err(&mut sink, "that name is reserved for the backing lane").await;
        return;
    }
    {
        let mut r = hub.room.lock().await;
        if room_name != "session" {
            drop(r);
            hub.guard.fail(&ip);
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
                hub.guard.fail(&ip);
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
    hub.guard.ok(&ip);

    // rehearsal tape: fold members learn (and claim) their tape lane here
    let live_tape = if hub.fold_for(live) {
        hub.tape_begin(&name).await
    } else {
        None
    };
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
            bitrate: r.bitrate,
            mode: if hub.fold_for(live) {
                "jam".into()
            } else {
                "grid".into()
            },
            live_key: if hub.fold_for(live) {
                hub.live_key.iter().map(|b| format!("{b:02x}")).collect()
            } else {
                String::new()
            },
            live_tape,
        })
        .unwrap()
    };
    let mut rx = hub.room.lock().await.tx.subscribe();
    let mut kx = hub.room.lock().await.kick_tx.subscribe();
    if !send(&mut sink, Message::text(welcome)).await {
        return;
    }
    // deck board snapshot for the new member (six empties stay invisible)
    let deck_msg = deck_state_msg(&hub).await;
    if !send(&mut sink, Message::text(deck_msg)).await {
        return;
    }
    write_manifest(&hub);
    println!("player joined: {name}");

    let mut codec = Codec::new().expect("opus");
    // rehearsal-tape lane state for this connection
    let mut tape_ok: Option<String> = None;
    let mut chat_last = 0.0f64;
    let mut tape_chunks = 0u64;

    loop {
        tokio::select! {
            msg = src.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => {
                        match serde_json::from_str::<Msg>(&t) {
                            Ok(Msg::Ping { t0 }) => {
                                let t1 = unix_secs();
                                let t2 = unix_secs();
                                let pong =
                                    serde_json::to_string(&Msg::Pong { t0, t1, t2 }).unwrap();
                                if !send(&mut sink, Message::text(pong)).await {
                                    break;
                                }
                            }
                            Ok(Msg::LiveSalt { salt }) => {
                                if hub.jam || hub.both {
                                    hub.live
                                        .lock()
                                        .await
                                        .entry(name.clone())
                                        .or_default()
                                        .salt = Some(salt);
                                    hub.broadcast_roster().await;
                                }
                            }
                            Ok(Msg::TapeOpen { session, token }) => {
                                let ok = hub.live_tape
                                    && hub.fold_for(live)
                                    && hub.tape.lock().await.as_ref().is_some_and(|st| {
                                        st.session == session
                                    })
                                    && ct_eq(&token, &tape_cap(&hub.live_key, &session, &name));
                                let reply = if ok {
                                    tape_ok = Some(session.clone());
                                    tape_chunks = 0;
                                    if let Some(tx) = &hub.tape_tx {
                                        if let Some(st) = hub.tape.lock().await.as_ref() {
                                            tx.send(TapeCmd::Open {
                                                session: session.clone(),
                                                started_ms: st.started_ms,
                                                name: name.clone(),
                                            })
                                            .ok();
                                        }
                                    }
                                    println!("tape lane open: {name} ({session})");
                                    Msg::TapeReady { session }
                                } else {
                                    Msg::TapeError {
                                        why: "this hub keeps no tape for you".into(),
                                    }
                                };
                                send(
                                    &mut sink,
                                    Message::text(serde_json::to_string(&reply).unwrap()),
                                )
                                .await;
                            }
                            Ok(Msg::TapeClosed {}) => {
                                if let Some(s) = tape_ok.take() {
                                    if let Some(tx) = &hub.tape_tx {
                                        tx.send(TapeCmd::Close {
                                            session: s,
                                            name: name.clone(),
                                        })
                                        .ok();
                                    }
                                }
                            }
                            Ok(Msg::Stats {
                                sent,
                                heard,
                                dropouts,
                                rtt_ms,
                            }) => {
                                let card = PlayerNet {
                                    name: name.clone(),
                                    rtt_ms: rtt_ms.clamp(0.0, 30_000.0),
                                    heard,
                                    sent,
                                    dropouts,
                                };
                                let mut r = hub.room.lock().await;
                                r.stats.insert(name.clone(), card);
                                // stale players (left but unacked) must not
                                // haunt the board: only live names
                                let mut v: Vec<PlayerNet> = r
                                    .stats
                                    .values()
                                    .filter(|p| r.players.contains(&p.name))
                                    .cloned()
                                    .collect();
                                v.sort_by(|a, b| a.name.cmp(&b.name));
                                let msg =
                                    serde_json::to_string(&Msg::RoomStats { players: v }).unwrap();
                                r.tx.send(Message::text(msg)).ok();
                            }
                            Ok(Msg::Chat { text, .. }) => {
                                // one line per 250 ms per connection; the
                                // relay always carries the AUTHENTICATED
                                // name, control junk stripped, 300 chars max
                                let now = unix_secs();
                                if now - chat_last < 0.25 {
                                    continue;
                                }
                                chat_last = now;
                                let clean: String = text
                                    .chars()
                                    .filter(|c| !c.is_control())
                                    .take(300)
                                    .collect();
                                let clean = clean.trim();
                                if clean.is_empty() {
                                    continue;
                                }
                                let m = serde_json::to_string(&Msg::Chat {
                                    from: name.clone(),
                                    text: clean.to_string(),
                                })
                                .unwrap();
                                hub.room.lock().await.tx.send(Message::text(m)).ok();
                                // dashboard feed only: the last lines, ever
                                // in RAM, gone when the hub restarts
                                let mut c = hub.chat.lock().await;
                                c.push_back(((now * 1000.0) as u64, name.clone(), clean.to_string()));
                                while c.len() > 80 {
                                    c.pop_front();
                                }
                            }
                            Ok(Msg::DeckPlay { slot }) => {
                                if let Err(e) = deck_trigger(&hub, slot).await {
                                    send_err(&mut sink, &e).await;
                                }
                                deck_broadcast(&hub).await;
                            }
                            Ok(Msg::LiveEcho { on }) if hub.fold_for(live) => {
                                if let Some(m) = hub.live.lock().await.get_mut(&name) {
                                    m.echo = on;
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(b))) => {
                        if hub.fold_for(live) {
                            if b.starts_with(tape::MAGIC) {
                                // rehearsal-tape upload: never relayed; the
                                // writer decodes and places it on disk
                                let Some(session) = tape_ok.clone() else {
                                    continue;
                                };
                                match tape::parse_chunk(&b) {
                                    Ok(recs) => {
                                        tape_chunks += 1;
                                        if tape_chunks > 5000 {
                                            tape_ok = None;
                                            let why = Msg::TapeError {
                                                why: "tape quota reached".into(),
                                            };
                                            send(&mut sink, Message::text(serde_json::to_string(&why).unwrap())).await;
                                            continue;
                                        }
                                        if let Some(tx) = &hub.tape_tx {
                                            tx.send(TapeCmd::Chunk {
                                                session,
                                                name: name.clone(),
                                                recs,
                                            })
                                            .ok();
                                        }
                                    }
                                    Err(why) => {
                                        tape_ok = None;
                                        let m = Msg::TapeError {
                                            why: why.to_string(),
                                        };
                                        send(&mut sink, Message::text(serde_json::to_string(&m).unwrap())).await;
                                    }
                                }
                                continue;
                            }
                            // live fold packet (any carrier): blind relay.
                            // salt identifies the sender; clients skip their
                            // own salt, the hub never decrypts anything.
                            if b.len() < jamjar_live::HDR + jamjar_live::TAG
                                || b[0] != jamjar_live::V
                            {
                                continue;
                            }
                            let salt = [b[1], b[2], b[3], b[4]];
                            if let Some(m) = hub
                                .live
                                .lock()
                                .await
                                .values_mut()
                                .find(|m| m.salt == Some(salt))
                            {
                                m.udp = None; // this sender rides the WS
                            }
                            if let Some(u) = hub.udp.get() {
                                let lv = hub.live.lock().await;
                                for m in lv.values() {
                                    if m.salt == Some(salt) && !m.echo {
                                        continue;
                                    }
                                    if let Some(a) = m.udp {
                                        let _ = u.send_to(&b, a).await;
                                    }
                                }
                            }
                            hub.room.lock().await.tx.send(Message::binary(b)).ok();
                            continue;
                        }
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
        r.stats.remove(&name);
        let n = serde_json::to_string(&Msg::PlayerLeft {
            player: name.clone(),
        })
        .unwrap();
        r.tx.send(Message::text(n)).ok();
    }
    if let Some(s) = tape_ok.take() {
        if let Some(tx) = &hub.tape_tx {
            tx.send(TapeCmd::Close {
                session: s,
                name: name.clone(),
            })
            .ok();
        }
    }
    if hub.jam || hub.both {
        hub.live.lock().await.remove(&name);
        hub.broadcast_roster().await;
        // an empty room ends the tape session: the next jam gets a fresh
        // folder, the way a new grid session does. Both rooms count — a
        // fold member leaving must not close the tape while the rest of
        // the band is still playing.
        let empty = {
            let r = hub.room.lock().await;
            r.players.is_empty()
        } && hub.live.lock().await.is_empty();
        if empty {
            let mut t = hub.tape.lock().await;
            if let Some(st) = t.take() {
                if let Some(tx) = &hub.tape_tx {
                    tx.send(TapeCmd::CloseSession {
                        session: st.session,
                    })
                    .ok();
                }
            }
            // retention rides the rotation: a forgotten hub dir cannot fill
            // the disk months after the last jam (audit M6)
            prune_old_sessions(&hub);
        }
    }
    write_manifest(&hub);
    println!("player left: {name}");
}

/// Retention (audit M6): when `JAMJAR_KEEP_SESSIONS=N`, prune all but the
/// newest N *finished* session dirs per library root. Runs when a room
/// empties (right after the tape closed) and once at startup. The live
/// session dir is never touched; pruning only ever deletes dirs older than
/// the kept window, so finalized-ness is not a concern.
pub(crate) fn prune_old_sessions(hub: &Hub) {
    let keep = hub.keep_sessions;
    if keep == 0 {
        return;
    }
    let cur = std::path::Path::new(&hub.dir);
    let cur_name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for root in crate::http::session_roots(hub) {
        let mut done: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for e in entries.filter_map(|e| e.ok()) {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name == cur_name || !p.is_dir() || !p.join("session.json").exists() {
                continue;
            }
            let m = std::fs::metadata(p.join("session.json"))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            done.push((m, p));
        }
        done.sort_by_key(|x| std::cmp::Reverse(x.0));
        for (_, p) in done.iter().skip(keep) {
            match std::fs::remove_dir_all(p) {
                Ok(()) => println!("retention: pruned {}", p.display()),
                Err(e) => eprintln!("retention: {} skipped: {e}", p.display()),
            }
        }
    }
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

/// Percent-encode everything outside RFC 3986 unreserved, for query params.
fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Fire-and-forget Telegram push (blocking client on a small thread:
/// a slow or dead API must never stall the hub or the invite response).
fn tg_send(hub: &Hub, text: String) {
    let Some(tg) = &hub.tg else { return };
    let (api, token, chat) = (tg.api.clone(), tg.token.clone(), tg.chat.clone());
    std::thread::spawn(move || {
        let url = format!("{api}/bot{token}/sendMessage");
        let body = serde_json::json!({ "chat_id": chat, "text": text });
        match ureq::post(&url).send_json(body) {
            Ok(_) => println!("telegram: pushed to band chat"),
            Err(e) => eprintln!("telegram push failed: {e}"),
        }
    });
}

/// A loaded tape-deck trigger: what the dashboard put in a slot.
#[derive(Clone)]
pub(crate) struct DeckSlot {
    pub label: String,
    pub samples: std::sync::Arc<Vec<f32>>,
}

/// fixed deck width: hotkeys 1..6, no growing rosters of buttons
pub(crate) const DECK_SLOTS: usize = 6;

pub(crate) async fn deck_load(
    hub: &Hub,
    slot: usize,
    bytes: &[u8],
) -> Result<serde_json::Value, String> {
    if slot >= DECK_SLOTS {
        return Err(format!("deck has slots 0..{}", DECK_SLOTS - 1));
    }
    let (sr, pcm) = jamjar_engine::wav::parse(bytes)?;
    let samples = std::sync::Arc::new(jamjar_engine::wav::to_48k(sr, pcm));
    if samples.is_empty() {
        return Err("the wav has no samples".into());
    }
    let label = format!(
        "slot {} ({:.1}s)",
        slot + 1,
        samples.len() as f64 / 48_000.0
    );
    hub.deck.lock().await[slot] = Some(DeckSlot {
        label: label.clone(),
        samples,
    });
    deck_broadcast(hub).await;
    Ok(serde_json::json!({"ok": true, "slot": slot, "label": label}))
}

pub(crate) async fn deck_clear(hub: &Hub, slot: usize) -> bool {
    let mut d = hub.deck.lock().await;
    let Some(s) = d.get_mut(slot) else {
        return false;
    };
    *s = None;
    drop(d);
    deck_broadcast(hub).await;
    true
}

/// fire a deck slot onto the backing lane (255 = stop the lane). Any room
/// member may fire: an invite already means "band".
pub(crate) async fn deck_trigger(hub: &Hub, slot: u8) -> Result<(), String> {
    if slot == 255 {
        backing_stop(hub).await;
        hub.deck_playing
            .store(255, std::sync::atomic::Ordering::Relaxed);
        return Ok(());
    }
    let i = slot as usize;
    let samples = hub
        .deck
        .lock()
        .await
        .get(i)
        .and_then(|s| s.as_ref())
        .map(|d| d.samples.clone());
    let Some(samples) = samples else {
        return Err(format!("deck slot {} is empty", i + 1));
    };
    // the lane may carry the dashboard's long track: deck triggers take
    // it over cleanly (PlayerLeft then a fresh PlayerJoined)
    backing_stop(hub).await;
    hub.backing.lock().await.samples = samples;
    hub.deck_playing
        .store(slot, std::sync::atomic::Ordering::Relaxed);
    backing_start(hub).await
}

/// push the deck board (labels + what last fired) to the whole room
pub(crate) async fn deck_broadcast(hub: &Hub) {
    let msg = deck_state_msg(hub).await;
    hub.room.lock().await.tx.send(Message::text(msg)).ok();
}

pub(crate) async fn deck_state_msg(hub: &Hub) -> String {
    let slots: Vec<Option<String>> = hub
        .deck
        .lock()
        .await
        .iter()
        .map(|s| s.as_ref().map(|d| d.label.clone()))
        .collect();
    let playing = hub.deck_playing.load(std::sync::atomic::Ordering::Relaxed);
    serde_json::to_string(&Msg::DeckState { slots, playing }).unwrap()
}

/// Load a WAV into the backing lane (replaces any previous take and stops
/// a running stream). Returns the track length for the console.
pub(crate) async fn backing_upload(hub: &Hub, bytes: &[u8]) -> Result<serde_json::Value, String> {
    let (sr, pcm) = jamjar_engine::wav::parse(bytes)?;
    let samples = jamjar_engine::wav::to_48k(sr, pcm);
    if samples.is_empty() {
        return Err("track is empty after decoding".into());
    }
    let mut b = hub.backing.lock().await;
    if let Some(h) = b.stream.take() {
        h.abort();
    }
    let secs = samples.len() as f64 / 48_000.0;
    b.samples = std::sync::Arc::new(samples);
    Ok(serde_json::json!({ "ok": true, "seconds": (secs * 10.0).round() / 10.0 }))
}

/// Stream the lane onto the grid: interval n goes out a few ms after
/// boundary n, which is exactly when a client's flush lands — jam.js
/// schedules arrivals at max(boundary, now+10 ms), so the lane lands on
/// the beat like a human instead of a full interval early. Each pass is
/// also written as a stem, so the multitrack contains the take.
pub(crate) async fn backing_start(hub: &Hub) -> Result<(), String> {
    let mut b = hub.backing.lock().await;
    if b.stream.as_ref().is_some_and(|h| !h.is_finished()) {
        return Err("backing track is already playing".into());
    }
    // a lane that ended on its own leaves a finished handle behind; it
    // must not block a replay (state_json treats !is_finished as playing)
    b.stream = None;
    if b.samples.is_empty() {
        return Err("upload a .wav first".into());
    }
    let b_samples = b.samples.clone();
    let (tx, grid, t0, bitrate, stems_tx) = {
        let r = hub.room.lock().await;
        (
            r.tx.clone(),
            r.grid,
            r.t0_millis,
            r.bitrate,
            hub.stems_tx.clone(),
        )
    };
    let joined = serde_json::to_string(&Msg::PlayerJoined {
        player: BACKING_NAME.into(),
    })
    .unwrap();
    tx.send(Message::text(joined)).ok();
    println!("+ {BACKING_NAME} joined (backing lane)");
    let handle = tokio::spawn(async move {
        use tokio::time::{sleep_until, Instant as TInstant};
        let frames = grid.frames_per_interval() as usize;
        let iv = frames as f64 / 48_000.0;
        let now = unix_secs() * 1000.0;
        let mut n = (((now - t0 as f64) / (iv * 1000.0)).floor() as i64 + 1).max(0) as u64;
        let n_start = n;
        let mut codec = match Codec::with_bitrate(bitrate as i32) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("backing: opus encoder failed: {e}");
                return;
            }
        };
        loop {
            let at = t0 as f64 / 1000.0 + n as f64 * iv + 0.004;
            let elapsed = unix_secs();
            if at > elapsed {
                sleep_until(TInstant::now() + std::time::Duration::from_secs_f64(at - elapsed))
                    .await;
            }
            let pos = (n - n_start) as usize * frames;
            if pos >= b_samples.len() {
                break; // song's over; the lane quietly leaves the room
            }
            let end = (pos + frames).min(b_samples.len());
            let mut chunk = b_samples[pos..end].to_vec();
            chunk.resize(frames, 0.0);
            let blob = match codec.encode_interval(&chunk) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("backing: encode error: {e}");
                    break;
                }
            };
            let frame = jamjar_engine::frame::build_down(n, BACKING_NAME, &blob);
            if tx.send(Message::binary(frame)).is_err() {
                return; // hub is shutting down
            }
            stems_tx
                .send((BACKING_NAME.to_string(), grid, n, chunk))
                .ok();
            n += 1;
        }
        let left = serde_json::to_string(&Msg::PlayerLeft {
            player: BACKING_NAME.into(),
        })
        .unwrap();
        tx.send(Message::text(left)).ok();
        println!("- {BACKING_NAME} left (track finished)");
    });
    b.stream = Some(handle.abort_handle());
    Ok(())
}

/// Stop the lane and announce its exit (mixer card disappears with it).
pub(crate) async fn backing_stop(hub: &Hub) {
    let mut b = hub.backing.lock().await;
    if let Some(h) = b.stream.take() {
        if !h.is_finished() {
            h.abort();
            let r = hub.room.lock().await;
            let left = serde_json::to_string(&Msg::PlayerLeft {
                player: BACKING_NAME.into(),
            })
            .unwrap();
            r.tx.send(Message::text(left)).ok();
        }
        // already finished: the task sent its own PlayerLeft on the way out
    }
}

/// One invite email through the provider API (Resend-shape JSON body).
/// Blocking — callers hand it a helper thread and wait off-executor.
fn mail_send(mail: &Mail, to: &str, subject: &str, text: &str) -> Result<(), String> {
    let body = serde_json::json!({
        "from": mail.from,
        "to": [to],
        "subject": subject,
        "text": text,
    });
    match ureq::post(&mail.api)
        .timeout(std::time::Duration::from_secs(10))
        .set("Authorization", &format!("Bearer {}", mail.key))
        .send_json(body)
    {
        Ok(r) if (200..300).contains(&r.status()) => Ok(()),
        Ok(r) => Err(format!("mail provider replied HTTP {}", r.status())),
        Err(e) => Err(format!("mail provider unreachable: {e}")),
    }
}

/// Absolute join link for a freshly minted invite, as pushed to Telegram.
/// What invite links and join commands advertise as the room address —
/// the place bandmates actually reach, which on a VPS is NOT the bind
/// address. Priority: explicit `--ws-url` (used verbatim, scheme optional);
/// a concrete bind address; the host from `--public-url` keeping the WS
/// port (the documented docker recipe); otherwise wildcard + a warning.
pub(crate) fn resolve_hint(
    ws_url: Option<&str>,
    local: std::net::SocketAddr,
    public: Option<&str>,
) -> (String, Option<String>) {
    if let Some(u) = ws_url {
        let h = u
            .split_once("://")
            .map_or(u, |(_, rest)| rest)
            .trim_end_matches('/');
        return (h.to_string(), None);
    }
    if !local.ip().is_unspecified() {
        return (local.to_string(), None);
    }
    if let Some(p) = public {
        let hostport = p
            .split_once("://")
            .map_or(p, |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or("");
        if !hostport.is_empty() {
            let shown = if hostport.contains(':') {
                hostport.to_string()
            } else {
                format!(
                    "{}:{}",
                    hostport.split(':').next().unwrap_or(hostport),
                    local.port()
                )
            };
            return (
                shown.clone(),
                Some(format!(
                    "note: rooms announce {shown} (from --public-url); if a reverse proxy \
                     terminates wss on a different port, pass --ws-url <host:port>"
                )),
            );
        }
    }
    (
        local.to_string(),
        Some(format!(
            "WARNING: bound to {local} (all interfaces) with no --ws-url/--public-url — \
             invite links will advertise {local} and fail for everyone else"
        )),
    )
}

/// Host part of an address/URL for certificate SANs (best effort).
pub(crate) fn san_host(s: &str) -> Option<String> {
    let s = s.split_once("://").map_or(s, |(_, r)| r);
    let s = s.split('/').next().unwrap_or("");
    if let Some(rest) = s.strip_prefix('[') {
        return rest
            .split(']')
            .next()
            .filter(|h| !h.is_empty())
            .map(str::to_string);
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            Some(host.to_string())
        }
        _ if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

/// Labeled join links for invites. A `both` hub lets the bandmate pick the
/// room: the jam link goes straight to the browser fold (no setup page —
/// tap and play), recording keeps the setup lobby. Single-mode hubs show
/// the one honest link.
pub fn invite_links(
    public: &str,
    ws_hint: &str,
    code: &str,
    name: &str,
    jam: bool,
    both: bool,
    live_tape: bool,
) -> Vec<(String, String)> {
    let base = format!("u={}&t={}&n={}", pct(ws_hint), code, pct(name));
    let abs = |path: &str, extra: &str| {
        format!("{}{}?{}{}", public.trim_end_matches('/'), path, base, extra)
    };
    // a tape hub must never promise "nothing is recorded": consent first
    let jam_label = if live_tape {
        "\u{1F3B8} Jam live \u{2014} a tape will be kept"
    } else {
        "\u{1F3B8} Jam live \u{2014} nothing is recorded"
    };
    if both {
        vec![
            (jam_label.to_string(), abs("/jam", "&m=jam")),
            (
                "\u{1F399} Record a song \u{2014} your song is saved".to_string(),
                abs("/join", "&m=record"),
            ),
        ]
    } else if jam {
        vec![(jam_label.to_string(), abs("/join", ""))]
    } else {
        vec![("\u{1F399} Record a song".to_string(), abs("/join", ""))]
    }
}

fn die(msg: String) -> ! {
    eprintln!("jamjar-hub: {msg}");
    std::process::exit(2);
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:9443".to_string();
    let mut dir = "/tmp/jamjar-session".to_string();
    // session key: --token «redacted-secret» JAMJAR_TOKEN env > demo key (opt-in only)
    let mut token = std::env::var("JAMJAR_TOKEN");
    let mut bpm = 120.0f64;
    let mut bpi = 4u32;
    let mut cert: Option<String> = None;
    // Telegram notifier: token + chat required, api base overridable for tests
    let mut tg_token: Option<String> = std::env::var("JAMJAR_TG_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());
    let mut tg_chat: Option<String> = std::env::var("JAMJAR_TG_CHAT")
        .ok()
        .filter(|s| !s.is_empty());
    let mut tg_api =
        std::env::var("JAMJAR_TG_API").unwrap_or_else(|_| "https://api.telegram.org".into());
    // provider-API mailer: key + from required; api overridable for tests
    let mut mail_api =
        std::env::var("JAMJAR_MAIL_API").unwrap_or_else(|_| "https://api.resend.com/emails".into());
    let mut mail_key: Option<String> = std::env::var("JAMJAR_MAIL_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    let mut mail_from: Option<String> = std::env::var("JAMJAR_MAIL_FROM")
        .ok()
        .filter(|s| !s.is_empty());
    let mut public_url: Option<String> = std::env::var("JAMJAR_PUBLIC_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let mut ws_url: Option<String> = std::env::var("JAMJAR_WS_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let env_ss: Option<bool> = std::env::var("JAMJAR_SELF_SIGNED")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    // privacy gate (audit M7/M8): --private/--public > JAMJAR_PRIVATE >
    // default. Default mirrors the TLS rule: if the site binds non-loopback,
    // recordings, tape pages and the session list need the session key.
    let env_priv: Option<bool> = std::env::var("JAMJAR_PRIVATE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    let mut priv_opt: Option<bool> = None;
    let mut demo_flag = false; // --demo: opt in to the shared demo session key (M1)
    let mut tls_opt: Option<bool> = None; // --self-signed / --insecure, last wins
    let mut jam_mode = false; // --mode jam: live fold room (docs/LIVE-WIRE.md)
    let mut both_mode = false; // --mode both: the web page picks fold or grid per join
    let mut live_tape = false; // --live-tape: fold rooms keep a rehearsal tape
                               // container knob: JAMJAR_LIVE_TAPE=1 (--live-tape still wins)
    if let Ok(v) = std::env::var("JAMJAR_LIVE_TAPE") {
        live_tape = v == "1" || v == "true" || v == "yes";
    }
    // container default knob: JAMJAR_MODE=grid|jam|both (--mode still wins)
    if let Ok(m) = std::env::var("JAMJAR_MODE") {
        match m.trim().to_ascii_lowercase().as_str() {
            "grid" | "" => {}
            "jam" => jam_mode = true,
            "both" => both_mode = true,
            _ => die(format!("JAMJAR_MODE must be grid, jam or both (got {m:?})")),
        }
    }
    let mut key: Option<String> = None;
    let mut http_addr: Option<String> = None;
    // wire bitrate: --bitrate accepts kbps (96) or bps (96000)
    let mut bitrate: u32 = std::env::var("JAMJAR_BITRATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(96_000);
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
            "--bitrate" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| die("--bitrate needs a value".into()))
                    .parse::<u32>()
                    .unwrap_or_else(|_| die("--bitrate must be an integer".into()));
                bitrate = if (16..=256).contains(&v) { v * 1000 } else { v };
                if !(16_000..=256_000).contains(&bitrate) {
                    die("--bitrate must be 16..256 (kbps) or 16000..256000 (bps)".into());
                }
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
            "--private" => priv_opt = Some(true),
            "--public" => priv_opt = Some(false),
            "--demo" => demo_flag = true,
            "--tg-token" => {
                tg_token = Some(
                    args.next()
                        .unwrap_or_else(|| die("--tg-token needs a value".into())),
                )
            }
            "--tg-chat" => {
                tg_chat = Some(
                    args.next()
                        .unwrap_or_else(|| die("--tg-chat needs a value".into())),
                )
            }
            "--tg-api" => {
                tg_api = args
                    .next()
                    .unwrap_or_else(|| die("--tg-api needs a value".into()));
            }
            "--public-url" => {
                public_url = Some(
                    args.next()
                        .unwrap_or_else(|| die("--public-url needs a value".into())),
                )
            }
            "--ws-url" => {
                ws_url = Some(
                    args.next()
                        .unwrap_or_else(|| die("--ws-url needs a value".into())),
                )
            }
            "--mode" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| die("--mode needs grid|jam|both".into()));
                both_mode = v == "both";
                jam_mode = v == "jam";
                if !both_mode && !jam_mode && v != "grid" {
                    die("--mode must be grid, jam or both".into());
                }
            }
            "--self-signed" => tls_opt = Some(true),
            "--live-tape" => live_tape = true,
            "--insecure" => tls_opt = Some(false),
            "--mail-api" => {
                mail_api = args
                    .next()
                    .unwrap_or_else(|| die("--mail-api needs a value".into()))
            }
            "--mail-key" => {
                mail_key = Some(
                    args.next()
                        .unwrap_or_else(|| die("--mail-key needs a value".into())),
                )
            }
            "--mail-from" => {
                mail_from = Some(
                    args.next()
                        .unwrap_or_else(|| die("--mail-from needs a value".into())),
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
    // fail loud, not open (audit M1): the shared demo key needs an explicit
    // opt-in; without a key the hub refuses to start rather than wave in
    // everyone who ever reads this repo
    let demo = std::env::var("JAMJAR_DEMO")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
        || demo_flag;
    let token = token.unwrap_or_else(|_| {
        if demo {
            "letmein".to_string()
        } else {
            die("no session key: pass --token or set JAMJAR_TOKEN \
                 (--demo opts in to the shared demo key, for trusted-LAN demos only)"
                .to_string())
        }
    });
    if token == "letmein" {
        println!(
            "WARNING: built-in demo session key (explicit --demo opt-in) — anyone \
             with this repo knows it; set --token or JAMJAR_TOKEN for real sessions"
        );
    }
    let tg = match (tg_token, tg_chat) {
        (Some(t), Some(c)) => Some(Tg {
            token: t,
            chat: c,
            api: tg_api.trim_end_matches('/').to_string(),
        }),
        (None, None) => None,
        _ => die("--tg-token and --tg-chat must be given together".into()),
    };
    let mail = match (mail_key, mail_from) {
        (Some(k), Some(f)) => Some(Mail {
            api: mail_api.trim_end_matches('/').to_string(),
            key: k,
            from: f,
        }),
        (None, None) => None,
        _ => die("--mail-key and --mail-from must be given together".into()),
    };
    let public = match (&public_url, &http_addr) {
        (Some(u), _) => u.trim_end_matches('/').to_string(),
        (None, Some(h)) => {
            if tg.is_some() {
                eprintln!(
                    "note: no --public-url, Telegram links use http://{h} \
       (bandmates off this LAN need the reachable URL)"
                );
            }
            format!("http://{h}")
        }
        (None, None) => String::new(),
    };
    if tg.is_some() && http_addr.is_none() {
        die("--tg-* needs --http (join links live on the dashboard)".into());
    }
    let loopback =
        addr.starts_with("127.") || addr.starts_with("[::1]") || addr.contains("localhost");
    // Secure by default: every non-loopback bind gets https + wss (browsers
    // only hand out the microphone on a secure context, and plain ws carries
    // the session key in the clear). Precedence: --cert/--key > last of
    // --self-signed/--insecure > JAMJAR_SELF_SIGNED > non-loopback default.
    let use_tls = tls_opt.unwrap_or_else(|| env_ss.unwrap_or(!loopback));
    let tls = match (&cert, &key) {
        (Some(c), Some(k)) => Some(make_acceptor(c, k)?),
        (None, None) if use_tls => {
            // SAN names: whatever we announce + concrete bind host; the
            // wildcard bind itself is meaningless in a certificate.
            let mut names: Vec<String> = Vec::new();
            for src in [
                ws_url.as_deref(),
                public_url.as_deref(),
                Some(addr.as_str()),
            ] {
                if let Some(h) = src.and_then(san_host) {
                    if h != "0.0.0.0" && h != "::" && !names.contains(&h) {
                        names.push(h);
                    }
                }
            }
            let st = tls::load_or_create(std::path::Path::new(&dir), &names)?;
            let acc = acceptor_from_pem(&st.cert_pem, &st.key_pem)?;
            eprintln!(
                "{} self-signed tls (private ca, 390-day leaf) for {} — https + wss{}",
                if st.created { "generated" } else { "reusing" },
                names.join(", "),
                if tls_opt == Some(true) || env_ss == Some(true) {
                    ""
                } else {
                    " (default for non-loopback binds; --insecure to opt out)"
                }
            );
            eprintln!("  the browser warns once; pin sha256:{}", st.fingerprint);
            eprintln!(
                "  players can verify instead of warning: hand out {dir}/tls/ca.pem, \
                 then start clients with JAMJAR_CA=<path to ca.pem>"
            );
            Some(acc)
        }
        (None, None) => None,
        _ => die("--cert and --key must be given together".into()),
    };
    if tls.is_none() && !loopback {
        eprintln!(
            "WARNING: plain ws:// on a non-loopback address was explicitly chosen \
             (--insecure / JAMJAR_SELF_SIGNED=0): session key and audio travel in \
             the clear, and browsers will NOT allow the microphone on http. For \
             internet use pass --cert/--key (wss://); see docs/INTERNET.md"
        );
    }
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        let local = listener
            .local_addr()
            .unwrap_or_else(|_| addr.parse().unwrap_or(([127, 0, 0, 1], 9443).into()));
        let (ws_hint, hint_note) = resolve_hint(ws_url.as_deref(), local, public_url.as_deref());
        if let Some(n) = hint_note {
            eprintln!("{n}");
        }
        // who may hear the recordings: the site stays open on a trusted-LAN
        // bind, an internet-facing one keeps the library behind the key
        let http_loopback = match &http_addr {
            Some(h) => h.starts_with("127.") || h.starts_with("[::1]") || h.contains("localhost"),
            None => true,
        };
        let private = priv_opt.or(env_priv).unwrap_or(!http_loopback);
        let hub = build_hub_tg(
            &dir,
            &token,
            bpm,
            bpi,
            bitrate,
            tg.clone(),
            mail.clone(),
            public.clone(),
            jam_mode,
            both_mode,
            live_tape,
            private,
        )?;
        // retention at boot too: a hub that sat off for months prunes the
        // backlog the moment it wakes (audit M6)
        prune_old_sessions(&hub);
        if jam_mode || both_mode {
            // fold relay rides the same port over UDP; failure is not fatal,
            // the WS binary carrier still serves everyone (browser first)
            match tokio::net::UdpSocket::bind(local).await {
                Ok(u) => {
                    let u = Arc::new(u);
                    let _ = hub.udp.set(u.clone());
                    println!("live fold: UDP relay on {local} (browser members ride the WS)");
                    tokio::spawn(udp_relay(hub.clone(), u));
                }
                Err(e) => eprintln!("live fold: UDP bind failed ({e}); WS-carrier only"),
            }
        }
        if live_tape {
            if jam_mode || both_mode {
                println!(
                    "rehearsal tape: ON - fold jams are kept as rough stems \
                     (cards and invites say 'a tape will be kept')"
                );
            } else {
                eprintln!(
                    "WARNING: --live-tape/JAMJAR_LIVE_TAPE set on a grid-only hub; \
                     the rehearsal tape applies to fold rooms (--mode jam|both)"
                );
            }
        }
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
            if private {
                println!(
                    "privacy gate: ON - recordings, tape pages and the session list \
                     need the session key (?t=, carried by invite links)"
                );
            }
            if let Some(m) = &mail {
                println!("email invites: on (via {} as {})", m.api, m.from);
            }
            if let Some(t) = &tg {
                println!("telegram invite push: on (chat {})", t.chat);
                tg_send(
                    &hub,
                    format!(
                        "\u{1F3B6} jamjar session is open ({bpm} bpm, {bpi} beats per \
                         interval).\nDashboard: {public}"
                    ),
                );
            }
        }
        serve_ws(listener, hub, tls).await
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn retention_keeps_newest_finished_sessions() {
        use std::sync::Arc;
        let base = std::env::temp_dir().join(format!("jjkeep{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let library = base.join("library");
        let cur = library.join("live-cur");
        let mut h = Arc::try_unwrap(build_hub(&cur.to_string_lossy(), "k", 120.0, 4).unwrap())
            .unwrap_or_else(|_| panic!("fresh hub has one owner"));
        h.keep_sessions = 1;
        let hub = Arc::new(h);
        let mk = |name: &str, days: u64| {
            let d = library.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let f = d.join("session.json");
            std::fs::write(&f, "{}").unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(86400 * days);
            let times = std::fs::FileTimes::new().set_modified(t);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&f)
                .unwrap()
                .set_times(times)
                .unwrap();
        };
        mk("fin-old", 10);
        mk("fin-mid", 5);
        mk("fin-new", 1);
        // a dir that is not a session must survive regardless of age
        std::fs::create_dir_all(library.join("notasession")).unwrap();
        prune_old_sessions(&hub);
        assert!(!library.join("fin-old").exists());
        assert!(!library.join("fin-mid").exists());
        assert!(library.join("fin-new").exists(), "newest finished kept");
        assert!(library.join("notasession").exists());
        assert!(cur.exists(), "live session never touched");
        // keep = 0 (default) never prunes
        let h2 = Arc::try_unwrap(build_hub(&cur.to_string_lossy(), "k", 120.0, 4).unwrap())
            .unwrap_or_else(|_| panic!("fresh hub has one owner"));
        mk("fin-older", 20);
        prune_old_sessions(&h2);
        assert!(
            library.join("fin-older").exists(),
            "retention off by default"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn san_host_extracts_hosts() {
        assert_eq!(san_host("127.0.0.1:9443").as_deref(), Some("127.0.0.1"));
        assert_eq!(san_host("[::1]:9443").as_deref(), Some("::1"));
        assert_eq!(
            san_host("https://jam.example/x").as_deref(),
            Some("jam.example")
        );
        assert_eq!(san_host("jam.example").as_deref(), Some("jam.example"));
        assert_eq!(san_host(""), None);
    }

    #[test]
    fn hint_prefers_explicit_announce() {
        let local = "0.0.0.0:9443".parse().unwrap();
        assert_eq!(
            resolve_hint(Some("wss://jam.example:443/"), local, None).0,
            "jam.example:443"
        );
        assert_eq!(
            resolve_hint(Some("jam.example"), local, None).0,
            "jam.example"
        );
    }

    #[test]
    fn hint_falls_back_for_wildcard_bind() {
        let local = "0.0.0.0:9443".parse().unwrap();
        let (h, note) = resolve_hint(None, local, Some("https://jam.example/join"));
        assert_eq!(h, "jam.example:9443");
        assert!(note.unwrap().contains("reverse"));
        let (h2, note2) = resolve_hint(None, local, None);
        assert_eq!(h2, "0.0.0.0:9443");
        assert!(note2.unwrap().contains("WARNING"));
    }

    #[test]
    fn concrete_bind_needs_no_announce() {
        let (h, note) = resolve_hint(None, "192.168.55.179:9443".parse().unwrap(), None);
        assert_eq!(h, "192.168.55.179:9443");
        assert!(note.is_none(), "LAN binds must stay silent");
    }
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use jamjar_live::{Opener, Seal, HDR, TAG, V};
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

    fn hexkey(h: &str) -> [u8; 32] {
        let mut k = [0u8; 32];
        for (i, c) in h.as_bytes().chunks(2).enumerate() {
            k[i] = u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap();
        }
        k
    }

    async fn join_live(addr: &str, name: &str) -> (Client, String) {
        let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let join = Msg::Join {
            room: "session".into(),
            token: "testtok".into(),
            name: name.into(),
            live: true,
        };
        ws.send(Message::text(serde_json::to_string(&join).unwrap()))
            .await
            .unwrap();
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Msg::Welcome { mode, live_key, .. }) = serde_json::from_str::<Msg>(&t)
                    {
                        assert_eq!(mode, "jam");
                        assert_eq!(live_key.len(), 64, "hub must deliver a live key");
                        return (ws, live_key);
                    }
                }
                Some(_) => continue,
                None => panic!("closed before welcome"),
            }
        }
    }

    async fn wait_roster(ws: &mut Client, n: usize) {
        for _ in 0..24 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Ok(Msg::LiveRoster { peers }) = serde_json::from_str::<Msg>(&t) {
                        if peers.len() == n {
                            return;
                        }
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => panic!("no roster {n}"),
            }
        }
        panic!("roster never reached {n} peers");
    }

    /// Rehearsal tape end-to-end: capability from Welcome, refusal on a
    /// wrong one, chunk upload over the member's own WS, placed PCM16 wav
    /// (holes stay silence), header finalized on close, session rotation.
    #[tokio::test]
    async fn live_tape_records_fold_captures() {
        let dir = std::env::temp_dir().join(format!(
            "jamjar-tape-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("room")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ds = dir.join("room").to_string_lossy().to_string();
        let hub = build_hub_tg(
            &ds,
            "testtok",
            120.0,
            4,
            96_000,
            None,
            None,
            String::new(),
            true,
            false,
            true,
            false,
        )
        .unwrap();
        tokio::spawn(async move { serve_ws(listener, hub, None).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let host = addr.to_string();

        // join fold: the welcome must carry the tape announcement
        let (mut ws, _) = connect_async(format!("ws://{host}")).await.unwrap();
        ws.send(Message::text(
            serde_json::to_string(&Msg::Join {
                room: "session".into(),
                token: "testtok".into(),
                name: "taper".into(),
                live: true,
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        let tape = loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Msg::Welcome {
                        live_tape: Some(tp),
                        ..
                    }) = serde_json::from_str::<Msg>(&t)
                    {
                        break tp;
                    }
                }
                Some(_) => continue,
                None => panic!("closed before tape welcome"),
            }
        };
        assert!(tape.session.starts_with("live-"));
        let sdir = dir.join(&tape.session);
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(sdir.join("session.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["mode"], "live");
        let started = manifest["started_millis"].as_u64().unwrap();

        // a forged capability is refused
        ws.send(Message::text(
            serde_json::to_string(&Msg::TapeOpen {
                session: tape.session.clone(),
                token: "00".repeat(16),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        let got_error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(Ok(Message::Text(t))) = ws.next().await {
                    if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                        if matches!(m, Msg::TapeError { .. }) {
                            return true;
                        }
                        if matches!(m, Msg::TapeReady { .. }) {
                            return false;
                        }
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(got_error, "forged tape capability must be refused");

        // the real one opens the lane
        ws.send(Message::text(
            serde_json::to_string(&Msg::TapeOpen {
                session: tape.session.clone(),
                token: tape.token.clone(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                if let Ok(m) = serde_json::from_str::<Msg>(&t) {
                    if matches!(m, Msg::TapeReady { .. }) {
                        break;
                    }
                }
            }
        }

        // three 20 ms frames at slots 0, 1 and 4: the hole must stay silence
        let mut enc =
            opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::LowDelay).unwrap();
        enc.set_vbr(false).unwrap();
        let mut ebuf = vec![0u8; 1275];
        let mut frames = Vec::new();
        for f in 0..3 {
            let mut tone = vec![0f32; 960];
            for (i, s) in tone.iter_mut().enumerate() {
                *s = 0.4
                    * ((i + f * 960) as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48000.0).sin();
            }
            let n = enc.encode_float(&tone, &mut ebuf).unwrap();
            frames.push(ebuf[..n].to_vec());
        }
        let recs = vec![
            tape::Rec {
                hub_ms: started,
                opus: frames[0].clone(),
            },
            tape::Rec {
                hub_ms: started + 20,
                opus: frames[1].clone(),
            },
            tape::Rec {
                hub_ms: started + 80,
                opus: frames[2].clone(),
            },
        ];
        ws.send(Message::binary(tape::write_chunk(&recs)))
            .await
            .unwrap();

        let wavp = sdir.join("taper").join("tape.wav");
        let wav = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(m) = std::fs::metadata(&wavp) {
                    if m.len() >= 44 + 5 * 1920 {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        wav.await.expect("tape.wav never filled to slot 4");

        // close: the header gets its real sizes
        ws.send(Message::text(
            serde_json::to_string(&Msg::TapeClosed {}).unwrap(),
        ))
        .await
        .unwrap();
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let b = std::fs::read(&wavp).unwrap_or_default();
                if b.len() == 44 + 5 * 1920 && b[40..44] == (5 * 1920u32).to_le_bytes() {
                    break b;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("tape header never finalized");
        assert_eq!(&bytes[..4], b"RIFF");
        let sample =
            |i: usize| i16::from_le_bytes([bytes[44 + i * 2], bytes[44 + i * 2 + 1]]) as f32;
        let loud = |slot: usize| (slot * 960..(slot + 1) * 960).any(|i| sample(i).abs() > 3000.0);
        assert!(loud(0), "slot 0 must carry the uploaded tone");
        assert!(loud(1), "slot 1 must carry the uploaded tone");
        assert!(loud(4), "slot 4 must carry the uploaded tone");
        let quiet = (2 * 960..4 * 960).all(|i| sample(i) == 0.0); // slots 2+3
        assert!(quiet, "skipped slots must stay exact silence");

        // leaving the room rotates the session: the next jam gets a new dir
        drop(ws);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (mut ws2, _) = connect_async(format!("ws://{host}")).await.unwrap();
        ws2.send(Message::text(
            serde_json::to_string(&Msg::Join {
                room: "session".into(),
                token: "testtok".into(),
                name: "taper2".into(),
                live: true,
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        loop {
            match ws2.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Msg::Welcome {
                        live_tape: Some(tp),
                        ..
                    }) = serde_json::from_str::<Msg>(&t)
                    {
                        assert_ne!(tp.session, tape.session, "room-empty must rotate the tape");
                        break;
                    }
                }
                Some(_) => continue,
                None => panic!("closed before second welcome"),
            }
        }
    }

    /// LIVE fold end-to-end: WS signalling + UDP relay with learned
    /// addresses + WS->UDP + UDP->WS, real AES-GCM envelopes both ways.
    /// Everything below the audio layer, no devices needed.
    #[tokio::test]
    async fn both_mode_picks_the_room_per_join() {
        let dir = std::env::temp_dir().join(format!(
            "jamjar-both-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ds = dir.to_string_lossy().to_string();
        tokio::spawn(async move {
            run_with_modes(listener, &ds, "testtok", 120.0, 4, false, true)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let host = addr.to_string();

        // live:true joins the fold: jam mode, delivered key, roster works
        let (mut wf, key_hex) = join_live(&host, "fella").await;
        assert_eq!(key_hex.len(), 64, "fold joiner must get the room key");
        wf.send(Message::text(
            serde_json::to_string(&Msg::LiveSalt { salt: [7u8; 4] }).unwrap(),
        ))
        .await
        .unwrap();
        wait_roster(&mut wf, 1).await;
        drop(wf);

        // live:false on the same hub: classic grid welcome, no key
        let (mut wg, _) = connect_async(format!("ws://{host}")).await.unwrap();
        let join = Msg::Join {
            room: "session".into(),
            token: "testtok".into(),
            name: "gridder".into(),
            live: false,
        };
        wg.send(Message::text(serde_json::to_string(&join).unwrap()))
            .await
            .unwrap();
        loop {
            match wg.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(Msg::Welcome { mode, live_key, .. }) = serde_json::from_str::<Msg>(&t)
                    {
                        assert_eq!(mode, "grid");
                        assert!(live_key.is_empty(), "grid joiner gets no fold key");
                        break;
                    }
                }
                Some(_) => continue,
                None => panic!("closed before welcome"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fold_udp_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "jamjar-fold-e2e-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ds = dir.to_string_lossy().to_string();
        tokio::spawn(async move {
            run_with_jam(listener, &ds, "testtok", 120.0, 4, true)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let host = addr.to_string();

        let (mut wa, key_hex) = join_live(&host, "ella").await;
        let (mut wb, key_hex_b) = join_live(&host, "john").await;
        assert_eq!(key_hex, key_hex_b, "one room, one key");
        let key = hexkey(&key_hex);

        let salt_a = [0xa5u8; 4];
        let salt_b = [0x5bu8; 4];
        wa.send(Message::text(
            serde_json::to_string(&Msg::LiveSalt { salt: salt_a }).unwrap(),
        ))
        .await
        .unwrap();
        wb.send(Message::text(
            serde_json::to_string(&Msg::LiveSalt { salt: salt_b }).unwrap(),
        ))
        .await
        .unwrap();
        wait_roster(&mut wa, 2).await;
        wait_roster(&mut wb, 2).await;

        // B rides UDP (the desktop/TUI path): hello binds the learned addr
        let udp_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        udp_b.connect(addr).await.unwrap();
        let mut seal_b = Seal::new(&key, salt_b);
        udp_b.send(&seal_b.seal(b"")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // A -> hub over UDP -> B over UDP (learned-address relay)
        let mut seal_a = Seal::new(&key, salt_a);
        let payload = b"fold me over udp".to_vec();
        let pkt = seal_a.seal(&payload);
        let udp_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        udp_a.connect(addr).await.unwrap();
        udp_a.send(&pkt).await.unwrap();
        let mut buf = vec![0u8; 2048];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), udp_b.recv(&mut buf))
            .await
            .expect("no UDP relay to B")
            .unwrap();
        assert!(n >= HDR + TAG && buf[0] == V);
        let mut opener = Opener::new(&key, salt_a);
        assert_eq!(opener.open(&buf[..n]).unwrap(), payload);

        // A -> hub over WS (browser carrier) -> B over UDP
        let payload2 = b"fold from ws to udp".to_vec();
        let pkt2 = seal_a.seal(&payload2);
        wa.send(Message::binary(pkt2)).await.unwrap();
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), udp_b.recv(&mut buf))
            .await
            .expect("no WS->UDP relay to B")
            .unwrap();
        assert_eq!(opener.open(&buf[..n]).unwrap(), payload2);

        // replay of the exact bytes B already accepted must not open twice
        assert!(opener.open(&buf[..n]).is_err(), "replay must not open");

        // B (UDP member) -> hub -> broadcast lands on A's WS, intact
        let payload3 = b"fold from udp to ws".to_vec();
        let pkt3 = seal_b.seal(&payload3);
        udp_b.send(&pkt3).await.unwrap();
        let mut seen = false;
        for _ in 0..8 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), wa.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => {
                    if b.len() >= HDR + TAG && b[1..5] == salt_b {
                        // B's UDP hello (empty payload) may ride along; only
                        // the real frame closes the loop
                        if let Ok(p) = Opener::new(&key, salt_b).open(&b) {
                            if p == payload3 {
                                seen = true;
                                break;
                            }
                        }
                    }
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
        assert!(seen, "UDP->WS broadcast missing");

        std::fs::remove_dir_all(&dir).ok();
    }

    async fn ws_msg(ws: &mut Client) -> Message {
        loop {
            match ws.next().await {
                Some(Ok(m @ (Message::Text(_) | Message::Binary(_)))) => return m,
                Some(_) => continue,
                None => panic!("socket closed"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn live_fold_ws_relay() {
        let dir = std::env::temp_dir().join(format!(
            "jamjar-live-{}-{}",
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
            run_with_jam(listener, &ds, "testtok", 120.0, 4, true)
                .await
                .unwrap();
        });

        let (mut a, wa) = ws_join(&addr, "ella", "testtok").await;
        let Msg::Welcome { mode, .. } = &wa else {
            panic!("no welcome: {wa:?}")
        };
        assert_eq!(mode, "jam", "jam hub must announce jam mode");
        let (mut b, _) = ws_join(&addr, "john", "testtok").await;

        a.send(Message::text(
            serde_json::to_string(&Msg::LiveSalt { salt: [1, 1, 1, 1] }).unwrap(),
        ))
        .await
        .unwrap();
        b.send(Message::text(
            serde_json::to_string(&Msg::LiveSalt { salt: [2, 2, 2, 2] }).unwrap(),
        ))
        .await
        .unwrap();

        // both sides eventually see the two-peer roster
        for ws in [&mut a, &mut b] {
            loop {
                if let Message::Text(t) = ws_msg(ws).await {
                    if let Ok(Msg::LiveRoster { peers }) = serde_json::from_str::<Msg>(&t) {
                        if peers.len() == 2 {
                            break;
                        }
                    }
                }
            }
        }

        // blind relay: a well-formed packet from ella reaches john byte-exact
        let mut pkt = vec![jamjar_live::V, 1, 1, 1, 1];
        pkt.extend_from_slice(&42u64.to_be_bytes());
        pkt.extend_from_slice(&[7u8; 32]);
        a.send(Message::binary(pkt.clone())).await.unwrap();
        let mut relayed = false;
        for _ in 0..8 {
            if let Message::Binary(v) = ws_msg(&mut b).await {
                if v[..] == pkt[..] {
                    relayed = true;
                    break;
                }
            }
        }
        assert!(relayed, "fold packet did not relay over WS");

        // leave: roster shrinks for the survivor
        drop(b);
        loop {
            if let Message::Text(t) = ws_msg(&mut a).await {
                if let Ok(Msg::LiveRoster { peers }) = serde_json::from_str::<Msg>(&t) {
                    assert_eq!(peers.len(), 1);
                    assert_eq!(peers[0].name, "ella");
                    break;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn ws_join(addr: &str, name: &str, token: &str) -> (Client, Msg) {
        let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let join = serde_json::to_string(&Msg::Join {
            room: "session".into(),
            token: token.to_string(),
            name: name.to_string(),
            live: false,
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
                while let Ok((s, peer)) = listener.accept().await {
                    let h = h.clone();
                    let ip = peer.ip().to_string();
                    let Some(cg) = h.guard.conn_open(&ip) else {
                        continue;
                    };
                    tokio::spawn(async move { handle_conn(s, h, ip, cg).await });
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
            live: false,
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

    fn tiny_wav() -> Vec<u8> {
        let mut v = Vec::new();
        let data: Vec<u8> = (0..100i16)
            .flat_map(|i| (i * 100i16).to_le_bytes())
            .collect();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // pcm
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&48000u32.to_le_bytes());
        v.extend_from_slice(&96000u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&data);
        v
    }

    #[tokio::test]
    async fn deck_lifecycle() {
        let dir = std::env::temp_dir().join(format!(
            "jjdeck-{}-{}",
            std::process::id(),
            std::fs::read_dir(std::env::temp_dir())
                .map(|d| d.count())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let hub = build_hub(&dir.to_string_lossy(), "k", 120.0, 4).unwrap();
        // slot range is checked before any parsing
        assert!(deck_load(&hub, DECK_SLOTS, &tiny_wav()).await.is_err());
        // an empty slot cannot be fired
        assert!(deck_trigger(&hub, 0).await.is_err());
        deck_load(&hub, 0, &tiny_wav()).await.unwrap();
        let st: Msg = serde_json::from_str(&deck_state_msg(&hub).await).unwrap();
        match st {
            Msg::DeckState { slots, playing } => {
                assert!(slots[0].as_deref().unwrap_or("").starts_with("slot 1"));
                assert_eq!(playing, 255);
            }
            _ => panic!("deck_state expected"),
        }
        // fire it: the lane takes the slot and announces itself
        deck_trigger(&hub, 0).await.unwrap();
        let st: Msg = serde_json::from_str(&deck_state_msg(&hub).await).unwrap();
        assert!(matches!(st, Msg::DeckState { playing: 0, .. }));
        deck_trigger(&hub, 255).await.unwrap(); // stop
        assert!(deck_clear(&hub, 0).await);
        assert!(!deck_clear(&hub, 99).await);
        // garbage in the slot is refused, loudly
        assert!(deck_load(&hub, 1, b"not a wav").await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn chat_relay_rewrites_name_and_throttles() {
        let (addr, dir) = hub().await;
        async fn join_grid(addr: String, name: &str) -> Client {
            let (mut ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            let j = Msg::Join {
                room: "session".into(),
                token: "testtok".into(),
                name: name.into(),
                live: false,
            };
            ws.send(Message::text(serde_json::to_string(&j).unwrap()))
                .await
                .unwrap();
            loop {
                match ws.next().await {
                    Some(Ok(Message::Text(t)))
                        if serde_json::from_str::<Msg>(&t)
                            .map(|m| matches!(m, Msg::Welcome { .. }))
                            .unwrap_or(false) =>
                    {
                        break ws;
                    }
                    Some(_) => continue,
                    None => panic!("closed before welcome"),
                }
            }
        }
        let mut a = join_grid(addr.clone(), "caller").await;
        let mut b = join_grid(addr.clone(), "listnr").await;
        // pre-join Pong already proved the handshake loop; now chat:
        a.send(Message::text(
            serde_json::to_string(&Msg::Chat {
                from: "impersonator".into(), // must be ignored and rewritten
                text: "he\u{7}llo\r\n".into(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        let mut got = None;
        for _ in 0..8 {
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(std::time::Duration::from_secs(5), b.next()).await
            {
                if let Ok(Msg::Chat { from, text }) = serde_json::from_str::<Msg>(&t) {
                    got = Some((from, text));
                    break;
                }
            }
        }
        let (from, text) = got.expect("chat must arrive");
        assert_eq!(from, "caller", "hub rewrites the name to the auth one");
        assert_eq!(text, "hello", "control junk stripped and trimmed");
        // same-instant second line: rate-limited away
        a.send(Message::text(
            serde_json::to_string(&Msg::Chat {
                from: String::new(),
                text: "spam".into(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(120), b.next())
                .await
                .is_err(),
            "second line inside the throttle window must not relay"
        );
        // after the window the next line flows again
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        a.send(Message::text(
            serde_json::to_string(&Msg::Chat {
                from: String::new(),
                text: "later".into(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
        let mut got2 = false;
        for _ in 0..8 {
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(std::time::Duration::from_secs(5), b.next()).await
            {
                if let Ok(Msg::Chat { text, .. }) = serde_json::from_str::<Msg>(&t) {
                    assert_eq!(text, "later");
                    got2 = true;
                    break;
                }
            }
        }
        assert!(got2, "chat must resume after the throttle window");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
