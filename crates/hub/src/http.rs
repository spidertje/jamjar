//! Hub web UI (P3): a tiny HTTP(S) server on a second port.
//!
//!   GET /               single-page session browser (no build step)
//!   GET /api/state      JSON: live room + recorded sessions on disk
//!   GET /bundle/NAME    zip bundle, packaged on demand when missing/stale
//!   GET /preview/NAME   mixdown.wav preview (404 until packaged)
//!
//! GET-only, path names validated through the same slug policy as players,
//! traversal impossible. If the hub runs with --cert/--key the UI is served
//! over HTTPS with the same certificate.

use crate::{now_millis, Hub};
use jamjar_engine::names::valid_name;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serve until process end. `tls` wraps the HTTP listener with the same
/// acceptor the websocket uses, so the UI is https when wss is on.
pub async fn serve_http(
    listener: TcpListener,
    hub: Arc<Hub>,
    tls: Option<tokio_rustls::TlsAcceptor>,
    ws_hint: String,
) -> io::Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let hub = hub.clone();
        let tls = tls.clone();
        let hint = ws_hint.clone();
        let ip = peer.ip().to_string();
        // cap concurrency per IP (64 is generous for NAT houses and
        // reverse proxies; blocked IPs still get a proper 429 below)
        let Some(cg) = hub.guard.conn_open(&ip) else {
            continue;
        };
        tokio::spawn(async move {
            let front = match tls {
                Some(a) => {
                    match tokio::time::timeout(std::time::Duration::from_secs(10), a.accept(stream))
                        .await
                    {
                        Ok(Ok(s)) => HttpFront::Tls(Box::new(s)),
                        _ => return,
                    }
                }
                None => HttpFront::Plain(stream),
            };
            handle(front, hub, hint, ip, cg).await;
        });
    }
}

enum HttpFront {
    Plain(tokio::net::TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<tokio::net::TcpStream>>),
}
impl AsyncRead for HttpFront {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            HttpFront::Plain(s) => Pin::new(s).poll_read(cx, buf),
            HttpFront::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for HttpFront {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            HttpFront::Plain(s) => Pin::new(s).poll_write(cx, buf),
            HttpFront::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            HttpFront::Plain(s) => Pin::new(s).poll_flush(cx),
            HttpFront::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            HttpFront::Plain(s) => Pin::new(s).poll_shutdown(cx),
            HttpFront::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

async fn handle<S>(
    mut stream: S,
    hub: Arc<Hub>,
    ws_hint: String,
    ip: String,
    _cg: crate::guard::ConnGuard,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // read the request head only; a GET line + headers fits easily in 4 KiB
    let mut buf = vec![0u8; 4096];
    let mut filled = 0;
    let head = loop {
        let n = match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read(&mut buf[filled..]),
        )
        .await
        {
            Ok(Ok(0)) | Err(_) => return,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return,
        };
        filled += n;
        if let Some(p) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
            break String::from_utf8_lossy(&buf[..p]).to_string();
        }
        if filled >= buf.len() {
            return; // oversized request head: drop
        }
    };
    let mut lines = head.lines();
    let Some(reqline) = lines.next() else { return };
    let mut parts = reqline.split(' ');
    let (method, path) = match (parts.next(), parts.next()) {
        (Some(m), Some(p)) => (m.to_string(), p.to_string()),
        _ => return,
    };
    // POST bodies: admin API is tiny JSON; the backing-lane upload is raw
    // bytes (WAV) and gets its own, much larger, size cap
    let req_body: Vec<u8> = if method == "POST" {
        let clen = head
            .lines()
            .find_map(|l| {
                let l = l.to_ascii_lowercase();
                l.strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        let cap = if path.starts_with("/api/backing/upload") || path.starts_with("/api/deck/upload")
        {
            64 * 1024 * 1024
        } else {
            8192
        };
        if clen == 0 || clen > cap {
            return respond(&mut stream, 400, "text/plain", b"bad body").await;
        }
        // bytes already buffered past the header end
        let hdr_end = buf[..filled]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap()
            + 4;
        let mut body = buf[hdr_end..filled].to_vec();
        while body.len() < clen {
            let mut tmp = [0u8; 65536];
            let n = match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stream.read(&mut tmp),
            )
            .await
            {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => n,
                Ok(Err(_)) => break,
            };
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(clen);
        body
    } else {
        Vec::new()
    };
    let (status, ctype, body) = route(&hub, &method, &path, &req_body, &ws_hint, &ip).await;
    respond(&mut stream, status, ctype, &body).await;
}

async fn respond<S>(stream: &mut S, status: u16, ctype: &str, body: &[u8])
where
    S: AsyncWrite + Unpin,
{
    {
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            _ => "Unknown",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\ncontent-type: {ctype}\r\n\
             content-length: {}\r\ncache-control: no-store\r\n\
             connection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(body).await;
        let _ = stream.flush().await;
    }
}

/// Pure router: (status, content-type, body). Split out so tests never
/// need a socket.
pub async fn route(
    hub: &Hub,
    method: &str,
    path: &str,
    body: &[u8],
    ws_hint: &str,
    ip: &str,
) -> (u16, &'static str, Vec<u8>) {
    let (path, query) = match path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path, ""),
    };
    // privacy gate (audit M7/M8): on a private hub the recordings, the tape
    // pages and the session index ride the session key as ?t= - the same
    // stateless capability the invite links and the backing upload already
    // use. The live room (join, presence, ws) is untouched: players carry
    // the key in their join message anyway.
    let authed = !hub.private || {
        let t = url_param(query, "t");
        crate::ct_eq(&t, &hub.room.lock().await.token)
    };
    if method == "POST" {
        // per-listener mixer memory is the one keyless POST: a jam player
        // has no host key but should keep their mix across devices. Size
        // capped (8 KB), name slug-validated, file overwritten per name.
        if path == "/api/mix" {
            return save_mix(hub, body).await;
        }
        // take notes are public like the tape itself: knowing the session
        // name is the capability (same threat model as /bundle/)
        if let Some(rest) = path.strip_prefix("/api/session/") {
            return match rest.strip_suffix("/notes") {
                Some(name) => tape_notes(hub, name, body),
                None => (
                    405,
                    "application/json",
                    b"{\"error\":\"only /notes exists here\"}".to_vec(),
                ),
            };
        }
        // raw WAV body leaves no room for a JSON key: it rides the query
        if path == "/api/backing/upload" {
            let key = url_param(query, "key");
            if !crate::ct_eq(&key, &hub.room.lock().await.token) {
                hub.guard.fail(ip);
                return (
                    401,
                    "application/json",
                    b"{\"error\":\"host key required\"}".to_vec(),
                );
            }
            hub.guard.ok(ip);
            return match crate::backing_upload(hub, body).await {
                Ok(v) => (200, "application/json", v.to_string().into_bytes()),
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::json!({ "error": e }).to_string().into_bytes(),
                ),
            };
        }
        // the tape deck is the same story: raw WAV body, key + slot ride the
        // query; slots 1..6 match the hotkeys in the jam clients
        if path == "/api/deck/upload" {
            let key = url_param(query, "key");
            if !crate::ct_eq(&key, &hub.room.lock().await.token) {
                hub.guard.fail(ip);
                return (
                    401,
                    "application/json",
                    b"{\"error\":\"host key required\"}".to_vec(),
                );
            }
            hub.guard.ok(ip);
            let slot = url_param(query, "slot")
                .parse::<usize>()
                .unwrap_or(usize::MAX);
            return match crate::deck_load(hub, slot, body).await {
                Ok(v) => (200, "application/json", v.to_string().into_bytes()),
                Err(e) => (
                    400,
                    "application/json",
                    serde_json::json!({ "error": e }).to_string().into_bytes(),
                ),
            };
        }
        return admin(hub, path, body, ws_hint, ip).await;
    }
    if method != "GET" {
        return (405, "text/plain", b"GET/POST only".to_vec());
    }
    match path {
        "/" | "/index.html" => (
            200,
            "text/html; charset=utf-8",
            if authed {
                PAGE.as_bytes()
            } else {
                LOCKPAGE.as_bytes()
            }
            .to_vec(),
        ),
        "/qr.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_str!("../assets/qrcode.js").as_bytes().to_vec(),
        ),
        "/api/state" => (
            200,
            "application/json",
            state_json(hub, ws_hint, authed).await,
        ),
        "/api/mix" => load_mix(hub, query),
        p if p.starts_with("/api/session/") => {
            if authed {
                tape_api(hub, &p["/api/session/".len()..])
            } else {
                (
                    401,
                    "application/json",
                    b"{\"error\":\"session key required (?t=)\"}".to_vec(),
                )
            }
        }
        "/join" => join_page(query),
        "/jam" => {
            let mut page = JAMPAGE.as_bytes().to_vec();
            if hub.live_tape {
                // equal-length swap: a tape hub never says "nothing is
                // recorded" - consent starts with the card
                let mut i = 0;
                while i + 19 <= page.len() {
                    if &page[i..i + 19] == b"nothing is recorded" {
                        page[i..i + 19].copy_from_slice(b"a tape will be kept");
                        i += 19;
                    } else {
                        i += 1;
                    }
                }
            }
            (200, "text/html; charset=utf-8", page)
        }
        "/jam.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_str!("../assets/jam.js").as_bytes().to_vec(),
        ),
        // PWA: installable on phones (the jam lives on a phone in the
        // room more often than on a laptop) and usable offline-shell
        "/manifest.webmanifest" => (
            200,
            "application/manifest+json",
            include_str!("../assets/manifest.webmanifest")
                .as_bytes()
                .to_vec(),
        ),
        "/sw.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_str!("../assets/sw.js").as_bytes().to_vec(),
        ),
        "/icon.svg" => (
            200,
            "image/svg+xml",
            include_str!("../assets/icon.svg").as_bytes().to_vec(),
        ),
        "/jamjam.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_str!("../assets/jamjam.js").as_bytes().to_vec(),
        ),
        "/jamjam_bg.wasm" => (
            200,
            "application/wasm",
            include_bytes!("../assets/jamjam_bg.wasm").to_vec(),
        ),
        p if p.starts_with("/bundle/") => {
            if authed {
                bundle(hub, &p["/bundle/".len()..]).await
            } else {
                (
                    401,
                    "application/json",
                    b"{\"error\":\"session key required: open from the dashboard or append ?t=<key>\"}".to_vec(),
                )
            }
        }
        p if p.starts_with("/tape/") => (
            200,
            "text/html; charset=utf-8",
            if authed {
                TAPEPAGE.as_bytes()
            } else {
                LOCKPAGE.as_bytes()
            }
            .to_vec(),
        ),
        "/tape.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_str!("../assets/tape.js").as_bytes().to_vec(),
        ),
        p if p.starts_with("/preview/") => {
            if !authed {
                return (
                    401,
                    "application/json",
                    b"{\"error\":\"session key required (?t=)\"}".to_vec(),
                );
            }
            let name = &p["/preview/".len()..];
            match session_file(hub, name) {
                Some(dir) => {
                    let wav = dir.join("mixdown.wav");
                    match std::fs::read(wav) {
                        Ok(b) => (200, "audio/wav", b),
                        Err(_) => (404, "text/plain", b"not packaged yet".to_vec()),
                    }
                }
                None => (400, "text/plain", b"invalid session name".to_vec()),
            }
        }
        _ => (404, "text/plain", b"no such path".to_vec()),
    }
}

/// The hub records into <root>/<current>. Sessions on disk are the children
/// of <root>; the current session is addressed by its own directory name.
/// Tape sessions additionally may sit INSIDE the hub dir (Docker layout per
/// tape_root, and layouts written before the sibling fix) — scan there too,
/// keyed on a real session.json so plain player dirs never pose as sessions.
fn session_file(hub: &Hub, name: &str) -> Option<std::path::PathBuf> {
    if !valid_name(name) {
        return None;
    }
    let cur = std::path::Path::new(&hub.dir);
    if name == cur.file_name()?.to_string_lossy() {
        return Some(cur.to_path_buf());
    }
    for root in [cur.parent(), Some(cur)] {
        let p = root?.join(name);
        // must be a direct child directory that actually holds a session
        if p.is_dir() && p.join("session.json").exists() {
            return Some(p);
        }
    }
    None
}

/// Every directory that may hold a session: the parent library plus the
/// hub dir itself (tape sessions in the Docker/legacy layouts).
pub(crate) fn session_roots(hub: &Hub) -> Vec<std::path::PathBuf> {
    let cur = std::path::Path::new(&hub.dir);
    // same rule as tape_root: a parent that IS the filesystem root is not a
    // library - scanning / on every dashboard refresh (and finding nothing)
    // is waste at best
    let mut v: Vec<std::path::PathBuf> = match cur.parent() {
        Some(pp) if !pp.as_os_str().is_empty() && pp.parent().is_some() => vec![pp.to_path_buf()],
        _ => Vec::new(),
    };
    if !v.iter().any(|r| r == cur) {
        v.push(cur.to_path_buf());
    }
    v
}

