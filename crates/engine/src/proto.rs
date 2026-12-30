//! Wire protocol control frames (JSON). Audio intervals ride binary frames
//! (see `frame`), NOT JSON — never reintroduce PCM payloads here.

use serde::{Deserialize, Serialize};

pub const SR: u32 = 48000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    Join {
        room: String,
        token: String,
        name: String,
        /// live-fold (jam) request; absent/false = classic grid session.
        #[serde(default)]
        live: bool,
    },
    Welcome {
        session_id: String,
        players: Vec<String>,
        bpm: f64,
        bpi: u32,
        t0_millis: u64, // unix ms of grid frame 0
        /// wire bitrate the hub expects, bits/s. Default keeps old clients
        /// (which never send the field) at the historic 96 kbps.
        #[serde(default = "default_bitrate")]
        bitrate: u32,
        /// room type: "grid" (recorded interval jam) or "jam" (live fold,
        /// ephemeral). Absent = grid, so old clients keep working.
        #[serde(default = "default_mode")]
        mode: String,
        /// live fold room key, 64 hex chars: random per hub boot, delivered
        /// to every member over the (w)ss channel — invite-code joiners
        /// never see the room token, so the key cannot be derived from it.
        #[serde(default)]
        live_key: String,
        /// rehearsal tape (hub `--live-tape`, fold rooms): session dir name
        /// plus a capability token bound to (session, this member). It lets
        /// that one member stream its own capture chunks, nothing else.
        /// Absent means no tape: "nothing is recorded" stays true.
        #[serde(default)]
        live_tape: Option<LiveTape>,
    },
    Ping {
        t0: f64, // client local clock (s)
    },
    Pong {
        t0: f64,
        t1: f64, // hub recv (s)
        t2: f64, // hub send (s)
    },
    /// per-client network/report card, sent every few seconds; the hub
    /// relays a merged snapshot to everyone as `room_stats`
    Stats {
        sent: u64,
        heard: u64,
        dropouts: u64,
        rtt_ms: f64,
    },
    /// hub broadcast: latest Stats per player (mixer-visible network story)
    RoomStats {
        players: Vec<PlayerNet>,
    },
    Error {
        why: String,
    },
    PlayerJoined {
        player: String,
    },
    PlayerLeft {
        player: String,
    },
    Kick {
        why: String,
    },
    /// live-fold: a joined client announces its 4-byte sender salt so the
    /// hub can map relayed packets (salt -> name) and peers can open them.
    LiveSalt {
        salt: [u8; 4],
    },
    /// hub broadcast in jam rooms: everyone's salt, so each client builds a
    /// per-source opener and skips its own salt.
    LiveRoster {
        peers: Vec<LivePeer>,
    },
    /// fold tape: claim the upload lane with the capability from
    /// `Welcome.live_tape`; the hub answers `TapeReady` or `TapeError`.
    TapeOpen {
        session: String,
        token: String,
    },
    TapeReady {
        session: String,
    },
    /// fold tape: no more chunks; the hub finalizes this member's wav.
    TapeClosed {},
    /// fold tape: refusal (bad capability, wrong session, caps exceeded).
    TapeError {
        why: String,
    },
}

/// Rehearsal-tape announcement carried in `Welcome` for fold members.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTape {
    pub session: String,
    pub token: String,
}

/// One live sender's identity for the fold roster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LivePeer {
    pub name: String,
    pub salt: [u8; 4],
}

/// One player's slice of the network story (round-trip + audio counters).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerNet {
    pub name: String,
    pub rtt_ms: f64,
    pub heard: u64,
    pub sent: u64,
    pub dropouts: u64,
}

pub fn default_bitrate() -> u32 {
    96_000
}

pub fn default_mode() -> String {
    "grid".into()
}

/// Clients must reject nonsensical grids (bpm=0/NaN panics frame math).
pub fn valid_grid(bpm: f64, bpi: u32) -> bool {
    bpm.is_finite() && (20.0..=300.0).contains(&bpm) && (1..=64).contains(&bpi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_serde() {
        let m = Msg::Ping { t0: 1.5 };
        let j = serde_json::to_string(&m).unwrap();
        assert!(j.contains("\"ping\""));
        let back: Msg = serde_json::from_str(&j).unwrap();
        match back {
            Msg::Ping { t0 } => assert_eq!(t0, 1.5),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn grid_validation() {
        assert!(valid_grid(120.0, 4));
        assert!(!valid_grid(0.0, 4));
        assert!(!valid_grid(f64::NAN, 4));
        assert!(!valid_grid(120.0, 0));
        assert!(!valid_grid(-90.0, 4));
    }
}
