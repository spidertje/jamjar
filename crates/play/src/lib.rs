//! jamjar-play: the standalone session's audio core + device plumbing,
//! shared by the terminal client (jamjar-client) and the desktop GUI
//! (jamjar-desktop). No UI in here: capture/play are driven by cpal
//! callbacks; the network loop feeds `received` and drains `uploads`.
//!
//! NINJAM semantics: you hear click + everyone else's PREVIOUS interval;
//! your capture for interval N uploads the moment N ends.

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::SampleFormat;
use jamjar_engine::{click::render_click, Grid};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod live;

pub fn unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as f64
        / 1e6
}

/// A rustls client config trusting ONLY the CA file given by --ca/JAMJAR_CA
/// (jamjar's self-signed hub: private ca + leaf, verified chain, pinned
/// roots — not a verification bypass).
pub fn ca_config(path: &str) -> Result<Arc<rustls::ClientConfig>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let mut roots = rustls::RootCertStore::empty();
    let mut n = 0;
    for c in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots
            .add(c.map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    if n == 0 {
        return Err(format!("{path}: no certificates"));
    }
    Ok(Arc::new(
        // ring provider, matching what tungstenite's webpki-roots
        // feature resolves in this graph (single provider: ring).
        #[allow(deprecated)] // ring provider: mingw-portable, deliberate
        rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
}

/// Per-player receive mixer: volume, mute, solo. Wholly local — the mix
/// you make never leaves your machine. One Arc is shared between the UI
/// and whichever mixer is running (grid and fold both consult it by
/// player name), so dragging a slider takes effect on the next render.
#[derive(Default)]
pub struct PeerMix {
    inner: Mutex<PeerMixInner>,
}

#[derive(Default)]
struct PeerMixInner {
    gain: HashMap<String, f32>,
    muted: HashSet<String>,
    solo: HashSet<String>,
}

impl PeerMix {
    /// what the mixers multiply this player by (unity when there is no
    /// opinion; any active solo silences everyone else)
    pub fn factor(&self, name: &str) -> f32 {
        let i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !i.solo.is_empty() && !i.solo.contains(name) {
            return 0.0;
        }
        if i.muted.contains(name) {
            return 0.0;
        }
        *i.gain.get(name).unwrap_or(&1.0)
    }

    pub fn set_gain(&self, name: &str, gain: f32) {
        let mut i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let gain = gain.clamp(0.0, 1.5);
        if (gain - 1.0).abs() <= 0.01 {
            i.gain.remove(name); // opinions default to unity
        } else {
            i.gain.insert(name.to_string(), gain);
        }
    }

    pub fn gain(&self, name: &str) -> f32 {
        let i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        *i.gain.get(name).unwrap_or(&1.0)
    }

    pub fn toggle_mute(&self, name: &str) -> bool {
        let mut i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if i.muted.contains(name) {
            i.muted.remove(name);
            false
        } else {
            i.muted.insert(name.to_string());
            true
        }
    }

    pub fn toggle_solo(&self, name: &str) -> bool {
        let mut i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if i.solo.contains(name) {
            i.solo.remove(name);
            false
        } else {
            i.solo.insert(name.to_string());
            true
        }
    }

    pub fn is_muted(&self, name: &str) -> bool {
        let i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        i.muted.contains(name)
    }

    pub fn is_soloed(&self, name: &str) -> bool {
        let i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        i.solo.contains(name)
    }

    /// forget every opinion (new session, different band)
    pub fn clear(&self) {
        let mut i = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        i.gain.clear();
        i.muted.clear();
        i.solo.clear();
    }
}

/// Session audio state, shared between the two cpal threads and the
/// net loop. One mutex; blocks are small (P1 correctness first).
/// `muted` and `peak` are atomics so a UI can toggle and meter without
/// ever touching the audio-thread lock.
pub struct AudioState {
    pub grid: Grid,
    pub click: Vec<f32>,
    pub uploads: Option<tokio::sync::mpsc::UnboundedSender<(u64, Vec<f32>)>>,

    // capture side
    pub in_anchor: u64, // global grid frame at first input sample
    pub in_counter: u64,
    pub cap_n: u64, // interval index the current buffer belongs to
    pub cap_buf: Vec<f32>,
    pub sent: u64,

    // playback side
    pub out_anchor: u64, // global grid frame at first output sample
    pub out_next: u64,   // next global frame to render
    pub out_started: bool,
    pub render: Vec<f32>,
    pub render_pos: usize,
    pub heard: u64,
    pub dropouts: u64,

    pub received: HashMap<(String, u64), Vec<f32>>,
    pub gate: Option<jamjar_engine::gate::Gate>,
    /// per-player receive mix (the UI holds the same Arc)
    pub mix: Arc<PeerMix>,

    /// transmit toggle (UI writes, capture callback reads)
    pub muted: Arc<AtomicBool>,
    /// |peak| of the live input as f32 bits, self-decaying via drain_peak
    pub peak: Arc<AtomicU32>,
}

impl AudioState {
    pub fn new(grid: Grid, uploads: tokio::sync::mpsc::UnboundedSender<(u64, Vec<f32>)>) -> Self {
        Self {
            grid,
            click: render_click(&grid),
            uploads: Some(uploads),
            in_anchor: 0,
            in_counter: 0,
            cap_n: u64::MAX,
            cap_buf: Vec::new(),
            sent: 0,
            out_anchor: 0,
            out_next: 0,
            out_started: false,
            render: Vec::new(),
            render_pos: 0,
            heard: 0,
            dropouts: 0,
            received: HashMap::new(),
            gate: None,
            mix: Arc::new(PeerMix::default()),
            muted: Arc::new(AtomicBool::new(false)),
            peak: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Mic peak since the last drain (for level meters).
    pub fn drain_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    pub fn counters(&self) -> (u64, u64, u64) {
        (self.sent, self.heard, self.dropouts)
    }

    pub fn capture(&mut self, mono_raw: &[f32]) {
        let p = mono_raw.iter().fold(0.0f32, |a, &s| a.max(s.abs()));
        self.peak.fetch_max(p.to_bits(), Ordering::Relaxed);
        let zeroed;
        let mono_raw = if self.muted.load(Ordering::Relaxed) {
            zeroed = vec![0.0f32; mono_raw.len()];
            zeroed.as_slice()
        } else {
            mono_raw
        };
        let mut gated;
        let mono = if let Some(g) = &mut self.gate {
            gated = mono_raw.to_vec();
            g.process(&mut gated);
            gated.as_slice()
        } else {
            mono_raw
        };
        let fpi = self.grid.frames_per_interval();
        for &s in mono {
            let n = self.grid.interval_at(self.in_anchor + self.in_counter);
            self.in_counter += 1;
            if self.cap_buf.is_empty() {
                self.cap_n = n;
                self.cap_buf.reserve(fpi as usize);
            } else if n != self.cap_n {
                if self.cap_buf.len() as u64 == fpi {
                    if let Some(tx) = &self.uploads {
                        let _ = tx.send((self.cap_n, std::mem::take(&mut self.cap_buf)));
                        self.sent += 1;
                    }
                }
                // else: partial interval (session edge) — dropped
                self.cap_n = n;
                self.cap_buf.clear();
                self.cap_buf.reserve(fpi as usize);
            }
            self.cap_buf.push(s);
        }
    }

    pub fn play(&mut self, out: &mut [f32]) {
        let mut i = 0;
        while i < out.len() {
            if self.render_pos >= self.render.len() {
                self.build_render();
            }
            let take = (self.render.len() - self.render_pos).min(out.len() - i);
            out[i..i + take].copy_from_slice(&self.render[self.render_pos..self.render_pos + take]);
            self.render_pos += take;
            i += take;
        }
    }

    pub fn build_render(&mut self) {
        let m = self.grid.interval_at(self.out_next);

        if !self.out_started {
            // FIRST render after start: continue the in-progress interval's
            // click from its current phase, then align to grid boundaries.
            self.out_started = true;
            let phase = self.grid.phase_at(self.out_next) as usize;
            self.render = self.click[phase..].to_vec();
            self.out_next = self.grid.start_frame(m + 1);
            self.render_pos = 0;
            return;
        }

        self.out_next = self.grid.start_frame(m + 1);
        self.render = self.click.clone();
        self.render_pos = 0;
        if m == 0 {
            return; // session start: nothing precedes interval 0
        }
        let prev = m - 1;
        let keys: Vec<(String, u64)> = self.received.keys().cloned().collect();
        let mut any = false;
        for (player, n) in keys {
            if n != prev {
                continue;
            }
            let key = (player.clone(), n);
            if let Some(pcm) = self.received.remove(&key) {
                // the player was heard (counted even when mixed down: a
                // deliberate mute must never read as a dropout)
                any = true;
                let g = self.mix.factor(&key.0);
                if g > 0.0 {
                    for (a, b) in self.render.iter_mut().zip(pcm.iter()) {
                        *a += b * g;
                    }
                }
            }
        }
        if any {
            self.heard += 1;
        } else {
            self.dropouts += 1;
        }
        // drop late arrivals we will never play (bounded memory)
        self.received.retain(|key, _| key.1 + 2 >= m);
        for s in self.render.iter_mut() {
            *s = s.clamp(-0.99, 0.99);
        }
    }
}

// ---------- device plumbing ----------

pub fn pick_config(
    device: &cpal::Device,
    input: bool,
) -> Result<(cpal::SupportedStreamConfig, SampleFormat), String> {
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_input_configs()
        .map_err(|e| e.to_string())?
        .collect();
    let ranges2: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map_err(|e| e.to_string())?
        .collect();
    let mut ranges = if input { ranges } else { ranges2 };
    // 48 kHz must be inside the range; prefer F32/I16 with 1-2 channels
    let fits = |r: &cpal::SupportedStreamConfigRange| {
        r.min_sample_rate().0 <= 48000 && r.max_sample_rate().0 >= 48000
    };
    let mut best: Option<(usize, u16)> = None; // (index, channels)
    for (i, r) in ranges.iter().enumerate() {
        if !fits(r) {
            continue;
        }
        let fmt = r.sample_format();
        let ch = r.channels();
        let good_fmt = fmt == SampleFormat::F32 || fmt == SampleFormat::I16;
        if !(good_fmt && (ch == 1 || ch == 2)) {
            continue;
        }
        if best.map(|(_, bc)| ch > bc).unwrap_or(true) {
            best = Some((i, ch));
        }
    }
    let idx = match best {
        Some((i, _)) => i,
        None => ranges
            .iter()
            .enumerate()
            .filter(|(_, r)| fits(r))
            .max_by_key(|(_, r)| r.channels())
            .map(|(i, _)| i)
            .ok_or_else(|| {
                format!(
                    "{} device offers no 48 kHz config — jamjar P1 requires 48 kHz",
                    if input { "input" } else { "output" }
                )
            })?,
    };
    let fmt = ranges[idx].sample_format();
    let cfg = ranges
        .remove(idx)
        .try_with_sample_rate(cpal::SampleRate(48000))
        .ok_or("failed to pin 48 kHz")?;
    Ok((cfg, fmt))
}

pub fn device_list(input: bool) -> Result<Vec<cpal::Device>, String> {
    let host = cpal::default_host();
    let list: Box<dyn Iterator<Item = cpal::Device>> = if input {
        Box::new(host.input_devices().map_err(|e| e.to_string())?)
    } else {
        Box::new(host.output_devices().map_err(|e| e.to_string())?)
    };
    Ok(list.collect())
}

pub fn default_name(input: bool) -> Option<String> {
    let host = cpal::default_host();
    let d = if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    d.and_then(|d| d.name().ok())
}

pub fn device_name(d: &cpal::Device, i: usize) -> String {
    d.name().unwrap_or_else(|_| format!("device #{}", i + 1))
}

/// Resolve a wanted device ("2" = nth, else name substring) or fall back
/// to the system default.
pub fn open_device(wanted: &Option<String>, input: bool) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    let devices = device_list(input)?;
    let noun = if input { "input" } else { "output" };
    if let Some(w) = wanted {
        if let Ok(n) = w.trim().parse::<usize>() {
            return devices
                .into_iter()
                .nth(n.saturating_sub(1))
                .ok_or_else(|| format!("no {noun} device #{n} (see --devices)"));
        }
        let wl = w.to_lowercase();
        return devices
            .into_iter()
            .find(|d| d.name().unwrap_or_default().to_lowercase().contains(&wl))
            .ok_or_else(|| format!("no {noun} device matching {w} (see --devices)"));
    }
    if input {
        host.default_input_device().ok_or("no default input".into())
    } else {
        host.default_output_device()
            .ok_or("no default output".into())
    }
}

/// downmix device frames -> mono
pub fn downmix<T>(data: &[T], ch: usize) -> Vec<f32>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    data.chunks(ch)
        .map(|f| {
            let sum: f32 = f
                .iter()
                .map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s))
                .sum();
            sum / ch as f32
        })
        .collect()
}

