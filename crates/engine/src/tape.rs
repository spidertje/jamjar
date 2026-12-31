//! Rehearsal-tape upload format (fold sessions with `--live-tape`).
//!
//! A member that wants its capture on the tape streams chunk frames over
//! the existing websocket: every member already holds the fold key and the
//! capability token from `Welcome.live_tape`, so the upload rides the same
//! authenticated channel as the fold itself — no second listener, no
//! unbounded HTTP body, and a chunk that made it is a chunk that survived
//! a later crash.
//!
//! Chunk layout (all big-endian):
//!
//! ```text
//! "JTP1" | u16 count | count * { u64 hub_ms | u16 len | opus_frame }
//! ```
//!
//! `hub_ms` is the sender's *capture* instant expressed in hub clock (the
//! sender maps its monotonic clock through the ping-synced pair, so stamps
//! stay corrected against drift); `opus_frame` is exactly one 20 ms CBR
//! fold frame — the same bytes its bandmates open. The hub places each
//! frame on the session timeline at `round((hub_ms - started)/20ms)`;
//! collisions (device jitter inside half a slot) resolve last-write, and
//! gaps stay silence — never a left-shift, same law as the grid stems.

pub const MAGIC: &[u8; 4] = b"JTP1";
/// one fold frame slot on the tape timeline
pub const SLOT_MS: u64 = 20;
/// frames per chunk cap (10 s of audio at 20 ms)
pub const MAX_CHUNK_FRAMES: usize = 500;
/// one opus frame cap (RFC-sized; fold is 20 ms CBR, far below)
pub const MAX_FRAME_LEN: usize = 1275;

/// One captured frame: hub-clock capture instant + raw opus payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rec {
    pub hub_ms: u64,
    pub opus: Vec<u8>,
}

/// Serialize records into one upload chunk.
pub fn write_chunk(recs: &[Rec]) -> Vec<u8> {
    let mut out = Vec::with_capacity(recs.len() * 160);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(recs.len() as u16).to_be_bytes());
    for r in recs {
        out.extend_from_slice(&r.hub_ms.to_be_bytes());
        out.extend_from_slice(&(r.opus.len() as u16).to_be_bytes());
        out.extend_from_slice(&r.opus);
    }
    out
}

/// Parse one upload chunk, enforcing every length on untrusted bytes.
pub fn parse_chunk(bytes: &[u8]) -> Result<Vec<Rec>, &'static str> {
    if bytes.len() < 6 || &bytes[..4] != MAGIC {
        return Err("bad tape magic");
    }
    let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    if count == 0 || count > MAX_CHUNK_FRAMES {
        return Err("tape chunk count out of range");
    }
    let mut recs = Vec::with_capacity(count);
    let mut p = 6usize;
    for _ in 0..count {
        if p + 10 > bytes.len() {
            return Err("tape chunk truncated");
        }
        let hub_ms = u64::from_be_bytes(
            bytes[p..p + 8]
                .try_into()
                .map_err(|_| "tape chunk truncated")?,
        );
        let len = u16::from_be_bytes([bytes[p + 8], bytes[p + 9]]) as usize;
        p += 10;
        if len == 0 || len > MAX_FRAME_LEN || p + len > bytes.len() {
            return Err("tape frame length out of range");
        }
        recs.push(Rec {
            hub_ms,
            opus: bytes[p..p + len].to_vec(),
        });
        p += len;
    }
    Ok(recs)
}

/// Timeline slot for a capture stamp, relative to the session origin.
/// Stamps before the session started (a skewed client) return `None`.
pub fn slot_of(hub_ms: u64, started_ms: u64) -> Option<i64> {
    if hub_ms < started_ms {
        return None;
    }
    let d = hub_ms - started_ms;
    Some(((d + SLOT_MS / 2) / SLOT_MS) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_roundtrips() {
        let recs = vec![
            Rec {
                hub_ms: 1_700_000_000_000,
                opus: vec![0xaa; 240],
            },
            Rec {
                hub_ms: 1_700_000_000_020,
                opus: vec![0x5a; 1],
            },
        ];
        assert_eq!(parse_chunk(&write_chunk(&recs)).unwrap(), recs);
    }

    #[test]
    fn hostile_chunks_rejected() {
        assert_eq!(parse_chunk(b"XXXX").err(), Some("bad tape magic"));
        assert_eq!(parse_chunk(&[]).err(), Some("bad tape magic"));
        // count claims far more records than bytes
        let mut bad = b"JTP1".to_vec();
        bad.extend_from_slice(&300u16.to_be_bytes());
        assert!(parse_chunk(&bad).is_err());
        // frame length over the cap
        let mut bad = b"JTP1".to_vec();
        bad.extend_from_slice(&1u16.to_be_bytes());
        bad.extend_from_slice(&7u64.to_be_bytes());
        bad.extend_from_slice(&4000u16.to_be_bytes());
        assert!(parse_chunk(&bad).is_err());
        // truncated tail
        let recs = vec![Rec {
            hub_ms: 9,
            opus: vec![1, 2, 3],
        }];
        let mut bytes = write_chunk(&recs);
        bytes.truncate(bytes.len() - 2);
        assert!(parse_chunk(&bytes).is_err());
    }

    #[test]
    fn slots_round_and_guard() {
        assert_eq!(slot_of(1000, 1000), Some(0));
        assert_eq!(slot_of(1009, 1000), Some(0)); // half-slot jitter absorbs
        assert_eq!(slot_of(1010, 1000), Some(1));
        assert_eq!(slot_of(999, 1000), None); // skewed clock: never negative
    }
}
