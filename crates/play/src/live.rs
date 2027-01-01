//! Live-fold audio core, shared by the TUI and the desktop client.
//! Contract: docs/LIVE-WIRE.md. Grid path (AudioState) untouched.
//!
//! Hard rule: the cpal callbacks only memcpy — delay-line locks are held
//! for sample-copy work only; encoding, crypto and decode live on the net
//! thread. Counters are plain fields read under the same short lock.

use crate::PeerMix;
use jamjar_live::{DelayLine, FRAME_SAMPLES};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// One fold source: display name + its receiver ring.
pub struct LiveSource {
    pub name: String,
    pub line: DelayLine,
    /// eased playback gain (toward `PeerMix::factor` each callback, so
    /// slider moves never click)
    pub g: f32,
}

/// Shared half: cheap handles for the UI, atomics for meters.
#[derive(Clone)]
pub struct LiveHandles {
    pub muted: Arc<AtomicBool>,
    /// mic peak, same encoding as AudioState::drain_peak (bits of f32)
    pub peak: Arc<AtomicU32>,
    pub sent: Arc<AtomicU64>,
    pub heard: Arc<AtomicU64>,
    pub dropouts: Arc<AtomicU64>,
}

pub struct LiveAudio {
    sources: Mutex<HashMap<[u8; 4], LiveSource>>,
    scratch: Vec<f32>,
    handles: LiveHandles,
    /// mic frames (20 ms mono) for the net thread to encode+seal+send
    pub cap_tx: std::sync::mpsc::SyncSender<Vec<f32>>,
    cap_rx: std::sync::mpsc::Receiver<Vec<f32>>,
    /// cpal buffers are arbitrary sizes; this FIFO cuts them into 20 ms
    /// frames for the encoder (a few ms of extra delay, nothing more)
    pending: Mutex<Vec<f32>>,
    target_ms: u32,
    max_ms: u32,
    /// per-player receive mix (the GUI holds the same Arc)
    pub mix: Arc<PeerMix>,
    /// input noise gate (None = off), applied after the mute check
    gate: Mutex<Option<jamjar_engine::gate::Gate>>,
    /// soundcheck echo: our own salt kept in `sources` as "you" while the
    /// hub relays our packets back (Msg::LiveEcho)
    echo: Mutex<Option<[u8; 4]>>,
}

impl LiveAudio {
    pub fn new(target_ms: u32, max_ms: u32) -> Self {
        let (cap_tx, cap_rx) = std::sync::mpsc::sync_channel(8); // 160 ms of audio then drop
        Self {
            sources: Mutex::new(HashMap::new()),
            scratch: Vec::new(),
            handles: LiveHandles {
                muted: Arc::new(AtomicBool::new(false)),
                peak: Arc::new(AtomicU32::new(0)),
                sent: Arc::new(AtomicU64::new(0)),
                heard: Arc::new(AtomicU64::new(0)),
                dropouts: Arc::new(AtomicU64::new(0)),
            },
            cap_tx,
            cap_rx,
            pending: Mutex::new(Vec::with_capacity(4 * FRAME_SAMPLES)),
            target_ms: target_ms.clamp(20, 200),
            max_ms: max_ms.max(target_ms),
            mix: Arc::new(PeerMix::default()),
            gate: Mutex::new(None),
            echo: Mutex::new(None),
        }
    }

    pub fn handles(&self) -> LiveHandles {
        self.handles.clone()
    }

    /// Input noise gate at `db` dBFS (None = off).
    pub fn set_gate(&self, db: Option<f64>) {
        *self.gate.lock().unwrap_or_else(|p| p.into_inner()) =
            db.map(|d| jamjar_engine::gate::Gate::new(d, 48_000));
    }

    /// Soundcheck echo: keep our own salt as an audible "you" source
    /// (paired with `Msg::LiveEcho`; the hub starts returning our
    /// packets). None removes it again.
    pub fn set_echo(&self, salt: Option<[u8; 4]>) {
        let old = *self.echo.lock().unwrap_or_else(|p| p.into_inner());
        *self.echo.lock().unwrap_or_else(|p| p.into_inner()) = salt;
        let mut src = self.sources.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = old {
            if Some(s) != salt {
                src.remove(&s);
            }
        }
        if let Some(s) = salt {
            src.entry(s).or_insert_with(|| LiveSource {
                name: "you".into(),
                line: DelayLine::new(self.target_ms, self.max_ms, 48_000),
                g: 1.0,
            });
        }
    }

