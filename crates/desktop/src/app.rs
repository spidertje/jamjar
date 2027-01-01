//! jamjar desktop UI (prototype scope, by design): the connect bar and
//! the live room strip. Immediate mode fits what a jam actually is —
//! meters, RTTs and the grid pulse are "redraw the truth every frame".
//!
//! Text is ASCII-only and every icon is a painter shape: egui's bundled
//! fonts never tofu, whatever the OS ships (the U+23F8 lesson).

use crate::session::lk;
use crate::session::{Card, FoldRow, Handle, JoinOpts, ST_CONNECTED, ST_CONNECTING, ST_ERROR};
use eframe::egui::{self, Color32, FontId, Frame, Margin, Pos2, Rect, Stroke, Vec2};
use jamjar_play::PeerMix;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

// jamjar palette — the same language as the hub console and the tape
const BG: Color32 = Color32::from_rgb(13, 17, 23);
const PANEL: Color32 = Color32::from_rgb(22, 27, 34);
const LINE: Color32 = Color32::from_rgb(48, 54, 61);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const DIM: Color32 = Color32::from_rgb(139, 148, 158);
const GREEN: Color32 = Color32::from_rgb(63, 185, 80);
const PINK: Color32 = Color32::from_rgb(247, 120, 186);
const YELLOW: Color32 = Color32::from_rgb(210, 153, 34);
const RED: Color32 = Color32::from_rgb(248, 81, 73);

fn rtt_color(ms: f64) -> Color32 {
    if !ms.is_finite() {
        DIM
    } else if ms < 150.0 {
        GREEN
    } else if ms < 400.0 {
        YELLOW
    } else {
        RED
    }
}

/// pre-flight line probe outcome: (average ms, jitter ms) or why not
type PrefResult = Result<(f64, f64), String>;

/// input noise gate ladder; index 0 = off (applies on the next Join)
const GATES: [(&str, Option<f64>); 7] = [
    ("gate off", None),
    ("gate -70", Some(-70.0)),
    ("gate -60", Some(-60.0)),
    ("gate -50", Some(-50.0)),
    ("gate -45", Some(-45.0)),
    ("gate -40", Some(-40.0)),
    ("gate -35", Some(-35.0)),
];

/// dBFS from linear peak, clamped for meters.
fn dbfs(peak: f32) -> f32 {
    (20.0 * peak.max(1e-7f32).log10()).clamp(-60.0, 0.0)
}