// ---------- device list printing (shared by --devices flows) ----------

pub fn print_devices() -> Result<(), String> {
    for input in [true, false] {
        let noun = if input { "inputs" } else { "outputs" };
        println!("{noun}:");
        let dflt = default_name(input);
        let devices = device_list(input)?;
        if devices.is_empty() {
            println!("  (none found)");
        }
        for (i, d) in devices.iter().enumerate() {
            let name = device_name(d, i);
            let mark = if Some(&name) == dflt.as_ref() {
                "*"
            } else {
                " "
            };
            println!("  {mark}[{}] {name}", i + 1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_buckets_on_grid_edges() {
        let grid = Grid {
            bpm: 100.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut st = AudioState::new(grid, tx);
        st.in_anchor = 0;
        let fpi = grid.frames_per_interval() as usize;
        st.capture(&vec![0.1; fpi - 10]);
        assert_eq!(st.cap_buf.len(), fpi - 10);
        st.capture(&[0.1; 20]); // crosses the interval edge
        let (n, pcm) = rx.try_recv().expect("interval uploaded");
        assert_eq!(n, 0);
        assert_eq!(pcm.len(), fpi);
    }

    #[test]
    fn mute_uploads_silence_and_peak_still_meters() {
        let grid = Grid {
            bpm: 100.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut st = AudioState::new(grid, tx);
        st.muted.store(true, std::sync::atomic::Ordering::Relaxed);
        let fpi = grid.frames_per_interval() as usize;
        st.capture(&vec![0.5; fpi + 1]);
        let (_, pcm) = rx.try_recv().expect("silence interval uploaded");
        assert!(pcm.iter().all(|&s| s == 0.0));
        assert!((st.drain_peak() - 0.5).abs() < 1e-6, "meter sees live mic");
        assert_eq!(st.drain_peak(), 0.0, "peak self-decays after drain");
    }

    #[test]
    fn render_mixes_previous_interval_and_counts() {
        let grid = Grid {
            bpm: 100.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut st = AudioState::new(grid, tx);
        st.out_next = 0;
        st.build_render(); // first render: click continuation only
        let fpi = grid.frames_per_interval() as usize;
        st.received.insert(("bob".into(), 0), vec![0.5; fpi]);
        st.out_next = grid.start_frame(1);
        st.build_render();
        assert_eq!(st.heard, 1);
        assert!(st.render.iter().any(|&s| s > 0.4)); // bob audible
        st.build_render(); // nothing arrived for interval 1
        assert_eq!(st.dropouts, 1);
    }
}

#[cfg(test)]
mod mix_tests {
    use super::*;

    #[test]
    fn peermix_rules() {
        let m = PeerMix::default();
        assert_eq!(m.factor("ella"), 1.0);
        m.set_gain("ella", 0.5);
        assert_eq!(m.factor("ella"), 0.5);
        assert!(m.toggle_mute("ella"));
        assert_eq!(m.factor("ella"), 0.0);
        m.toggle_mute("ella");
        assert_eq!(m.factor("ella"), 0.5);
        // any solo silences everyone else
        assert!(m.toggle_solo("john"));
        assert_eq!(m.factor("ella"), 0.0);
        assert_eq!(m.factor("john"), 1.0);
        m.toggle_solo("john");
        assert_eq!(m.factor("ella"), 0.5);
        // unity opinions are forgotten, gain clamps
        m.set_gain("zoe", 9.0);
        assert_eq!(m.factor("zoe"), 1.5);
        m.set_gain("zoe", 1.0);
        assert_eq!(m.factor("zoe"), 1.0);
        m.clear();
        assert_eq!(m.factor("ella"), 1.0);
    }

    #[test]
    fn grid_render_applies_mix() {
        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut st = AudioState::new(grid, tx);
        let fpi = grid.frames_per_interval() as usize;
        st.out_started = true;
        st.out_next = grid.start_frame(1); // rendering interval 0's audio
        st.received.insert(("ella".into(), 0u64), vec![0.2f32; fpi]);
        st.received.insert(("john".into(), 0u64), vec![0.2f32; fpi]);
        st.mix.set_gain("ella", 0.5);
        st.mix.toggle_mute("john");
        let mut out = vec![0.0f32; fpi];
        st.play(&mut out);
        // click is silent at sample 0 of the first real render? no: render
        // = click + mixed audio; compare against a reference with full mix
        let full = {
            let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
            let mut st2 = AudioState::new(grid, tx2);
            st2.out_started = true;
            st2.out_next = grid.start_frame(1);
            st2.received
                .insert(("ella".into(), 0u64), vec![0.2f32; fpi]);
            st2.received
                .insert(("john".into(), 0u64), vec![0.2f32; fpi]);
            let mut o = vec![0.0f32; fpi];
            st2.play(&mut o);
            o
        };
        // same click, minus half of ella (gain 0.5) minus all of john
        for i in 0..fpi {
            assert!(
                (out[i] - (full[i] - 0.3)).abs() < 1e-6,
                "sample {i}: {} vs {}",
                out[i],
                full[i] - 0.3
            );
        }
        // consumed audio still counts as heard, never as a dropout
        assert_eq!(st.heard, 1);
        assert_eq!(st.dropouts, 0);
    }
}
