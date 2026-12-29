//! Browser lane for jamjar: Opus codec + interval framing compiled to
//! wasm32 so a phone or laptop joins with nothing installed. Timing and
//! audio live in JS (WebAudio owns the clock); this crate is side-effect
//! free and mirrors `jamjar_engine::{codec, frame}` on the wire without
//! libopus (no C toolchain on wasm32).

use js_sys::Float32Array;
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use wasm_bindgen::prelude::*;

const SR: u32 = 48_000;
const FRAME_SAMPLES: usize = 960; // 20 ms @48k
const MAGIC: [u8; 2] = *b"JJ";
const VER: u8 = 2;
const KIND_UP: u8 = 1;
const KIND_DOWN: u8 = 2;
const MAX_PAYLOAD: usize = 4 * 1024 * 1024;

pub struct Jam {
    enc: OpusEncoder,
    dec: OpusDecoder,
    scratch: Vec<f32>,
}

impl Jam {
    fn new_inner() -> Result<Self, String> {
        let mut enc = OpusEncoder::new(SR as i32, 1, Application::RestrictedLowDelay)
            .map_err(|e| e.to_string())?;
        enc.bitrate_bps = 96_000;
        let dec = OpusDecoder::new(SR as i32, 1).map_err(|e| e.to_string())?;
        Ok(Jam {
            enc,
            dec,
            scratch: vec![0.0; FRAME_SAMPLES],
        })
    }

    fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut packet = vec![0u8; 4000];
        for chunk in pcm.chunks(FRAME_SAMPLES) {
            // Opus needs exact frame sizes: zero-pad the tail, decode trims.
            let data: std::borrow::Cow<[f32]> = if chunk.len() == FRAME_SAMPLES {
                std::borrow::Cow::Borrowed(chunk)
            } else {
                let mut padded = chunk.to_vec();
                padded.resize(FRAME_SAMPLES, 0.0);
                std::borrow::Cow::Owned(padded)
            };
            let n = self
                .enc
                .encode(&data, FRAME_SAMPLES, &mut packet)
                .map_err(|e| e.to_string())?;
            out.extend_from_slice(&(n as u32).to_le_bytes());
            out.extend_from_slice(&packet[..n]);
        }
        Ok(out)
    }

    /// one 960-sample frame -> bare opus packet (LIVE envelope is JS's job)
    fn live_encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
        let mut packet = vec![0u8; 4000];
        let data: std::borrow::Cow<[f32]> = if pcm.len() == FRAME_SAMPLES {
            std::borrow::Cow::Borrowed(pcm)
        } else {
            let mut padded = pcm.to_vec();
            padded.resize(FRAME_SAMPLES, 0.0);
            std::borrow::Cow::Owned(padded)
        };
        let n = self
            .enc
            .encode(&data, FRAME_SAMPLES, &mut packet)
            .map_err(|e| format!("{e:?}"))?;
        Ok(packet[..n].to_vec())
    }

    fn live_decode(&mut self, blob: &[u8]) -> Result<Vec<f32>, String> {
        let written = self
            .dec
            .decode(blob, FRAME_SAMPLES, &mut self.scratch)
            .map_err(|e| format!("{e:?}"))?;
        Ok(self.scratch[..written].to_vec())
    }

    fn decode(&mut self, blob: &[u8], frames: usize) -> Result<Vec<f32>, String> {
        let mut pcm = Vec::with_capacity(frames);
        let mut off = 0usize;
        while off + 4 <= blob.len() && pcm.len() < frames {
            let n = u32::from_le_bytes(blob[off..off + 4].try_into().unwrap()) as usize;
            off += 4;
            if n > blob.len() - off {
                return Err("truncated opus packet".into());
            }
            let written = self
                .dec
                .decode(&blob[off..off + n], FRAME_SAMPLES, &mut self.scratch)
                .map_err(|e| e.to_string())?;
            pcm.extend_from_slice(&self.scratch[..written]);
            off += n;
        }
        pcm.truncate(frames);
        Ok(pcm)
    }
}

#[wasm_bindgen]
pub struct JsJam {
    inner: Jam,
}

#[wasm_bindgen]
impl JsJam {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Result<JsJam, String> {
        Ok(JsJam {
            inner: Jam::new_inner()?,
        })
    }

    /// Parse one binary down-frame and decode its payload to PCM.
    /// Returns `{ n, player, pcm }` (Float32Array @48k mono, `frames`
    /// samples exactly — the caller knows the grid).
    #[wasm_bindgen(js_name = decodeFrame)]
    pub fn decode_frame(&mut self, data: &[u8], frames: usize) -> Result<JsValue, String> {
        if data.len() < 18 || data[0..2] != MAGIC || data[2] != VER || data[3] != KIND_DOWN {
            return Err("bad frame".into());
        }
        let n = u64::from_le_bytes(data[4..12].try_into().unwrap());
        let nlen = u16::from_le_bytes(data[12..14].try_into().unwrap()) as usize;
        if data.len() < 14 + nlen + 4 {
            return Err("truncated name".into());
        }
        let player = std::str::from_utf8(&data[14..14 + nlen])
            .map_err(|_| "bad name")?
            .to_string();
        let plen = u32::from_le_bytes(data[14 + nlen..18 + nlen].try_into().unwrap()) as usize;
        if plen > MAX_PAYLOAD || data.len() < 18 + nlen + plen {
            return Err("bad payload length".into());
        }
        let pcm = self
            .inner
            .decode(&data[18 + nlen..18 + nlen + plen], frames)?;
        let out = js_sys::Object::new();
        // interval numbers stay exact in f64 far past any real session
        js_sys::Reflect::set(&out, &"n".into(), &(n as f64).into())
            .map_err(|e| format!("{e:?}"))?;
        js_sys::Reflect::set(&out, &"player".into(), &player.into())
            .map_err(|e| format!("{e:?}"))?;
        js_sys::Reflect::set(&out, &"pcm".into(), &Float32Array::from(pcm.as_slice()))
            .map_err(|e| format!("{e:?}"))?;
        Ok(out.into())
    }

