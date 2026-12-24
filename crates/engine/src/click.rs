//! Click track: the shared timing reference every client renders locally,
//! anchored to the hub's grid. One tick per beat, accent on beat 0.

use crate::clock::Grid;

pub fn render_click(grid: &Grid) -> Vec<f32> {
    let fpi = grid.frames_per_interval() as usize;
    let beat = grid.beat_frames();
    let mut out = vec![0.0f32; fpi];
    for b in 0..grid.bpi {
        let start = (b as f64 * beat).round() as usize;
        let freq = if b == 0 { 1500.0 } else { 1000.0 };
        let len = (0.03 * grid.sample_rate as f64) as usize; // 30 ms tick
        for i in 0..len {
            let idx = start + i;
            if idx < fpi {
                let env = (1.0 - i as f32 / len as f32).max(0.0);
                out[idx] += 0.5
                    * env
                    * (2.0 * std::f32::consts::PI * freq * i as f32 / grid.sample_rate as f32)
                        .sin();
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_is_exactly_one_interval_and_has_energy() {
        let grid = Grid {
            bpm: 120.0,
            bpi: 16,
            sample_rate: 48000,
        };
        let c = render_click(&grid);
        assert_eq!(c.len(), grid.frames_per_interval() as usize);
        let energy: f32 = c.iter().map(|s| s * s).sum();
        assert!(energy > 0.0);
    }
}