    /// Roster from the hub: keep rings for salts that stay, add newcomers
    /// (pre-roll silence), drop leavers. Own salt is never a source —
    /// callers filter it before push_pcm, and roster builders filter too.
    pub fn apply_roster(&self, peers: &[(String, [u8; 4])]) {
        let mut src = self.sources.lock().unwrap();
        // (the soundcheck echo stays while it is armed)
        let echo = *self.echo.lock().unwrap_or_else(|p| p.into_inner());
        src.retain(|salt, _| peers.iter().any(|(_, s)| s == salt) || echo == Some(*salt));
        for (name, salt) in peers {
            src.entry(*salt)
                .or_insert_with(|| LiveSource {
                    name: name.clone(),
                    line: DelayLine::new(self.target_ms, self.max_ms, 48_000),
                    g: 1.0,
                })
                .name = name.clone();
        }
    }

    /// Net thread: decoded 20 ms chunk for one salt. Unknown salts are
    /// buffered as "(pending)" until the roster names them — a packet can
    /// beat the roster by a hair over separate carriers.
    pub fn push_pcm(&self, salt: [u8; 4], chunk: &[f32], now_ms: u64) {
        debug_assert_eq!(
            chunk.len() % FRAME_SAMPLES,
            0,
            "live chunks are whole 20 ms"
        );
        let mut src = self.sources.lock().unwrap();
        let s = src.entry(salt).or_insert_with(|| LiveSource {
            name: "(pending)".into(),
            line: DelayLine::new(self.target_ms, self.max_ms, 48_000),
            g: 1.0,
        });
        s.line.push(chunk, now_ms);
    }

    /// Audio callback: sum every source ring into `out`, clamped.
    /// Counts one `heard` per callback that drained real audio and folds
    /// underruns/trims into the dropout counter (UI reads counters via
    /// `stats()`; nothing here blocks longer than a memcpy).
    pub fn play(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let mut src = self.sources.lock().unwrap();
        if src.is_empty() {
            return;
        }
        if self.scratch.len() != out.len() {
            self.scratch.resize(out.len(), 0.0);
        }
        let mut any = false;
        let mut drops = 0u64;
        for s in src.values_mut() {
            // ease toward this player's mix factor: 0.2/callback at ~50
            // callbacks/s settles a slider move in ~150 ms - instant
            // enough to feel direct, smooth enough never to click
            let target = self.mix.factor(&s.name);
            s.g += (target - s.g) * 0.2;
            if target == 0.0 && s.g < 0.001 {
                s.g = 0.0;
            } else if (target - s.g).abs() < 0.001 {
                s.g = target;
            }
            let ok = s.line.drain(&mut self.scratch);
            if ok {
                any = true;
            } else {
                drops += 1;
            }
            if s.g > 0.0 {
                for (o, x) in out.iter_mut().zip(self.scratch.iter()) {
                    *o += x * s.g;
                }
            }
        }
        for o in out.iter_mut() {
            *o = o.clamp(-0.99, 0.99);
        }
        if any {
            self.handles.heard.fetch_add(1, Relaxed);
        }
        if drops > 0 {
            self.handles.dropouts.fetch_add(drops, Relaxed);
        }
    }

    /// Mic callback: meter + hand the frame to the net thread. Same meter
    /// encoding as the grid AudioState so the existing UI meter just works.
    pub fn capture(&self, mono_raw: &[f32]) {
        let mut peak = 0.0f32;
        for &v in mono_raw {
            if v.abs() > peak {
                peak = v.abs();
            }
        }
        self.handles.peak.store(peak.to_bits(), Relaxed);
        if self.handles.muted.load(Relaxed) {
            return;
        }
        // gate (when armed) rides between the mute and the queue: the same
        // cheap envelope the grid path uses
        let mut gated;
        let mono_raw = if let Some(g) = &mut *self.gate.lock().unwrap_or_else(|p| p.into_inner()) {
            gated = mono_raw.to_vec();
            g.process(&mut gated);
            gated.as_slice()
        } else {
            mono_raw
        };
        // never block the audio callback beyond two memcpys: a full queue
        // means the net thread is behind — dropping mic frames is the
        // honest live-mode failure
        let mut pend = self.pending.lock().unwrap();
        pend.extend_from_slice(mono_raw);
        while pend.len() >= FRAME_SAMPLES {
            let frame: Vec<f32> = pend.drain(..FRAME_SAMPLES).collect();
            if self.cap_tx.try_send(frame).is_err() {
                break;
            }
        }
    }

    /// Net thread: take any pending mic frames (drains at most a few).
    pub fn take_capture(&self) -> Vec<Vec<f32>> {
        let mut v = Vec::new();
        while let Ok(f) = self.cap_rx.try_recv() {
            v.push(f);
            if v.len() >= 4 {
                break;
            }
        }
        v
    }

