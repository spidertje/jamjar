//! Wire protocol. JSON control frames + JSON interval frames carrying
//! base64 f32-LE mono PCM (P0 prototype; Opus + binary frames in P1).

use serde::{Deserialize, Serialize};

pub const SR: u32 = 48000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    Join {
        room: String,
        token: String,
        name: String,
    },
    Welcome {
        session_id: String,
        players: Vec<String>,
        bpm: f64,
        bpi: u32,
        t0_millis: u64, // unix ms of grid frame 0
    },
    Ping {
        t0: f64, // client local clock (s)
    },
    Pong {
        t0: f64,
        t1: f64, // hub recv (s)
        t2: f64, // hub send (s)
    },
    Error {
        why: String,
    },
    IntervalUp {
        n: u64,
        pcm: String, // base64 of f32-LE mono @ SR
    },
    IntervalDown {
        n: u64,
        player: String,
        pcm: String,
    },
    PlayerJoined {
        player: String,
    },
    PlayerLeft {
        player: String,
    },
    Chat {
        player: String,
        text: String,
    },
}

pub fn b64_encode_pcm(samples: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    b64(&bytes)
}

pub fn b64_decode_pcm(s: &str) -> Vec<f32> {
    let bytes = from_b64(s);
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

// tiny stdlib-only base64 (no external dep in P0)
const TBL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TBL[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn from_b64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = TBL.iter().position(|&x| x == c).unwrap_or(0) as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_roundtrip() {
        let samples = vec![0.0f32, 1.0, -1.0, 0.5, f32::MIN, 1234.5678];
        let enc = b64_encode_pcm(&samples);
        let dec = b64_decode_pcm(&enc);
        assert_eq!(samples, dec);
    }

    #[test]
    fn msg_serde() {
        let m = Msg::IntervalUp {
            n: 7,
            pcm: "AAA=".into(),
        };
        let j = serde_json::to_string(&m).unwrap();
        assert!(j.contains("\"interval_up\""));
        let back: Msg = serde_json::from_str(&j).unwrap();
        match back {
            Msg::IntervalUp { n, .. } => assert_eq!(n, 7),
            _ => panic!("wrong variant"),
        }
    }
}
