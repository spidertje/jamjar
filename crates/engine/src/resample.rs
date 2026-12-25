//! Host-rate <-> hub-grid-rate bridge.
//!
//! The jamjar grid and Opus codec are fixed at 48 kHz, but DAWs happily run
//! at 44.1 kHz (GarageBand/Logic default) or anything else. This module
//! streams arbitrary-size blocks through windowed-sinc resamplers in both
//! directions; callers only ever see host-rate audio in/out and 48 kHz
//! frames inside the engine.
//!
//! Design notes:
//! - rubato's async resampler wants a FIXED input chunk, while hosts deliver
//!   variable block sizes; we stage input into fixed chunks and let leftover
//!   frames ride over to the next block, and buffer output the same way.
//! - Latency is one staging chunk plus filter delay (~10 ms at 256-frame
//!   chunks) and applies to the whole mix uniformly, so inter-player
//!   alignment is untouched — the jam protocol is latency-tolerant by design.
//! - No allocations on the hot path after construction.

use rubato::{Async, FixedAsync, PolynomialDegree, Resampler};

const CHUNK: usize = 256;

/// One streaming direction (single channel).
pub struct Dir {
    r: Async<f32>,
    /// host-side frames waiting for a full chunk
    inflow: Vec<f32>,
    /// scratch: one fixed chunk fed to rubato (channel-of-one for the adapter)
    cvecs: Vec<Vec<f32>>,
    /// scratch: rubato output (channel-of-one sized output_frames_max)
    ovecs: Vec<Vec<f32>>,
    /// resampled frames waiting to be pulled
    outflow: Vec<f32>,
    head: usize,
}

impl Dir {
    pub fn new(in_rate: f64, out_rate: f64) -> Dir {
        let r = Async::<f32>::new_poly(
            out_rate / in_rate,
            2.0,
            PolynomialDegree::Cubic,
            CHUNK,
            1,
            FixedAsync::Input,
        )
        .expect("valid resampler config");
        let omax = r.output_frames_max();
        Dir {
            r,
            inflow: Vec::with_capacity(4096),
            cvecs: vec![vec![0.0; CHUNK]],
            ovecs: vec![vec![0.0; omax]],
            outflow: Vec::with_capacity(4096),
            head: 0,
        }
    }

    /// Feed host frames; runs every complete chunk through the resampler.
    pub fn push(&mut self, input: &[f32]) {
        self.inflow.extend_from_slice(input);
        let mut pos = 0usize;
        while self.inflow.len() - pos >= CHUNK {
            self.cvecs[0].copy_from_slice(&self.inflow[pos..pos + CHUNK]);
            pos += CHUNK;
            let in_ad = rubato::audioadapter_buffers::direct::SequentialSliceOfVecs::new(
                &self.cvecs,
                1,
                CHUNK,
            )
            .expect("in adapter");
            let olen = self.ovecs[0].len();
            let mut out_ad =
                rubato::audioadapter_buffers::direct::SequentialSliceOfVecs::new_mut(
                    &mut self.ovecs,
                    1,
                    olen,
                )
                .expect("out adapter");
            let ok = self
                .r
                .process_into_buffer(&in_ad, &mut out_ad, None)
                .map(|(_c, produced)| produced)
                .unwrap_or(0);
            if ok > 0 {
                self.outflow.extend_from_slice(&self.ovecs[0][..ok]);
            }
        }
        if pos > 0 {
            self.inflow.drain(..pos);
        }
        // reclaim consumed output lazily
        if self.head > 8192 {
            self.outflow.drain(..self.head);
            self.head = 0;
        }
    }

    /// Resampled frames ready to pull.
    pub fn available(&self) -> usize {
        self.outflow.len() - self.head
    }

