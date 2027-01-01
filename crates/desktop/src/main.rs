//! jamjar-desktop: the standalone GUI client (eframe/egui).
//!
//!   jamjar-desktop                      open the window
//!   jamjar-desktop --probe [--url ... --token *** --name ...]
//!       headless smoke test: join, sync the clock, watch the grid and
//!       the room list for ~12 s, print a JSON report, leave. Runs
//!       without a display — this is the CI/container gate for the
//!       session code; the GUI itself needs a screen.

mod app;
mod session;

use crate::session::lk;
use session::{Handle, JoinOpts, ST_CONNECTED, ST_ERROR};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

struct Args {
    probe: bool,
    url: String,
    token: String,
    name: String,
    explicit: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        probe: false,
        url: std::env::var("JAMJAR_URL").unwrap_or_else(|_| "ws://127.0.0.1:9443".into()),
        token: std::env::var("JJ_TOKEN")
            .or_else(|_| std::env::var("JAMJAR_TOKEN"))
            .unwrap_or_else(|_| "letmein".into()),
        name: std::env::var("JAMJAR_NAME").unwrap_or_else(|_| "gui".into()),
        explicit: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--probe" => a.probe = true,
            "--url" => {
                a.url = it.next().expect("--url");
                a.explicit = true;
            }
            "--token" => {
                a.token = it.next().expect("--token");
                a.explicit = true;
            }
            "--name" => {
                a.name = it.next().expect("--name");
                a.explicit = true;
            }
            other => eprintln!("unknown arg: {other}"),
        }
    }
    // fail loud, not open (audit M1): the built-in demo key only ever rides
    // a loopback target or an explicit JJ_DEMO=1 opt-in
    if a.token == "letmein"
        && std::env::var("JJ_DEMO").is_err()
        && !(a.url.contains("127.0.0.1") || a.url.contains("localhost") || a.url.contains("[::1]"))
    {
        eprintln!(
            "jamjar-desktop: refusing the built-in demo key against {} — set \
             JJ_TOKEN/JAMJAR_TOKEN to the session key, or JJ_DEMO=1 to opt in",
            a.url
        );
        std::process::exit(2);
    }
    a
}

