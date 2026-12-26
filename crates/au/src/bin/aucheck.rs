// Headless AU host: drives JamJarAu through manguebyte's Harness (no macOS
// required), paced in wall-clock like a real AudioUnit, against a live hub +
// sim bassist. Verifies the shared audio core through the AU wrapper:
// others audible, click on the bar grid, dry input silenced.
//
// JJ_SR selects the host sample rate (default 44100: proves the bridge).

use std::time::{Duration, Instant};

use jamjar_au::JamJarAu;
use manguebyte_core::AudioBuffer;
use manguebyte_plugin::Harness;

fn goertzel(x: &[f32], freq: f64, sr: f64) -> f64 {
    let n = x.len() as f64;
    let w = 2.0 * std::f64::consts::PI * freq / sr;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = v as f64 + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / n
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sr: f64 = std::env::var("JJ_SR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(44_100.0);
    let block = 512usize;
    let secs = 12.0;
    let blocks = (secs * sr / block as f64) as usize;
    println!("[aucheck] host sample rate {sr} block {block} for {secs}s");

    let mut harness = Harness::<JamJarAu>::new(sr, block);
    // sanity: parameter plumbing through the AU param set
    harness.params().others_level.set(1.0);

    let start = Instant::now();
    let mut t = 0.0f64;
    let mut out: Vec<f32> = Vec::with_capacity((secs * sr) as usize);
    for b in 0..blocks {
        let mut input = AudioBuffer::<f32>::new(2, block);
        // 880 Hz sine, 1s on / 1s off per bar: our own dry signal
        let on = ((t % 2.0) < 1.0) as i32;
        if on == 1 {
            for i in 0..block {
                let tt = t + i as f64 / sr;
                let v = (2.0 * std::f64::consts::PI * 880.0 * tt).sin() as f32 * 0.2;
                input.channel_mut(0)[i] = v;
                input.channel_mut(1)[i] = v;
            }
        }
        let o = harness.process(&input);
        out.extend_from_slice(o.channel(0));
        t += block as f64 / sr;
        // real-time pacing: the hub grid is wall-clock
        let target = start + Duration::try_from_secs_f64(t)?;
        let now = Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
        if b % 240 == 0 {
            eprintln!("[aucheck] block {b}/{blocks} t={t:.2}");
        }
    }

    let seg = |a: f64, b: f64| -> Vec<f32> {
        let i = (a * sr) as usize;
        let j = ((b * sr) as usize).min(out.len());
        out[i.max(1)..j].to_vec()
    };
    let mut fails = 0usize;
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("[aucheck] {name}: {}", if ok { "PASS" } else { "FAIL" });
        println!("    {detail}");
        if !ok {
            fails += 1;
        }
    };

    // A) bandmates audible (sim plays 440/330/220 per interval)
    let others = [4.0, 5.0]
        .into_iter()
        .map(|a| {
            let s = seg(a, a + 1.0);
            goertzel(&s, 440.0, sr) + goertzel(&s, 330.0, sr) + goertzel(&s, 220.0, sr)
        })
        .fold(f64::NEG_INFINITY, f64::max);
    check("others-audible", others > 0.1, format!("level {others:.5}"));

    // B) click present on the grid: 1500 Hz peaks at bar boundaries
    let mut dbs: Vec<(f64, f64)> = Vec::new();
    let mut tt = 3.0;
    while tt + 0.16 < secs {
        let s = seg(tt, tt + 0.16);
        dbs.push((tt, goertzel(&s, 1500.0, sr)));
        tt += 0.08;
    }
    let peak = dbs.iter().map(|&(_, v)| v).fold(0.0f64, f64::max);
    let floor = dbs.iter().map(|&(_, v)| v).fold(f64::INFINITY, f64::min);
    // count bar-aligned click clusters (120 bpm -> bar = 2.0 s)
    let mut clusters = 0usize;
    let mut in_c = false;
    for (_, v) in &dbs {
        if *v > peak * 0.4 && !in_c {
            clusters += 1;
            in_c = true;
        } else if *v < peak * 0.2 {
            in_c = false;
        }
    }
    check(
        "click-grid",
        peak > 0.02 && clusters >= 2 && floor < peak / 10.0,
        format!("peak {peak:.5} clusters {clusters} floor {floor:.5}"),
    );

    // C) dry input silenced (we replace, not mix)
    let leak = seg(4.0, 5.0); // input tone is ON here
    let leak = goertzel(&leak, 880.0, sr);
    check(
        "dry-silenced",
        leak < 0.01,
        format!("880 Hz leak {leak:.5}"),
    );

    if fails > 0 {
        Err(format!("{fails} AU checks failed").into())
    } else {
        println!("[aucheck] PASS");
        Ok(())
    }
}
