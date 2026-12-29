//! Live-fold wire core (contract: docs/LIVE-WIRE.md).
//!
//! Three pieces, zero I/O, wasm-safe:
//! * [`Seal`]/[`Opener`] — AES-256-GCM envelopes `V|salt|seq|ct|tag` with
//!   per-source sequence replay windows.
//! * [`DelayLine`] — the receiver ring buffer: fixed target depth, grows a
//!   step on underrun (bloom), trims stale head on overrun.
//! * [`derive_key`] — the room key KDF.
//!
//! Audio codec stays per-client (libopus native / rusty_opus wasm); this
//! crate only ever sees already-encoded payload bytes.

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};

pub const V: u8 = 0x01;
/// version(1) + salt(4) + seq(8)
pub const HDR: usize = 13;
pub const TAG: usize = 16;
pub const SALT_LEN: usize = 4;
/// Opus 20 ms @ 48 kHz.
pub const FRAME_SAMPLES: usize = 960;
/// Slice-1 sanity bound for a single live payload (CBR 256k*20ms = 640 B;
/// 4 KiB is generous) — bounds parse-time copies like the grid frame does.
pub const MAX_PAYLOAD: usize = 4096;
/// How far below the newest seq a packet may arrive out of order and still
/// count as fresh (bits of the window).
pub const WINDOW: u64 = 256;

/// Room key: `SHA-256("jamjar-live-v1" || session_token_utf8)` — one line
/// each in sha2 and WebCrypto, identical result.
pub fn derive_key(token: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"jamjar-live-v1");
    h.update(token.as_bytes());
    h.finalize().into()
}

fn make_nonce(salt: [u8; SALT_LEN], seq: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&salt);
    n[4..].copy_from_slice(&seq.to_be_bytes());
    n
}

/// Sender side. The salt must be random and fixed for the sender's
/// session; `seq` starts at 0 and strictly increments.
pub struct Seal {
    cipher: Aes256Gcm,
    pub salt: [u8; SALT_LEN],
    seq: u64,
}

impl Seal {
    pub fn new(token: &str, salt: [u8; SALT_LEN]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(&derive_key(token)).expect("32-byte key"),
            salt,
            seq: 0,
        }
    }

    pub fn seal(&mut self, payload: &[u8]) -> Vec<u8> {
        let seq = self.seq;
        self.seq += 1;
        let mut out = Vec::with_capacity(HDR + payload.len() + TAG);
        out.push(V);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(payload);
        let aad: [u8; HDR] = out[..HDR].try_into().unwrap();
        let n = make_nonce(self.salt, seq);
        let nonce = Nonce::from_slice(&n);
        // encrypt_in_place_detached returns the tag; we append it.
        let tag = self
            .cipher
            .encrypt_in_place_detached(nonce, &aad, &mut out[HDR..])
            .expect("encryption cannot fail on fresh nonce");
        out.extend_from_slice(tag.as_slice());
        out
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    Short,
    Version,
    Replay,
    TooLarge,
    Tag,
}

/// Receiver side for exactly one source salt. The hub does not need
/// per-source openers (it relays sealed bytes blind); clients keep one of
/// these per peer salt from [`LiveRoster`]-style bindings.
pub struct Opener {
    cipher: Aes256Gcm,
    salt: [u8; SALT_LEN],
    newest: u64,
    seen: u128, // sliding bitmap of the 128 seqs below `newest`
    started: bool,
}

impl Opener {
    pub fn new(token: &str, salt: [u8; SALT_LEN]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(&derive_key(token)).expect("32-byte key"),
            salt,
            newest: 0,
            seen: 0,
            started: false,
        }
    }

    pub fn salt(&self) -> [u8; SALT_LEN] {
        self.salt
    }

    /// Unseal one wire packet; enforces version, size and the replay window.
    pub fn open(&mut self, pkt: &[u8]) -> Result<Vec<u8>, OpenError> {
        if pkt.len() < HDR + TAG {
            return Err(OpenError::Short);
        }
        if pkt[0] != V {
            return Err(OpenError::Version);
        }
        if pkt[1..1 + SALT_LEN] != self.salt {
            return Err(OpenError::Tag); // wrong source: never unseals
        }
        let seq = u64::from_be_bytes(pkt[5..13].try_into().unwrap());
        if self.started {
            if seq > self.newest {
                if seq > self.newest + WINDOW {
                    return Err(OpenError::Replay); // absurd future
                }
                let shift = seq - self.newest;
                self.seen = if shift >= 128 {
                    1
                } else {
                    (self.seen << shift) | 1
                };
                self.newest = seq;
            } else {
                let back = self.newest - seq;
                if back > WINDOW {
                    return Err(OpenError::Replay); // aged out
                }
                if back < 128 {
                    if (self.seen >> back) & 1 == 1 {
                        return Err(OpenError::Replay);
                    }
                    self.seen |= 1 << back;
                }
                // 128..=WINDOW back: accepted untracked (bitmap reach limit)
            }
        } else {
            self.started = true;
            self.newest = seq;
            self.seen = 1;
        }
        let dlen = pkt.len() - HDR - TAG;
        if dlen > MAX_PAYLOAD {
            return Err(OpenError::TooLarge);
        }
        let mut body = pkt[HDR..pkt.len() - TAG].to_vec();
        let n = make_nonce(self.salt, seq);
        let nonce = Nonce::from_slice(&n);
        let tag = aes_gcm::aead::generic_array::GenericArray::from_slice(&pkt[pkt.len() - TAG..]);
        self.cipher
            .decrypt_in_place_detached(nonce, &pkt[..HDR], &mut body, tag)
            .map_err(|_| OpenError::Tag)?;
        Ok(body)
    }
}

