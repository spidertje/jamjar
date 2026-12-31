//! Binary interval frames (protocol v2): interval payloads no longer ride
//! base64 JSON. Layout (all LE):
//!   [b'J'][b'J'][ver u8=2][kind u8: 1=up 2=down][n u64]
//!   (down only: [name_len u16][name utf8])
//!   [payload_len u32][opus blob]

pub const MAGIC: [u8; 2] = *b"JJ";
pub const VER: u8 = 2;
pub const KIND_UP: u8 = 1;
pub const KIND_DOWN: u8 = 2;
/// Hard protocol cap for an interval payload (a 8 s interval at 96 kbps
/// Opus is ~100 KB; 4 MiB is wildly generous and bounds parse-time copies).
pub const MAX_PAYLOAD: usize = 4 * 1024 * 1024;

pub struct IntervalFrame<'a> {
    pub kind: u8,
    pub n: u64,
    pub player: Option<&'a str>,
    pub payload: Vec<u8>,
}

pub fn build_up(n: u64, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(15 + payload.len());
    v.extend_from_slice(&MAGIC);
    v.push(VER);
    v.push(KIND_UP);
    v.extend_from_slice(&n.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn build_down(n: u64, player: &str, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(17 + player.len() + payload.len());
    v.extend_from_slice(&MAGIC);
    v.push(VER);
    v.push(KIND_DOWN);
    v.extend_from_slice(&n.to_le_bytes());
    v.extend_from_slice(&(player.len() as u16).to_le_bytes());
    v.extend_from_slice(player.as_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn parse(frame: &[u8]) -> Result<IntervalFrame<'_>, &'static str> {
    if frame.len() < 15 || frame[0] != MAGIC[0] || frame[1] != MAGIC[1] || frame[2] != VER {
        return Err("bad magic/version");
    }
    let kind = frame[3];
    if kind != KIND_UP && kind != KIND_DOWN {
        return Err("unknown kind");
    }
    let n = u64::from_le_bytes(frame[4..12].try_into().map_err(|_| "short frame")?);
    let mut off = 12usize;
    let mut player = None;
    if kind == KIND_DOWN {
        let plen =
            u16::from_le_bytes(frame[12..14].try_into().map_err(|_| "short frame")?) as usize;
        if frame.len() < 14 + plen {
            return Err("truncated name");
        }
        player = Some(std::str::from_utf8(&frame[14..14 + plen]).map_err(|_| "bad utf8")?);
        off = 14 + plen;
    }
    if frame.len() < off + 4 {
        return Err("truncated payload len");
    }
    let dlen =
        u32::from_le_bytes(frame[off..off + 4].try_into().map_err(|_| "short frame")?) as usize;
    if dlen > MAX_PAYLOAD {
        return Err("payload too large");
    }
    if frame.len() < off + 4 + dlen {
        return Err("truncated payload");
    }
    Ok(IntervalFrame {
        kind,
        n,
        player,
        payload: frame[off + 4..off + 4 + dlen].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_roundtrip() {
        let f = build_up(42, &[1, 2, 3, 4]);
        let p = parse(&f).unwrap();
        assert_eq!(p.kind, KIND_UP);
        assert_eq!(p.n, 42);
        assert_eq!(p.player, None);
        assert_eq!(p.payload, vec![1, 2, 3, 4]);
    }

    #[test]
    fn down_roundtrip_with_name() {
        let f = build_down(7, "alice", &[9; 100]);
        let p = parse(&f).unwrap();
        assert_eq!(p.kind, KIND_DOWN);
        assert_eq!(p.n, 7);
        assert_eq!(p.player, Some("alice"));
        assert_eq!(p.payload.len(), 100);
    }

    #[test]
    fn garbage_rejected() {
        assert!(parse(&[0, 0, 0]).is_err());
        assert!(parse(b"JJ\x02\x02garbage").is_err());
    }

    #[test]
    fn unknown_kind_rejected() {
        let mut f = build_up(1, &[9; 8]);
        f[3] = 7;
        assert!(matches!(parse(&f), Err(e) if e == "unknown kind"));
    }

    #[test]
    fn oversized_payload_len_rejected() {
        let mut f = build_up(1, &[9; 8]);
        f[12..16].copy_from_slice(&(MAX_PAYLOAD as u32 + 1).to_le_bytes());
        assert!(matches!(parse(&f), Err(e) if e == "payload too large"));
    }
}
