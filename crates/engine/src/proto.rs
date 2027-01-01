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
    /// Text chat for the room. Clients send `text` with `from` empty; the
    /// hub rewrites `from` to the *authenticated* name (no spoofing),
    /// strips control chars, caps length, rate-limits per connection, and
    /// relays to everyone. Transient by design: never written to disk.
    Chat {
        #[serde(default)]
        from: String,
        text: String,
    },
    /// Any room member may fire the shared tape deck (dashboard loads the
    /// slots). `slot` 255 = stop whatever the lane is playing.
    DeckPlay {
        slot: u8,
    },
    /// Hub broadcast: label of each loaded deck slot (fixed count) plus
    /// the slot currently on the lane (255 = idle).
    DeckState {
        slots: Vec<Option<String>>,
        playing: u8,
    },
    /// fold soundcheck ask: the hub starts relaying this client's own fold
    /// packets back to it (everyone else already receives them; clients
    /// normally skip their own salt). Absent `on` = off.
    LiveEcho {
        #[serde(default)]
        on: bool,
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
    fn chat_and_deck_frames() {
        let j = serde_json::to_string(&Msg::Chat {
            from: "ella".into(),
            text: "one more take?".into(),
        })
        .unwrap();
        assert!(j.contains("\"chat\""));
        let back: Msg = serde_json::from_str(&j).unwrap();
        assert!(matches!(back, Msg::Chat { ref from, .. } if from == "ella"));
        // clients send chat without a name; the hub fills it in
        let open: Msg = serde_json::from_str("{\"type\":\"chat\",\"text\":\"hi\"}").unwrap();
        assert!(matches!(open, Msg::Chat { ref from, .. } if from.is_empty()));
        let d: Msg = serde_json::from_str("{\"type\":\"deck_play\",\"slot\":3}").unwrap();
        assert!(matches!(d, Msg::DeckPlay { slot: 3 }));
        let s = serde_json::to_string(&Msg::DeckState {
            slots: vec![Some("count-in.wav".into()), None],
            playing: 255,
        })
        .unwrap();
        assert!(s.contains("deck_state"));
        let e: Msg = serde_json::from_str("{\"type\":\"live_echo\"}").unwrap();
        assert!(matches!(e, Msg::LiveEcho { on: false }));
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