/// Receiver delay line for one source. Fed in 20 ms chunks by a network
/// thread, drained by the audio callback. `target` is in ms; underrun
/// grows the target by `GROW_MS` (one-shot bloom, manual reset upstream)
/// and counts a dropout; deep overrun drops the stale head.
pub struct DelayLine {
    buf: std::collections::VecDeque<f32>,
    target_ms: u32,
    max_ms: u32,
    sr: u32,
    pub dropouts: u64,
    pub trims: u64,
    pub bloomed: bool,
    // inter-arrival jitter EWMA (ms), fed by push() wall-clock hints
    jit_ewma_ms: f64,
    last_arrival_ms: u64,
}

pub const GROW_MS: u32 = 20;

impl DelayLine {
    pub fn new(target_ms: u32, max_ms: u32, sr: u32) -> Self {
        let cap = (max_ms as usize * sr as usize / 1000).max(FRAME_SAMPLES * 4);
        Self {
            buf: std::collections::VecDeque::with_capacity(cap),
            target_ms: target_ms.min(max_ms),
            max_ms,
            sr,
            dropouts: 0,
            trims: 0,
            bloomed: false,
            jit_ewma_ms: 0.0,
            last_arrival_ms: 0,
        }
    }

    fn target_frames(&self) -> usize {
        self.target_ms as usize * self.sr as usize / 1000
    }

    /// Push one decoded 20 ms chunk. `now_ms` is any monotonic ms clock;
    /// pass 0 to skip jitter estimation.
    pub fn push(&mut self, chunk: &[f32], now_ms: u64) {
        if now_ms > 0 {
            let last = self.last_arrival_ms;
            self.last_arrival_ms = now_ms;
            if last > 0 {
                let d = now_ms.saturating_sub(last);
                // expected inter-arrival is one frame (20 ms) per steady
                // feed; deviation is jitter, smoothed hard (alpha 1/8).
                let dev = (d as f64 - 20.0).abs();
                self.jit_ewma_ms += (dev - self.jit_ewma_ms) / 8.0;
            }
        }
        self.buf.extend(chunk);
        // overrun: if we are far past target + one bloom, shed the stale head
        let ceiling = self.target_frames() + 5 * FRAME_SAMPLES;
        while self.buf.len() > ceiling {
            let over = self.buf.len() - ceiling;
            for _ in 0..over.min(FRAME_SAMPLES) {
                self.buf.pop_front();
            }
            self.trims += 1;
        }
    }

    /// Drain `n` samples into `out`, zero-padding what has not arrived.
    /// Returns false if it underran (silence was needed).
    pub fn drain(&mut self, out: &mut [f32]) -> bool {
        let mut ok = true;
        for s in out.iter_mut() {
            match self.buf.pop_front() {
                Some(v) => *s = v,
                None => {
                    *s = 0.0;
                    if ok {
                        ok = false;
                        self.dropouts += 1;
                        if self.target_ms + GROW_MS <= self.max_ms {
                            self.target_ms += GROW_MS;
                            self.bloomed = true;
                        }
                    }
                }
            }
        }
        ok
    }

