//! The musical grid. The hub is the only clock authority; everything is
//! integer frames relative to session start. Interval N spans
//! [N*fpi, (N+1)*fpi). Clients play interval N while hearing N-1.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    pub bpm: f64,
    pub bpi: u32, // beats per interval
    pub sample_rate: u32,
}

impl Grid {
    pub fn frames_per_interval(&self) -> u64 {
        (60.0 / self.bpm * self.bpi as f64 * self.sample_rate as f64).round() as u64
    }

    pub fn interval_at(&self, frame: u64) -> u64 {
        frame / self.frames_per_interval()
    }

    pub fn phase_at(&self, frame: u64) -> u64 {
        frame % self.frames_per_interval()
    }

    pub fn start_frame(&self, interval: u64) -> u64 {
        interval * self.frames_per_interval()
    }

    pub fn beat_frames(&self) -> f64 {
        60.0 / self.bpm * self.sample_rate as f64
    }

    /// Anchor the capture grid to the host (DAW) transport instead of the raw
    /// wall clock: returns `(wait_frames, boundary_n)` where `wait_frames` is
    /// the number of audio samples until the NEXT host bar line (a multiple of
    /// `bpi` beats), and `boundary_n` is the hub interval that will be closed
    /// at that moment. The DAW must be at (or near) the session bpm; callers
    /// warn on mismatch. This keeps interval cuts aligned with DAW bars so
    /// per-interval DAW exports line up with hub stems at mixdown.
    pub fn anchor_to_host(&self, hub_frame: u64, song_pos_beats: f64) -> (u64, u64) {
        let bpi = self.bpi as f64;
        let to_bar = (bpi - song_pos_beats.rem_euclid(bpi)).rem_euclid(bpi);
        let wait = (to_bar * self.beat_frames()).round() as u64;
        (wait, (hub_frame + wait) / self.frames_per_interval())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> Grid {
        Grid {
            bpm: 120.0,
            bpi: 16,
            sample_rate: 48000,
        }
    }

    #[test]
    fn fpi_120bpm_16beats_is_8_seconds() {
        assert_eq!(g().frames_per_interval(), 384_000);
    }

    #[test]
    fn anchor_to_host_lands_on_bar_line() {
        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        }; // fpi 96000
           // song at beat 1.5 -> next bar (beat 4) is 2.5 beats = 60000 frames away
        let (wait, boundary) = grid.anchor_to_host(1000, 1.5);
        assert_eq!(wait, 60_000);
        assert_eq!(boundary, (1000 + 60_000) / 96_000);
        // exactly on a bar line -> wait 0
        assert_eq!(grid.anchor_to_host(0, 8.0), (0, 0));
        // negative-ish positions stay sane via rem_euclid
        let (w, _) = grid.anchor_to_host(0, 3.9);
        assert!((1.0..=2400.0).contains(&(w as f64)), "w={w}");
    }

    #[test]
    fn interval_boundaries() {
        let grid = g();
        assert_eq!(grid.interval_at(0), 0);
        assert_eq!(grid.interval_at(383_999), 0);
        assert_eq!(grid.interval_at(384_000), 1);
        assert_eq!(grid.interval_at(768_000), 2);
        assert_eq!(grid.phase_at(384_005), 5);
        assert_eq!(grid.start_frame(3), 1_152_000);
    }

    #[test]
    fn beat_frames_roundtrip() {
        // 0.5 s per beat at 120 bpm = 24000 samples
        assert!((g().beat_frames() - 24_000.0).abs() < 1e-9);
    }

    #[test]
    fn odd_bpm_rounds_to_nearest_frame() {
        let grid = Grid {
            bpm: 137.0,
            bpi: 8,
            sample_rate: 48000,
        };
        let expected = (60.0f64 / 137.0 * 8.0 * 48000.0).round() as u64;
        assert_eq!(grid.frames_per_interval(), expected);
    }
}
