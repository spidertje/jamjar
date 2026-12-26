//! Packager: grid placement, gap silence, bundle contents.
use hound::SampleFormat;
use jamjar_engine::{clock::Grid, stems::StemWriter};
use jamjar_hub::package::{self, BundleOpts};

fn sine(n: usize, freq: f64) -> Vec<f32> {
    (0..n)
        .map(|i| (0.5 * (2.0 * std::f64::consts::PI * freq * i as f64 / 96000.0)).sin() as f32)
        .collect()
}

fn mk_session(dir: &std::path::Path, grid: Grid) {
    let fpi = grid.frames_per_interval() as usize;
    let sw = StemWriter::new(dir).unwrap();
    // alice plays everything; bob misses interval 1 (dropout) — his stem
    // must keep the gap as silence, not shift interval 2 left.
    sw.write_interval("alice", &grid, 0, &sine(fpi, 440.0))
        .unwrap();
    sw.write_interval("alice", &grid, 1, &sine(fpi, 440.0))
        .unwrap();
    sw.write_interval("alice", &grid, 2, &sine(fpi, 440.0))
        .unwrap();
    sw.write_interval("bob", &grid, 0, &sine(fpi, 330.0))
        .unwrap();
    sw.write_interval("bob", &grid, 2, &sine(fpi, 330.0))
        .unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::json!({
            "app": "jamjar", "version": 2,
            "bpm": grid.bpm, "bpi": grid.bpi, "sample_rate": grid.sample_rate,
            "frames_per_interval": grid.frames_per_interval(),
            "t0_millis": 0, "players": ["alice", "bob"],
        })
        .to_string(),
    )
    .unwrap();
}

fn read_f32(p: &std::path::Path) -> Vec<f32> {
    hound::WavReader::open(p)
        .unwrap()
        .samples::<f32>()
        .map(|s| s.unwrap())
        .collect()
}

#[test]
fn bundle_is_grid_aligned_and_complete() {
    let grid = Grid {
        bpm: 120.0,
        bpi: 4,
        sample_rate: 96000,
    };
    let fpi = grid.frames_per_interval() as usize;
    let tmp = std::env::temp_dir().join(format!("jj-pkg-{}", std::process::id()));
    let sess = tmp.join("sess");
    let out = tmp.join("out");
    std::fs::create_dir_all(&sess).unwrap();
    mk_session(&sess, grid);

    let b = package::package(&sess, &out, &BundleOpts::default()).unwrap();
    assert_eq!(b.intervals, 3);
    assert_eq!(b.frames, 3 * fpi as u64);
    assert_eq!(b.players, vec!["alice".to_string(), "bob".to_string()]);

    let alice = read_f32(&out.join("sess/stems/alice.wav"));
    let bob = read_f32(&out.join("sess/stems/bob.wav"));
    assert_eq!(alice.len(), 3 * fpi);
    assert_eq!(bob.len(), 3 * fpi);
    // bob's missed interval is silent, and his interval 2 did NOT shift
    assert!(bob[fpi..2 * fpi].iter().all(|s| *s == 0.0));
    let win = |v: &[f32]| v.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        win(&bob[2 * fpi..]) > 0.3,
        "bob's interval 2 present at right place"
    );
    assert!(win(&bob[..fpi]) > 0.3);

    // click track on the same grid
    let click = read_f32(&out.join("sess/click.wav"));
    assert_eq!(click.len(), 3 * fpi);
    assert!(win(&click) > 0.1, "click has content");

    // mixdown is 16-bit, exact length, bounded
    let mut mr = hound::WavReader::open(out.join("sess/mixdown.wav")).unwrap();
    assert_eq!(mr.spec().bits_per_sample, 16);
    assert_eq!(mr.spec().sample_format, SampleFormat::Int);
    let mix: Vec<i16> = mr.samples::<i16>().map(|s| s.unwrap()).collect();
    assert_eq!(mix.len(), 3 * fpi);

    // REAPER project: tempo + one FILE line per stem + click
    let rpp = std::fs::read_to_string(out.join("sess/jamjar.rpp")).unwrap();
    assert!(rpp.contains("TEMPO 120 4 4"));
    assert!(rpp.contains("FILE \"stems/alice.wav\""));
    assert!(rpp.contains("FILE \"stems/bob.wav\""));
    assert!(rpp.contains("FILE \"click.wav\""));

    // zip carries the whole bundle
    let zf = std::fs::File::open(&b.zip).unwrap();
    let mut z = zip::ZipArchive::new(zf).unwrap();
    let mut names: Vec<_> = (0..z.len())
        .map(|i| z.by_index(i).unwrap().name().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "click.wav",
            "jamjar.rpp",
            "mixdown.wav",
            "session.json",
            "stems/alice.wav",
            "stems/bob.wav",
        ]
    );

    // error path: no stems
    let empty = tmp.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(
        empty.join("session.json"),
        r#"{"bpm":120,"bpi":4,"sample_rate":96000}"#,
    )
    .unwrap();
    assert!(package::package(&empty, &out, &BundleOpts::default()).is_err());

    std::fs::remove_dir_all(&tmp).ok();
}
