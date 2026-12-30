//! Opus codec for interval payloads: music mode, 48 kHz mono (P1),
//! 96 kbps VBR. An interval is encoded as 20 ms frames packed with
//! u32-LE length prefixes; the last frame is zero-padded and trimmed
//! on decode, so round-trips are exactly frame-accurate.

pub const FRAME_SAMPLES: usize = 960; // 20 ms @ 48k
pub const BITRATE: i32 = 96_000;

pub struct Codec {
    enc: opus::Encoder,
    dec: opus::Decoder,
}

pub type CodecError = String;

impl Codec {
    pub fn new() -> Result<Self, CodecError> {
        Self::with_bitrate(BITRATE)
    }

    /// Same codec, encoder pinned to `bps` bits/s (hub broadcasts the rate
    /// in Welcome so the whole band encodes alike).
    pub fn with_bitrate(bps: i32) -> Result<Self, CodecError> {
        let mut enc = opus::Encoder::new(
            crate::proto::SR,
            opus::Channels::Mono,
            opus::Application::Audio,
        )
        .map_err(|e| e.to_string())?;
        enc.set_bitrate(opus::Bitrate::Bits(bps))
            .map_err(|e| e.to_string())?;
        enc.set_vbr(true).map_err(|e| e.to_string())?;
        enc.set_signal(opus::Signal::Music)
            .map_err(|e| e.to_string())?;
        let dec = opus::Decoder::new(crate::proto::SR, opus::Channels::Mono)
            .map_err(|e| e.to_string())?;
        Ok(Self { enc, dec })
    }

    /// PCM (mono f32) -> packed Opus frames.
    pub fn encode_interval(&mut self, pcm: &[f32]) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 3840];
        for chunk in pcm.chunks(FRAME_SAMPLES) {
            // Opus requires valid frame sizes: zero-pad the tail, decode trims.
            let data: std::borrow::Cow<[f32]> = if chunk.len() == FRAME_SAMPLES {
                std::borrow::Cow::Borrowed(chunk)
            } else {
                let mut padded = chunk.to_vec();
                padded.resize(FRAME_SAMPLES, 0.0);
                std::borrow::Cow::Owned(padded)
            };
            let n = self
                .enc
                .encode_float(&data, &mut buf)
                .map_err(|e| e.to_string())?;
            out.extend_from_slice(&(n as u32).to_le_bytes());
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    /// Packed Opus frames -> PCM, trimmed to exactly `frames` samples.
    pub fn decode_interval(&mut self, blob: &[u8], frames: usize) -> Result<Vec<f32>, CodecError> {
        let mut out = Vec::with_capacity(frames);
        let mut i = 0usize;
        let mut buf = vec![0.0f32; FRAME_SAMPLES + 120];
        while i + 4 <= blob.len() {
            let n = u32::from_le_bytes([blob[i], blob[i + 1], blob[i + 2], blob[i + 3]]) as usize;
            i += 4;
            if i + n > blob.len() {
                return Err("truncated opus stream".into());
            }
            let decoded = self
                .dec
                .decode_float(&blob[i..i + n], &mut buf, false)
                .map_err(|e| e.to_string())?;
            out.extend_from_slice(&buf[..decoded]);
            i += n;
        }
        out.truncate(frames);
        if out.len() < frames {
            out.resize(frames, 0.0); // pad: keeps grid alignment sacred
        }
        Ok(out)
    }
}

impl Default for Codec {
    fn default() -> Self {
        Self::new().expect("opus init")
    }
}

/// Single-fold-frame decoder for the rehearsal tape: fold payloads are one
/// raw Opus 20 ms frame each (LIVE-WIRE), not interval blobs, so the tape
/// writer on the hub needs a frame-at-a-time path. Decode-only: the hub
/// never re-encodes anyone's audio.
pub struct LiveCodec {
    dec: opus::Decoder,
}

impl LiveCodec {
    pub fn new() -> Result<Self, CodecError> {
        let dec = opus::Decoder::new(crate::proto::SR, opus::Channels::Mono)
            .map_err(|e| e.to_string())?;
        Ok(Self { dec })
    }

    /// Decode one fold frame into `out` (>= FRAME_SAMPLES usable). Returns
    /// the sample count written (960 for a full 20 ms frame).
    pub fn decode_frame(&mut self, in_buf: &[u8], out: &mut [f32]) -> Result<usize, CodecError> {
        self.dec
            .decode_float(in_buf, out, false)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / 48000.0).sin())
            .collect()
    }

    fn goertzel_mag(xs: &[f32], freq: f32, sr: f32) -> f32 {
        let w = 2.0 * std::f32::consts::PI * freq / sr;
        let c = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in xs {
            let s0 = x + c * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - c * s1 * s2).max(0.0).sqrt()
    }

    #[test]
    fn interval_roundtrip_exact_length() {
        let mut codec = Codec::new().unwrap();
        let pcm = sine(440.0, 96_000); // 2 s
        let blob = codec.encode_interval(&pcm).unwrap();
        assert!(
            blob.len() * 4 < pcm.len() * 4 / 2,
            "opus should compress 2s music below half"
        );
        let back = codec.decode_interval(&blob, 96_000).unwrap();
        assert_eq!(back.len(), 96_000);
        // Opus has codec delay (~25 ms) so compare spectral magnitude,
        // not sample correlation: the 440 Hz energy must survive.
        let m_in = goertzel_mag(&pcm, 440.0, 48000.0);
        let m_out = goertzel_mag(&back, 440.0, 48000.0);
        let ratio = m_out / m_in;
        assert!(ratio > 0.9, "opus 440Hz magnitude ratio {ratio}");
    }

    #[test]
    fn odd_interval_length_pads_and_trims() {
        let mut codec = Codec::new().unwrap();
        let pcm = sine(330.0, 1000); // not a multiple of 960
        let blob = codec.encode_interval(&pcm).unwrap();
        let back = codec.decode_interval(&blob, 1000).unwrap();
        assert_eq!(back.len(), 1000);
    }
}
