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

use crate::{Hub, now_millis};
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
) -> io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let hub = hub.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            match tls {
                Some(a) => {
                    if let Ok(s) = a.accept(stream).await {
                        handle(HttpFront::Tls(Box::new(s)), hub).await
                    }
                }
                None => handle(HttpFront::Plain(stream), hub).await,
            }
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
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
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

async fn handle<S>(mut stream: S, hub: Arc<Hub>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // read the request head only; a GET line + headers fits easily in 4 KiB
    let mut buf = vec![0u8; 4096];
    let mut filled = 0;
    let head = loop {
        let n = match stream.read(&mut buf[filled..]).await {
            Ok(0) => return,
            Ok(n) => n,
            Err(_) => return,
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
        (Some(m), Some(p)) => (m, p),
        _ => return,
    };
    if method != "GET" {
        return respond(&mut stream, 405, "text/plain", b"GET only").await;
    }
    let (status, ctype, body) = route(&hub, path).await;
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
pub async fn route(hub: &Hub, path: &str) -> (u16, &'static str, Vec<u8>) {
    match path {
        "/" | "/index.html" => (200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
        "/api/state" => (200, "application/json", state_json(hub).await),
        p if p.starts_with("/bundle/") => bundle(hub, &p["/bundle/".len()..]).await,
        p if p.starts_with("/preview/") => {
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
fn session_file(hub: &Hub, name: &str) -> Option<std::path::PathBuf> {
    if !valid_name(name) {
        return None;
    }
    let cur = std::path::Path::new(&hub.dir);
    if name == cur.file_name()?.to_string_lossy() {
        return Some(cur.to_path_buf());
    }
    let p = cur.parent()?.join(name);
    // must be a direct child directory that actually holds a session
    (p.is_dir() && p.join("session.json").exists()).then_some(p)
}

async fn state_json(hub: &Hub) -> Vec<u8> {
    let cur = std::path::Path::new(&hub.dir);
    let root = cur.parent().unwrap_or(cur);
    let cur_name = cur
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut sessions = Vec::new();
    // recorded sessions = child dirs of the root that hold manifests;
    // the currently recording session shows as `live`, not duplicated here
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
    // current session (live): read its own manifest
    let (live_players, mut live) = (
        hub.room.lock().await.players.clone(),
        session_info(cur, &cur_name, true),
    );
    if let Some(l) = live.as_mut() {
        // live players list wins over the last-written manifest
        if let Some(obj) = l.as_object_mut() {
            obj.insert("players".into(), serde_json::json!(live_players));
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
        "grid": grid,
        "sessions": sessions,
    })
    .to_string()
    .into_bytes()
}

/// Gather manifest + stem stats for one session dir; None if not a session.
fn session_info(dir: &std::path::Path, name: &str, live: bool) -> Option<serde_json::Value> {
    let manifest: serde_json::Value =
        std::fs::read_to_string(dir.join("session.json"))
            .ok()?
            .parse()
            .ok()?;
    // players with at least one interval file on disk
    let mut players: Vec<String> = Vec::new();
    let mut intervals = 0u64;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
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
    }))
}

async fn bundle(hub: &Hub, name: &str) -> (u16, &'static str, Vec<u8>) {
    let Some(dir) = session_file(hub, name) else {
        return (400, "text/plain", b"invalid session name".to_vec());
    };
    let zip_path = std::path::Path::new(&hub.dir)
        .parent()
        .map(|p| p.join(format!("{name}.zip")))
        .unwrap_or_else(|| dir.join(format!("{name}.zip")));
    // reuse the zip if it is newer than the newest interval file
    let fresh = zip_path.metadata().ok().map(|zm| {
        let newest = newest_interval(&dir);
        zm.modified()
            .map(|zt| newest.map(|nt| zt >= nt).unwrap_or(true))
            .unwrap_or(false)
    });
    if !matches!(fresh, Some(true)) {
        // packaging is CPU-bound but sub-second for typical jams; the UI
        // is host-facing, so a blocking rebuild on request is acceptable.
        let out = std::path::Path::new(&hub.dir)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from(&hub.dir));
        let sess = dir.clone();
        let done = tokio::task::spawn_blocking(move || {
            jamjar_hub::package::package(
                &sess,
                std::path::Path::new(&out),
                &jamjar_hub::package::BundleOpts::default(),
            )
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
                            newest = Some(newest.map(|n: std::time::SystemTime| n.max(t)).unwrap_or(t));
                        }
                    }
                }
            }
        }
    }
    newest
}