    /// (heard/s, sent/s, dropouts, max buffer fill ms, max jitter ms,
    /// bloomed) — everything the TUI/GUI shows, all read cheaply.
    pub fn stats(&self) -> LiveStats {
        let src = self.sources.lock().unwrap();
        let mut fill = 0u32;
        let mut jit = 0.0f64;
        let mut bloomed = false;
        for s in src.values() {
            fill = fill.max(s.line.fill_ms());
            jit = jit.max(s.line.jitter_ms());
            bloomed |= s.line.bloomed;
        }
        LiveStats {
            heard: self.handles.heard.swap(0, Relaxed),
            sent: self.handles.sent.swap(0, Relaxed),
            dropouts: self.handles.dropouts.swap(0, Relaxed),
            fill_ms: fill,
            jitter_ms: jit,
            bloomed,
            target_ms: self.target_ms,
            sources: src.len(),
        }
    }

    /// Display snapshot that does NOT reset counters (report lines).
    /// (max fill ms, max jitter ms, any bloomed, source count, target ms)
    pub fn peek(&self) -> (u32, f64, bool, usize, u32) {
        let src = self.sources.lock().unwrap();
        let mut fill = 0u32;
        let mut jit = 0.0f64;
        let mut bloomed = false;
        for x in src.values() {
            fill = fill.max(x.line.fill_ms());
            jit = jit.max(x.line.jitter_ms());
            bloomed |= x.line.bloomed;
        }
        (fill, jit, bloomed, src.len(), self.target_ms)
    }

