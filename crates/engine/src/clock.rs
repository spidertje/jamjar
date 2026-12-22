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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> Grid {
        Grid { bpm: 120.0, bpi: 16, sample_rate: 48000 }
    }

    #[test]
    fn fpi_120bpm_16beats_is_8_seconds() {
        assert_eq!(g().frames_per_interval(), 384_000);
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
        let grid = Grid { bpm: 137.0, bpi: 8, sample_rate: 48000 };
        let expected = (60.0f64 / 137.0 * 8.0 * 48000.0).round() as u64;
        assert_eq!(grid.frames_per_interval(), expected);
    }
}