const PAGE: &str = r##"<!doctype html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>jamjar</title>
<style>
 :root{--bg:#0d1117;--card:#161b22;--bd:#30363d;--tx:#e6edf3;--dim:#8b949e;--acc:#f778ba;--ok:#3fb950}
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
 .name{font-weight:600;display:flex;align-items:center;gap:8px;margin-bottom:2px;word-break:break-all}
 .badge{font:600 10px/1 system-ui;padding:3px 7px;border-radius:99px;background:#1f6f2f;color:#c8ffc8;text-transform:uppercase;letter-spacing:.6px}
 .meta{color:var(--dim);font-size:12.5px;margin-bottom:10px}
 .chips{display:flex;flex-wrap:wrap;gap:6px;margin-bottom:12px}
 .chip{background:#21262d;border:1px solid var(--bd);border-radius:99px;padding:2px 10px;font-size:12px}
 .row{display:flex;gap:8px;align-items:center}
 a.btn,a.btn:visited{display:inline-block;text-decoration:none;background:#238636;color:#fff;border-radius:6px;
   padding:6px 12px;font-size:13px;font-weight:600}
 a.btn.sec{background:#21262d;border:1px solid var(--bd);color:var(--tx);font-weight:400}
 audio{width:100%;margin-top:10px;height:32px}
 .empty{color:var(--dim);padding:40px 4px;text-align:center;border:1px dashed var(--bd);border-radius:10px;margin-top:16px}
 .playerslive{display:flex;gap:6px}
 .dot{width:8px;height:8px;border-radius:50%;background:var(--ok);display:inline-block;animation:p 1.6s infinite}
 @keyframes p{50%{opacity:.25}}
</style></head><body>
<header><h1><svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--acc);vertical-align:-3px"><path d="M4 14v-3a8 8 0 0 1 16 0v3"/><rect x="3" y="14" width="4" height="6" rx="1.5"/><rect x="17" y="14" width="4" height="6" rx="1.5"/></svg> <span>jam</span>jar</h1><div class="sub" id="gridinfo">&hellip;</div></header>
<main>
  <div id="live"></div>
  <div class="grid" id="sessions"></div>
  <div class="empty" id="empty" hidden>No recorded sessions yet &mdash; join the live room and play.</div>
</main>
<script>
const fmtDur=s=>s>=60?`${Math.floor(s/60)}m ${Math.round(s%60)}s`:`${Math.round(s)}s`;
const fmtSize=b=>b>1048576?`${(b/1048576).toFixed(1)} MB`:`${Math.round(b/1024)} KB`;
async function refresh(){
 let st;try{st=await (await fetch('/api/state')).json()}catch(e){return}
 const fpi=st.grid?60/st.grid.bpm*st.grid.bpi:2;
 document.getElementById('gridinfo').textContent=
   st.grid?`${st.grid.bpm} BPM \u00b7 ${st.grid.bpi} beats/interval`:'disconnected';
 const live=document.getElementById('live');
 if(st.live){
  const p=st.live.players||[];
  live.innerHTML=`<div class="card live" style="margin-bottom:16px">
   <div class="name">${esc(st.live.name)} <span class="badge">live</span>
    <span class="playerslive" style="margin-left:auto">${p.map(()=>'<span class="dot"></span>').join('')}</span></div>
   <div class="meta">${p.length} player${p.length===1?'':'s'} right now \u00b7 intervals recorded: ${st.live.intervals}</div>
   <div class="row"><a class="btn" href="/bundle/${encodeURIComponent(st.live.name)}">download bundle (.zip)</a></div>
  </div>`;
 } else live.innerHTML='';
 const box=document.getElementById('sessions');
 box.innerHTML='';
 const list=st.sessions||[];
 document.getElementById('empty').hidden=!!(list.length||st.live);
 for(const s of list){
  const dur=s.intervals*fpi;
  const el=document.createElement('div');el.className='card';
  el.innerHTML=`<div class="name">${esc(s.name)}</div>
   <div class="meta">${s.intervals} intervals \u00b7 ${fmtDur(dur)} \u00b7 ${fmtSize(s.bytes)}${s.bpm?' \u00b7 '+s.bpm+' bpm':''}</div>
   <div class="chips">${(s.players||[]).map(p=>`<span class="chip">${esc(p)}</span>`).join('')}</div>
   <div class="row"><a class="btn" href="/bundle/${encodeURIComponent(s.name)}">bundle .zip</a>
   <a class="btn sec" href="/preview/${encodeURIComponent(s.name)}" target="_blank">mixdown</a></div>
   <audio controls preload="none" src="/preview/${encodeURIComponent(s.name)}"></audio>`;
  box.appendChild(el);
 }
}
function esc(s){return String(s).replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]))}
refresh();setInterval(refresh,2000);
</script></body></html>
"##;

#[cfg(test)]
mod ui_tests {
    use super::*;
    use crate::build_hub;
    use jamjar_engine::{stems::StemWriter, Grid};

    fn mk_session(dir: &std::path::Path) {
        let grid = Grid { bpm: 120.0, bpi: 4, sample_rate: 48000 };
        let fpi = grid.frames_per_interval() as usize;
        let sw = StemWriter::new(dir).unwrap();
        sw.write_interval("alice", &grid, 0, &vec![0.1f32; fpi]).unwrap();
        sw.write_interval("alice", &grid, 1, &vec![0.1f32; fpi]).unwrap();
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

        let (st, _, body) = route(&hub, "/").await;
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&body).contains("<title>jamjar"));

        let (st, _, body) = route(&hub, "/api/state").await;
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
        for bad in ["/bundle/..%2f..%2fetc", "/bundle/../uicurr", "/preview/%2e%2e", "/bundle/a%00b"] {
            let (st, _, _) = route(&hub, bad).await;
            assert!(st == 400 || st == 404, "{bad} -> {st}");
        }

        // on-demand packaging produces a real zip + preview
        let (st, _, body) = route(&hub, "/bundle/uicurr").await;
        assert_eq!(st, 200);
        assert_eq!(&body[..2], b"PK", "zip magic");
        let (st, ct, _) = route(&hub, "/preview/uicurr").await;
        assert_eq!((st, ct), (200, "audio/wav"));

        std::fs::remove_dir_all(&root).ok();
    }
}