    /// Pin the encoder rate (the hub broadcasts its --bitrate in Welcome).
    #[wasm_bindgen(js_name = setBitrate)]
    pub fn set_bitrate(&mut self, bps: u32) {
        self.inner.enc.bitrate_bps = bps.clamp(16_000, 256_000) as i32;
    }

    /// Encode PCM (Float32Array @48k mono) into an up-frame for interval
    /// `n`. Returns Uint8Array, ready for ws.send().
    #[wasm_bindgen(js_name = encodeFrame)]
    pub fn encode_frame(&mut self, pcm: &[f32], n: f64) -> Result<js_sys::Uint8Array, String> {
        let blob = self.inner.encode(pcm)?;
        let mut v = Vec::with_capacity(15 + blob.len());
        v.extend_from_slice(&MAGIC);
        v.push(VER);
        v.push(KIND_UP);
        v.extend_from_slice(&(n.max(0.0) as u64).to_le_bytes());
        v.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        v.extend_from_slice(&blob);
        Ok(js_sys::Uint8Array::from(v.as_slice()))
    }

    /// Encode a 960-sample PCM frame for live (jam) mode.
    /// Returns a Uint8Array containing just theopus frame bytes (no envelope).
    /// The caller (JS) is responsible for adding the LIVE envelope via WebCrypto.
    #[wasm_bindgen(js_name = liveEncode)]
    pub fn live_encode(&mut self, pcm: &[f32]) -> Result<js_sys::Uint8Array, String> {
        let out = self.inner.live_encode(pcm)?;
        Ok(js_sys::Uint8Array::from(out.as_slice()))
    }

    /// Decode ONE live (jam) opus packet to PCM. The LIVE envelope
    /// (V|salt|seq|tag) is opened by JS via WebCrypto before calling this;
    /// what arrives here is the bare opus frame. Float32Array @48k mono.
    #[wasm_bindgen(js_name = liveDecode)]
    pub fn live_decode(&mut self, blob: &[u8]) -> Result<js_sys::Float32Array, String> {
        let pcm = self.inner.live_decode(blob)?;
        Ok(js_sys::Float32Array::from(pcm.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_encoder_output_decodes_with_libopus() {
        // wire-compatibility guard: the hub decodes with jamjar-engine
        // (libopus); our pure-Rust packets must survive it.
        let mut j = Jam::new_inner().unwrap();
        let pcm = vec![0.3f32; FRAME_SAMPLES * 5];
        let blob = j.encode(&pcm).unwrap();
        let mut engine = jamjar_engine::codec::Codec::new().unwrap();
        let back = engine
            .decode_interval(&blob, FRAME_SAMPLES * 5)
            .expect("libopus decodes pure-Rust packets");
        assert_eq!(back.len(), FRAME_SAMPLES * 5);
    }

    #[test]
    fn libopus_output_decodes_with_wasm_decoder() {
        let mut engine = jamjar_engine::codec::Codec::new().unwrap();
        let pcm = vec![0.3f32; FRAME_SAMPLES * 4];
        let blob = engine.encode_interval(&pcm).unwrap();
        let mut j = Jam::new_inner().unwrap();
        let back = j.decode(&blob, FRAME_SAMPLES * 4).unwrap();
        assert_eq!(back.len(), FRAME_SAMPLES * 4);
    }
    #[test]
    fn live_frame_roundtrips_through_libopus() {
        // the pure-Rust live packet must be decodable by the hub's libopus
        let mut j = Jam::new_inner().unwrap();
        let pcm = vec![0.3f32; FRAME_SAMPLES];
        let opus_bytes = j.live_encode(&pcm).unwrap();
        let mut framed = Vec::new();
        framed.extend_from_slice(&(opus_bytes.len() as u32).to_le_bytes());
        framed.extend_from_slice(&opus_bytes);
        let mut engine = jamjar_engine::codec::Codec::new().unwrap();
        let back = engine.decode_interval(&framed, FRAME_SAMPLES).unwrap();
        assert_eq!(back.len(), FRAME_SAMPLES);
    }

    #[test]
    fn live_envelope_and_opus_roundtrip() {
        // full browser-side pipeline minus network and WebCrypto:
        // encode -> seal -> open -> decode stays frame-accurate
        use jamjar_live::{Opener, Seal};
        let key = [3u8; 32];
        let mut j = Jam::new_inner().unwrap();
        let pcm: Vec<f32> = (0..FRAME_SAMPLES)
            .map(|i| 0.3 * (i as f32 * 0.05).sin())
            .collect();
        let opus = j.live_encode(&pcm).unwrap();
        let mut seal = Seal::new(&key, [1, 2, 3, 4]);
        let mut opener = Opener::new(&key, [1, 2, 3, 4]);
        let opened = opener.open(&seal.seal(&opus)).unwrap();
        let mut j2 = Jam::new_inner().unwrap();
        let back = j2.live_decode(&opened).unwrap();
        assert_eq!(back.len(), FRAME_SAMPLES);
    }
}