async fn state_json(hub: &Hub, ws_hint: &str, authed: bool) -> Vec<u8> {
    let show_sessions = authed || !hub.private;
    let cur = std::path::Path::new(&hub.dir);
    let cur_name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut sessions = Vec::new();
    // recorded sessions = child dirs of the library roots that hold
    // manifests (parent library + hub dir, see session_roots); the
    // currently recording session shows as `live`, not duplicated here
    for root in session_roots(hub) {
        if let Ok(rd) = std::fs::read_dir(root) {
            for e in rd.flatten() {
                let p = e.path();
                if !p.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if name == cur_name {
                    continue;
                }
                if let Some(info) = session_info(&p, &name, false) {
                    sessions.push(info);
                }
            }
        }
    }
    // current session (live): read its own manifest. Presence is the
    // UNION of the grid room and the live-fold room: fold members ride
    // their own map, so a jam-only room had no card at all and members
    // left no trace on the dashboard.
    let mut live_players = hub.room.lock().await.players.clone();
    let fold_players: Vec<String> = {
        let mut f: Vec<String> = hub.live.lock().await.keys().cloned().collect();
        f.sort();
        f
    };
    for n in fold_players.iter() {
        if !live_players.contains(n) {
            live_players.push(n.clone());
        }
    }
    let mut live = session_info(cur, &cur_name, true);
    // a jam-only room records nothing, so there is no manifest to read;
    // synthesize a presence card while the fold room holds members.
    if live.is_none() && !fold_players.is_empty() {
        live = Some(serde_json::json!({
            "name": cur_name,
            "live": true,
            "fold": true,
            "players": fold_players,
        }));
    }
    if let Some(l) = live.as_mut() {
        // live players list wins over the last-written manifest
        if let Some(obj) = l.as_object_mut() {
            obj.insert("players".into(), serde_json::json!(live_players));
            let r = hub.room.lock().await;
            // the whole room is live-fold: nothing is being recorded, the
            // card is presence only (a manifest may exist from earlier grid
            // sessions in this same dir, so ask the room, not the disk)
            obj.insert(
                "fold".into(),
                serde_json::json!(
                    !fold_players.is_empty() && r.players.iter().all(|p| fold_players.contains(p))
                ),
            );
            let mut net: Vec<&jamjar_engine::proto::PlayerNet> = r
                .stats
                .values()
                .filter(|pn| live_players.contains(&pn.name))
                .collect();
            net.sort_by(|a, b| a.name.cmp(&b.name));
            obj.insert("net".into(), serde_json::json!(net));
            obj.insert("bitrate".into(), serde_json::json!(r.bitrate));
            let b = hub.backing.lock().await;
            obj.insert(
                "backing".into(),
                serde_json::json!({
                    "loaded": !b.samples.is_empty(),
                    "playing": b.stream.as_ref().is_some_and(|h| !h.is_finished()),
                    "seconds": (b.samples.len() as f64 / 48_000.0 * 10.0).round() / 10.0,
                }),
            );
            obj.insert(
                "deck".into(),
                serde_json::json!({
                    "slots": hub
                        .deck
                        .lock()
                        .await
                        .iter()
                        .map(|s| s.as_ref().map(|d| {
                            serde_json::json!({
                                "label": d.label,
                                "seconds": (d.samples.len() as f64 / 48_000.0 * 10.0).round() / 10.0,
                            })
                        }))
                        .collect::<Vec<_>>(),
                    "playing": hub
                        .deck_playing
                        .load(std::sync::atomic::Ordering::Relaxed),
                }),
            );
            // chat lines reach the host dashboard read-only; players ride
            // the live wire instead, and nothing of this hits the disk
            if authed {
                obj.insert(
                    "chat".into(),
                    serde_json::Value::Array(
                        hub.chat
                            .lock()
                            .await
                            .iter()
                            .map(|(t, f, x)| serde_json::json!({"t": t, "from": f, "text": x}))
                            .collect(),
                    ),
                );
            }
        }
    }
    let grid = {
        let r = hub.room.lock().await;
        serde_json::json!({"bpm": r.grid.bpm, "bpi": r.grid.bpi,
                           "t0_millis": r.t0_millis})
    };
    serde_json::json!({
        "now_millis": now_millis(),
        "live": live,
        "mode": if hub.jam { "jam" } else if hub.both { "both" } else { "grid" },
        "live_tape": hub.live_tape,
        "private": hub.private,
        "auth": authed,
        "grid": grid,
        // locked visitors get the live room only: the session index is the
        // library's table of contents (audit M8)
        "sessions": if show_sessions { sessions } else { Vec::<serde_json::Value>::new() },
        "ws_addr": ws_hint,
    })
    .to_string()
    .into_bytes()
}

/// Gather manifest + stem stats for one session dir; None if not a session.
fn session_info(dir: &std::path::Path, name: &str, live: bool) -> Option<serde_json::Value> {
    let manifest: serde_json::Value = std::fs::read_to_string(dir.join("session.json"))
        .ok()?
        .parse()
        .ok()?;
    // players with at least one interval file on disk (a live tape
    // session instead holds one tape.wav per member)
    let is_tape = manifest.get("mode").and_then(|m| m.as_str()) == Some("live");
    let mut players: Vec<String> = Vec::new();
    let mut intervals = 0u64;
    let mut bytes = 0u64;
    let mut seconds = 0f64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            if is_tape {
                let wav = p.join("tape.wav");
                if wav.exists() {
                    players.push(e.file_name().to_string_lossy().to_string());
                    if let Ok(m) = wav.metadata() {
                        bytes += m.len();
                        seconds = seconds.max((m.len().saturating_sub(44) / 2) as f64 / 48000.0);
                    }
                }
                continue;
            }
            let mut own = 0;
            if let Ok(id) = std::fs::read_dir(&p) {
                for ie in id.flatten() {
                    let n = ie.file_name().to_string_lossy().to_string();
                    if n.starts_with("interval_") && n.ends_with(".wav") {
                        own += 1;
                        if let Ok(m) = ie.metadata() {
                            bytes += m.len();
                        }
                    }
                }
            }
            if own > 0 {
                players.push(e.file_name().to_string_lossy().to_string());
                intervals = intervals.max(own);
            }
        }
    }
    players.sort();
    if players.is_empty() && !live {
        return None;
    }
    let parent = dir.parent()?;
    let packaged = parent.join(format!("{name}.zip")).exists();
    Some(serde_json::json!({
        "name": name,
        "bpm": manifest.get("bpm"),
        "bpi": manifest.get("bpi"),
        "t0_millis": manifest.get("t0_millis"),
        "players": players,
        "intervals": intervals,
        "bytes": bytes,
        "packaged": packaged,
        "live": live,
        "tape_mode": is_tape,
        "seconds": seconds,
    }))
}

async fn bundle(hub: &Hub, name: &str) -> (u16, &'static str, Vec<u8>) {
    let Some(dir) = session_file(hub, name) else {
        return (400, "text/plain", b"invalid session name".to_vec());
    };
    // the zip lives ALONGSIDE the session dir - which is the library root
    // for whichever layout discovered it. Deriving it from hub.dir instead
    // pointed at / in the Docker layout (uid 10001 cannot write there) and
    // made /bundle 500 on a live tape that was otherwise perfectly fine.
    let out = dir.parent().map(|p| p.to_path_buf()).unwrap_or(dir.clone());
    let zip_path = out.join(format!("{name}.zip"));
    // a live tape grows until the room empties; its zip is cheap, rebuild
    let is_tape = std::fs::read_to_string(dir.join("session.json"))
        .ok()
        .and_then(|s| s.parse::<serde_json::Value>().ok())
        .map(|m| m.get("mode").and_then(|v| v.as_str()) == Some("live"))
        .unwrap_or(false);
    // reuse the zip if it is newer than the newest interval file
    let fresh = if is_tape {
        None
    } else {
        zip_path.metadata().ok().map(|zm| {
            let newest = newest_interval(&dir);
            zm.modified()
                .map(|zt| newest.map(|nt| zt >= nt).unwrap_or(true))
                .unwrap_or(false)
        })
    };
    if !matches!(fresh, Some(true)) {
        // packaging is CPU-bound but sub-second for typical jams; the UI
        // is host-facing, so a blocking rebuild on request is acceptable.
        let sess = dir.clone();
        let done = tokio::task::spawn_blocking(move || {
            if is_tape {
                jamjar_hub::package::package_live(&sess, std::path::Path::new(&out))
            } else {
                jamjar_hub::package::package(
                    &sess,
                    std::path::Path::new(&out),
                    &jamjar_hub::package::BundleOpts::default(),
                )
            }
        })
        .await;
        if done.map(|r| r.is_err()).unwrap_or(true) {
            return (500, "text/plain", b"packaging failed".to_vec());
        }
    }
    match std::fs::read(&zip_path) {
        Ok(b) => (200, "application/zip", b),
        Err(_) => (404, "text/plain", b"bundle missing".to_vec()),
    }
}

/// The tape: review-page data for one session. Presence per take comes
/// from the stem files themselves (runs of interval indices), so there is
/// no second book of record to drift.
fn tape_api(hub: &Hub, tail: &str) -> (u16, &'static str, Vec<u8>) {
    let parts: Vec<&str> = tail.split('/').collect();
    match parts.as_slice() {
        [name] => tape_json(hub, name),
        [name, "wav", player, "tape"] => tape_file(hub, name, player, "tape.wav"),
        [name, "wav", player, take] => tape_wav(hub, name, player, take),
        _ => (
            404,
            "application/json",
            b"{\"error\":\"no such tape path\"}".to_vec(),
        ),
    }
}

fn tape_json(hub: &Hub, name: &str) -> (u16, &'static str, Vec<u8>) {
    let notfound = |why: &str| {
        (
            404,
            "application/json",
            serde_json::json!({ "error": why }).to_string().into_bytes(),
        )
    };
    let Some(dir) = session_file(hub, name) else {
        return notfound("no such session");
    };
    let Ok(raw) = std::fs::read_to_string(dir.join("session.json")) else {
        return notfound("no manifest");
    };
    let m: serde_json::Value = raw.parse().unwrap_or(serde_json::Value::Null);
    if m.get("mode").and_then(|s| s.as_str()) == Some("live") {
        return tape_json_live(name, &dir, &m);
    }
    let mut players: Vec<serde_json::Value> = Vec::new();
    let mut intervals = 0u64;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let mut takes: Vec<u64> = Vec::new();
            let mut pb = 0u64;
            if let Ok(id) = std::fs::read_dir(&p) {
                for ie in id.flatten() {
                    let n = ie.file_name().to_string_lossy().to_string();
                    if let Some(core) = n
                        .strip_prefix("interval_")
                        .and_then(|s| s.strip_suffix(".wav"))
                    {
                        if let Ok(t) = core.parse::<u64>() {
                            takes.push(t);
                            intervals = intervals.max(t + 1);
                            if let Ok(md) = ie.metadata() {
                                pb += md.len();
                            }
                        }
                    }
                }
            }
            if takes.is_empty() {
                continue;
            }
            takes.sort_unstable();
            takes.dedup();
            // presence as compact runs [[start,len],…] of interval indices
            let mut runs: Vec<[u64; 2]> = Vec::new();
            for t in takes {
                match runs.last_mut() {
                    Some(r) if r[0] + r[1] == t => r[1] += 1,
                    _ => runs.push([t, 1]),
                }
            }
            bytes += pb;
            players.push(serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "count": runs.iter().map(|r| r[1]).sum::<u64>(),
                "runs": runs,
            }));
        }
    }
    players.sort_by_key(|p| p["name"].as_str().unwrap_or("").to_string());
    let notes: serde_json::Value = std::fs::read_to_string(dir.join("notes.json"))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| serde_json::json!([]));
    let live = std::path::Path::new(&hub.dir)
        .file_name()
        .map(|d| d == name)
        .unwrap_or(false);
    let packaged = dir
        .parent()
        .map(|p| p.join(format!("{name}.zip")).exists())
        .unwrap_or(false);
    let interval_seconds = match (
        m.get("frames_per_interval").and_then(|f| f.as_f64()),
        m.get("sample_rate").and_then(|s| s.as_f64()),
    ) {
        (Some(f), Some(sr)) if sr > 0.0 => f / sr,
        _ => 2.4,
    };
    (
        200,
        "application/json",
        serde_json::json!({
            "name": name, "live": live, "packaged": packaged,
            "bpm": m.get("bpm"), "bpi": m.get("bpi"), "sample_rate": m.get("sample_rate"),
            "interval_seconds": interval_seconds, "t0_millis": m.get("t0_millis"),
            "intervals": intervals, "bytes": bytes,
            "players": players, "notes": notes,
        })
        .to_string()
        .into_bytes(),
    )
}

/// one named file from a member dir (live tape sessions).
fn tape_file(hub: &Hub, name: &str, player: &str, file: &str) -> (u16, &'static str, Vec<u8>) {
    if !valid_name(player) {
        return (400, "text/plain", b"bad player".to_vec());
    }
    let Some(dir) = session_file(hub, name) else {
        return (404, "text/plain", b"no such session".to_vec());
    };
    match std::fs::read(dir.join(player).join(file)) {
        Ok(b) => (200, "audio/wav", b),
        Err(_) => (404, "text/plain", b"no such tape".to_vec()),
    }
}

/// tape data for a live rehearsal session: one continuous take per member,
/// seconds straight from the wav sizes - no grid, no intervals.
fn tape_json_live(
    name: &str,
    dir: &std::path::Path,
    m: &serde_json::Value,
) -> (u16, &'static str, Vec<u8>) {
    let mut players: Vec<serde_json::Value> = Vec::new();
    let mut bytes = 0u64;
    let mut seconds = 0f64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let wav = e.path().join("tape.wav");
            let Ok(md) = wav.metadata() else { continue };
            if !e.path().is_dir() || md.len() < 44 {
                continue;
            }
            let sec = (md.len() - 44) as f64 / 2.0 / 48000.0;
            bytes += md.len();
            seconds = seconds.max(sec);
            players.push(serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "seconds": sec,
                "bytes": md.len(),
            }));
        }
    }
    players.sort_by_key(|p| p["name"].as_str().unwrap_or("").to_string());
    let packaged = dir
        .parent()
        .map(|p| p.join(format!("{name}.zip")).exists())
        .unwrap_or(false);
    (
        200,
        "application/json",
        serde_json::json!({
            "name": name, "mode": "live", "live": false, "packaged": packaged,
            "sample_rate": m.get("sample_rate"),
            "started_millis": m.get("started_millis"),
            "seconds": seconds, "bytes": bytes,
            "players": players,
        })
        .to_string()
        .into_bytes(),
    )
}

fn tape_wav(hub: &Hub, name: &str, player: &str, take: &str) -> (u16, &'static str, Vec<u8>) {
    if !valid_name(player)
        || take.is_empty()
        || take.len() > 9
        || !take.bytes().all(|b| b.is_ascii_digit())
    {
        return (400, "text/plain", b"bad player or take".to_vec());
    }
    let Some(dir) = session_file(hub, name) else {
        return (404, "text/plain", b"no such session".to_vec());
    };
    let n: u64 = take.parse().unwrap_or(u64::MAX);
    match std::fs::read(dir.join(player).join(format!("interval_{n:09}.wav"))) {
        Ok(b) => (200, "audio/wav", b),
        Err(_) => (404, "text/plain", b"no such take".to_vec()),
    }
}

/// Pin a note to a take. Notes live in notes.json next to the stems, and
/// package() ships the file inside the bundle so they travel with the
/// recording itself. No host key: the tape is as public as /bundle/.
fn tape_notes(hub: &Hub, name: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let err = |why: &str, code: u16| {
        (
            code,
            "application/json",
            serde_json::json!({ "error": why }).to_string().into_bytes(),
        )
    };
    let Some(dir) = session_file(hub, name) else {
        return err("no such session", 404);
    };
    let Ok(j) = serde_json::from_slice::<serde_json::Value>(body) else {
        return err("bad json", 400);
    };
    let by = j.get("by").and_then(|s| s.as_str()).unwrap_or("guest");
    let by = if valid_name(by) { by } else { "guest" };
    let Some(tk) = j.get("take").and_then(|t| t.as_u64()) else {
        return err("take (number) required", 400);
    };
    if tk > 999_999 {
        return err("take number out of range", 400);
    }
    let text = j.get("text").and_then(|s| s.as_str()).unwrap_or("").trim();
    if text.is_empty() || text.chars().count() > 280 {
        return err("text of 1..280 chars required", 400);
    }
    let path = dir.join("notes.json");
    let mut notes: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if notes.len() >= 1000 {
        return err("note limit for this session reached", 400);
    }
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    notes.push(serde_json::json!({ "by": by, "take": tk, "text": text, "at": at }));
    if std::fs::write(&path, serde_json::to_string_pretty(&notes).unwrap()).is_err() {
        return err("could not write notes", 500);
    }
    (
        200,
        "application/json",
        serde_json::json!({ "ok": true, "count": notes.len() })
            .to_string()
            .into_bytes(),
    )
}

fn newest_interval(dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut newest = None;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            if let Ok(id) = std::fs::read_dir(&p) {
                for ie in id.flatten() {
                    if let Ok(m) = ie.metadata() {
                        if let Ok(t) = m.modified() {
                            newest =
                                Some(newest.map(|n: std::time::SystemTime| n.max(t)).unwrap_or(t));
                        }
                    }
                }
            }
        }
    }
    newest
}