fn probe(a: &Args) -> Result<(), String> {
    let h = Handle::join(JoinOpts {
        url: a.url.clone(),
        token: a.token.clone(),
        name: a.name.clone(),
        input: None,
        output: None,
        ca: std::env::var("JAMJAR_CA").ok().filter(|s| !s.is_empty()),
        mix: std::sync::Arc::new(jamjar_play::PeerMix::default()),
        gate_db: None,
    });
    let started = Instant::now();
    let mut take_start = None;
    let mut take_end = 0u64;
    let mut players: Vec<String> = Vec::new();
    let mut peak_seen = 0.0f32;
    let mut report = String::new();
    let mut ok = false;
    let mut first_ok: Option<Instant> = None;
    while started.elapsed() < Duration::from_secs(12) {
        match h.status() {
            ST_ERROR => {
                let err = lk(&h.snap.err).clone().unwrap_or_default();
                println!(r#"{{"status":"error","why":{err:?}}}"#);
                return Err("session error".into());
            }
            ST_CONNECTED => {
                if let Some(c) = lk(&h.snap.clock).as_ref() {
                    let (t, _) = c.take_phase();
                    take_start.get_or_insert(t);
                    take_end = t;
                }
                let cards = lk(&h.snap.players).clone();
                if !cards.is_empty() {
                    players = cards
                        .iter()
                        .map(|c| {
                            format!(
                                r#"{{"name":{:?},"you":{},"rtt_ms":{:.1},"heard":{},"sent":{},"dropouts":{}}}"#,
                                c.name, c.you, c.rtt_ms, c.heard, c.sent, c.dropouts
                            )
                        })
                        .collect();
                }
                if let Some(au) = h.audio() {
                    let p = lk(&au).drain_peak();
                    peak_seen = peak_seen.max(p);
                }
                if h.live().is_some() {
                    // fold room: no grid clock by design — success is a
                    // jam-mode session that has actually seen a peer
                    // fold; hold a few seconds of overlap before leaving
                    let seen_peer = h
                        .live()
                        .map(|la| !lk(&la).fold_rows().is_empty())
                        .unwrap_or(false);
                    // hold six seconds AFTER the first peer lands: members
                    // that join late must still be folding when we report,
                    // and everyone reads their rows a beat before leaving
                    let at = if seen_peer {
                        *first_ok.get_or_insert_with(Instant::now)
                    } else {
                        first_ok = None;
                        continue;
                    };
                    if at.elapsed() < Duration::from_secs(6) {
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    // read the fold directly: snap.fold is a 1 s GUI
                    // snapshot and would race a roster that just landed
                    let rows: Vec<(String, u32, f64, bool)> =
                        h.live().map(|la| lk(&la).fold_rows()).unwrap_or_default();
                    let fold: Vec<String> = rows
                        .iter()
                        .map(|(name, fill_ms, jit_ms, bloomed)| {
                            format!(
                                r#"{{"name":{:?},"buf_ms":{},"jit_ms":{:.1},"bloomed":{}}}"#,
                                name, fill_ms, jit_ms, bloomed
                            )
                        })
                        .collect();
                    ok = true;
                    report = format!(
                        r#"{{"status":"folded","mode":"jam","peak_seen":{peak_seen:.5},"fold":[{}]}}"#,
                        fold.join(",")
                    );
                    break;
                }
                if take_start.is_some() && !players.is_empty() {
                    // hold 3 s so the take counter must actually advance
                    let at = *first_ok.get_or_insert_with(Instant::now);
                    if at.elapsed() < Duration::from_secs(3) {
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    let (sent, heard, dropouts) =
                        h.audio().map(|au| lk(&au).counters()).unwrap_or((0, 0, 0));
                    let muted = h
                        .audio()
                        .map(|au| lk(&au).muted.load(Ordering::Relaxed))
                        .unwrap_or(false);
                    ok = true;
                    report = format!(
                        r#"{{"status":"connected","take_start":{},"take_end":{},"grid_advanced":{},"own":{{"sent":{},"heard":{},"dropouts":{}}},"peak_seen":{peak_seen:.5},"muted":{muted},"players":[{}]}}"#,
                        take_start.unwrap_or(0),
                        take_end,
                        take_end > take_start.unwrap_or(0),
                        sent,
                        heard,
                        dropouts,
                        players.join(",")
                    );
                    break;
                }
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    h.leave();
    if ok {
        println!("{report}");
        Ok(())
    } else {
        println!(
            r#"{{"status":"timeout","why":"never saw a connected session with a room list within 12s"}}"#
        );
        Err("probe timeout".into())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a = parse_args();
    if a.probe {
        return probe(&a).map_err(|e| e.into());
    }
    // Flags are the window's config too (not only --probe's): the connect
    // fields read the environment, so export what was parsed. Without this
    // `jamjar app --url …` / `open app --args --url …` silently opened the
    // loopback defaults instead of the session.
    std::env::set_var("JAMJAR_URL", &a.url);
    std::env::set_var("JAMJAR_TOKEN", &a.token);
    std::env::set_var("JAMJAR_NAME", &a.name);
    if a.explicit {
        // an explicit --url/--token on the command line means "join this
        // session", exactly what the invite page's line promises
        std::env::set_var("JAMJAR_AUTOJOIN", "1");
    }
    let opts = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([860.0, 560.0])
            .with_min_inner_size([640.0, 430.0]),
        ..Default::default()
    };
    eframe::run_native(
        "jamjar",
        opts,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
    .map_err(|e| format!("window: {e}"))?;
    Ok(())
}
