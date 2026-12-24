//! Hub-clock synchronisation (NTP-style). Client pings with t0; hub
//! replies with t1 (server receive) and t2 (server send) and client
//! stamps t3. offset = ((t1-t0)+(t2-t3))/2 picks the lowest-delay sample.

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub t0: f64,
    pub t1: f64,
    pub t2: f64,
    pub t3: f64,
}

impl Sample {
    pub fn offset(&self) -> f64 {
        ((self.t1 - self.t0) + (self.t2 - self.t3)) / 2.0
    }
    pub fn delay(&self) -> f64 {
        (self.t3 - self.t0) - (self.t2 - self.t1)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Sync {
    pub offset: f64, // add to local clock to get hub clock
    pub delay: f64,
}

pub fn estimate(samples: &[Sample]) -> Option<Sync> {
    let best = samples
        .iter()
        .filter(|s| s.delay() >= 0.0)
        .min_by(|a, b| a.delay().partial_cmp(&b.delay()).unwrap())?;
    Some(Sync {
        offset: best.offset(),
        delay: best.delay(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_offset_with_symmetric_delay() {
        // hub clock = local + 5.05, one-way network 0.1, server dwell 0.1
        let s = Sample {
            t0: 100.0,
            t1: 105.1,
            t2: 105.2,
            t3: 100.2,
        };
        let est = estimate(&[s]).unwrap();
        assert!((est.offset - 5.05).abs() < 1e-9);
        assert!((est.delay - 0.1).abs() < 1e-9);
    }

    #[test]
    fn picks_lowest_delay_sample() {
        let noisy = Sample {
            t0: 0.0,
            t1: 5.9,
            t2: 6.1,
            t3: 0.5,
        }; // delay 0.3
        let clean = Sample {
            t0: 10.0,
            t1: 15.05,
            t2: 15.15,
            t3: 10.1,
        }; // delay 0.0, offset 5.05
        let est = estimate(&[noisy, clean]).unwrap();
        assert!((est.offset - 5.05).abs() < 1e-9);
    }
}