    pub fn fill_ms(&self) -> u32 {
        self.buf.len() as u32 * 1000 / self.sr
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn jitter_ms(&self) -> f64 {
        self.jit_ewma_ms
    }

    /// Manual reset of the bloom after the player acknowledges it.
    pub fn reset_bloom(&mut self, target_ms: u32) {
        self.target_ms = target_ms.min(self.max_ms);
        self.bloomed = false;
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(i: u8) -> Vec<u8> {
        vec![i; 200]
    }

    #[test]
    fn seal_open_roundtrip() {
        let salt = [1, 2, 3, 4];
        let mut seal = Seal::new("letmein", salt);
        let mut open = Opener::new("letmein", salt);
        for i in 0..5u8 {
            let pkt = seal.seal(&payload(i));
            assert_eq!(pkt[0], V);
            assert_eq!(open.open(&pkt).unwrap(), payload(i));
        }
    }

    #[test]
    fn wrong_key_and_wrong_salt_never_open() {
        let salt = [9; 4];
        let mut seal = Seal::new("a", salt);
        let mut wrong_key = Opener::new("b", salt);
        let mut wrong_salt = Opener::new("a", [8; 4]);
        let pkt = seal.seal(&payload(1));
        assert_eq!(wrong_key.open(&pkt), Err(OpenError::Tag));
        assert_eq!(wrong_salt.open(&pkt), Err(OpenError::Tag));
    }

    #[test]
    fn tamper_detected() {
        let salt = [5; 4];
        let mut seal = Seal::new("k", salt);
        let mut open = Opener::new("k", salt);
        let mut pkt = seal.seal(&payload(1));
        let mid = HDR + 3;
        pkt[mid] ^= 0x01;
        assert_eq!(open.open(&pkt), Err(OpenError::Tag));
    }

    #[test]
    fn replay_rejected_out_of_order_accepted() {
        let salt = [7; 4];
        let mut seal = Seal::new("k", salt);
        let mut open = Opener::new("k", salt);
        let p3 = seal.seal(&payload(3));
        let p4 = seal.seal(&payload(4));
        let p5 = seal.seal(&payload(5));
        assert!(open.open(&p5).is_ok()); // newest first
        assert!(open.open(&p3).is_ok()); // one back: window accepts
        assert!(open.open(&p4).is_ok()); // fills the gap
        assert_eq!(open.open(&p5), Err(OpenError::Replay)); // exact replay
        assert_eq!(open.open(&p3), Err(OpenError::Replay));
    }

    #[test]
    fn too_old_rejected_too_far_future_rejected() {
        let salt = [2; 4];
        let mut seal = Seal::new("k", salt);
        let mut open = Opener::new("k", salt);
        let first = seal.seal(&payload(0));
        assert!(open.open(&first).is_ok());
        // jump the seal far ahead
        for _ in 0..(WINDOW + 10) {
            let _ = seal.seal(&payload(1));
        }
        assert_eq!(open.open(&first), Err(OpenError::Replay)); // aged out
        let far = seal.seal(&payload(2));
        // pretend we only ever saw seq 0: far packet is absurd future
        let mut fresh = Opener::new("k", salt);
        fresh.open(&first).unwrap();
        assert_eq!(fresh.open(&far), Err(OpenError::Replay));
    }

    #[test]
    fn short_and_version() {
        let salt = [3; 4];
        let mut open = Opener::new("k", salt);
        assert_eq!(open.open(&[0; 10]), Err(OpenError::Short));
        let mut pkt = vec![0u8; HDR + TAG];
        pkt[1..1 + SALT_LEN].copy_from_slice(&salt);
        assert_eq!(open.open(&pkt), Err(OpenError::Version));
    }

    #[test]
    fn delayline_fill_underrun_bloom() {
        let mut dl = DelayLine::new(60, 200, 48_000);
        let chunk = vec![0.5f32; FRAME_SAMPLES];
        dl.push(&chunk, 0);
        assert_eq!(dl.fill_ms(), 20);
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        assert!(dl.drain(&mut out)); // the 20 ms we had
        assert!(!dl.drain(&mut out)); // underrun
        assert_eq!(dl.dropouts, 1);
        assert!(dl.bloomed);
        assert_eq!(dl.target_ms(), 80); // bloomed by 20
        dl.reset_bloom(60);
        assert!(!dl.bloomed);
        assert_eq!(dl.fill_ms(), 0);
    }

    #[test]
    fn delayline_overrun_trims() {
        let mut dl = DelayLine::new(20, 100, 48_000);
        let chunk = vec![0.25f32; FRAME_SAMPLES];
        for _ in 0..20 {
            dl.push(&chunk, 0);
        }
        assert!(dl.trims > 0);
        assert!(dl.fill_ms() <= 20 + 5 * 20);
    }

    #[test]
    fn key_stable_across_calls() {
        assert_eq!(derive_key("letmein"), derive_key("letmein"));
        assert_ne!(derive_key("letmein"), derive_key("letmeiN"));
    }
}
