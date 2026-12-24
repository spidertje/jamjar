//! Stem recording. Every interval a player uploads is written as
//! `<session>/<player>/interval_<N>.wav`; the bundle (stems + manifest)
//! is the recording product. Grid math guarantees alignment.

use crate::clock::Grid;
use std::path::{Path, PathBuf};

pub struct StemWriter {
    dir: PathBuf,
}

fn eio(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

impl StemWriter {
    pub fn new(session_dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = session_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn spec(&self) -> hound::WavSpec {
        hound::WavSpec {
            channels: 1,
            sample_rate: crate::proto::SR,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        }
    }

    pub fn write_interval(
        &self,
        player: &str,
        grid: &Grid,
        n: u64,
        samples: &[f32],
    ) -> std::io::Result<PathBuf> {
        let pdir = self.dir.join(player);
        std::fs::create_dir_all(&pdir)?;
        let fpi = grid.frames_per_interval() as usize;
        assert_eq!(
            samples.len(),
            fpi,
            "stem must be exactly one interval long (grid alignment)"
        );
        // 9-digit zero pad: merge_player sorts lexicographically and must
        // stay correct past 99_999 intervals
        let path = pdir.join(format!("interval_{n:09}.wav"));
        let mut w = hound::WavWriter::create(&path, self.spec()).map_err(eio)?;
        for s in samples {
            w.write_sample(*s).map_err(eio)?;
        }
        w.finalize().map_err(eio)?;
        Ok(path)
    }

    /// Concatenate a player's intervals into one stem WAV (session export).
    pub fn merge_player(&self, player: &str) -> std::io::Result<PathBuf> {
        let pdir = self.dir.join(player);
        let mut intervals: Vec<_> = std::fs::read_dir(&pdir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("interval_"))
            .collect();
        intervals.sort_by_key(|e| e.file_name());
        let out = pdir.join("stem.wav");
        let mut w = hound::WavWriter::create(&out, self.spec()).map_err(eio)?;
        for entry in intervals {
            let mut reader = hound::WavReader::open(entry.path()).map_err(eio)?;
            for s in reader.samples::<f32>() {
                w.write_sample(s.map_err(eio)?).map_err(eio)?;
            }
        }
        w.finalize().map_err(eio)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_merge_roundtrip() {
        let grid = Grid {
            bpm: 120.0,
            bpi: 4,
            sample_rate: 48000,
        }; // 1 s intervals
        let tmp = std::env::temp_dir().join(format!("jjtest-{}", std::process::id()));
        let sw = StemWriter::new(&tmp).unwrap();
        for n in 0..3 {
            let s: Vec<f32> = (0..grid.frames_per_interval())
                .map(|i| (i as f32 * 0.01).sin())
                .collect();
            sw.write_interval("alice", &grid, n, &s).unwrap();
        }
        let merged = sw.merge_player("alice").unwrap();
        let r = hound::WavReader::open(merged).unwrap();
        assert_eq!(r.len() as u64, 3 * grid.frames_per_interval());
        std::fs::remove_dir_all(&tmp).ok();
    }
}
