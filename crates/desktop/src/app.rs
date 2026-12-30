//! jamjar desktop UI (prototype scope, by design): the connect bar and
//! the live room strip. Immediate mode fits what a jam actually is —
//! meters, RTTs and the grid pulse are "redraw the truth every frame".
//!
//! Text is ASCII-only and every icon is a painter shape: egui's bundled
//! fonts never tofu, whatever the OS ships (the U+23F8 lesson).

use crate::session::{Card, FoldRow, Handle, JoinOpts, ST_CONNECTED, ST_CONNECTING, ST_ERROR};
use eframe::egui::{self, Color32, FontId, Frame, Margin, Pos2, Rect, Stroke, Vec2};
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
            name: String::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            in_sel: 0,
            out_sel: 0,
            sess: None,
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
        self.sess = Some(Handle::join(JoinOpts {
            url: self.url.trim().to_string(),
            token: self.token.clone(),
            name,
            input: clean(inp),
            output: clean(outp),
            ca: std::env::var("JAMJAR_CA").ok().filter(|s| !s.is_empty()),
        }));
    }

    /// The big unmistakable transmit state; also SPACE (when not typing).
    fn tx_button(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        // grid rooms mute AudioState, fold rooms mute LiveAudio — same bolt
        let muted_flag = match (sess.live(), sess.audio()) {
            (Some(la), _) => la.lock().unwrap().handles().muted.clone(),
            (None, Some(a)) => a.lock().unwrap().muted.clone(),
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
        let elapsed = sess.snap.joined_at.lock().unwrap().map(|t| t.elapsed());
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
            (Some(la), _) => {
                f32::from_bits(la.lock().unwrap().handles().peak.swap(0, Ordering::Relaxed))
            }
            (None, Some(a)) => a.lock().unwrap().drain_peak(),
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
        let rows: Vec<FoldRow> = sess.snap.fold.lock().unwrap().clone();
        let bloom = sess.snap.bloom.load(Ordering::Relaxed);
        ui.add_space(10.0);
        ui.separator();
        let taped = *sess.snap.tape.lock().unwrap();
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
                la.lock().unwrap().reset_bloom();
            }
        }
    }

    fn room_rows(&self, ui: &mut egui::Ui) {
        let Some(sess) = &self.sess else { return };
        let cards: Vec<Card> = sess.snap.players.lock().unwrap().clone();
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
                    });
                }
            });
    }

    fn idle_help(&self, ui: &mut egui::Ui) {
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
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new("device changes apply on the next Join")
                        .color(DIM)
                        .size(11.0),
                );
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let busy = self.sess.is_some();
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
                        .and_then(|s| s.snap.err.lock().unwrap().clone())
                        .unwrap_or_else(|| "connection lost".into());
                    ui.label(egui::RichText::new(format!("lost the jam: {err}")).color(RED));
                    ui.label(
                        egui::RichText::new("press Leave, then Join again to retry")
                            .color(DIM)
                            .size(12.0),
                    );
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