/// Percent-decode (minimal: %XX and +), for join-link query params.
fn pct_decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn qparam(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| pct_decode(v))
    })
}

fn esc_html(v: &str) -> String {
    // same charset as the JS esc() helpers (audit L7), incl. backtick
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('`', "&#96;")
}

/// Join landing page: what a bandmate sees when they click an invite link.
/// Shows copy-ready commands for REAPER (macOS controller) and the
/// standalone client. The invite code rides in the link (single-use).
fn join_page(query: &str) -> (u16, &'static str, Vec<u8>) {
    let addr = qparam(query, "u").unwrap_or_default();
    let code = qparam(query, "t").unwrap_or_default();
    let name = qparam(query, "n").unwrap_or_default();
    let addr_ok = addr.len() <= 200
        && !addr.contains('/')
        && addr
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:_[]".contains(c));
    let code_ok =
        (10..=64).contains(&code.len()) && code.chars().all(|c| c.is_ascii_alphanumeric());
    if !addr_ok || !code_ok {
        return (400, "text/html", b"<h1>broken invite link</h1>".to_vec());
    }
    let name = if valid_name(&name) {
        name
    } else {
        String::new()
    };
    let html = JOINPAGE
        .replace("{{ADDR}}", &esc_html(&addr))
        .replace("{{NAME_RAW}}", &esc_html(&name))
        .replace(
            "{{NAME_OR}}",
            &esc_html(if name.is_empty() { "me" } else { &name }),
        )
        .replace(
            "{{NAME}}",
            &if name.is_empty() {
                String::new()
            } else {
                format!(" as <b>{}</b>", esc_html(&name))
            },
        )
        .replace("{{CODE}}", &esc_html(&code));
    (200, "text/html; charset=utf-8", html.into_bytes())
}

/// Admin POST endpoints. All gated on the host key (= session key):
/// visitors may browse, only the host may invite, revoke or kick.
async fn admin(
    hub: &Hub,
    path: &str,
    body: &[u8],
    ws_hint: &str,
    ip: &str,
) -> (u16, &'static str, Vec<u8>) {
    if let Some(secs) = hub.guard.blocked(ip) {
        return (
            429,
            "application/json",
            format!("{{\"error\":\"too many failed attempts; retry in {secs}s\"}}").into_bytes(),
        );
    }
    let body_text = String::from_utf8_lossy(body);
    let j: serde_json::Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(_) => {
            return (
                400,
                "application/json",
                b"{\"error\":\"bad json\"}".to_vec(),
            )
        }
    };
    let key = j.get("key").and_then(|k| k.as_str()).unwrap_or("");
    if !crate::ct_eq(key, &hub.room.lock().await.token) {
        hub.guard.fail(ip);
        return (
            401,
            "application/json",
            b"{\"error\":\"host key required\"}".to_vec(),
        );
    }
    hub.guard.ok(ip);
    let json = |v: serde_json::Value| (200, "application/json", v.to_string().into_bytes());
    match path {
        // key gate passed above; this endpoint exists so the dashboard can
        // show a real unlocked state instead of guessing
        "/api/unlock" => json(serde_json::json!({"ok": true})),
        "/api/invite" => {
            let name = j.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let hours = j
                .get("hours")
                .and_then(|h| h.as_f64())
                .unwrap_or(24.0)
                .clamp(0.02, 336.0);
            match crate::create_invite(hub, name, hours).await {
                Some(code) => {
                    let link = format!(
                        "/join?u={}&t={}&n={}",
                        ws_hint.replace('%', "%25"),
                        code,
                        name
                    );
                    let links = crate::invite_links(
                        &hub.public_url,
                        ws_hint,
                        &code,
                        name,
                        hub.jam,
                        hub.both,
                        hub.live_tape,
                    );
                    if hub.tg.is_some() {
                        let body = links
                            .iter()
                            .map(|(label, url)| format!("{label}:\n{url}"))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let pick = if links.len() > 1 {
                            ", pick one \u{2014} choose the same as the band"
                        } else {
                            ", tap to join"
                        };
                        crate::tg_send(
                            hub,
                            format!(
                                "\u{1F3B8} {name}{pick} (one-use link, good for \
                                 {hours:.0} h):\n\n{body}"
                            ),
                        );
                    }
                    let link_json: Vec<_> = links
                        .iter()
                        .map(|(label, url)| serde_json::json!({"label": label, "url": url}))
                        .collect();
                    json(serde_json::json!({
                        "code": code, "name": name, "link": link, "links": link_json
                    }))
                }
                None => (
                    400,
                    "application/json",
                    b"{\"error\":\"bad name or invite limit reached\"}".to_vec(),
                ),
            }
        }
        "/api/email" => {
            let code = j.get("code").and_then(|c| c.as_str()).unwrap_or("");
            let to = j
                .get("to")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let Some(mail) = hub.mail.clone() else {
                return (
                    400,
                    "application/json",
                    b"{\"error\":\"email invites are off: start the hub with --mail-key and --mail-from\"}".to_vec(),
                );
            };
            if !crate::valid_email(&to) {
                return (
                    400,
                    "application/json",
                    b"{\"error\":\"that email address looks off\"}".to_vec(),
                );
            }
            let found = {
                let r = hub.room.lock().await;
                r.invites.get(code).cloned()
            };
            let Some((name, exp)) = found else {
                return (
                    404,
                    "application/json",
                    b"{\"error\":\"invite expired or unknown - create a fresh one\"}".to_vec(),
                );
            };
            let hours = ((exp.saturating_sub(crate::now_millis())) / 3_600_000).max(1);
            let links = crate::invite_links(
                &hub.public_url,
                ws_hint,
                code,
                &name,
                hub.jam,
                hub.both,
                hub.live_tape,
            );
            let (subject, text) = crate::invite_mail(&name, &links, hours);
            // provider POST on a helper thread; the wait runs off-executor
            // so a slow mail service can never stall the jam runtime
            let (tx, rx) = std::sync::mpsc::channel();
            let to2 = to.clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::mail_send(&mail, &to2, &subject, &text));
            });
            match tokio::task::spawn_blocking(move || {
                rx.recv_timeout(std::time::Duration::from_secs(12))
            })
            .await
            {
                Ok(Ok(Ok(()))) => {
                    println!("invite emailed to {to} ({name})");
                    json(serde_json::json!({"ok": true}))
                }
                Ok(Ok(Err(e))) => (
                    502,
                    "application/json",
                    serde_json::json!({"error": e}).to_string().into_bytes(),
                ),
                _ => (
                    504,
                    "application/json",
                    b"{\"error\":\"mail provider did not answer in time\"}".to_vec(),
                ),
            }
        }
        "/api/revoke" => {
            let code = j.get("code").and_then(|c| c.as_str()).unwrap_or("");
            let ok = crate::revoke_invite(hub, code).await;
            json(serde_json::json!({"ok": ok}))
        }
        "/api/kick" => {
            let name = j.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let ok = crate::kick(hub, name, "kicked by host").await;
            if ok {
                json(serde_json::json!({"ok": true}))
            } else {
                (
                    404,
                    "application/json",
                    b"{\"error\":\"not in the room\"}".to_vec(),
                )
            }
        }
        "/api/backing/start" => match crate::backing_start(hub).await {
            Ok(()) => json(serde_json::json!({"ok": true})),
            Err(e) => (
                409,
                "application/json",
                serde_json::json!({ "error": e }).to_string().into_bytes(),
            ),
        },
        "/api/backing/stop" => {
            crate::backing_stop(hub).await;
            json(serde_json::json!({"ok": true}))
        }
        "/api/deck/play" => {
            let slot = j.get("slot").and_then(|s| s.as_u64()).unwrap_or(255) as u8;
            match crate::deck_trigger(hub, slot).await {
                Ok(()) => {
                    crate::deck_broadcast(hub).await;
                    json(serde_json::json!({"ok": true}))
                }
                Err(e) => (
                    409,
                    "application/json",
                    serde_json::json!({"error": e}).to_string().into_bytes(),
                ),
            }
        }
        "/api/deck/clear" => {
            let slot = j.get("slot").and_then(|s| s.as_u64()).unwrap_or(u64::MAX) as usize;
            if crate::deck_clear(hub, slot).await {
                json(serde_json::json!({"ok": true}))
            } else {
                (
                    404,
                    "application/json",
                    b"{\"error\":\"no such deck slot\"}".to_vec(),
                )
            }
        }
        _ => (
            404,
            "application/json",
            b"{\"error\":\"no such endpoint\"}".to_vec(),
        ),
    }
}

/// Browser jam session (beta): plays and uploads entirely in the page
/// using the jamjar-wasm module. Same invite params as /join.
/// privacy gate front door (audit M7/M8): asks for the session key and
/// re-opens the same path with ?t= appended - the stateless capability the
/// download links ride. An invite link already carries the key, so players
/// never see this page.
const LOCKPAGE: &str = r#"<!doctype html>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>jamjar &middot; private session</title>
<style>body{background:#0d1117;color:#e6edf3;font:15px/1.5 system-ui;display:grid;
 place-items:center;min-height:90vh;margin:0}