    /// Pull up to `dst.len()` resampled frames; returns how many were copied.
    pub fn take(&mut self, dst: &mut [f32]) -> usize {
        let avail = &self.outflow[self.head..];
        let got = avail.len().min(dst.len());
        dst[..got].copy_from_slice(&avail[..got]);
        self.head += got;
        got
    }

    /// Append all available frames to `dst` (capture path).
    pub fn drain_append(&mut self, dst: &mut Vec<f32>) -> usize {
        let got = self.outflow.len() - self.head;
        dst.extend_from_slice(&self.outflow[self.head..]);
        self.head = self.outflow.len();
        if self.head > 8192 {
            self.outflow.clear();
            self.head = 0;
        }
        got
    }
}

/// Bidirectional host <-> grid bridge for one plugin instance.
pub struct RateBridge {
    /// host input -> 48 kHz capture
    pub tx: Dir,
    /// 48 kHz render -> host output
    pub rx: Dir,
}

impl RateBridge {
    pub fn new(host_sr: f64, grid_sr: f64) -> RateBridge {
        let rx = Dir::new(grid_sr, host_sr);
        // prime the output queue so per-block pulls of exactly n frames never
        // hit the chunk-production quantization (which would insert zero
        // holes); costs one constant ~10 ms delay instead
        let mut rx = rx;
        let prime = vec![0.0f32; CHUNK * 2];
        rx.push(&prime);
        RateBridge { tx: Dir::new(host_sr, grid_sr), rx }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goertzel_pow(x: &[f32], fs: f64, f: f64) -> f64 {
        let w = std::f64::consts::TAU * f / fs;
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        let c = 2.0 * w.cos();
        for &v in x {
            let s0 = v as f64 + c * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - c * s1 * s2) / (x.len().max(1) as f64)
    }

    #[test]
    fn tx_preserves_pitch_and_length() {
        // 1 s of 440 Hz @ 44.1 kHz through host->grid
        let mut b = RateBridge::new(44100.0, 48000.0);
        let sig: Vec<f32> = (0..44100)
            .map(|i| (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 44100.0).sin() as f32)
            .collect();
        let mut out = Vec::with_capacity(49152);
        for blk in sig.chunks(512) {
            b.tx.push(blk);
            b.tx.drain_append(&mut out);
        }
        b.tx.push(&[]);
        b.tx.drain_append(&mut out);
        // length within chunk+filter tolerance of 48000
        assert!((46900..49200).contains(&out.len()), "len {}", out.len());
        assert!(out.iter().all(|v| v.is_finite()));
        // 440 Hz must dominate everything else we check
        let p440 = goertzel_pow(&out, 48000.0, 440.0);
        for f in [110.0, 1000.0, 4000.0] {
            assert!(p440 > 100.0 * goertzel_pow(&out, 48000.0, f), "leak at {f}");
        }
    }

    #[test]
    fn roundtrip_energy_holds() {
        // 44.1 -> 48 -> 44.1: RMS within a few dB, no NaNs (startup delay eats the
        // head/tail, so measure the middle)
        let mut b = RateBridge::new(44100.0, 48000.0);
        let sig: Vec<f32> = (0..22050)
            .map(|i| (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 44100.0).sin() as f32)
            .collect();
        let mut mid = Vec::with_capacity(49152);
        for blk in sig.chunks(311) {
            b.tx.push(blk);
            b.tx.drain_append(&mut mid);
        }
        let mut back: Vec<f32> = Vec::with_capacity(49152);
        for blk in mid.chunks(499) {
            b.rx.push(blk);
            let mut tmp = vec![0.0f32; 512];
            let g = b.rx.take(&mut tmp);
            back.extend_from_slice(&tmp[..g]);
        }
        let core = &back[back.len() / 4..back.len() * 3 / 4];
        let rms = (core.iter().map(|v| (v * v) as f64).sum::<f64>() / core.len() as f64).sqrt();
        assert!(rms > 0.25, "rms {rms} too low");
        assert!(core.iter().all(|v| v.is_finite()));
    }
}