    /// Per-source panel rows for the GUI: (name, fill ms, jitter ms,
    /// bloomed). Names arrive with the roster; empty until then.
    pub fn fold_rows(&self) -> Vec<(String, u32, f64, bool)> {
        let mut rows: Vec<(String, u32, f64, bool)> = self
            .sources
            .lock()
            .unwrap()
            .values()
            .map(|s| {
                (
                    s.name.clone(),
                    s.line.fill_ms(),
                    s.line.jitter_ms(),
                    s.line.bloomed,
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Player acknowledged a bloom: reset every line to the base target.
    pub fn reset_bloom(&self) {
        let mut src = self.sources.lock().unwrap();
        for s in src.values_mut() {
            s.line.reset_bloom(self.target_ms);
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LiveStats {
    pub heard: u64,
    pub sent: u64,
    pub dropouts: u64,
    pub fill_ms: u32,
    pub jitter_ms: f64,
    pub bloomed: bool,
    pub target_ms: u32,
    pub sources: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_keeps_lines_adds_drops() {
        let la = LiveAudio::new(60, 200);
        la.push_pcm([1, 0, 0, 0], &[0.25f32; FRAME_SAMPLES], 0);
        la.apply_roster(&[("ella".into(), [1, 0, 0, 0]), ("john".into(), [2, 0, 0, 0])]);
        {
            let s = la.sources.lock().unwrap();
            assert_eq!(s.len(), 2);
            assert_eq!(s[&[1, 0, 0, 0]].name, "ella");
            assert_eq!(s[&[1, 0, 0, 0]].line.fill_ms(), 20); // survived roster
        }
        la.apply_roster(&[("ella".into(), [1, 0, 0, 0])]);
        assert_eq!(la.sources.lock().unwrap().len(), 1);
    }

    #[test]
    fn play_sums_and_counts() {
        let mut la = LiveAudio::new(60, 200);
        la.apply_roster(&[("a".into(), [1, 0, 0, 0]), ("b".into(), [2, 0, 0, 0])]);
        la.push_pcm([1, 0, 0, 0], &[0.4f32; 960], 0);
        la.push_pcm([2, 0, 0, 0], &[0.4f32; 960], 0);
        let mut out = vec![0.0f32; 960];
        la.play(&mut out);
        assert!((out[0] - 0.8).abs() < 1e-5);
        let st = la.stats();
        assert_eq!(st.heard, 1);
        // next callback drains empty: heard stops, dropouts climb
        la.play(&mut out);
        assert_eq!(out[0], 0.0);
        let st2 = la.stats();
        assert_eq!(st2.heard, 0);
        assert!(st2.dropouts >= 1);
    }

    #[test]
    fn capture_queue_and_mute() {
        let la = LiveAudio::new(60, 200);
        la.capture(&[0.1f32; FRAME_SAMPLES / 2]);
        assert_eq!(la.take_capture().len(), 0, "half frames wait in the FIFO");
        la.capture(&[0.1f32; FRAME_SAMPLES / 2]);
        la.capture(&[0.1f32; FRAME_SAMPLES]);
        let f = la.take_capture();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].len(), FRAME_SAMPLES);
        la.handles.muted.store(true, Relaxed);
        la.capture(&[0.1f32; FRAME_SAMPLES]);
        assert_eq!(la.take_capture().len(), 0);
        let bits = la.handles.peak.load(Relaxed);
        assert_eq!(f32::from_bits(bits), 0.1);
    }

    #[test]
    fn clamps_mixer_output() {
        let mut la = LiveAudio::new(60, 200);
        la.apply_roster(&[("a".into(), [1, 0, 0, 0]), ("b".into(), [2, 0, 0, 0])]);
        la.push_pcm([1, 0, 0, 0], &[0.9f32; 960], 0);
        la.push_pcm([2, 0, 0, 0], &[0.9f32; 960], 0);
        let mut out = vec![0.0f32; 960];
        la.play(&mut out);
        assert!(out[0] <= 0.99);
    }
}
#[test]
fn fold_rows_sorted_and_named() {
    let la = LiveAudio::new(60, 200);
    la.apply_roster(&[("zoe".into(), [9u8; 4]), ("amy".into(), [8u8; 4])]);
    la.push_pcm([9u8; 4], &[0.1f32; 960], 0);
    let rows = la.fold_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "amy");
    assert_eq!(rows[1].0, "zoe");
    assert!(rows[1].1 > 0, "zoe has audio buffered");
    assert_eq!(rows[0].1, 0, "amy silent");
}

#[test]
fn fold_mix_mutes_and_solos() {
    let mut la = LiveAudio::new(60, 200);
    la.apply_roster(&[("a".into(), [1, 0, 0, 0]), ("b".into(), [2, 0, 0, 0])]);
    la.push_pcm([1, 0, 0, 0], &[0.4f32; 960], 0);
    la.push_pcm([2, 0, 0, 0], &[0.4f32; 960], 0);
    // a delay line hands out what it holds once; keep feeding so every
    // callback drains audio and the gain easing actually reaches the sum
    let mut out = vec![0.0f32; 960];
    la.push_pcm([1, 0, 0, 0], &[0.4f32; 960], 0);
    la.push_pcm([2, 0, 0, 0], &[0.4f32; 960], 0);
    la.play(&mut out);
    assert!(out[0] > 0.5, "both audible at unity: {}", out[0]);
    // mute a: drains must fade to silence while b stays
    la.mix.toggle_mute("a");
    for i in 0..40 {
        la.push_pcm([1, 0, 0, 0], &[0.4f32; 960], i as u64 * 20);
        la.push_pcm([2, 0, 0, 0], &[0.4f32; 960], i as u64 * 20);
        la.play(&mut out);
    }
    assert!((out[0] - 0.4).abs() < 0.02, "b only: {}", out[0]);
    la.mix.toggle_mute("a");
    la.mix.toggle_solo("b");
    for i in 40..80 {
        la.push_pcm([1, 0, 0, 0], &[0.4f32; 960], i as u64 * 20);
        la.push_pcm([2, 0, 0, 0], &[0.4f32; 960], i as u64 * 20);
        la.play(&mut out);
    }
    assert!((out[0] - 0.4).abs() < 0.02, "solo b: {}", out[0]);
    // heard still counts while others are muted (mute is not a dropout)
    let st = la.stats();
    assert!(st.heard > 0);
}

#[test]
fn fold_echo_survives_roster() {
    let mut la = LiveAudio::new(60, 200);
    let mine = [7u8; 4];
    la.set_echo(Some(mine));
    la.apply_roster(&[("ella".into(), [1, 0, 0, 0])]);
    {
        let s = la.sources.lock().unwrap();
        assert!(s.contains_key(&mine), "echo must outlive roster churn");
        assert_eq!(s[&mine].name, "you");
    }
    la.push_pcm(mine, &[0.3f32; 960], 0);
    let mut out = vec![0.0f32; 960];
    la.play(&mut out);
    assert!(out[0] > 0.1, "self must be audible during soundcheck");
    la.set_echo(None);
    la.apply_roster(&[("ella".into(), [1, 0, 0, 0])]);
    assert!(!la.sources.lock().unwrap().contains_key(&mine));
}

#[test]
fn fold_gate_silences_room_hiss() {
    let la = LiveAudio::new(60, 200);
    la.set_gate(Some(-50.0));
    la.capture(&[0.001f32; FRAME_SAMPLES]); // -60 dBFS: gated away
    let f = la.take_capture();
    assert_eq!(f.len(), 1);
    let peak = f[0].iter().fold(0.0f32, |a, &x| a.max(x.abs()));
    assert!(peak < 0.0005, "hiss must attenuate, got {peak}");
    la.set_gate(None);
    la.capture(&[0.001f32; FRAME_SAMPLES]);
    let f = la.take_capture();
    assert_eq!(f.len(), 1);
    assert!((f[0][0] - 0.001).abs() < 1e-9, "gate off is transparent");
}
