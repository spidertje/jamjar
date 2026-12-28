//! A minimal peak-follower noise gate for the capture path: keeps open-mic
//! bleed (talkback, room hiss) out of the stems. Deliberally dumb — one
//! threshold in dBFS, fixed-ish musical attack/release, no sidechain.

#[derive(Debug, Clone, Copy)]
pub struct Gate {
    thr: f32,
    attack: f32,
    release: f32,
    env: f32,
}

impl Gate {
    /// `threshold_dbfs` e.g. -50.0; sr in Hz (48000). Out of range disables.
    pub fn new(threshold_dbfs: f64, sr: u32) -> Self {
        let dbfs = threshold_dbfs.clamp(-90.0, -20.0) as f32;
        let thr = 10f32.powf(dbfs / 20.0);
        let sr = sr.max(1) as f32;
        // ~10 ms attack, ~180 ms release: fast enough for transients,
        // slow enough to never clip a note off
        let attack = (-1.0 / (0.010 * sr)).exp();
        let release = (-1.0 / (0.180 * sr)).exp();
        Self {
            thr,
            attack,
            release,
            env: 0.0,
        }
    }

    pub fn disabled() -> Self {
        Self {
            thr: 0.0,
            attack: 1.0,
            release: 1.0,
            env: 1.0,
        }
    }

    /// Gate `buf` in place. Gain eases toward 1 above threshold, toward 0
    /// below it; silence never hard-switches (no click).
    pub fn process(&mut self, buf: &mut [f32]) {
        if self.thr <= 0.0 {
            return;
        }
        for x in buf.iter_mut() {
            let target = if x.abs() > self.thr { 1.0 } else { 0.0 };
            let c = if target > self.env {
                self.attack
            } else {
                self.release
            };
            self.env += (target - self.env) * (1.0 - c);
            *x *= self.env;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(buf: &[f32]) -> f32 {
        (buf.iter().map(|x| x * x).sum::<f32>() / buf.len() as f32).sqrt()
    }

    #[test]
    fn silence_is_gated_tone_passes() {
        let mut g = Gate::new(-50.0, 48000);
        let mut silent = vec![0.001f32; 9600]; // -60 dBFS
        g.process(&mut silent);
        assert!(rms(&silent) < 0.0005, "silence must attenuate");
        let mut tone = vec![0f32; 9600];
        for (i, s) in tone.iter_mut().enumerate() {
            *s = 0.5 * ((i as f32) * 0.05).sin();
        }
        g.process(&mut tone);
        assert!(rms(&tone) > 0.2, "tone must pass, rms {}", rms(&tone));
    }

    #[test]
    fn no_hard_clicks_on_onset() {
        let mut g = Gate::new(-40.0, 48000);
        // one sample at the start above threshold: gain must ramp, not jump
        let mut buf = vec![0.9f32, 0.0, 0.0, 0.0];
        g.process(&mut buf);
        assert!(buf[0] < 0.9 * 0.6, "first sample must ease in: {}", buf[0]);
    }

    #[test]
    fn disabled_gate_is_transparent() {
        let mut g = Gate::disabled();
        let mut buf = vec![0.25f32; 16];
        g.process(&mut buf);
        assert_eq!(buf[0], 0.25);
    }
}