pub struct App {
    url: String,
    token: String,
    name: String,
    inputs: Vec<String>,
    outputs: Vec<String>,
    in_sel: usize, // index into inputs; 0 = system default
    out_sel: usize,
    sess: Option<Arc<Handle>>,
    /// per-player local mix, shared with the session thread (survives a
    /// Leave/Join of the same band)
    mix: Arc<PeerMix>,
    cfg_gate: usize,
    cfg_auto: bool,
    /// last jams, newest first: (url, token, name)
    recents: Vec<(String, String, String)>,
    chat_in: String,
    /// stable widget id (egui 0.38: unique once, kept for the app's life)
    chat_id: egui::Id,
    /// set by the C key; consumed the frame the chat box grabs focus
    chat_focus: bool,
    /// "hear myself" window end (soundcheck button + countdown)
    check_end: Option<std::time::Instant>,
    /// auto-reconnect: backoff attempt count + next retry instant
    attempt: u32,
    retry_at: Option<std::time::Instant>,
    /// pressing Leave opts out of reconnecting until the next Join
    user_left: bool,
    /// pre-flight line test
    pref_busy: bool,
    pref: Arc<std::sync::Mutex<Option<PrefResult>>>,
    /// Headless frame grab: JAMJAR_SHOT=/path writes a PNG of the window via
    /// GL readback `JAMJAR_SHOT_AFTER` seconds after launch. For docs and CI
    /// artifacts on machines with a window server but no interactive
    /// screencapture (unattended Mac runs).
    shot_path: Option<std::path::PathBuf>,
    shot_after: f64,
    born: std::time::Instant,
    shot_done: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = PANEL;
        v.faint_bg_color = PANEL;
        v.override_text_color = Some(TEXT);
        v.selection.bg_fill = PINK.lerp_to_gamma(PANEL, 0.6);
        v.widgets.inactive.weak_bg_fill = PANEL;
        v.widgets.hovered.weak_bg_fill = PANEL.linear_multiply(1.25);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
        cc.egui_ctx.set_visuals(v);
        let mut app = Self {
            url: std::env::var("JAMJAR_URL").unwrap_or_else(|_| "ws://127.0.0.1:9443".into()),
            token: std::env::var("JAMJAR_TOKEN").unwrap_or_default(),
            name: std::env::var("JAMJAR_NAME").unwrap_or_default(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            in_sel: 0,
            out_sel: 0,
            sess: None,
            mix: Arc::new(PeerMix::default()),
            cfg_gate: 0,
            cfg_auto: true,
            recents: Vec::new(),
            chat_in: String::new(),
            chat_id: egui::Id::unique("jamjar-chat"),
            chat_focus: false,
            check_end: None,
            attempt: 0,
            retry_at: None,
            user_left: true,
            pref_busy: false,
            pref: Arc::new(std::sync::Mutex::new(None)),
            shot_path: std::env::var("JAMJAR_SHOT")
                .ok()
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from),
            shot_after: std::env::var("JAMJAR_SHOT_AFTER")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(12.0),
            born: std::time::Instant::now(),
            shot_done: false,
        };
        // remembered jams + settings from ~/.jamjar/desktop.cfg
        let (recents, gate, auto) = Self::load_cfg();
        app.recents = recents;
        app.cfg_gate = gate.min(GATES.len() - 1);
        app.cfg_auto = auto;
        if app.name.trim().is_empty() {
            if let Some(r) = app.recents.first() {
                // last time, unless the environment said otherwise
                if std::env::var("JAMJAR_URL").is_err() {
                    app.url = r.0.clone();
                }
                if std::env::var("JAMJAR_TOKEN").is_err() {
                    app.token = r.1.clone();
                }
                app.name = r.2.clone();
            }
        }
        app.rescan();
        // zero-click bandmate flow: with JAMJAR_AUTOJOIN=1 (and URL/TOKEN
        // env, e.g. from ~/.jamjar/config.env) the window joins on launch.
        if std::env::var("JAMJAR_AUTOJOIN").is_ok_and(|v| v == "1") && !app.url.trim().is_empty() {
            app.join();
        }
        app
    }

    fn rescan(&mut self) {
        let mk = |input: bool| -> Vec<String> {
            let dflt = jamjar_play::default_name(input);
            jamjar_play::device_list(input)
                .unwrap_or_default()
                .iter()
                .enumerate()
                .map(|(i, d)| jamjar_play::device_name(d, i))
                .map(|n| {
                    if Some(&n) == dflt.as_ref() {
                        format!("{n}  (default)")
                    } else {
                        n
                    }
                })
                .collect()
        };
        self.inputs = mk(true);
        self.outputs = mk(false);
    }

    /// Encode a screenshot callback image (top-down RGBA) into a PNG file.
    fn write_shot(path: &std::path::Path, img: &egui::ColorImage) -> Result<(), String> {
        let mut rgba = Vec::with_capacity(img.pixels().len() * 4);
        for px in img.pixels() {
            rgba.extend_from_slice(&px.to_array());
        }
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut enc =
            png::Encoder::new(file, img.resolution()[0] as u32, img.resolution()[1] as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn status_dot(ui: &mut egui::Ui, sess: Option<&Arc<Handle>>) {
        let (color, label) = match sess {
            Some(h) => match h.status() {
                ST_CONNECTING => (YELLOW, "connecting..."),
                ST_CONNECTED => (GREEN, "in session"),
                ST_ERROR => (RED, "disconnected"),
                _ => (DIM, "idle"),
            },
            None => (DIM, "not joined"),
        };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), egui::Sense::hover());
        let c = Pos2::new(rect.center().x, rect.center().y);
        ui.painter().circle_filled(c, 5.0, color);
        ui.label(label);
    }

    fn join(&mut self) {
        let name = if self.name.trim().is_empty() {
            "player".to_string()
        } else {
            self.name.trim().to_string()
        };
        let clean = |s: Option<String>| s.map(|s| s.replace("  (default)", ""));
        // selection index 0 = system default (None); 1.. = devices[i-1]
        let (inp, outp) = (
            self.inputs.get(self.in_sel.saturating_sub(1)).cloned(),
            self.outputs.get(self.out_sel.saturating_sub(1)).cloned(),
        );
        let url = self.url.trim().to_string();
        // remember this jam (newest first, deduped) - reconnecting to a
        // band should never mean retyping an invite
        self.recents.retain(|r| !(r.0 == url && r.2 == name));
        self.recents
            .insert(0, (url.clone(), self.token.clone(), name.clone()));
        self.recents.truncate(8);
        self.save_cfg();
        self.user_left = false;
        self.attempt = 0;
        self.retry_at = None;
        self.check_end = None;
        self.sess = Some(Handle::join(JoinOpts {
            url,
            token: self.token.clone(),
            name,
            input: clean(inp),
            output: clean(outp),
            ca: std::env::var("JAMJAR_CA").ok().filter(|s| !s.is_empty()),
            mix: self.mix.clone(),
            gate_db: GATES[self.cfg_gate].1,
        }));
    }

    /// ~/.jamjar/desktop.cfg - plain tabs, best effort both ways: a
    /// broken file must never keep the app from opening.
    fn cfg_path() -> Option<std::path::PathBuf> {
        let home = std::env::var("HOME").ok()?;
        Some(
            std::path::PathBuf::from(home)
                .join(".jamjar")
                .join("desktop.cfg"),
        )
    }

    fn load_cfg() -> (Vec<(String, String, String)>, usize, bool) {
        let mut out = (Vec::new(), 0usize, true);
        let Some(path) = Self::cfg_path() else {
            return out;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return out;
        };
        for line in text.lines() {
            let mut f = line.split('\t');
            match f.next() {
                Some("recent") => {
                    if let (Some(u), Some(k), Some(n)) = (f.next(), f.next(), f.next()) {
                        out.0.push((u.to_string(), k.to_string(), n.to_string()));
                    }
                }
                Some("gate") => out.1 = f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                Some("auto") => out.2 = f.next() != Some("0"),
                _ => {}
            }
        }
        out.0.truncate(8);
        out
    }

    fn save_cfg(&self) {
        let Some(path) = Self::cfg_path() else { return };
        if path.parent().is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).ok();
        }
        let mut text = String::new();
        for (u, k, n) in &self.recents {
            // tabs/newlines inside a field would desync the file
            let clean = |s: &String| s.replace(['\t', '\n', '\r'], " ");
            text.push_str(&format!(
                "recent\t{}\t{}\t{}\n",
                clean(u),
                clean(k),
                clean(n)
            ));
        }
        text.push_str(&format!(
            "gate\t{}\nauto\t{}\n",
            self.cfg_gate, self.cfg_auto as u8
        ));
        std::fs::write(path, text).ok();
    }

    /// line probe: TCP RTT x5 to the hub (no join). TLS adds one more
    /// handshake roundtrip on wss; the number shown is the floor.
    fn start_preflight(&mut self) {
        if self.pref_busy {
            return;
        }
        self.pref_busy = true;
        *self.pref.lock().unwrap() = None;
        let url = self.url.trim().to_string();
        let out = self.pref.clone();
        std::thread::spawn(move || {
            let r = (|| -> Result<(f64, f64), String> {
                let rest = url.split("://").nth(1).ok_or("no scheme in url")?;
                let hostport = rest.split(['/']).next().unwrap_or(rest);
                let (host, port) = match hostport.split_once(':') {
                    Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| "bad port")?),
                    None => (
                        hostport.to_string(),
                        if url.starts_with("wss") { 443 } else { 80 },
                    ),
                };
                let addrs = {
                    use std::net::ToSocketAddrs;
                    (host.as_str(), port)
                        .to_socket_addrs()
                        .map_err(|e| format!("dns: {e}"))?
                        .next()
                        .ok_or("no address")?
                };
                let mut rtts = Vec::new();
                for _ in 0..5 {
                    let t = std::time::Instant::now();
                    let _ = std::net::TcpStream::connect_timeout(&addrs, Duration::from_secs(2))
                        .map_err(|e| format!("hub unreachable: {e}"))?;
                    rtts.push(t.elapsed().as_secs_f64() * 1000.0);
                    std::thread::sleep(Duration::from_millis(250));
                }
                let avg = rtts.iter().sum::<f64>() / rtts.len() as f64;
                let jitter = rtts.iter().map(|r| (r - avg).abs()).fold(0.0f64, f64::max);
                Ok((avg, jitter))
            })();
            *out.lock().unwrap() = Some(r);
        });
    }

    /// The big unmistakable transmit state; also SPACE (when not typing).
    fn tx_button(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        // grid rooms mute AudioState, fold rooms mute LiveAudio — same bolt
        let muted_flag = match (sess.live(), sess.audio()) {
            (Some(la), _) => lk(&la).handles().muted.clone(),
            (None, Some(a)) => lk(&a).muted.clone(),
            (None, None) => {
                ui.spinner();
                return;
            }
        };
        let muted = muted_flag.load(Ordering::Relaxed);
        let space_pressed = ui.input(|i| i.key_pressed(egui::Key::Space))
            && ui.ctx().memory(|m| m.focused().is_none());
        let label = if muted { "MUTED" } else { "TRANSMITTING" };
        let fill = if muted {
            PANEL
        } else {
            GREEN.lerp_to_gamma(BG, 0.15)
        };
        let txt = if muted { DIM } else { BG };
        let resp = ui.add(
            egui::Button::new(egui::RichText::new(label).strong().color(txt).size(15.0))
                .fill(fill)
                .stroke(Stroke::new(1.5, txt))
                .min_size(Vec2::new(150.0, 30.0)),
        );
        if resp.clicked() || space_pressed {
            muted_flag.store(!muted, Ordering::Relaxed);
        }
    }

    fn pulse(&self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let take_phase = sess
            .snap
            .clock
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.take_phase());
        let Some((take, phase)) = take_phase else {
            return;
        };
        let (rect, _) = ui.allocate_at_least(Vec2::new(0.0, 96.0), egui::Sense::hover());
        let p = ui.painter();
        // pulse ring: pink at the take edge, relaxes to green
        let c = Pos2::new(rect.left() + 52.0, rect.center().y);
        let radius = 30.0 + 12.0 * (1.0 - phase);
        let col = PINK.lerp_to_gamma(GREEN, phase.min(1.0));
        p.circle(c, radius, Color32::TRANSPARENT, Stroke::new(3.0, col));
        p.text(
            c,
            egui::Align2::CENTER_CENTER,
            "take",
            FontId::proportional(11.0),
            DIM,
        );
        p.text(
            Pos2::new(c.x + 70.0, rect.center().y - 12.0),
            egui::Align2::LEFT_CENTER,
            format!("{take}"),
            FontId::proportional(42.0),
            TEXT,
        );
        let elapsed = lk(&sess.snap.joined_at).map(|t| t.elapsed());
        if let Some(e) = elapsed {
            let mm = e.as_secs() / 60;
            let ss = e.as_secs() % 60;
            p.text(
                Pos2::new(c.x + 70.0, rect.center().y + 20.0),
                egui::Align2::LEFT_CENTER,
                format!("{mm}:{ss:02} in this jam"),
                FontId::proportional(13.0),
                DIM,
            );
        }
    }

    fn mic_meter(&self, ui: &mut egui::Ui) {
        let peak = match (
            self.sess.as_ref().and_then(|s| s.live()),
            self.sess.as_ref().and_then(|s| s.audio()),
        ) {
            (Some(la), _) => f32::from_bits(lk(&la).handles().peak.swap(0, Ordering::Relaxed)),
            (None, Some(a)) => lk(&a).drain_peak(),
            (None, None) => return,
        };
        let frac = ((dbfs(peak) + 60.0) / 60.0).clamp(0.0, 1.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("mic").color(DIM).size(12.0));
            let (rect, _) = ui.allocate_exact_size(Vec2::new(220.0, 10.0), egui::Sense::hover());
            let p = ui.painter();
            p.rect_filled(rect, 3.0, PANEL);
            if frac > 0.0 {
                let r =
                    Rect::from_min_size(rect.min, Vec2::new(rect.width() * frac, rect.height()));
                let col = if frac > 0.93 {
                    RED
                } else if frac > 0.78 {
                    YELLOW
                } else {
                    GREEN
                };
                p.rect_filled(r, 3.0, col);
            }
            let db = dbfs(peak);
            ui.label(
                egui::RichText::new(format!("{db:.0} dBFS"))
                    .color(DIM)
                    .size(12.0),
            );
        });
    }

    /// LIVE fold panel: per-source buffer/jitter readout straight from the
    /// delay lines (passive), plus the bloom acknowledgement reset.
    fn fold_panel(&self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let Some(la) = sess.live() else { return };
        let rows: Vec<FoldRow> = lk(&sess.snap.fold).clone();
        let bloom = sess.snap.bloom.load(Ordering::Relaxed);
        ui.add_space(10.0);
        ui.separator();
        let taped = *lk(&sess.snap.tape);
        ui.label(
            egui::RichText::new(if taped {
                "LIVE FOLD - REC: a rehearsal tape is kept"
            } else {
                "LIVE FOLD - nothing is recorded"
            })
            .strong()
            .color(if taped { RED } else { YELLOW })
            .size(12.0),
        );
        if rows.is_empty() {
            ui.label(
                egui::RichText::new("waiting for the first fold...")
                    .color(DIM)
                    .italics(),
            );
        }
        for row in rows {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&row.name)
                        .strong()
                        .color(TEXT)
                        .size(15.0),
                );
                let buf_col = if row.fill_ms > 250 { YELLOW } else { GREEN };
                ui.label(
                    egui::RichText::new(format!("buf {} ms", row.fill_ms))
                        .color(buf_col)
                        .size(12.0),
                );
                ui.label(
                    egui::RichText::new(format!("jit {:.0} ms", row.jit_ms))
                        .color(DIM)
                        .size(12.0),
                );
                if row.bloomed {
                    ui.label(egui::RichText::new("bloomed").color(YELLOW).size(12.0));
                }
            });
        }
        if bloom {
            ui.label(
                egui::RichText::new("fold buffer grew to absorb jitter - sound is later but whole")
                    .color(YELLOW)
                    .size(12.0),
            );
            if ui.button("reset buffer").clicked() {
                lk(&la).reset_bloom();
            }
        }
    }

    fn room_rows(&self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let cards: Vec<Card> = lk(&sess.snap.players).clone();
        if cards.is_empty() {
            ui.label(
                egui::RichText::new("waiting for the room list...")
                    .color(DIM)
                    .italics(),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for card in cards {
                    ui.horizontal(|ui| {
                        let name_col = if card.you { PINK } else { TEXT };
                        ui.label(
                            egui::RichText::new(&card.name)
                                .strong()
                                .color(name_col)
                                .size(15.0),
                        );
                        if card.you {
                            ui.label(egui::RichText::new("(you)").color(DIM).size(12.0));
                        }
                        // RTT chip
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(64.0, 18.0), egui::Sense::hover());
                        let col = rtt_color(card.rtt_ms);
                        let p = ui.painter();
                        p.rect_stroke(rect, 4.0, Stroke::new(1.0, col), egui::StrokeKind::Middle);
                        let t = if card.rtt_ms.is_finite() {
                            format!("{:.0} ms", card.rtt_ms)
                        } else {
                            "n/a".into()
                        };
                        p.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            t,
                            FontId::proportional(11.0),
                            col,
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "heard {}  sent {}  drops {}",
                                card.heard, card.sent, card.dropouts
                            ))
                            .color(DIM)
                            .size(12.0),
                        );
                        if card.rtt_ms > 400.0 || card.dropouts > 3 {
                            // honest warning, painter-drawn — never a glyph we can't render
                            let (tr, _) =
                                ui.allocate_exact_size(Vec2::new(14.0, 14.0), egui::Sense::hover());
                            ui.painter().text(
                                tr.center(),
                                egui::Align2::CENTER_CENTER,
                                "!",
                                FontId::proportional(13.0),
                                RED,
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !card.you {
                                self.mix_controls(ui, &card.name);
                            }
                        });
                    });
                }
            });
    }

    fn idle_help(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            ui.label(
                egui::RichText::new("jamjar")
                    .size(30.0)
                    .strong()
                    .color(PINK),
            );
            ui.label(
                egui::RichText::new(
                    "play together over the internet - one new loop every few beats",
                )
                .color(DIM),
            );
            ui.add_space(14.0);
            ui.label(
                egui::RichText::new(concat!(
                    "1. paste the URL from your host's invite link\n",
                    "2. type the session key they gave you\n",
                    "3. press Join - you'll hear the click and everyone else",
                ))
                .color(TEXT)
                .size(14.0),
            );
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(format!(
                    "audio: {} input(s), {} output(s)",
                    self.inputs.len(),
                    self.outputs.len()
                ))
                .color(DIM)
                .size(12.0),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if !self.recents.is_empty() {
                    egui::ComboBox::from_id_salt("recents")
                        .selected_text("last jams")
                        .show_ui(ui, |ui| {
                            let picks: Vec<(String, String, String)> = self.recents.clone();
                            for (u, k, n) in picks {
                                if ui
                                    .selectable_label(false, format!("{n} @ {u}"))
                                    .clicked()
                                {
                                    self.url = u;
                                    self.token = k;
                                    self.name = n;
                                }
                            }
                        });
                }
            });
            // pre-flight: measure the line before committing a name to a room
            ui.horizontal(|ui| {
                if self.pref_busy {
                    ui.spinner();
                    let done = self.pref.lock().unwrap().clone();
                    if let Some(r) = done {
                        self.pref_busy = false;
                        match r {
                            Ok((avg, jitter)) => {
                                let col = if avg < 80.0 {
                                    GREEN
                                } else if avg < 250.0 {
                                    YELLOW
                                } else {
                                    RED
                                };
                                let verdict = if avg < 80.0 {
                                    "fine for grid jams"
                                } else if avg < 250.0 {
                                    "fine for LIVE; grid takes are slower"
                                } else {
                                    "use LIVE and expect slow takes"
                                };
                                ui.label(
                                    egui::RichText::new(format!(
                                        "hub line: {avg:.0} ms avg, jitter {jitter:.0} ms - {verdict}"
                                    ))
                                    .color(col)
                                    .size(12.0),
                                );
                            }
                            Err(e) => {
                                ui.label(egui::RichText::new(e).color(RED).size(12.0));
                            }
                        }
                    }
                } else if ui
                    .button("test my line")
                    .on_hover_text("measures round-trip to the hub before you join")
                    .clicked()
                {
                    self.start_preflight();
                }
            });
        });
    }

    /// per-player local mix row: mute, solo, volume. Local only - this is
    /// what YOU hear, nobody else's mix changes.
    fn mix_controls(&self, ui: &mut egui::Ui, name: &str) {
        let muted = self.mix.is_muted(name);
        let soloed = self.mix.is_soloed(name);
        if ui
            .button(
                egui::RichText::new(if muted { "M" } else { "m" })
                    .color(if muted { RED } else { DIM })
                    .size(12.0),
            )
            .on_hover_text("mute this player in your ears only")
            .clicked()
        {
            self.mix.toggle_mute(name);
        }
        if ui
            .button(
                egui::RichText::new(if soloed { "S" } else { "s" })
                    .color(if soloed { YELLOW } else { DIM })
                    .size(12.0),
            )
            .on_hover_text("solo: hear this player alone")
            .clicked()
        {
            self.mix.toggle_solo(name);
        }
        let mut g = self.mix.gain(name);
        let r = ui.add_sized(
            Vec2::new(80.0, 16.0),
            egui::Slider::new(&mut g, 0.0..=1.5)
                .show_value(false)
                .text(""),
        );
        if r.changed() || r.drag_stopped() {
            self.mix.set_gain(name, g);
        }
        let pct = (g * 100.0) as i32;
        if pct != 100 {
            ui.label(egui::RichText::new(format!("{pct}%")).color(DIM).size(11.0));
        }
    }

    /// shared tape deck: everyone in the room fires the same slots (keys
    /// 1-6, 0 stops). Loading lives on the host console.
    fn deck_bar(&self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let (labels, playing) = lk(&sess.snap.deck).clone();
        if labels.iter().all(|l| l.is_none()) {
            return;
        }
        ui.add_space(8.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("TAPE DECK")
                    .strong()
                    .color(YELLOW)
                    .size(12.0),
            );
            for (i, label) in labels.iter().enumerate() {
                let Some(label) = label else { continue };
                let hot = playing as usize == i;
                let resp = ui.add(
                    egui::Button::new(
                        egui::RichText::new(format!("{} - {}", i + 1, label))
                            .color(if hot { BG } else { TEXT })
                            .size(12.0),
                    )
                    .fill(if hot { YELLOW } else { PANEL }),
                );
                if resp.clicked() {
                    sess.deck(i as u8);
                }
            }
            if playing != 255 && ui.button("stop").clicked() {
                sess.deck(255);
            }
            ui.label(
                egui::RichText::new("keys 1-6 fire, 0 stops")
                    .color(DIM)
                    .size(11.0),
            );
        });
    }

    /// "hear myself": 8 s where the room's path plays you back to yourself
    /// (grid: your last take; fold: the hub echoes your packets). This is
    /// what the others hear - not your mic.
    fn soundcheck_button(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let left = self
            .check_end
            .map(|e| {
                e.saturating_duration_since(std::time::Instant::now())
                    .as_secs_f32()
            })
            .unwrap_or(0.0);
        if left > 0.5 {
            self.check_end = Some(self.check_end.unwrap());
            ui.label(
                egui::RichText::new(format!("listening to yourself... {left:.0}s"))
                    .color(PINK)
                    .size(12.0),
            );
            if ui.button("stop").clicked() {
                self.check_end = None;
                sess.check(false);
            }
            return;
        }
        if self.check_end.is_some() {
            self.check_end = None;
        }
        if ui
            .button(
                egui::RichText::new("hear myself (8 s)")
                    .color(DIM)
                    .size(12.0),
            )
            .on_hover_text("play back your own audio exactly as the room hears it")
            .clicked()
        {
            self.check_end = Some(std::time::Instant::now() + Duration::from_secs(8));
            sess.check(true);
        }
    }

    fn chat_panel(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        ui.add_space(10.0);
        ui.separator();
        ui.label(
            egui::RichText::new("ROOM CHAT")
                .strong()
                .color(DIM)
                .size(12.0),
        );
        let log = lk(&sess.snap.chat).clone();
        egui::ScrollArea::vertical()
            .max_height(110.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if log.is_empty() {
                    ui.label(
                        egui::RichText::new("say hi - chat lives only in this jam")
                            .color(DIM)
                            .italics()
                            .size(12.0),
                    );
                }
                for (from, text) in &log {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{from}:"))
                                .strong()
                                .color(PINK)
                                .size(12.0),
                        );
                        ui.label(egui::RichText::new(text).size(12.0));
                    });
                }
            });
        ui.horizontal(|ui| {
            let te = egui::TextEdit::singleline(&mut self.chat_in)
                .hint_text("say something  (press C)")
                .desired_width(ui.available_width() - 52.0)
                .id(self.chat_id);
            let r = ui.add(te);
            if self.chat_focus {
                r.request_focus();
                self.chat_focus = false;
            }
            let fired = (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                || ui.button("send").clicked();
            if fired && !self.chat_in.trim().is_empty() {
                sess.send_chat(&self.chat_in);
                self.chat_in.clear();
            }
        });
    }

    fn device_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let in_text = self
                .inputs
                .get(self.in_sel.saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| "system default".into());
            egui::ComboBox::from_id_salt("indev")
                .selected_text(format!("in: {in_text}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.in_sel, 0, "system default");
                    for (i, n) in self.inputs.iter().enumerate() {
                        ui.selectable_value(&mut self.in_sel, i + 1, n);
                    }
                });
            let out_text = self
                .outputs
                .get(self.out_sel.saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| "system default".into());
            egui::ComboBox::from_id_salt("outdev")
                .selected_text(format!("out: {out_text}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.out_sel, 0, "system default");
                    for (i, n) in self.outputs.iter().enumerate() {
                        ui.selectable_value(&mut self.out_sel, i + 1, n);
                    }
                });
            if ui.button("rescan").clicked() {
                self.rescan();
            }
            let before = self.cfg_gate;
            egui::ComboBox::from_id_salt("gate")
                .selected_text(GATES[self.cfg_gate].0)
                .show_ui(ui, |ui| {
                    for (i, (label, _)) in GATES.iter().enumerate() {
                        ui.selectable_value(&mut self.cfg_gate, i, *label);
                    }
                });
            if self.cfg_gate != before {
                self.save_cfg();
            }
            let a0 = self.cfg_auto;
            ui.checkbox(&mut self.cfg_auto, "auto-reconnect");
            if self.cfg_auto != a0 {
                self.save_cfg();
            }
            // inline label, NOT a nested right-to-left layout: when the bar
            // auto-sizes, r2l draws leftward over the device cluster (seen in
            // the v0.3.2 doc shots at the default 860px width). Kept short so
            // it never clips either (v0.3.3 shot clipped "C chat").
            ui.label(
                egui::RichText::new("1-6 deck - 0 stop - C chat")
                    .color(DIM)
                    .size(11.0),
            );
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let busy = self.sess.is_some();
        // global keys, never while typing in a box
        let typing = ui.ctx().memory(|m| m.focused().is_some());
        if busy && !typing {
            if ui.input(|i| i.key_pressed(egui::Key::C)) {
                self.chat_focus = true;
            }
            if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::D)) {
                if let Some(sess) = self.sess.take() {
                    sess.leave();
                }
                self.user_left = true;
            }
            let deck_key = ui.input(|i| {
                [
                    (egui::Key::Num1, 0u8),
                    (egui::Key::Num2, 1),
                    (egui::Key::Num3, 2),
                    (egui::Key::Num4, 3),
                    (egui::Key::Num5, 4),
                    (egui::Key::Num6, 5),
                    (egui::Key::Num0, 255),
                ]
                .iter()
                .find(|(k, _)| i.key_pressed(*k))
                .map(|(_, s)| *s)
            });
            if let Some(slot) = deck_key {
                if let Some(sess) = &self.sess {
                    sess.deck(slot);
                }
            }
        }
        // auto-reconnect: a dropped jam retries with backoff, Leave opts out
        if let Some(s) = self.sess.clone() {
            let st = s.status();
            if st == ST_ERROR && self.cfg_auto && !self.user_left && self.retry_at.is_none() {
                self.attempt += 1;
                let secs = 2u64.pow(self.attempt.min(5)).clamp(2, 30);
                self.retry_at = Some(std::time::Instant::now() + Duration::from_secs(secs));
            } else if st == ST_CONNECTED && (self.retry_at.is_some() || self.attempt > 0) {
                self.attempt = 0;
                self.retry_at = None;
            }
        }
        if let Some(at) = self.retry_at {
            if std::time::Instant::now() >= at {
                self.join();
            }
        }
        let live = busy
            && matches!(
                self.sess.as_ref().map(|s| s.status()),
                Some(ST_CONNECTING) | Some(ST_CONNECTED)
            );
        egui::Panel::top("bar")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    Self::status_dot(ui, self.sess.as_ref());
                    ui.separator();
                    if !busy {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.url)
                                .hint_text("ws://host:9443 or wss://...")
                                .desired_width(260.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.token)
                                .password(true)
                                .hint_text("session key")
                                .desired_width(130.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.name)
                                .hint_text("your name")
                                .desired_width(110.0),
                        );
                        let can = !self.url.trim().is_empty();
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Join")
                                        .strong()
                                        .color(if can { BG } else { DIM })
                                        .size(15.0),
                                )
                                .fill(if can { GREEN } else { LINE })
                                .min_size(Vec2::new(80.0, 28.0)),
                            )
                            .clicked()
                            && can
                        {
                            self.join();
                        }
                    } else {
                        let st = self.sess.as_ref().map(|s| s.status()).unwrap_or(0);
                        if st == ST_CONNECTED {
                            self.tx_button(ui);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Leave")
                                        .strong()
                                        .color(if st == ST_ERROR { TEXT } else { RED })
                                        .size(15.0),
                                )
                                .stroke(Stroke::new(1.0, LINE))
                                .min_size(Vec2::new(80.0, 28.0)),
                            )
                            .clicked()
                        {
                            self.sess = None; // Drop stops + joins the session thread
                            self.user_left = true;
                            self.retry_at = None;
                        }
                    }
                });
            });

        egui::Panel::bottom("dev")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| self.device_bar(ui));

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                if !busy {
                    self.idle_help(ui);
                    return;
                }
                let st = self.sess.as_ref().map(|s| s.status()).unwrap_or(0);
                if st == ST_ERROR {
                    let err = self
                        .sess
                        .as_ref()
                        .and_then(|s| lk(&s.snap.err).clone())
                        .unwrap_or_else(|| "connection lost".into());
                    ui.label(egui::RichText::new(format!("lost the jam: {err}")).color(RED));
                    if self.cfg_auto && !self.user_left {
                        let wait = self
                            .retry_at
                            .map(|at| {
                                at.saturating_duration_since(std::time::Instant::now())
                                    .as_secs()
                            })
                            .unwrap_or(0);
                        ui.label(
                            egui::RichText::new(format!(
                                "reconnecting in {wait} s (try {}) - press Leave to stop",
                                self.attempt
                            ))
                            .color(DIM)
                            .size(12.0),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("press Leave, then Join again to retry")
                                .color(DIM)
                                .size(12.0),
                        );
                    }
                    return;
                }
                if st == ST_CONNECTING {
                    ui.spinner();
                    ui.label(egui::RichText::new("warming up the grid...").color(DIM));
                    return;
                }
                self.pulse(ui);
                ui.add_space(2.0);
                self.mic_meter(ui);
                self.soundcheck_button(ui);
                ui.add_space(10.0);
                ui.separator();
                ui.label(
                    egui::RichText::new("in the room")
                        .strong()
                        .color(DIM)
                        .size(12.0),
                );
                self.room_rows(ui);
                self.fold_panel(ui);
                self.deck_bar(ui);
                self.chat_panel(ui);
            });

        if !self.shot_done {
            if let Some(path) = self.shot_path.clone() {
                if self.born.elapsed().as_secs_f64() >= self.shot_after {
                    self.shot_done = true;
                    // backend grabs pixels right after this frame is painted
                    ui.ctx()
                        .request_screenshot(move |img| match Self::write_shot(&path, &img) {
                            Ok(()) => eprintln!("jamjar: shot written {}", path.display()),
                            Err(e) => eprintln!("jamjar: shot failed: {e}"),
                        });
                }
            }
        }

        // pulse + meters animate at ~60 Hz while a session is live;
        // idle windows repaint on interaction only (no CPU burn)
        let gap = if live { 16 } else { 500 };
        ui.ctx().request_repaint_after(Duration::from_millis(gap));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtt_banding() {
        assert_eq!(rtt_color(80.0), GREEN);
        assert_eq!(rtt_color(250.0), YELLOW);
        assert_eq!(rtt_color(900.0), RED);
        assert_eq!(rtt_color(f64::NAN), DIM);
    }

    #[test]
    fn meter_maps_dbfs() {
        assert_eq!(dbfs(1.0), 0.0);
        assert_eq!(dbfs(0.0), -60.0);
        assert!((dbfs(0.1) - -20.0).abs() < 0.01);
    }
}
