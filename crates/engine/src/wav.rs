//! Minimal RIFF/WAVE reader for the hub-side backing lane: uploaded
//! tracks become 48 kHz mono grids of samples the hub can stream like a
//! virtual band member. Supports PCM 8/16/24/32 int and IEEE float, any
//! channel count (downmixed to mono). No dependencies, no temp files.

/// Parse a WAV blob into (sample_rate, mono samples).
pub fn parse(bytes: &[u8]) -> Result<(u32, Vec<f32>), String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // (format, ch, sr, bits)
    let mut data: Option<(usize, usize)> = None; // (start, len)
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = pos + 8;
        if body + len > bytes.len() {
            // tolerate a missing final pad byte
            if id == b"data" {
                data = Some((body, bytes.len() - body));
                break;
            }
            return Err("truncated chunk".into());
        }
        match id {
            b"fmt " if len >= 16 => {
                let f = u16::from_le_bytes(bytes[body..body + 2].try_into().unwrap());
                let ch = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().unwrap());
                let sr = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().unwrap());
                let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().unwrap());
                fmt = Some((f, ch, sr, bits));
            }
            b"data" => data = Some((body, len)),
            _ => {}
        }
        pos = body + len + (len % 2); // chunks are word-aligned
    }
    let (format, ch, sr, bits) = fmt.ok_or("no fmt chunk")?;
    let (start, dlen) = data.ok_or("no data chunk")?;
    if ch == 0 || !(8000..=192_000).contains(&sr) {
        return Err("unsupported wav header".into());
    }
    let bytes_per_sample = (bits / 8) as usize;
    if bytes_per_sample == 0 || dlen.saturating_mul(2) > 512 * 1024 * 1024 {
        return Err("implausible data chunk".into());
    }
    let frame_bytes = bytes_per_sample * ch as usize;
    let frames = dlen / frame_bytes.max(1);
    let mut out = vec![0f32; frames];
    let raw = &bytes[start..start + frames * frame_bytes];
    match (format, bits) {
        (1, 8) => out
            .iter_mut()
            .zip(raw.chunks(ch as usize))
            .for_each(|(o, f)| {
                *o = f.iter().map(|&s| (s as f32 - 128.0) / 128.0).sum::<f32>() / ch as f32
            }),
        (1, 16) => out
            .iter_mut()
            .zip(raw.chunks(frame_bytes))
            .for_each(|(o, f)| {
                *o = f
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                    .sum::<f32>()
                    / ch as f32
            }),
        (1, 24) => out
            .iter_mut()
            .zip(raw.chunks(frame_bytes))
            .for_each(|(o, f)| {
                *o = f
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|b| {
                        let v = (b[0] as i32) | (b[1] as i32) << 8 | (b[2] as i32) << 16;
                        (v << 8) as f32 / 2147483648.0
                    })
                    .sum::<f32>()
                    / ch as f32
            }),
        (1, 32) => out
            .iter_mut()
            .zip(raw.chunks(frame_bytes))
            .for_each(|(o, f)| {
                *o = f
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64 / 4294967296.0)
                    .sum::<f64>() as f32
                    / ch as f32
            }),
        (3, 32) => out
            .iter_mut()
            .zip(raw.chunks(frame_bytes))
            .for_each(|(o, f)| {
                *o = f
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .sum::<f32>()
                    / ch as f32
            }),
        (3, 64) => out
            .iter_mut()
            .zip(raw.chunks(frame_bytes))
            .for_each(|(o, f)| {
                *o = f
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| {
                        let mut a = [0u8; 8];
                        a.copy_from_slice(b);
                        f64::from_le_bytes(a) as f32
                    })
                    .sum::<f32>()
                    / ch as f32
            }),
        _ => return Err(format!("unsupported wav format {format}/{bits} bit")),
    }
    Ok((sr, out))
}

/// One-shot offline resample into 48 kHz mono (backing-lane uploads).
/// Rubato's streaming converter is fed the whole file at once; a short
/// zero tail flushes the filter.
pub fn to_48k(in_rate: u32, samples: Vec<f32>) -> Vec<f32> {
    if in_rate == crate::proto::SR {
        return samples;
    }
    let mut d = crate::resample::Dir::new(in_rate as f64, crate::proto::SR as f64);
    d.push(&samples);
    d.push(&[0.0; 1024]);
    let mut out = Vec::with_capacity(samples.len() + 2048);
    let mut buf = vec![0f32; 8192];
    while d.available() > 0 {
        let k = d.take(&mut buf);
        out.extend_from_slice(&buf[..k]);
        if k == 0 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(fmt: u16, bits: u16, payload: &[u8], sr: u32, ch: u16) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + payload.len()) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&fmt.to_le_bytes());
        v.extend_from_slice(&ch.to_le_bytes());
        v.extend_from_slice(&sr.to_le_bytes());
        v.extend_from_slice(&(sr * ch as u32 * bits as u32 / 8).to_le_bytes());
        v.extend_from_slice(&(ch * bits / 8).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn pcm16_mono() {
        let p: Vec<u8> = (-32768i16..32767i16)
            .step_by(4096)
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let (sr, s) = parse(&wav(1, 16, &p, 48000, 1)).unwrap();
        assert_eq!(sr, 48000);
        assert!((s[0] + 1.0).abs() < 1e-3);
    }

    #[test]
    fn float32_stereo_downmix() {
        let mut p = Vec::new();
        for _ in 0..10 {
            p.extend_from_slice(&0.5f32.to_le_bytes());
            p.extend_from_slice(&(-0.5f32).to_le_bytes());
        }
        let (_, s) = parse(&wav(3, 32, &p, 44100, 2)).unwrap();
        assert_eq!(s.len(), 10);
        assert!(s.iter().all(|v| v.abs() < 1e-6));
    }

    #[test]
    fn pcm24_roundtrip() {
        let v = 0x7FFFFFi32; // near full scale
        let p = vec![
            (v & 0xff) as u8,
            ((v >> 8) & 0xff) as u8,
            ((v >> 16) & 0xff) as u8,
        ];
        let (_, s) = parse(&wav(1, 24, &p, 48000, 1)).unwrap();
        assert!(s[0] > 0.99);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"not a wav at all").is_err());
    }
}
