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
    PlayerJoined {
        player: String,
    },
    PlayerLeft {
        player: String,
    },
    Kick {
        why: String,
    },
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