.card{background:#161b22;border:1px solid #30363d;border-radius:12px;padding:28px 30px;max-width:380px}
h1{font-size:17px;margin:0 0 6px}.mut{color:#8b949e;font-size:13px;margin:0 0 18px}
input{width:100%;box-sizing:border-box;background:#0d1117;border:1px solid #30363d;
 border-radius:8px;color:#e6edf3;padding:10px 12px;font-size:14px}
button{margin-top:12px;width:100%;background:#238636;border:0;border-radius:8px;
 color:#fff;padding:10px;font-size:14px;cursor:pointer}</style>
<div class="card"><h1>this jam is private</h1>
<p class="mut">enter the session key to see the room and its recordings &mdash;
or just use the invite link, it carries the key for you.</p>
<form onsubmit="location=location.pathname+'?t='+encodeURIComponent(document.getElementById('k').value);return false">
<input id="k" type="password" placeholder="session key" autocomplete="off">
<button>unlock</button></form></div>
"#;

const JAMPAGE: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>jamjar &mdash; in the browser</title>
<style>
body{background:#14161a;color:#e6e6e6;font:16px/1.5 system-ui;margin:0;
 display:grid;place-items:center;min-height:100vh}
main{max-width:560px;padding:24px;text-align:center}
button{font:inherit;padding:12px 22px;border-radius:10px;border:0;
 background:#7bd88f;color:#10231a;font-weight:600;cursor:pointer}
button:disabled{opacity:.5}
#st{margin-top:14px;color:#9aa4ae}
#ctl{margin-top:18px;background:#1c2027;border:1px solid #2a303a;border-radius:12px;
 padding:12px 14px;text-align:left}
.mrow{display:flex;align-items:center;gap:10px;color:#9aa4ae;font-size:14px}
.mrow input[type=range]{width:150px}
#mixer{margin-top:8px;border-top:1px solid #2a303a;padding-top:8px}
.mxrow{display:grid;grid-template-columns:84px 1fr 1fr 24px;gap:10px;align-items:center}
.mxn{color:#cdd6e0;font-size:13.5px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
#net{margin-top:12px;color:#9aa4ae;font-size:13px}
#net .ok{color:#7bd88f}#net .mid{color:#e8c051}#net .bad{color:#ff7b72}
#late{margin-top:8px;color:#e8c051;font-size:13px}
input[type=range]{accent-color:#7bd88f}
#pick{display:grid;gap:10px;margin-top:14px}
.modeb{display:block;width:100%;padding:16px;border-radius:12px;background:#1c2027;
 color:#e6e6e6;border:2px solid #2a303a;font-size:17px;font-weight:600;text-align:center}
.modeb small{display:block;color:#9aa4ae;font-weight:400;font-size:12.5px;margin-top:3px}
.modeb.sel{background:#7bd88f;color:#10231a;border-color:#7bd88f}
.modeb.sel small{color:#28543a}
@media(min-width:520px){#pick{grid-template-columns:1fr 1fr}}
#pickhint{color:#9aa4ae;font-size:13px;margin-top:8px}
#deck{margin-top:10px;display:flex;flex-wrap:wrap;gap:6px;align-items:center;color:#9aa4ae;font-size:13px}
.deckb{padding:4px 10px;font-size:13px;border-radius:8px;border:1px solid #2a303a;background:#1c2027;color:#e6e6e6}
.deckb.on{background:#e8c051;color:#241d05;border-color:#e8c051}
#chat{margin-top:10px;border-top:1px solid #2a303a;padding-top:8px}
#chatlog{max-height:120px;overflow-y:auto;font-size:13.5px;color:#cdd6e0;text-align:left}
.cline{margin:2px 0}.cline b{color:#7bd88f}.cline.me b{color:#e8c051}
#chatin{width:70%;background:#14161a;border:1px solid #2a303a;border-radius:8px;color:#e6e6e6;padding:6px 10px;font:inherit;font-size:14px}
#chatsend{padding:6px 12px;font-size:14px}
.mini{margin-top:10px;display:flex;flex-wrap:wrap;gap:8px}
.mini button{padding:6px 12px;font-size:13px;background:#1c2027;color:#cdd6e0;border:1px solid #2a303a;border-radius:8px}
</style>
<link rel="manifest" href="/manifest.webmanifest">
<meta name="theme-color" content="#14161a">
</head>
<body>
<main>
 <h1>jamjar</h1>
 <p id="who">&hellip;</p>
 <button id="go">Join</button>
 <button id="stop" hidden>Leave</button>
 <p style="margin:8px 0 0"><button id="pre" type="button"
  style="padding:6px 12px;font-size:13px;background:#1c2027;color:#9aa4ae;border:1px solid #2a303a;border-radius:8px"
  title="measure the round trip before you join">test my line</button></p>
 <div id="pick" hidden>
  <button id="mJam" class="modeb" type="button">🎸 Jam live
   <small>real-time together &mdash; nothing is recorded</small></button>
  <button id="mRec" class="modeb" type="button">🎙 Record a song
   <small>perfectly aligned &mdash; your song is saved</small></button>
 </div>
 <p id="pickhint" hidden>everyone picks the same one &mdash; choose together.</p>
 <p id="st">headphones on &mdash; the mic permission comes next.</p>
 <p id="warn" hidden style="color:#e8a03c">this page is plain http, so the browser
  will not hand out the microphone here &mdash; you can listen, but not be heard. for
  two-way jamming use the host&rsquo;s https link (current hubs have it on by
  default) or open the jam through localhost.</p>
 <script>if (!window.isSecureContext) document.getElementById('warn').hidden = false;</script>
 <div id="ctl" hidden>
  <div class="mrow"><span>reverb</span>
   <input id="rv" type="range" min="0" max="1" step="0.05" value="0"
    title="listener-side room reverb (others still hear you dry)"></div>
  <div class="mrow"><span>noise gate</span>
   <input id="gate" type="checkbox" title="mute the mic below -50 dBFS (room bleed stays out of the stems)"></div>
  <div id="mixer"></div>
  <div class="mini">
   <button id="micmute" type="button" title="silence your mic (m)">mic: live (m)</button>
   <button id="chk" type="button" title="hear what the room hears (8 s)">hear myself (8 s)</button>
  </div>
  <div id="deck" hidden></div>
  <div id="chat" hidden>
   <div id="chatlog"></div>
   <p style="margin:6px 0 0"><input id="chatin" maxlength="300" placeholder="say something (C)" autocomplete="off"><button id="chatsend">send</button></p>
  </div>
 </div>
 <p id="late" hidden>catching up&hellip;</p>
 <p id="net"></p>
 <p id="livepanel" hidden>LIVE fold · nothing recorded · <span id="livenet"></span>
  <button id="livereset" hidden>reset buffer</button></p>
</main>
<script type="module" src="/jam.js"></script>
<script>
if ('serviceWorker' in navigator && location.protocol === 'https:') {
  navigator.serviceWorker.register('/sw.js').catch(function () {});
}
</script>
</body>
</html>"##;

const JOINPAGE: &str = r##"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>jamjar invite</title>
<style>
 :root{--bd:#21262d;--tx:#e6edf3;--mu:#8b949e;--ac:#3fb950;--bg:#0d1117}
 *{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--tx);
  font:15px/1.55 -apple-system,'Segoe UI',Roboto,sans-serif;display:flex;justify-content:center;padding:40px 20px}
 main{width:100%;max-width:640px}
 h1{font-size:22px;margin:0 0 4px}h1 span{color:var(--ac)}
 .sub{color:var(--mu);margin-bottom:22px}
 .sec{font-size:12.5px;letter-spacing:.09em;text-transform:uppercase;color:var(--mu);
  border-bottom:1px solid var(--bd);padding:22px 0 6px;margin:0 0 12px}
 .sec b{color:var(--ac)}
 .card{background:#161b22;border:1px solid var(--bd);border-radius:10px;padding:14px 18px;margin-bottom:12px}
 .name{font-weight:600;margin-bottom:6px}
 .fmt{color:var(--tx)}
 pre{background:#0d1117;border:1px solid var(--bd);border-radius:8px;padding:10px 12px;
  font:12.5px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace;overflow-x:auto;margin:8px 0;white-space:pre-wrap;overflow-wrap:anywhere}
 button{background:var(--ac);color:#fff;border:0;border-radius:6px;padding:6px 14px;
  font-size:13px;font-weight:600;cursor:pointer}
 button.sec2{background:#21262d;color:var(--tx);border:1px solid var(--bd)}
 .hint{color:var(--mu);font-size:13px}
 a.inl,a.inl:visited{color:var(--ac);font-weight:600}
 .step{margin-top:10px}
 code{background:#0d1117;border:1px solid var(--bd);border-radius:4px;padding:1px 6px;
  font:12.5px ui-monospace,SFMono-Regular,Menlo,monospace}
 input{background:#0d1117;border:1px solid var(--bd);color:var(--tx);border-radius:6px;padding:6px 10px;font-size:13px;width:200px}
 .row{display:flex;flex-wrap:wrap}
 .btn,a.btn{text-decoration:none;display:inline-block;border-radius:6px;padding:6px 14px;font-size:13px;font-weight:600;cursor:pointer}
 a.big,a.big:visited{display:block;text-align:center;text-decoration:none;background:var(--ac);color:#04260f;
  border-radius:10px;padding:14px;font-size:16px;font-weight:700;margin-bottom:16px}
 a.big:hover{filter:brightness(1.1)}
</style></head><body><main>
 <h1><span>jam</span>jar &mdash; you're in</h1>
<div class="sub">jamjar keeps everyone's recording perfectly aligned &mdash; you just play.
 Nothing is sent anywhere until you press play.<br>
 <span style="font-size:12px">hub <b>{{ADDR}}</b>{{NAME}} &middot; this invite works once &mdash;
 but it is only spent when you actually connect, so a mis-click costs nothing.</span></div>
<div class="row" style="gap:8px;margin:14px 0" id="signpost">
 <a class="btn" href="#sPlugin" style="background:#21262d;border:1px solid var(--bd);color:var(--tx)">DAW plugin</a>
 <a class="btn" href="#sStandalone" style="background:#21262d;border:1px solid var(--bd);color:var(--tx)">Standalone app</a>
 <a class="btn" href="#sPhone" style="background:#21262d;border:1px solid var(--bd);color:var(--tx)">Phone / tablet</a>
</div>
<a id="openbtn" class="big" href="#">Already set up? Open in jamjar &rarr;</a>
<div class="hint" id="openhint" style="margin:-8px 0 18px">needs the free jamjar app installed once
 &mdash; it opens jamjar&rsquo;s own window; if you host REAPER it opens that instead. First
 time on this Mac? Use the setup line in the <b>DAW plugin</b> section below.</div>

<h2 class="sec" id="sPlugin"><b>1</b> &middot; DAW plugin &mdash; best sound, what the band uses</h2>
<div class="hint" style="margin:-4px 0 12px">pick the one card below that matches your DAW.
 Each card tells you everything, start to finish &mdash; you only ever need one.</div>

<div class="card" id="cClap">
 <div class="name">CLAP</div>
 <div class="hint"><span class="fmt"><b>REAPER 7+ &middot; Bitwig Studio &middot; Waveform &middot; Harrison Mixbus 12</b></span><br>
  first choice for REAPER &mdash; macOS, Windows and Linux.</div>
 <div class="hint step"><b>1 &middot; install the plugin once.</b><br>
  macOS &mdash; paste this one line in Terminal (builds everything, registers the plugin):<br>
 <pre id="cmdClapMac">git clone https://github.com/spidertje/jamjar.git && cd jamjar && tools/macos/jamjar install</pre>
 <button onclick="copy('cmdClapMac',this)">copy</button><br>
 Windows &mdash; take <b>jamjar.clap</b> from your host or the
 <a class="inl" href="https://github.com/spidertje/jamjar/releases/latest">releases page</a>
 and put it in the folder <code>%APPDATA%\CLAP</code> (paste that into the address bar of
 any Explorer window).<br>
 Linux &mdash; same file into <code>~/.clap</code>.</div>
 <div class="hint step"><b>2 &middot; save this session</b> so the plugin knows where to
  connect. Mac with the jamjar app: the green button does it. Everyone else: paste this once
  &mdash; it creates the file the plugin reads at start-up:</div>
 <pre id="cfgClap"></pre>
 <button onclick="copy('cfgClap',this)">copy session setup</button><span style="font-size:12px;color:var(--mu)"> &mdash; no need to read it; copy, paste, done</span>
 <div class="hint step"><b>3 &middot; load JamJar.</b> REAPER: click <b>FX</b> on a track
  (or the master), type <b>jamjar</b>, <b>Add</b>. Bitwig / Waveform / Mixbus: load JamJar on
  the master output.</div>
 <div class="hint step"><b>4 &middot; play.</b> Set the project tempo to 120 (or your
  session&rsquo;s bpm) and press play. Everyone else arrives on JamJar&rsquo;s output &mdash;
  record that; your own mics stay yours.</div></div>

<div class="card" id="cVst3">
 <div class="name">VST3</div>
 <div class="hint"><span class="fmt"><b>Cubase &middot; Nuendo &middot; Studio One &middot; REAPER &middot; Bitwig &middot; Reason 12+</b></span><br>
  the universal standard &mdash; macOS and Windows. (Logic &amp; GarageBand use Audio Unit instead.)</div>
 <div class="hint step"><b>1 &middot; install the plugin once.</b> Take <b>JamJar.vst3</b> from
  your host or the <a class="inl" href="https://github.com/spidertje/jamjar/releases/latest">releases page</a>
  and put it in your DAW&rsquo;s VST3 folder:<br>
  Windows: <code>C:\Program Files\Common Files\VST3</code><br>
  macOS: <code>/Library/Audio/Plug-Ins/VST3</code><br>
  then let your DAW rescan plugins
  (usually on first start after a new file).</div>
 <div class="hint step"><b>2 &middot; save this session</b> &mdash; paste once into PowerShell
  (Windows) or Terminal (Mac); it creates the file the plugin reads at start-up:</div>
 <pre id="cfgVst"></pre>
 <button onclick="copy('cfgVst',this)">copy session setup</button><span style="font-size:12px;color:var(--mu)"> &mdash; no need to read it; copy, paste, done</span>
 <div class="hint step"><b>3 &middot; load JamJar on your master.</b> Cubase: MixConsole
  &rarr; Master strip &rarr; Inserts. Studio One: the <b>Main</b> track &rarr; Effects. REAPER:
  <b>FX</b> &rarr; type <b>jamjar</b>. Reason: the master section.</div>
 <div class="hint step"><b>4 &middot; play.</b> Set the project tempo to 120 (or your
  session&rsquo;s bpm) and press play. Everyone else arrives on JamJar&rsquo;s output &mdash;
  record that; your own mics stay yours.</div></div>

<div class="card" id="cAu">
 <div class="name">Audio Unit</div>
 <div class="hint"><span class="fmt"><b>Logic Pro &middot; GarageBand</b></span> &mdash; macOS only.</div>
 <div class="hint step"><b>1 &middot; install the plugin once.</b> Paste this one line in
  Terminal (builds everything, installs the component, verifies it):<br>
 <pre id="cmdAuMac">git clone https://github.com/spidertje/jamjar.git && cd jamjar && tools/macos/jamjar install && tools/macos/bundle-au.sh && tools/macos/install-au.sh</pre>
 <button onclick="copy('cmdAuMac',this)">copy</button><br>
 Not comfortable with Terminal? Ask your host to send you <b>JamJar.component</b> and drop it
  into <code>~/Library/Audio/Plug-Ins/Components</code>.</div>
 <div class="hint step"><b>2 &middot; save this session <u>before</u> opening the DAW</b>
  &mdash; the plugin reads the file at start-up. Easiest: the green button at the top of this
  page. Or paste this once in Terminal:</div>
 <pre id="cfgAu"></pre>
 <button onclick="copy('cfgAu',this)">copy session setup</button><span style="font-size:12px;color:var(--mu)"> &mdash; no need to read it; copy, paste, done</span>
 <div class="hint step"><b>3 &middot; load JamJar.</b> GarageBand: create an <b>Audio
  Track</b> &rarr; <b>Plugins</b> &rarr; enable JamJar under &ldquo;Audio Units&rdquo;, then
  load it. Logic: add <b>JamJar</b> as a channel-strip effect.</div>
 <div class="hint step"><b>4 &middot; play.</b> The click starts on bar lines; everyone else
  arrives on JamJar&rsquo;s output &mdash; record that; your own mic stays yours.</div></div>

<h2 class="sec" id="sStandalone"><b>2</b> &middot; Standalone app &mdash; no DAW needed</h2>
<div class="card" id="cMac">
 <div class="name">macOS</div>
 <div class="hint"><b>1.</b> download the jamjar app (free &mdash; Intel &amp; Apple&nbsp;Silicon
  builds run the same):
  <a class="inl" href="https://github.com/spidertje/jamjar/releases/latest/download/jamjar-macos-x86_64.zip">jamjar-macos.zip</a><br>
 <b>2.</b> unzip and drag <b>jamjar-desktop.app</b> wherever you like. The first
  launch needs one-time approval (nobody paid Apple for a notarization ticket):
  double-click it &rarr; <b>OK</b> on the warning, then <b>System Settings &rarr;
  Privacy &amp; Security</b> &rarr; scroll to the bottom &rarr; <b>Open Anyway</b>.
  After that, double-clicking just works (macOS 14 and older: right-click
  &rarr; Open).<br>
 <b>3.</b> double-click the app and fill the three fields &mdash; or paste this one Terminal
  line to join <u>this</u> session directly:</div>
 <pre id="cmdA"></pre>
 <button onclick="copy('cmdA',this)">copy</button>
 <div class="hint" style="margin-top:6px">want invite links and the green button to open this
  app by themselves? one-time Terminal line:
  <code>git clone https://github.com/spidertje/jamjar ~/jamjar &amp;&amp; ~/jamjar/tools/macos/jamjar install</code>
  &mdash; it also puts <code>jamjar</code> on your PATH; playing inside REAPER is then one
  verb away: <code>jamjar reaper &hellip;</code></div></div>
<div class="card" id="cWin">
 <div class="name">Windows 10/11</div>
 <div class="hint"><b>1.</b> download the jamjar player (free &mdash; nothing to install):
  <a class="inl" href="https://github.com/spidertje/jamjar/releases/latest/download/jamjar-windows-x86_64.zip">jamjar-windows.zip</a><br>
 <b>2.</b> unzip it anywhere. Windows may warn it&rsquo;s from an &ldquo;unknown publisher&rdquo;
  &mdash; that just means nobody paid Microsoft for a signature: <b>More info &rarr; Keep</b>.<br>
 <b>3.</b> double-click <b>jamjar-desktop.exe</b> for the window app &mdash; or open
  <b>PowerShell</b> (press the Start key, type &ldquo;powershell&rdquo;), paste these two
  lines and press Enter to join <u>this</u> session directly:</div>
 <pre id="cmdB"></pre>
 <button onclick="copy('cmdB',this)">copy</button>
 <div class="hint" style="margin-top:6px">headphones on before the second line. the command
  updates itself with your name below.</div></div>
<div class="card" id="cLinux">
 <div class="name">Linux</div>
 <div class="hint"><b>1.</b> download
  <a class="inl" href="https://github.com/spidertje/jamjar/releases/latest/download/jamjar-linux-x86_64.tar.gz">jamjar-linux.tar.gz</a>
  and unpack it. The folder holds <b>jamjar-desktop</b> (the window app),
  <b>jamjar-client</b> (headless player) and <b>jamjar-hub</b> (to host).<br>
 <b>2.</b> in a terminal, inside the unpacked folder:</div>
 <pre id="cmdL"></pre>
 <button onclick="copy('cmdL',this)">copy</button></div>

<h2 class="sec" id="sPhone"><b>3</b> &middot; Phone or tablet &mdash; nothing to install</h2>
<div class="card" id="cPhone">
 <div class="name">Jam in the browser (beta)</div>
 <div class="hint">Works on any phone, tablet or computer. Headphones are a hard requirement;
  for the mic your browser needs a secure hub address (https or localhost), otherwise the page
  joins and listens. A DAW still sounds and feels better &mdash; this works right now, though.<br>
  <a class="btn" id="jamlink" style="background:var(--ac);color:#10231a;margin-top:8px"
  href="#">Open in the browser</a></div></div>

<div class="hint" style="margin:16px 0 14px">Headphones on, keep phones out of mic range, start playing before the 4-bar click ends. Nobody counts in; the click is the conductor.</div>
<div class="card"><div class="name">playing as</div>
 <input id="pname" placeholder="{{NAME_OR}}" oninput="render()">
 <div class="hint" style="margin-top:6px">your host chose this name &mdash; it labels your track in the recording. letters, digits, dash, underscore; the commands update as you type.</div></div>
<script>
const ADDR="{{ADDR}}", CODE="{{CODE}}", NAME="{{NAME_RAW}}";
const MINV=(()=>{const m=new URLSearchParams(location.search).get('m');
 return (m==='jam'||m==='record')?'&m='+m:''})();
function wsurl(){return (location.protocol==='https:'?'wss':'ws')+'://'+ADDR}
function render(){
 const n=document.getElementById('pname').value.trim()||NAME||'me';
 document.getElementById('openbtn').href='jamjar://join?u='+encodeURIComponent(wsurl())+'&t='+CODE+'&n='+encodeURIComponent(n);
 document.getElementById('cmdA').textContent=
  'open ~/Downloads/jamjar-desktop.app --args --url '
  +wsurl()+' --token *** --name '+n;
 document.getElementById('cmdB').textContent=
  'cd Downloads\\jamjar-windows\n.\\jamjar-desktop.exe --url '
  +wsurl()+' --token *** --name '+n
 document.getElementById('jamlink').href=
  '/jam?u='+ADDR+'&t='+CODE+'&n='+encodeURIComponent(n||'web')+MINV;
 document.getElementById('cmdL').textContent=
  './jamjar-desktop --url '+wsurl()+' --token *** --name '+n
 const pw=/Win/.test(navigator.platform+ua());
 const cfg=pw
  ? 'ni $env:USERPROFILE\\.jamjar -Force; Set-Content "$env:USERPROFILE\\.jamjar\\config.env" "JAMJAR_URL='+wsurl()+'","JAMJAR_TOKEN='+CODE+'","JAMJAR_NAME='+n+'"'
  : "mkdir -p ~/.jamjar && printf 'JAMJAR_URL="+wsurl()+"\\nJAMJAR_TOKEN="+CODE+"\\nJAMJAR_NAME="+n+"\\n' > ~/.jamjar/config.env";
 for(const id of ['cfgClap','cfgVst','cfgAu'])document.getElementById(id).textContent=cfg;
}
function ua(){return navigator.userAgent||''}
function signpost(){
 const ua=navigator.userAgent||'', pl=navigator.platform||'';
 const p=/iPhone|iPad|Android/.test(ua)?'cPhone'
  :(/Mac/.test(pl+ua)?'cAu'
  :(/Linux|X11/.test(pl+ua)?'cLinux':'cWin'));
 const el=document.getElementById(p);
 if(el){el.style.borderColor='var(--ac)';}
 if(!/Mac/.test(pl+ua)){document.getElementById('openbtn').style.display='none';
  document.getElementById('openhint').style.display='none';}
}
signpost();
function cpText(t){if(navigator.clipboard&&window.isSecureContext)return navigator.clipboard.writeText(t);return new Promise(function(ok,no){try{var ta=document.createElement('textarea');ta.value=t;ta.readOnly=true;ta.style.position='fixed';ta.style.top='0';ta.style.opacity='0';document.body.appendChild(ta);ta.focus();ta.setSelectionRange(0,t.length);ta.select();var done=document.execCommand('copy');ta.remove();done?ok():no(new Error('copy blocked'))}catch(e){no(e)}})}
function copy(id,b){cpText(document.getElementById(id).textContent).then(()=>{b.textContent='copied ✓';setTimeout(()=>b.textContent='copy',1200)}).catch(()=>{b.textContent='select + Ctrl+C';setTimeout(()=>b.textContent='copy',1600)})}
render();
</script>
</main></html>"##;

/// Per-listener mixer memory lives next to the sessions (one small JSON
/// per player name) so a mixer card follows the name across devices.
fn mix_file(hub: &Hub, name: &str) -> Option<std::path::PathBuf> {
    // anchors to the session actually found on disk: its parent is the
    // library root of whichever layout holds it (hub.dir.parent() is / in
    // Docker - unwritable, and mixes would silently never persist)
    let dir = session_file(hub, name)?;
    let root = dir.parent().unwrap_or(&dir);
    Some(root.join(format!("mix-{name}.json")))
}

fn load_mix(hub: &Hub, query: &str) -> (u16, &'static str, Vec<u8>) {
    let name = url_param(query, "n");
    match mix_file(hub, &name).and_then(|f| std::fs::read(f).ok()) {
        Some(b) => (200, "application/json", b),
        None => (404, "application/json", b"{\"mix\":{}}".to_vec()),
    }
}

async fn save_mix(hub: &Hub, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    if body.len() > 8192 {
        return (
            413,
            "application/json",
            b"{\"error\":\"mix too large\"}".to_vec(),
        );
    }
    let text = String::from_utf8_lossy(body).to_string();
    let j: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return (
                400,
                "application/json",
                b"{\"error\":\"bad json\"}".to_vec(),
            )
        }
    };
    let name = j.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let Some(path) = mix_file(hub, name) else {
        return (
            400,
            "application/json",
            b"{\"error\":\"bad name\"}".to_vec(),
        );
    };
    let Some(mix) = j.get("mix") else {
        return (400, "application/json", b"{\"error\":\"no mix\"}".to_vec());
    };
    let out = serde_json::to_vec(mix).unwrap_or_default();
    if out.len() > 8192 {
        return (
            413,
            "application/json",
            b"{\"error\":\"mix too large\"}".to_vec(),
        );
    }
    match std::fs::write(&path, out) {
        Ok(()) => (200, "application/json", b"{\"ok\":true}".to_vec()),
        Err(_) => (
            500,
            "application/json",
            b"{\"error\":\"could not store mix\"}".to_vec(),
        ),
    }
}

fn url_param(query: &str, key: &str) -> String {
    for kv in query.split('&') {
        let mut it = kv.splitn(2, '=');
        if it.next() == Some(key) {
            return percent_decode(it.next().unwrap_or(""));
        }
    }
    String::new()
}

fn percent_decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The tape: per-session review page. Shell only — all data is fetched
/// by tape.js from /api/session/<name>, so one page serves every session.
const TAPEPAGE: &str = r##"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>the tape &middot; jamjar</title>
<style>
:root{--bg:#0d1117;--card:#161b22;--tx:#e6edf3;--mu:#8b949e;--bd:#30363d;
 --bd2:#21262d;--acc:#f778ba;--ac:#3fb950}
*{box-sizing:border-box}html,body{margin:0}
body{background:var(--bg);color:var(--tx);font:15px/1.55 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;padding-bottom:80px}
button{font:inherit;cursor:pointer}
:focus-visible{outline:2px solid var(--acc);outline-offset:2px}
.wrap{max-width:1060px;margin:0 auto;padding:22px 20px}
header{display:flex;flex-wrap:wrap;align-items:center;gap:14px;padding:6px 0 16px}
.logo{color:var(--acc);font-weight:800;font-size:20px}
.logo small{color:var(--mu);font-weight:400;font-size:13px;margin-left:10px}
.badge{background:var(--ac);color:#04260f;border-radius:99px;font-size:11px;font-weight:700;padding:2px 9px}
.spacer{flex:1}
.btn{display:inline-flex;align-items:center;gap:8px;background:var(--ac);color:#04260f;
 border:0;border-radius:8px;padding:8px 14px;font-weight:700;text-decoration:none}
.btn.sec{background:var(--card);color:var(--tx);border:1px solid var(--bd)}
.btn.sec:hover{border-color:var(--mu)}
.card{background:var(--card);border:1px solid var(--bd);border-radius:12px;padding:18px}
.meta{display:flex;flex-wrap:wrap;gap:10px;margin:4px 0 18px}
.chip{display:inline-flex;align-items:center;gap:7px;background:var(--card);
 border:1px solid var(--bd);border-radius:99px;padding:4px 13px;font-size:13px}
.dot{width:8px;height:8px;border-radius:50%;background:var(--ac)}
.tl-card{padding:16px 16px 10px;margin-bottom:16px}
.tl-head{display:flex;align-items:baseline;gap:12px;margin-bottom:10px;flex-wrap:wrap}
.tl-head h2{margin:0;font-size:15px}
.tl-head .hint{color:var(--mu);font-size:12.5px}
#tlwrap{position:relative}
canvas{display:block;width:100%;border-radius:8px}
#tip{position:absolute;pointer-events:none;background:#1c2128;border:1px solid var(--bd);
 border-radius:8px;padding:7px 10px;font-size:12.5px;opacity:0;transition:opacity .12s;
 white-space:nowrap;z-index:5;box-shadow:0 6px 20px #000a}
.legend{display:flex;flex-wrap:wrap;gap:14px;color:var(--mu);font-size:12px;padding:9px 2px 2px}
.legend i{display:inline-block;width:10px;height:10px;border-radius:3px;margin-right:5px;vertical-align:-1px}
.transport{display:flex;align-items:center;gap:14px;flex-wrap:wrap;margin-bottom:16px}
.tbtn{width:46px;height:46px;border-radius:50%;border:1px solid var(--bd);background:var(--card);
 color:var(--tx);font-size:17px;display:inline-flex;align-items:center;justify-content:center}
.tbtn.main{background:var(--ac);border-color:var(--ac);color:#04260f;width:56px;height:56px;font-size:20px}
.tbtn:hover{border-color:var(--mu)}
.pos{font-variant-numeric:tabular-nums;font-size:14px}
.pos small{color:var(--mu)}
.vol{display:flex;align-items:center;gap:8px;color:var(--mu);font-size:13px}
input[type=range]{accent-color:var(--ac);height:22px}
.stems{display:grid;gap:10px;margin-bottom:18px}
.stem{display:grid;grid-template-columns:230px 1fr 170px;gap:14px;align-items:center;
 background:var(--card);border:1px solid var(--bd);border-radius:12px;padding:12px 16px;transition:border-color .15s}
.stem.spot{border-color:var(--acc)}
.stem.hidden-row{opacity:.35}
.who{display:flex;align-items:center;gap:10px;min-width:0}
.av{width:34px;height:34px;border-radius:50%;display:inline-flex;align-items:center;
 justify-content:center;font-weight:800;color:#0d1117;font-size:15px;flex:none}
.who .n{font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.who .r{display:block;font-size:12px;color:var(--mu);font-weight:400}
.bar{display:flex;align-items:center;gap:10px;min-width:0}
.meter{height:6px;border-radius:99px;background:var(--bd2);position:relative;overflow:hidden;flex:1;min-width:60px}
.meter i{position:absolute;inset:0;transform-origin:left;transform:scaleX(0);border-radius:99px}
.bar input[type=range]{width:120px;flex:none}
.tools{display:flex;gap:8px;justify-content:flex-end}
.tb{background:var(--bg);border:1px solid var(--bd);color:var(--mu);border-radius:6px;
 padding:4px 11px;font-size:12.5px;font-weight:600}
.tb:hover{color:var(--tx);border-color:var(--mu)}
.tb.on{background:var(--tx);color:#0d1117;border-color:var(--tx)}
.tb.spot-on{background:var(--acc);color:#28061a;border-color:var(--acc)}
.cols{display:grid;grid-template-columns:1.25fr 1fr;gap:16px}
@media (max-width:860px){.cols{grid-template-columns:1fr}
 .stem{grid-template-columns:170px 1fr}
 .tools{grid-column:1/-1;justify-content:flex-start}}
h3{margin:0 0 12px;font-size:14px}
h3 small{color:var(--mu);font-weight:400;margin-left:8px}
.note{display:flex;gap:10px;padding:9px 0;border-top:1px solid var(--bd2)}
.note:first-of-type{border-top:0}
.note .av{width:26px;height:26px;font-size:12px}
.note .m{font-size:13.5px;overflow-wrap:anywhere}
.note .t{font-size:11.5px;color:var(--mu)}
.note .tk{color:var(--acc);font-weight:700;cursor:pointer}
.noteform{display:flex;gap:8px;margin-top:12px;flex-wrap:wrap}
.noteform input{background:var(--bg);border:1px solid var(--bd);border-radius:8px;
 color:var(--tx);padding:9px 12px;font:inherit;min-width:0}
.noteform input[type=text]:first-child{flex:2}
#noteBy{flex:0 0 90px}
.noteform input:focus{border-color:var(--mu);outline:none}
.stat{display:flex;justify-content:space-between;gap:12px;padding:8px 0;
 border-top:1px solid var(--bd2);font-size:13.5px}
.stat:first-of-type{border-top:0}
#modal{position:fixed;inset:0;background:#000c;display:none;align-items:center;
 justify-content:center;z-index:50;padding:20px}
#modal.open{display:flex}
#modal .box{background:var(--card);border:1px solid var(--bd);border-radius:14px;
 padding:20px;max-width:460px;width:100%}
#modal canvas{border-radius:10px;background:var(--bg)}
.modal-actions{display:flex;gap:10px;margin-top:14px;justify-content:flex-end}
#toasts{position:fixed;bottom:22px;left:50%;transform:translateX(-50%);z-index:60;
 display:flex;flex-direction:column;gap:8px;align-items:center}
.toast{background:#1c2128;border:1px solid var(--ac);border-radius:99px;
 padding:9px 18px;font-size:13.5px;box-shadow:0 8px 24px #000b}
.kbd{border:1px solid var(--bd);border-bottom-width:2px;border-radius:5px;
 padding:0 6px;font-size:11.5px;color:var(--mu);background:var(--bg)}
@media (prefers-reduced-motion:reduce){*{transition:none!important}}
</style></head><body>
<div class="wrap">
 <header>
  <span class="logo">jamjar <small>the tape</small></span>
  <span class="spacer"></span>
  <button class="btn sec" id="posterBtn">jam poster</button>
  <a class="btn" id="zipbtn" href="#">download bundle (.zip)</a>
 </header>
 <div class="meta" id="chips"></div>
 <div class="card tl-card">
  <div class="tl-head"><h2 id="tln">the jam, take by take</h2>
   <span class="hint">click to seek &middot; <span class="kbd">space</span> play &middot; <span class="kbd">&larr;</span><span class="kbd">&rarr;</span> take</span></div>
  <div id="tlwrap"><canvas id="tl" height="120" aria-label="take timeline"></canvas>
   <div id="tip" role="status"></div></div>
  <div class="legend" id="legend"></div>
 </div>
 <div class="transport">
  <button class="tbtn main" id="play" aria-label="play">&#9654;</button>
  <div class="pos"><span id="pos">take 1</span> <small id="clock"></small></div>
  <span class="spacer"></span>
  <label class="vol">you <input type="range" id="master" min="0" max="1" step="0.01" value="0.85" aria-label="master volume"></label>
  <svg width="30" height="34" viewBox="0 0 30 34" aria-hidden="true">
   <rect x="7" y="1" width="16" height="4" rx="1.5" fill="#f778ba"/>
   <path d="M8 5 h14 v4 l3 3 v17 a4 4 0 0 1 -4 4 h-12 a4 4 0 0 1 -4 -4 v-17 l3 -3 z"
     fill="#0d1117" stroke="#f778ba" stroke-width="1.6"/>
   <rect id="jarfill" x="8.6" y="30" width="12.8" height="0" fill="#3fb950" opacity=".85"/>
  </svg>
 </div>
 <div class="stems" id="stems"></div>
 <div class="cols">
  <div class="card">
   <h3>take notes <small>anchored to takes &mdash; they ship inside the bundle</small></h3>
   <div id="notes"></div>
   <form class="noteform" id="noteform">
    <input id="noteText" placeholder="note this take&hellip;" maxlength="280" aria-label="new note">
    <input id="noteBy" placeholder="you" maxlength="24" aria-label="your name">
    <button class="btn sec" type="submit">pin</button>
   </form>
  </div>
  <div class="card"><h3>the night, in numbers</h3><div id="stats"></div></div>
 </div>
</div>
<div id="modal" role="dialog" aria-modal="true" aria-label="jam poster">
 <div class="box"><canvas id="poster" width="420" height="420"></canvas>
  <div class="modal-actions">
   <button class="btn sec" id="closePoster">close</button>
   <button class="btn" id="savePoster">save poster (png)</button>
  </div></div>
</div>
<div id="toasts" aria-live="polite"></div>
<script src="/tape.js"></script>
</body></html>
"##;

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>jamjar</title>
<script src="/qr.js"></script>
<style>
 :root{--bg:#0d1117;--card:#161b22;--bd:#30363d;--tx:#e6edf3;--dim:#8b949e;--acc:#f778ba;--ok:#3fb950;--warn:#d29922}
 :root{color-scheme:dark}
 *{box-sizing:border-box}
 body{margin:0;background:var(--bg);color:var(--tx);font:15px/1.5 system-ui,sans-serif}
 header{padding:28px 32px 8px;display:flex;align-items:baseline;gap:14px;flex-wrap:wrap}
 h1{font-size:22px;margin:0;letter-spacing:.5px}
 h1 span{color:var(--acc)}
 .sub{color:var(--dim);font-size:13px}
 main{padding:16px 32px 48px;max-width:1080px}
 .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(300px,1fr));gap:16px;margin-top:8px}
 .card{background:var(--card);border:1px solid var(--bd);border-radius:10px;padding:16px}
 .card.live{border-color:var(--ok)}
 .name{font-weight:600;display:flex;align-items:center;gap:8px;margin-bottom:2px;word-break:break-all;flex-wrap:wrap}
 .badge{font:600 10px/1 system-ui;padding:3px 7px;border-radius:99px;background:#1f6f2f;color:#c8ffc8;text-transform:uppercase;letter-spacing:.6px}
 .meta{color:var(--dim);font-size:12.5px;margin-bottom:10px}
 .chips{display:flex;flex-wrap:wrap;gap:6px;margin-bottom:12px}
 .chip{background:#21262d;border:1px solid var(--bd);border-radius:99px;padding:2px 10px;font-size:12px;display:inline-flex;align-items:center;gap:6px}
 .chip button{background:none;border:0;color:var(--dim);cursor:pointer;font-size:12px;padding:0 2px}
 .chip button:hover{color:#f85149}
 .row{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
 a.btn,a.btn:visited{display:inline-block;text-decoration:none;background:#238636;color:#fff;border-radius:6px;
   padding:6px 12px;font-size:13px;font-weight:600}
 a.btn.sec{background:#21262d;border:1px solid var(--bd);color:var(--tx);font-weight:400}
 audio{width:100%;margin-top:10px;height:32px}
 .empty{color:var(--dim);padding:40px 4px;text-align:center;border:1px dashed var(--bd);border-radius:10px;margin-top:16px}
 .inp{background:#0d1117;border:1px solid var(--bd);color:var(--tx);border-radius:6px;padding:6px 10px;font-size:13px}
 button.btn2{background:#238636;color:#fff;border:0;border-radius:6px;padding:7px 14px;font-size:13px;font-weight:600;cursor:pointer}
 .dot{width:8px;height:8px;border-radius:50%;background:var(--ok);display:inline-block;animation:p 1.6s infinite}
 @keyframes p{50%{opacity:.25}}
 .ohcard{background:var(--card);border:1px solid var(--bd);border-radius:10px;padding:14px 16px;margin:6px 0 16px}
 .steps{display:flex;gap:18px;flex-wrap:wrap;padding:10px 0 0}
 .step{flex:1 1 210px;color:var(--dim);font-size:13px}
 .step b{display:block;color:var(--tx)}
 #hostbadge{color:var(--ok);font-weight:700;font-size:13px}
 body:not(.host) .needs-host{display:none!important}
 #reconnect{display:none;border-color:var(--warn);color:var(--warn)}
 .hint2{color:var(--dim);font-size:12px;margin-top:6px}
</style></head><body>
<header><h1><svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--acc);vertical-align:-3px"><path d="M4 14v-3a8 8 0 0 1 16 0v3"/><rect x="3" y="14" width="4" height="6" rx="1.5"/><rect x="17" y="14" width="4" height="6" rx="1.5"/></svg> <span>jam</span>jar</h1>
 <div class="sub">jam in sync &mdash; over the internet</div>
 <div class="sub" id="gridinfo">&hellip;</div>
 <span style="margin-left:auto;display:flex;gap:6px;align-items:center">
  <span id="hostbadge" hidden>&#9679;&#xFE0E; host &middot; unlocked</span>
  <span id="keybox" style="display:flex;gap:6px">
   <input id="hkey" class="inp" type="password" placeholder="host password" style="width:140px"
     onkeydown="if(event.key==='Enter')saveKey()">
   <button class="btn2" onclick="saveKey()">unlock</button></span></span></header>
<main>
  <div id="reconnect" class="ohcard">reconnecting to the hub&hellip;</div>
  <div id="oh" class="ohcard">
   <div style="display:flex;justify-content:space-between;gap:8px">
    <b>This is the host console &mdash; your jam's control room.</b>
    <span style="cursor:pointer;color:var(--dim)" onclick="hideOh()" title="hide">&times;</span></div>
   <div class="steps">
    <div class="step"><b>1 &middot; invite</b>add a player, get a one-use link. No accounts, nothing to install for you.</div>
    <div class="step"><b>2 &middot; they tap</b>the link tells each bandmate exactly what to do on their device.</div>
    <div class="step"><b>3 &middot; press play</b>everyone hears everyone; every take is recorded aligned.</div></div>
   <div class="hint2">Bandmate checking a link? There is nothing to do on this page &mdash; use the link your host sent you.</div>
  </div>
  <div id="live"></div>
  <div class="card needs-host" id="invitebox" style="margin-bottom:18px">
   <div class="name" style="font-size:14px">invite a player</div>
   <div class="row" style="margin-top:8px">
    <input id="iname" class="inp" placeholder="name (e.g. guitar-bob)" style="width:220px">
    <label style="display:flex;gap:4px;align-items:center;color:var(--dim);font-size:13px">expires in
     <input id="ihours" class="inp" type="number" value="24" min="1" max="168" style="width:64px">h</label>
    <button class="btn2" onclick="mkinvite()">create invite link</button></div>
   <div id="invout" style="margin-top:10px;font-size:13px"></div>
  </div>
  <div class="grid" id="sessions"></div>
  <div class="empty" id="empty">no recordings yet &mdash; invite the band, press play, and tonight's jam lands here.</div>
</main>
<script>
const fmtDur=s=>s>=60?`${Math.floor(s/60)}m ${Math.round(s%60)}s`:`${Math.round(s)}s`;
const fmtSize=b=>b>1048576?`${(b/1048576).toFixed(1)} MB`:`${Math.round(b/1024)} KB`;
let host=false;
function updOh(){document.getElementById('oh').style.display=
  (!host&&localStorage.getItem('jjhint')!=='0')?'':'none'}
function hideOh(){localStorage.setItem('jjhint','0');updOh()}
function setHost(on){host=on;document.body.classList.toggle('host',on);
 document.getElementById('hostbadge').hidden=!on;
 document.getElementById('keybox').style.display=on?'none':'';updOh()}
async function saveKey(){const v=document.getElementById('hkey').value.trim();
 try{const r=await fetch('/api/unlock',{method:'POST',
   headers:{'content-type':'application/json'},body:JSON.stringify({key:v})});
  if(r.ok){localStorage.setItem('jjkey',v);setHost(true);refresh()}
  else{document.getElementById('hkey').style.borderColor='#f85149';alert('that password was not accepted')}}
 catch(e){alert('hub unreachable')}}
async function refresh(){
 let st;
 try{const r=await fetch('/api/state');if(!r.ok)throw 0;st=await r.json()}
 catch(e){document.getElementById('reconnect').style.display='';return}
 document.getElementById('reconnect').style.display='none';
 try{render(st)}catch(e){/* keep the last good view */}
}
function render(st){
 // private hub: every recording link must carry the key the page itself was opened with
 let TQ=st.private&&st.auth?('&t='+encodeURIComponent(new URLSearchParams(location.search).get('t')||getKey())):'';
 const fpi=st.grid?60/st.grid.bpm*st.grid.bpi:2;
 document.getElementById('gridinfo').textContent=
   st.grid?`${st.grid.bpm} BPM \u00b7 a new loop every ${st.grid.bpi} beats (${Math.round(fpi*10)/10}s)`:'disconnected';
 const live=document.getElementById('live');
 if(st.live){
  const p=st.live.players||[];
  const fold=!!st.live.fold;
  live.innerHTML=`<div class="card live" style="margin-bottom:16px">
   <div class="name">this jam is live <span class="badge">live</span>${st.live_tape?' <span class="badge" style="background:#e5484d;color:#fff">REC</span>':''}</div>
   ${st.live_tape?'<div class="meta">rehearsal tape is on \u00b7 this jam will be kept as a rough multitrack</div>':''}
   ${fold?`<div class="meta">${p.length} musician${p.length===1?'':'s'} playing live \u00b7 nothing is recorded</div>`
        :`<div class="meta">${p.length} player${p.length===1?'':'s'} in the room right now \u00b7 ${st.live.intervals} loops recorded</div>`}
   ${p.length?`<div class="chips">${p.map(x=>`<span class="chip"><span class="dot"></span>${esc(x)}<button class="needs-host" title="remove from session" onclick="kickPlayer('${esc(x)}')">remove</button></span>`).join('')}</div>`:''}
   ${fold||st.private&&!st.auth?'':`
   <div class="row"><a class="btn" href="/bundle/${encodeURIComponent(st.live.name)}${TQ}">download recording (.zip)</a>
   <a class="btn sec" href="/tape/${encodeURIComponent(st.live.name)}${TQ}" style="margin-left:8px">open the tape</a></div>
   <div class="hint2">all tracks + the click, aligned &mdash; drop them into any DAW. folder: ${esc(st.live.name)}</div>
   <div class="row" style="margin-top:10px;gap:8px;display:flex;align-items:center;flex-wrap:wrap">
    <input id="bfile" type="file" accept=".wav" style="color:var(--mu);font-size:12.5px;max-width:220px">
    <button class="btn sec needs-host" onclick="bUpload()">upload backing track</button>
    ${(st.live.backing&&st.live.backing.loaded)?`<button class="btn needs-host" onclick="bToggle(${st.live.backing.playing})">${st.live.backing.playing?'stop':'start'} backing (${st.live.backing.seconds}s)</button>`:''}
   </div>
   <div class="hint2">shared click-track streamed on the grid as &lsquo;backing&rsquo; &mdash; everyone hears it, and it lands in the multitrack</div>`}
   ${(st.live.deck&&st.live.deck.slots)?`<div class="row" style="margin-top:8px;gap:6px;display:flex;align-items:center;flex-wrap:wrap">
    <input id="dfile" type="file" accept=".wav" style="color:var(--mu);font-size:12.5px;max-width:200px">
    <select id="dslot" style="padding:6px">${st.live.deck.slots.map((s,i)=>`<option value="${i}">slot ${i+1}${s?' \u00b7 loaded':''}</option>`).join('')}</select>
    <button class="btn sec needs-host" onclick="dUpload()">load deck slot</button>
    ${st.live.deck.slots.map((s,i)=>s?`<button class="btn" onclick="dPlay(${i})" title="hotkeys 1-6 in jam clients">\u25b6 ${esc(s.label)}</button><button class="btn sec needs-host" onclick="dClear(${i})">\u2715</button>`:'').join('')}
    ${(st.live.deck.playing!==255&&st.live.backing&&st.live.backing.playing)?`<button class="btn sec" onclick="dPlay(255)">stop deck</button>`:''}
   </div>
   <div class="hint2">shared tape deck \u2014 anyone in a jam can fire a slot (keys 1&ndash;6); it rides the click grid like the backing track</div>`:''}
   ${(st.chat&&st.chat.length)?`<div style="margin-top:10px;max-height:130px;overflow:auto;border-left:2px solid var(--bd);padding-left:8px">${st.chat.slice(-14).map(m=>`<div style="font-size:12px;color:var(--mu);line-height:1.5"><b style="color:var(--fg)">${esc(m.from)}</b> ${esc(m.text)}</div>`).join('')}</div>`:''}
  </div>`;
 } else live.innerHTML='';
 const box=document.getElementById('sessions');
 box.innerHTML='';
 const list=st.sessions||[];
 document.getElementById('empty').hidden=!!(list.length||st.live);
 for(const s of list){
  const tape=!!s.tape_mode;
  const dur=tape?(s.seconds||0):s.intervals*fpi;
  const el=document.createElement('div');el.className='card';
  el.innerHTML=`<div class="name">${esc(s.name)}${tape?' <span class="badge" style="background:#e5484d">rehearsal tape</span>':''}</div>
   <div class="meta">${tape?`${(s.players||[]).length} tape${(s.players||[]).length===1?'':'s'}`:`${s.intervals} loops`} \u00b7 ${fmtDur(dur)} \u00b7 ${fmtSize(s.bytes)}${s.bpm?' \u00b7 '+s.bpm+' bpm':''}</div>
   <div class="chips">${(s.players||[]).map(p=>`<span class="chip">${esc(p)}</span>`).join('')}</div>
   <div class="row"><a class="btn" href="/bundle/${encodeURIComponent(s.name)}${TQ}">${tape?'download tapes (.zip)':'download recording'}</a>
   <a class="btn sec" href="/tape/${encodeURIComponent(s.name)}${TQ}">open the tape</a>
   <a class="btn sec" href="/preview/${encodeURIComponent(s.name)}${TQ}" target="_blank">preview \u25b6</a></div>
   <audio controls preload="none" src="/preview/${encodeURIComponent(s.name)}${TQ}"></audio>`;
  box.appendChild(el);
 }
}
const getKey=()=>localStorage.getItem('jjkey')||'';
async function api(p,obj){
 const send=k=>fetch(p,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({key:k,...obj})});
 let r=await send(getKey());
 if(r.status===401){setHost(false);const k=prompt('host password for this session:');
   if(!k)return{error:'no key'};localStorage.setItem('jjkey',k);r=await send(k);
   if(r.status!==401)setHost(true)}
 return await r.json().catch(()=>({error:'request failed'}))
}
async function kickPlayer(nm){const r=await api('/api/kick',{name:nm});if(r.error)alert(r.error);refresh()}
async function bUpload(){const f=document.getElementById('bfile').files[0];
 if(!f)return alert('pick a .wav first');
 const r=await fetch('/api/backing/upload?key='+encodeURIComponent(getKey()),{method:'POST',body:f});
 const j=await r.json().catch(()=>({error:'upload failed'}));
 if(j.error)alert(j.error);else alert('backing loaded: '+j.seconds+' s');refresh()}
async function bToggle(playing){const r=await api('/api/backing/'+(playing?'stop':'start'),{});
 if(r.error)alert(r.error);refresh()}
async function dUpload(){const f=document.getElementById('dfile').files[0];
 if(!f)return alert('pick a .wav first');
 const s=document.getElementById('dslot').value;
 const r=await fetch('/api/deck/upload?key='+encodeURIComponent(getKey())+'&slot='+s,{method:'POST',body:f});
 const j=await r.json().catch(()=>({error:'upload failed'}));
 if(j.error)alert(j.error);refresh()}
async function dPlay(i){const r=await api('/api/deck/play',{slot:i});if(r.error)alert(r.error);refresh()}
async function dClear(i){const r=await api('/api/deck/clear',{slot:i});if(r.error)alert(r.error);refresh()}
async function mkinvite(){
 const nm=document.getElementById('iname').value.trim();
 if(!nm)return alert('give the player a name first');
 const h=parseFloat(document.getElementById('ihours').value)||24;
 const r=await api('/api/invite',{name:nm,hours:h});
 const out=document.getElementById('invout');
 if(r.error){out.innerHTML='<span style="color:#f85149">'+esc(r.error)+'</span>';return}
 const L=((r.links&&r.links.length)?r.links:[{label:'',url:r.link}])
  .map(o=>({label:o.label,url:o.url.startsWith('http')?o.url:location.origin+o.url}));
 const link=L[0].url;
 const txt='jamjar invite for '+r.name+' (one-use):\n'
  +L.map(o=>(o.label?o.label+': ':'')+o.url).join('\n');
 const row=o=>`${o.label?esc(o.label)+'<br>':''}<code style="user-select:all;font-size:12px;word-break:break-all">${esc(o.url)}</code> `
  +`<a class="btn sec" style="margin-top:4px" href="#" onclick="cpText(this.dataset.l).then(()=>{this.textContent='copied'}).catch(()=>{this.textContent='select + Ctrl+C'});return false" data-l="${esc(o.url)}">copy</a><br>`;
 out.innerHTML=`one-use invite for <b>${esc(r.name)}</b> (${h}h) &mdash; ${L.length>1?'pick one together, then send:':'send this link:'}<br>
  ${L.map(row).join('')}
  <a class="btn sec" style="margin-top:6px" target="_blank" rel="noopener" href="https://wa.me/?text=${encodeURIComponent(txt)}">WhatsApp</a>
  <a class="btn sec" style="margin-top:6px" target="_blank" rel="noopener" href="https://t.me/share/url?url=${encodeURIComponent(link)}&text=${encodeURIComponent(txt)}">Telegram</a>
  <button class="btn sec" id="ishr" style="display:none;margin-top:6px">Share…</button><br>
  <span style="display:inline-flex;gap:6px;align-items:center;margin-top:6px;flex-wrap:wrap">
   <input class="inp" id="imail" type="email" placeholder="or email it: name@band.example" style="width:250px">
   <button class="btn sec" id="imailbtn" onclick="mailinv('${r.code}')">email invite</button>
   <span id="imailst" style="font-size:12px"></span></span><br>
  <span id="qrbox" style="background:#fff;display:inline-block;padding:6px;border-radius:6px;margin-top:6px"><span style="color:#666;font-size:12px">scan on a phone</span></span>`;
 try{const q=qrcode(0,'M');q.addData(link);q.make();
  document.getElementById('qrbox').innerHTML=q.createSvgTag({cellSize:3,margin:1});}catch(e){}
 const sh=document.getElementById('ishr');
 if(navigator.share){sh.style.display='';sh.onclick=()=>navigator.share({text:txt}).catch(()=>{});}
 document.getElementById('iname').value=''
}
async function mailinv(code){
 const to=(document.getElementById('imail').value||'').trim();
 const st=document.getElementById('imailst');
 if(!to){st.textContent='enter an email first';st.style.color='#f85149';return}
 const b=document.getElementById('imailbtn');
 b.disabled=true;st.textContent='sending…';st.style.color='var(--dim)';
 const r=await api('/api/email',{code,to});
 b.disabled=false;
 if(r.error){st.textContent=r.error;st.style.color='#f85149'}
 else{st.textContent='sent ✓';st.style.color='#3fb950';document.getElementById('imail').value=''}
}
function esc(s){return String(s).replace(/[&<>\"\']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','\"':'&quot;','\'':'&#39;'}[c]))}
function cpText(t){if(navigator.clipboard&&window.isSecureContext)return navigator.clipboard.writeText(t);return new Promise(function(ok,no){try{var ta=document.createElement('textarea');ta.value=t;ta.readOnly=true;ta.style.position='fixed';ta.style.top='0';ta.style.opacity='0';document.body.appendChild(ta);ta.focus();ta.setSelectionRange(0,t.length);ta.select();var done=document.execCommand('copy');ta.remove();done?ok():no(new Error('copy blocked'))}catch(e){no(e)}})}
const k0=getKey();
if(k0){fetch('/api/unlock',{method:'POST',headers:{'content-type':'application/json'},
 body:JSON.stringify({key:k0})}).then(r=>{if(r.ok)setHost(true);else localStorage.removeItem('jjkey')}).catch(()=>{});}
updOh();
refresh();setInterval(refresh,2000);
</script></body></html>
"##;

#[cfg(test)]
mod ui_tests {

    #[test]
    fn joinpage_offers_prebuilt_downloads() {
        // first-click bandmates have NOTHING installed; both desktop cards
        // must start with a prebuilt download from the latest release.
        assert!(JOINPAGE.contains("releases/latest/download/jamjar-windows-x86_64.zip"));
        assert!(JOINPAGE.contains("releases/latest/download/jamjar-linux-x86_64.tar.gz"));
        assert!(JOINPAGE.contains("id=\"cLinux\""));
        // the standalone path is the window app on every desktop platform
        assert!(JOINPAGE.contains("jamjar-desktop.exe"));
        assert!(JOINPAGE.contains("./jamjar-desktop --url"));
        assert!(JOINPAGE.contains("id=\"jamlink\""));
        assert!(JAMPAGE.contains("/jam.js") && JAMPAGE.contains("id=\"go\""));
        // insecure origins get a visible heads-up BEFORE joining
        assert!(JAMPAGE.contains("isSecureContext") && JAMPAGE.contains("id=\"warn\""));
    }

    #[test]
    fn jamjs_degrades_without_secure_context() {
        // navigator.mediaDevices is UNDEFINED on plain-http non-localhost
        // origins; calling it threw synchronously and stranded the page on
        // "syncing clocks\u2026". The status must advance to the session line
        // before capture is attempted, and every mic failure must degrade to
        // listen-only via the shared guard.
        let js = include_str!("../assets/jam.js");
        assert!(js.contains("micDenied"), "mic guard missing");
        assert!(
            js.contains("isSecureContext"),
            "insecure-origin hint missing"
        );
        let in_session = js.find("'in session as '").expect("status line missing");
        let capture = js.find("startCapture();").expect("capture call missing");
        assert!(
            in_session < capture,
            "capture may strand the join status again"
        );
    }

    #[test]
    fn copy_buttons_work_over_plain_http() {
        // navigator.clipboard only exists on https/localhost; LAN users hit
        // http://<ip>, so BOTH pages must route copies through the fallback.
        assert!(PAGE.contains("cpText") && PAGE.contains("execCommand"));
        assert!(JOINPAGE.contains("cpText") && JOINPAGE.contains("execCommand"));
        assert!(PAGE.contains("cpText(this.dataset.l)"));
    }
    use super::*;

    #[test]
    fn escapers_cover_js_string_quotes() {
        // Names ride inside onclick JS strings; both escapers must map
        // ' too, else a hostile player name executes in the host console
        // and reads the localStorage key.
        assert!(PAGE.contains("&#39;"), "esc table lost &#39;");
        assert!(esc_html("a'b").contains("&#39;"));
        assert!(esc_html("a\"b").contains("&quot;"));
    }
    use crate::{build_hub, create_invite};
    use jamjar_engine::{stems::StemWriter, Grid};

    fn mk_session(dir: &std::path::Path) {
        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let fpi = grid.frames_per_interval() as usize;
        let sw = StemWriter::new(dir).unwrap();
        sw.write_interval("alice", &grid, 0, &vec![0.1f32; fpi])
            .unwrap();
        sw.write_interval("alice", &grid, 1, &vec![0.1f32; fpi])
            .unwrap();
        std::fs::write(
            dir.join("session.json"),
            serde_json::json!({"app":"jamjar","version":2,"bpm":120,"bpi":4,
                "sample_rate":48000,"frames_per_interval":96000,"t0_millis":0,
                "players":["alice"]})
            .to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn invite_pushes_telegram_message() {
        use std::io::{Read, Write};
        // dummy Telegram API: capture the one POST it receives
        let lst = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = lst.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = lst.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(300)));
                let mut acc = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                }
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
                let _ = tx.send(String::from_utf8_lossy(&acc).to_string());
            }
        });
        use crate::{build_hub_tg, Tg};
        let dir = std::env::temp_dir()
            .join(format!("jjtg-{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let hub = build_hub_tg(
            &dir,
            "secret",
            120.0,
            4,
            96_000,
            Some(Tg {
                token: "tok".into(),
                chat: "4242".into(),
                api: format!("http://127.0.0.1:{port}"),
            }),
            None,
            "https://jam.example".into(),
            false,
            false,
            false,
            false,
        )
        .unwrap();
        let (status, _) = post(
            &hub,
            "/api/invite",
            r#"{"key":"secret","name":"sax","hours":2}"#,
        )
        .await;
        assert_eq!(status, 200);
        let req = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("telegram POST arrived");
        assert!(req.starts_with("POST /bottok/sendMessage"), "{req}");
        assert!(req.contains("4242"), "chat id in body");
        assert!(req.contains("https://jam.example/join?"), "absolute link");
        assert!(req.contains("sax"), "player name");
    }

    #[test]
    fn valid_email_shape() {
        assert!(crate::valid_email("a@b.co"));
        assert!(crate::valid_email(" guitar.bob@band.example "));
        assert!(!crate::valid_email("a@b")); // no dot in domain
        assert!(!crate::valid_email("a b@x.co"));
        assert!(!crate::valid_email("@x.co"));
        assert!(!crate::valid_email("a@@x.co"));
        assert!(!crate::valid_email("a@x.co,x@y.org")); // bulk stuffing
    }

    #[test]
    fn invite_mail_carries_link_and_once_rule() {
        let links = vec![(
            "Record a song".to_string(),
            "https://jam.test/join?t=abc".to_string(),
        )];
        let (subject, body) = crate::invite_mail("sax", &links, 3);
        assert!(subject.contains("sax"));
        assert!(body.contains("https://jam.test/join?t=abc"));
        assert!(body.contains("once"));
        assert!(body.contains("3 h"));
    }

    #[test]
    fn invite_links_both_hubs_offer_both_rooms() {
        let one = crate::invite_links(
            "https://jam.test",
            "1.2.3.4:9",
            "c1",
            "sax",
            false,
            false,
            false,
        );
        assert_eq!(one.len(), 1, "grid hub: one honest link");
        let jam = crate::invite_links(
            "https://jam.test",
            "1.2.3.4:9",
            "c1",
            "sax",
            true,
            false,
            false,
        );
        assert_eq!(jam.len(), 1, "jam hub: one honest link");
        assert!(
            !jam[0].1.contains("m="),
            "single-mode hubs need no picker param"
        );
        let both = crate::invite_links(
            "https://jam.test",
            "1.2.3.4:9",
            "c1",
            "sax",
            false,
            true,
            false,
        );
        assert_eq!(both.len(), 2);
        assert!(
            both[0].1.contains("/jam?") && both[0].1.contains("&m=jam"),
            "tap-and-fold link"
        );
        assert!(both[1].1.contains("/join?") && both[1].1.contains("&m=record"));
    }

    #[test]
    fn invite_ui_offers_telegram_and_email() {
        assert!(PAGE.contains("t.me/share/url"), "telegram share row");
        assert!(PAGE.contains("mailinv(") && PAGE.contains("id=\"imail\""));
    }

    #[tokio::test]
    async fn email_invite_posts_to_dummy_provider() {
        use std::io::{Read, Write};
        let lst = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = lst.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = lst.accept() {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(300)));
                let mut acc = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                }
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
                let _ = tx.send(String::from_utf8_lossy(&acc).to_string());
            }
        });
        use crate::{build_hub_tg, Mail};
        let dir = std::env::temp_dir()
            .join(format!("jjmail-{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let hub = build_hub_tg(
            &dir,
            "secret",
            120.0,
            4,
            96_000,
            None,
            Some(Mail {
                from: "jam@hub.test".into(),
                key: "mk".into(),
                api: format!("http://127.0.0.1:{port}"),
            }),
            "https://jam.example".into(),
            false,
            false,
            false,
            false,
        )
        .unwrap();
        let (status, body) = post(
            &hub,
            "/api/invite",
            r#"{"key":"secret","name":"sax","hours":2}"#,
        )
        .await;
        assert_eq!(status, 200);
        let code = serde_json::from_str::<serde_json::Value>(&body).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, body) = post(
            &hub,
            "/api/email",
            &format!(r#"{{"key":"secret","code":"{code}","to":"so@ad.example"}}"#),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let req = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("provider POST arrived");
        assert!(req.starts_with("POST "), "{req}");
        assert!(req.contains("Bearer mk"), "bearer key sent");
        assert!(req.contains("so@ad.example"), "recipient in body");
        assert!(req.contains("jam@hub.test"), "from in body");
        assert!(req.contains(&code), "invite code rides in the link");
        // same code is now still pending (email does NOT spend it) — but a
        // fresh unknown code must 404, and junk addresses must 400
        let (status, _) = post(
            &hub,
            "/api/email",
            r#"{"key":"secret","code":"nosuchcode","to":"so@ad.example"}"#,
        )
        .await;
        assert_eq!(status, 404);
        let (status, _) = post(
            &hub,
            "/api/email",
            r#"{"key":"secret","code":"nosuchcode","to":"not an email"}"#,
        )
        .await;
        assert_eq!(status, 400, "address checked before lookup");
    }

    #[tokio::test]
    async fn session_browser_finds_tapes_in_both_layouts() {
        // regression: the live tape vanished whenever its dir was NOT a
        // sibling of hub.dir - Docker pins --dir /data (no usable sibling
        // above the filesystem root; tapes would land outside the volume),
        // and builds before the sibling fix wrote them INSIDE the hub dir.
        // The scanner must find manifests in the parent library AND inside
        // hub.dir, and must never mistake a player lane for a session.
        let root = std::env::temp_dir().join(format!("jjtapelayout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cur = root.join("room");
        std::fs::create_dir_all(&cur).unwrap();
        mk_session(&cur);
        let sib = root.join("live-111");
        std::fs::create_dir_all(&sib).unwrap();
        mk_session(&sib);
        let inside = cur.join("live-222");
        std::fs::create_dir_all(&inside).unwrap();
        mk_session(&inside);
        // a player lane inside the current session: no manifest, stays hidden
        std::fs::create_dir_all(cur.join("bob")).unwrap();
        let hub = build_hub(cur.to_str().unwrap(), "tok", 120.0, 4).unwrap();

        let (st, _, body) = route(&hub, "GET", "/api/state", b"", "127.0.0.1:0", "testip").await;
        assert_eq!(st, 200);
        let j: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = j["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"live-111"), "sibling tape gone: {names:?}");
        assert!(names.contains(&"live-222"), "in-dir tape gone: {names:?}");
        assert!(!names.contains(&"bob"), "player dir posed as a session");

        // both layouts resolve for the tape page itself
        for n in ["live-111", "live-222"] {
            let (st, _, _) = route(
                &hub,
                "GET",
                &format!("/tape/{n}"),
                b"",
                "127.0.0.1:0",
                "testip",
            )
            .await;
            assert_eq!(st, 200, "tape page {n}");
            let (st, _, _) = route(
                &hub,
                "GET",
                &format!("/api/session/{n}"),
                b"",
                "127.0.0.1:0",
                "testip",
            )
            .await;
            assert_eq!(st, 200, "session json {n}");
        }
    }

    #[tokio::test]
    async fn email_invite_off_by_default() {
        let dir = std::env::temp_dir()
            .join(format!("jjmail0-{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let hub = crate::build_hub(&dir, "secret", 120.0, 4).unwrap();
        let (status, body) = post(
            &hub,
            "/api/email",
            r#"{"key":"secret","code":"x","to":"so@ad.example"}"#,
        )
        .await;
        assert_eq!(status, 400);
        assert!(body.contains("--mail-key"), "tells the host the flag");
    }

    #[tokio::test]
    async fn ui_routes() {
        let root = std::env::temp_dir().join(format!("jjui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cur = root.join("uicurr");
        std::fs::create_dir_all(&cur).unwrap();
        mk_session(&cur);
        // a sibling recorded session must be picked up too
        let rec = root.join("oldjam");
        std::fs::create_dir_all(&rec).unwrap();
        mk_session(&rec);
        let hub = build_hub(cur.to_str().unwrap(), "tok", 120.0, 4).unwrap();

        let (st, _, body) = route(&hub, "GET", "/", b"", "127.0.0.1:0", "testip").await;
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&body).contains("<title>jamjar"));

        let (st, _, body) = route(&hub, "GET", "/api/state", b"", "127.0.0.1:0", "testip").await;
        let j: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(st, 200);
        assert_eq!(j["live"]["name"], "uicurr");
        assert_eq!(j["live"]["intervals"], 2);
        let names: Vec<_> = j["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"oldjam".to_string()), "{names:?}");

        // traversal and junk names are refused, never resolved
        for bad in [
            "/bundle/..%2f..%2fetc",
            "/bundle/../uicurr",
            "/preview/%2e%2e",
            "/bundle/a%00b",
        ] {
            let (st, _, _) = route(&hub, "GET", bad, b"", "127.0.0.1:0", "testip").await;
            assert!(st == 400 || st == 404, "{bad} -> {st}");
        }

        // on-demand packaging produces a real zip + preview
        let (st, _, body) =
            route(&hub, "GET", "/bundle/uicurr", b"", "127.0.0.1:0", "testip").await;
        assert_eq!(st, 200);
        assert_eq!(&body[..2], b"PK", "zip magic");
        let (st, ct, _) = route(&hub, "GET", "/preview/uicurr", b"", "127.0.0.1:0", "testip").await;
        assert_eq!((st, ct), (200, "audio/wav"));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn tape_endpoints() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tape-test");
        std::fs::remove_dir_all(&root).ok();
        let cur = root.join("uicurr");
        std::fs::create_dir_all(&cur).unwrap();
        mk_session(&cur);
        // a second, sparser player: one real stem at take 1
        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let sw = StemWriter::new(&cur).unwrap();
        sw.write_interval(
            "bob",
            &grid,
            1,
            &vec![0.1f32; grid.frames_per_interval() as usize],
        )
        .unwrap();
        let hub = build_hub(cur.to_str().unwrap(), "tok", 120.0, 4).unwrap();

        let r = route(&hub, "GET", "/api/session/uicurr", b"", "127.0.0.1:0", "t").await;
        assert_eq!(r.0, 200);
        let j: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        assert_eq!(j["live"], true);
        assert_eq!(j["intervals"], 2);
        let by: std::collections::HashMap<String, serde_json::Value> = j["players"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["name"].as_str().unwrap().to_string(), p["runs"].clone()))
            .collect();
        assert_eq!(by["alice"].to_string(), "[[0,2]]", "alice runs: {by:?}");
        assert_eq!(by["bob"].to_string(), "[[1,1]]", "bob runs: {by:?}");
        assert_eq!(j["notes"].as_array().unwrap().len(), 0);
        // other sessions 404 cleanly
        let r = route(&hub, "GET", "/api/session/nope", b"", "127.0.0.1:0", "t").await;
        assert_eq!(r.0, 404);

        let r = route(
            &hub,
            "GET",
            "/api/session/uicurr/wav/alice/1",
            b"",
            "127.0.0.1:0",
            "t",
        )
        .await;
        assert_eq!((r.0, r.1), (200, "audio/wav"));
        assert_eq!(&r.2[..4], b"RIFF", "stem is a real wav");
        for bad in [
            "/api/session/uicurr/wav/alice/7",  // no such take
            "/api/session/uicurr/wav/alice/-1", // not digits
            "/api/session/uicurr/wav/../sess",  // traversal player
            "/api/session/uicurr/wav/bob/1x",   // junk take
        ] {
            let r = route(&hub, "GET", bad, b"", "127.0.0.1:0", "t").await;
            assert!(r.0 == 400 || r.0 == 404, "{bad} -> {}", r.0);
        }

        // notes: pin, list, validate
        let ok = route(
            &hub,
            "POST",
            "/api/session/uicurr/notes",
            br#"{"by":"ana","take":2,"text":"circle this one"}"#,
            "127.0.0.1:0",
            "t",
        )
        .await;
        assert_eq!(ok.0, 200, "pin failed: {}", String::from_utf8_lossy(&ok.2));
        for bad in [
            r#"{"take":1}"#,               // no text
            r#"{"take":"x","text":"hi"}"#, // take must be a number
            r#"{"text":"hi"}"#,            // no take
        ] {
            let r = route(
                &hub,
                "POST",
                "/api/session/uicurr/notes",
                bad.as_bytes(),
                "127.0.0.1:0",
                "t",
            )
            .await;
            assert_eq!(r.0, 400, "{bad} -> {}", r.0);
        }
        let r = route(&hub, "GET", "/api/session/uicurr", b"", "127.0.0.1:0", "t").await;
        let j: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        let notes = j["notes"].as_array().unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0]["by"], "ana");
        assert_eq!(notes[0]["take"], 2);
        // junk author names degrade to guest, not to rejection
        route(
            &hub,
            "POST",
            "/api/session/uicurr/notes",
            br#"{"by":"../x","take":1,"text":"<b>hi</b>"}"#,
            "127.0.0.1:0",
            "t",
        )
        .await;
        let r = route(&hub, "GET", "/api/session/uicurr", b"", "127.0.0.1:0", "t").await;
        let j: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        assert_eq!(j["notes"][1]["by"], "guest");

        // the page + its script are served for any name (data is fetched)
        let r = route(&hub, "GET", "/tape/uicurr", b"", "127.0.0.1:0", "t").await;
        assert_eq!(r.0, 200);
        assert!(String::from_utf8_lossy(&r.2).contains("the tape"));
        let r = route(&hub, "GET", "/tape.js", b"", "127.0.0.1:0", "t").await;
        assert_eq!((r.0, r.1), (200, "text/javascript; charset=utf-8"));
        assert!(String::from_utf8_lossy(&r.2).contains("/api/session/"));

        // notes ship inside the bundle zip
        let r = route(&hub, "GET", "/bundle/uicurr", b"", "127.0.0.1:0", "t").await;
        assert_eq!(r.0, 200);
        let cursor = std::io::Cursor::new(&r.2);
        let z = zip::ZipArchive::new(cursor).unwrap();
        let names: Vec<String> = z.file_names().map(|s| s.to_string()).collect();
        assert!(names.contains(&"notes.json".to_string()), "{names:?}");

        std::fs::remove_dir_all(&root).ok();
    }

    async fn post(hub: &Hub, path: &str, body: &str) -> (u16, String) {
        post_ip(hub, path, body, "127.0.0.1:0").await
    }

    #[tokio::test]
    async fn private_mode_puts_the_library_behind_the_key() {
        use crate::build_hub_tg;
        let dir = std::env::temp_dir()
            .join(format!("jjpriv{}", now_millis()))
            .to_string_lossy()
            .to_string();
        let hub = build_hub_tg(
            &dir,
            "sectok",
            120.0,
            4,
            96_000,
            None,
            None,
            String::new(),
            false,
            false,
            false,
            true,
        )
        .unwrap();
        // front door: a locked visitor sees the key page, the key unlocks
        let r = route(&hub, "GET", "/", b"", "127.0.0.1:0", "t").await;
        assert!(String::from_utf8_lossy(&r.2).contains("this jam is private"));
        let r = route(&hub, "GET", "/?t=sectok", b"", "127.0.0.1:0", "t").await;
        assert!(!String::from_utf8_lossy(&r.2).contains("this jam is private"));

        // state: index withheld from locked callers, full for the key
        let r = route(&hub, "GET", "/api/state", b"", "127.0.0.1:0", "t").await;
        let j: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        assert_eq!(j["private"], serde_json::json!(true));
        assert_eq!(j["auth"], serde_json::json!(false));
        assert_eq!(j["sessions"].as_array().unwrap().len(), 0);
        let r = route(&hub, "GET", "/api/state?t=sectok", b"", "127.0.0.1:0", "t").await;
        let j: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        assert_eq!(j["auth"], serde_json::json!(true));

        // downloads, tape pages and tape data all refuse a missing/wrong key
        for p in [
            "/bundle/somesess",
            "/preview/somesess",
            "/api/session/somesess",
        ] {
            let r = route(&hub, "GET", p, b"", "127.0.0.1:0", "t").await;
            assert_eq!(r.0, 401, "{p} must refuse anonymous reads");
            let r = route(&hub, "GET", &format!("{p}?t=nope"), b"", "127.0.0.1:0", "t").await;
            assert_eq!(r.0, 401, "{p} must refuse a wrong key");
        }
        let r = route(&hub, "GET", "/tape/somesess", b"", "127.0.0.1:0", "t").await;
        assert!(String::from_utf8_lossy(&r.2).contains("this jam is private"));
        // but the right key gets real answers (404 = known path, past the gate)
        let r = route(
            &hub,
            "GET",
            "/bundle/somesess?t=sectok",
            b"",
            "127.0.0.1:0",
            "t",
        )
        .await;
        assert_ne!(r.0, 401);
        // the live room itself is untouched: players join over WS with the
        // key in the join message; the page and its assets stay public
        let r = route(&hub, "GET", "/jam.js", b"", "127.0.0.1:0", "t").await;
        assert_eq!(r.0, 200);
        std::fs::remove_dir_all(&dir).ok();
    }

    async fn post_ip(hub: &Hub, path: &str, body: &str, ip: &str) -> (u16, String) {
        let (st, _, b) = route(hub, "POST", path, body.as_bytes(), "127.0.0.1:9443", ip).await;
        (st, String::from_utf8_lossy(&b).into_owned())
    }

    #[tokio::test]
    async fn repeated_wrong_keys_get_the_ip_blocked() {
        let hub = build_hub(
            &std::env::temp_dir()
                .join(format!("jjrl{}", std::process::id()))
                .to_string_lossy(),
            "rltok",
            120.0,
            4,
        )
        .unwrap();
        hub.guard.set_test();
        for _ in 0..2 {
            let (st, _) = post_ip(&hub, "/api/unlock", r#"{"key":"nope"}"#, "9.9.9.9").await;
            assert_eq!(st, 401);
        }
        let (st, body) = post_ip(&hub, "/api/unlock", r#"{"key":"rltok"}"#, "9.9.9.9").await;
        assert_eq!(
            st, 429,
            "blocked ip refused even with the right key: {body}"
        );
        let (st, _) = post_ip(&hub, "/api/unlock", r#"{"key":"rltok"}"#, "8.8.8.8").await;
        assert_eq!(st, 200, "other ips unaffected");
    }

    #[tokio::test]
    async fn invite_kick_and_join_page() {
        let hub = build_hub(
            &std::env::temp_dir()
                .join(format!("jjapi{}", std::process::id()))
                .to_string_lossy(),
            "apitok",
            120.0,
            4,
        )
        .unwrap();
        // host key gate
        let (st, _) = post(&hub, "/api/invite", r#"{"key":"wrong","name":"dave"}"#).await;
        assert_eq!(st, 401);
        // unlock endpoint mirrors the gate: wrong 401, right 200
        let (st, _) = post(&hub, "/api/unlock", r#"{"key":"wrong"}"#).await;
        assert_eq!(st, 401);
        let (st, body) = post(&hub, "/api/unlock", r#"{"key":"apitok"}"#).await;
        assert_eq!(st, 200);
        assert!(body.contains("true"));
        // create an invite for dave
        let (st, body) = post(&hub, "/api/invite", r#"{"key":"apitok","name":"dave"}"#).await;
        assert_eq!(st, 200, "{body}");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        let code = j["code"].as_str().unwrap().to_string();
        assert_eq!(code.len(), 10);
        assert!(j["link"].as_str().unwrap().contains("/join?u="));
        // the invite store is exactly what the API handed out:
        assert!({
            let r = hub.room.lock().await;
            r.invites
                .get(&code)
                .map(|(p, _)| p == "dave")
                .unwrap_or(false)
        });
        let code2 = create_invite(&hub, "eva", 1.0).await.unwrap();
        assert_ne!(code, code2);
        assert_eq!(create_invite(&hub, "bad name!", 1.0).await, None);
        // kick needs the key; ghost player is a 404
        let (st, _) = post(&hub, "/api/kick", r#"{"key":"x","name":"dave"}"#).await;
        assert_eq!(st, 401);
        // revoke the unspent invite
        let (st, body) = post(
            &hub,
            "/api/revoke",
            &format!(r#"{{"key":"apitok","code":"{code2}"}}"#),
        )
        .await;
        assert_eq!(st, 200);
        assert!(body.contains("true"));
        // join page: good link renders, hostile link refused, injection escaped
        let (st, _, b) = route(
            &hub,
            "GET",
            "/join?u=jam.example:9443&t=qwertyuiop&n=dave",
            b"",
            "x",
            "testip",
        )
        .await;
        assert_eq!(st, 200);
        let page = String::from_utf8(b).unwrap();
        assert!(page.contains("jam.example:9443") && page.contains("qwertyuiop"));
        assert!(
            page.contains("jamjar://join?u="),
            "no one-click handler link"
        );
        let (st, _, _) = route(
            &hub,
            "GET",
            "/join?u=evil.com/%2Fx/&t=short",
            b"",
            "x",
            "testip",
        )
        .await;
        assert_eq!(st, 400);
        let (st, _, b) = route(
            &hub,
            "GET",
            "/join?u=a.b:1&t=qwertyuiop&n=%3Cscript%3E",
            b"",
            "x",
            "testip",
        )
        .await;
        assert_eq!(st, 200); // bad name falls back, page renders
        let page = String::from_utf8(b).unwrap();
        assert!(page.contains("NAME=\"\""), "injected name leaked: {page}");
    }
}
