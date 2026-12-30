//! P3 session packager: turns a recorded session directory into a
//! portable bundle that lands in a DAW with zero manual alignment.
//!
//! Input layout (as written by the hub):
//!   <session>/session.json          grid + player manifest
//!   <session>/<player>/interval_NNNNNNNNN.wav   exact-fpi f32 mono
//!
//! Output bundle (written under --out, also zipped as <session>.zip):
//!   stems/<player>.wav   one continuous stem per player; intervals are
//!                        placed at their GRID index — a player who missed
//!                        interval N gets silence there, so stems always
//!                        line up with each other and with click.wav
//!   click.wav            grid reference click (downbeat 1500 Hz, others 1000)
//!   mixdown.wav          16-bit preview of everyone summed (hear it anywhere)
//!   jamjar.rpp           minimal REAPER project: tempo + one track per stem,
//!                        all items at 0 — open it and the jam is aligned
//!   session.json         copied manifest (provenance)

use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use jamjar_engine::{click::render_click, clock::Grid};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

fn eio(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

#[derive(Debug, Default)]
pub struct BundleOpts {
    /// Also fold the reference click into mixdown.wav (default: stems only,
    /// like a real mix; the click track is still in the bundle).
    pub include_click_in_mix: bool,
}

pub struct Bundle {
    pub zip: PathBuf,
    pub players: Vec<String>,
    pub intervals: u64,
    pub frames: u64,
    pub sample_rate: u32,
}

fn f32_spec(sample_rate: u32) -> WavSpec {
    WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 32,
        sample_format: SampleFormat::Float,
    }
}

/// One interval file -> samples (must be exactly fpi long; hub guarantees).
fn read_interval(path: &Path, fpi: usize) -> std::io::Result<Vec<f32>> {
    let mut r = WavReader::open(path).map_err(eio)?;
    let v: Vec<f32> = r
        .samples::<f32>()
        .map(|s| s.map_err(eio))
        .collect::<std::io::Result<Vec<f32>>>()?;
    if v.len() != fpi {
        return Err(eio(format!(
            "{}: expected {fpi} frames, got {}",
            path.display(),
            v.len()
        )));
    }
    Ok(v)
}

/// Scan `<session>/<player>/` for interval files, return the set of indices.
fn player_intervals(pdir: &Path) -> std::io::Result<Vec<u64>> {
    let mut ns = Vec::new();
    for e in std::fs::read_dir(pdir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(rest) = name.strip_prefix("interval_") {
            if let Some(digits) = rest.strip_suffix(".wav") {
                if let Ok(n) = digits.parse::<u64>() {
                    ns.push(n);
                }
            }
        }
    }
    Ok(ns)
}

fn discover_players(session: &Path, manifest: &serde_json::Value) -> Vec<String> {
    let mut set = BTreeSet::new();
    if let Some(arr) = manifest.get("players").and_then(|p| p.as_array()) {
        for p in arr {
            if let Some(s) = p.as_str() {
                set.insert(s.to_string());
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(session) {
        for e in rd.flatten() {
            if e.path().is_dir() && !player_intervals(&e.path()).unwrap_or_default().is_empty() {
                set.insert(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    // Keep only players that actually have stems on disk.
    set.into_iter()
        .filter(|n| {
            session.join(n).is_dir()
                && !player_intervals(&session.join(n))
                    .unwrap_or_default()
                    .is_empty()
        })
        .collect()
}

/// Grid-correct per-player stem: index N placed at N*fpi, gaps silent.
fn build_stem(session: &Path, player: &str, fpi: usize, count: u64) -> std::io::Result<Vec<f32>> {
    let mut stem = vec![0.0f32; fpi * count as usize];
    for n in player_intervals(&session.join(player))? {
        if n >= count {
            continue; // count is the global max; cannot happen, defensive
        }
        let path = session.join(player).join(format!("interval_{n:09}.wav"));
        let v = read_interval(&path, fpi)?;
        stem[n as usize * fpi..(n as usize + 1) * fpi].copy_from_slice(&v);
    }
    Ok(stem)
}

fn write_f32(path: &Path, samples: &[f32], sample_rate: u32) -> std::io::Result<()> {
    let mut w = WavWriter::create(path, f32_spec(sample_rate)).map_err(eio)?;
    for s in samples {
        w.write_sample(*s).map_err(eio)?;
    }
    w.finalize().map_err(eio)
}

/// Portable 16-bit preview: sum of tracks with a soft knee so a busy jam
/// does not crackle when it clips.
fn write_preview(path: &Path, tracks: &[&[f32]], sample_rate: u32) -> std::io::Result<()> {
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut w = WavWriter::create(path, spec).map_err(eio)?;
    let n = tracks.iter().map(|t| t.len()).max().unwrap_or(0);
    let mut buf = vec![0.0f32; n];
    for t in tracks {
        for (i, s) in t.iter().enumerate() {
            buf[i] += s;
        }
    }
    for s in buf {
        // soft knee: linear up to 0.9, then compress the tail into 0.1
        let t = s.abs();
        let y = if t <= 0.9 {
            t
        } else {
            0.9 + (t - 0.9).min(3.1) / 3.1 * 0.1
        };
        let s = y * s.signum();
        w.write_sample((s * 32767.0) as i16).map_err(eio)?;
    }
    w.finalize().map_err(eio)
}

/// Minimal REAPER project: every stem and the click at position 0. REAPER
/// is forgiving about absent fields; items derive length from the file.
fn write_rpp(path: &Path, grid: &Grid, players: &[String], frames: u64) -> std::io::Result<()> {
    let dur = frames as f64 / grid.sample_rate as f64;
    let mut f = std::fs::File::create(path).map_err(eio)?;
    writeln!(f, "<REAPER_PROJECT 0.1 \"jamjar\" 0").map_err(eio)?;
    writeln!(f, "  TEMPO {} 4 4", grid.bpm).map_err(eio)?;
    writeln!(f, "  PLAYRATE 1 1 0").map_err(eio)?;
    writeln!(f, "  <TRACK").map_err(eio)?;
    writeln!(f, "    NAME \"jamjar click\"").map_err(eio)?;
    writeln!(f, "    <ITEM").map_err(eio)?;
    writeln!(f, "      POSITION 0").map_err(eio)?;
    writeln!(f, "      LENGTH {dur}").map_err(eio)?;
    writeln!(f, "      LOOP 0").map_err(eio)?;
    writeln!(f, "      NAME \"click\"").map_err(eio)?;
    writeln!(f, "      <SOURCE WAVE").map_err(eio)?;
    writeln!(f, "        FILE \"click.wav\"").map_err(eio)?;
    writeln!(f, "      >").map_err(eio)?;
    writeln!(f, "    >").map_err(eio)?;
    writeln!(f, "  >").map_err(eio)?;
    for p in players {
        writeln!(f, "  <TRACK").map_err(eio)?;
        writeln!(f, "    NAME \"{p}\"").map_err(eio)?;
        writeln!(f, "    <ITEM").map_err(eio)?;
        writeln!(f, "      POSITION 0").map_err(eio)?;
        writeln!(f, "      LENGTH {dur}").map_err(eio)?;
        writeln!(f, "      LOOP 0").map_err(eio)?;
        writeln!(f, "      NAME \"{p}\"").map_err(eio)?;
        writeln!(f, "      <SOURCE WAVE").map_err(eio)?;
        writeln!(f, "        FILE \"stems/{p}.wav\"").map_err(eio)?;
        writeln!(f, "      >").map_err(eio)?;
        writeln!(f, "    >").map_err(eio)?;
        writeln!(f, "  >").map_err(eio)?;
    }
    writeln!(f, ">").map_err(eio)
}

/// Package a recorded session; returns bundle stats + zip path.
pub fn package(session: &Path, out: &Path, opts: &BundleOpts) -> std::io::Result<Bundle> {
    let manifest_raw = std::fs::read_to_string(session.join("session.json"))
        .map_err(|e| eio(format!("{}: {}", session.join("session.json").display(), e)))?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).map_err(eio)?;
    let get = |k: &str| -> std::io::Result<f64> {
        manifest
            .get(k)
            .and_then(|v| v.as_f64())
            .ok_or_else(|| eio(format!("session.json missing numeric field {k}")))
    };
    let grid = Grid {
        bpm: get("bpm")?,
        bpi: get("bpi")? as u32,
        sample_rate: get("sample_rate")? as u32,
    };
    let fpi = grid.frames_per_interval() as usize;
    let players = discover_players(session, &manifest);
    if players.is_empty() {
        return Err(eio("no players with interval stems found in session"));
    }

    // Global interval count: stems stop when the session's LAST uploaded
    // interval ends (players shorter than that end in silence — their gap).
    let count = players
        .iter()
        .filter_map(|p| player_intervals(&session.join(p)).ok())
        .flat_map(|v| v.into_iter().map(|n| n + 1))
        .max()
        .unwrap_or(0);
    if count == 0 {
        return Err(eio("session has no intervals"));
    }

    let bundle = out.join(
        session
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "jamjar-session".into()),
    );
    let stems_dir = bundle.join("stems");
    std::fs::create_dir_all(&stems_dir)?;

    let mut stems = Vec::new();
    for p in &players {
        let s = build_stem(session, p, fpi, count)?;
        write_f32(&stems_dir.join(format!("{p}.wav")), &s, grid.sample_rate)?;
        stems.push(s);
    }

    let one_click = render_click(&grid);
    if one_click.len() != fpi {
        return Err(eio("click render does not match grid interval length"));
    }
    let mut click = Vec::with_capacity(fpi * count as usize);
    for _ in 0..count {
        click.extend_from_slice(&one_click);
    }
    write_f32(&bundle.join("click.wav"), &click, grid.sample_rate)?;

    let mut tracks: Vec<&[f32]> = stems.iter().map(|s| s.as_slice()).collect();
    if opts.include_click_in_mix {
        tracks.push(&click);
    }
    write_preview(&bundle.join("mixdown.wav"), &tracks, grid.sample_rate)?;

    write_rpp(
        &bundle.join("jamjar.rpp"),
        &grid,
        &players,
        fpi as u64 * count,
    )?;
    std::fs::copy(session.join("session.json"), bundle.join("session.json"))?;

    // Zip the whole bundle: single file to send to a bandmate.
    let zip_path = out.join(format!(
        "{}.zip",
        bundle
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "jamjar-session".into())
    ));
    {
        use zip::write::{SimpleFileOptions, ZipWriter};
        let zf = std::fs::File::create(&zip_path)?;
        let mut zw = ZipWriter::new(zf);
        let zopt =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut add = |name: &str, data: &[u8]| -> std::io::Result<()> {
            zw.start_file(name, zopt)
                .map_err(|e| eio(format!("zip {name}: {e}")))?;
            zw.write_all(data)
                .map_err(|e| eio(format!("zip {name}: {e}")))
        };
        add("session.json", manifest_raw.as_bytes())?;
        // take notes travel with the recording: they are part of the tape
        if let Ok(nj) = std::fs::read(session.join("notes.json")) {
            add("notes.json", &nj)?;
        }
        add("jamjar.rpp", &std::fs::read(bundle.join("jamjar.rpp"))?)?;
        add("mixdown.wav", &std::fs::read(bundle.join("mixdown.wav"))?)?;
        add("click.wav", &std::fs::read(bundle.join("click.wav"))?)?;
        for p in &players {
            let sp = stems_dir.join(format!("{p}.wav"));
            add(&format!("stems/{p}.wav"), &std::fs::read(sp)?)?;
        }
        zw.finish().map_err(|e| eio(format!("zip finish: {e}")))?;
    }

    Ok(Bundle {
        zip: zip_path,
        players,
        intervals: count,
        frames: fpi as u64 * count,
        sample_rate: grid.sample_rate,
    })
}

/// Rehearsal tape of a live fold session (`--live-tape`). Member wavs are
/// already placed on the hub clock, so packaging is copy + mixdown + zip:
/// no grid math, no click, nothing to re-align.
pub fn package_live(session: &Path, out: &Path) -> std::io::Result<Bundle> {
    let manifest_raw = std::fs::read_to_string(session.join("session.json"))
        .map_err(|e| eio(format!("{}: {e}", session.join("session.json").display())))?;
    let m: serde_json::Value = manifest_raw
        .parse()
        .map_err(|e| eio(format!("session.json: {e}")))?;
    if m.get("mode").and_then(|s| s.as_str()) != Some("live") {
        return Err(eio("not a live tape session"));
    }
    let sr = m
        .get("sample_rate")
        .and_then(|s| s.as_f64())
        .unwrap_or(48000.0) as u32;

    // players = member dirs holding a tape.wav
    let mut players: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(session) {
        for e in rd.flatten() {
            if e.path().is_dir() && e.path().join("tape.wav").exists() {
                players.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    players.sort();
    if players.is_empty() {
        return Err(eio("no tapes recorded yet"));
    }

    let bundle = out.join(
        session
            .file_name()
            .ok_or_else(|| eio("session path has no name"))?,
    );
    let stems_dir = bundle.join("stems");
    std::fs::create_dir_all(&stems_dir)?;

    // member tapes, read as PCM16; the stem IS the member's own file
    let mut tracks: Vec<Vec<i16>> = Vec::new();
    for p in &players {
        let src = session.join(p).join("tape.wav");
        let mut r = WavReader::open(&src).map_err(eio)?;
        let v: Vec<i16> = r
            .samples::<i16>()
            .map(|s| s.map_err(eio))
            .collect::<Result<_, _>>()?;
        std::fs::copy(&src, stems_dir.join(format!("{p}.wav")))?;
        tracks.push(v);
    }

    // mixdown: everyone summed at the longest tape, saturating
    let frames = tracks.iter().map(|v| v.len()).max().unwrap_or(0);
    let mut mix = vec![0i16; frames];
    for v in &tracks {
        for (i, s) in v.iter().enumerate() {
            let x = mix[i] as i32 + *s as i32;
            mix[i] = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
    {
        let spec = WavSpec {
            channels: 1,
            sample_rate: sr,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut w = WavWriter::create(bundle.join("mixdown.wav"), spec).map_err(eio)?;
        for s in &mix {
            w.write_sample(*s).map_err(eio)?;
        }
        w.finalize().map_err(eio)?;
    }

    let readme = format!(
        "jamjar rehearsal tape - {name}\n\
         ================================\n\
         mode:        live fold (real-time jam over the internet)\n\
         members:     {members}\n\
         audio:       {sr} Hz, mono, PCM16\n\
         started:     {started} (unix ms, hub clock)\n\n\
         Every stem is one member's own recording, laid onto the hub's\n\
         clock at 20 ms resolution. Alignment is rehearsal-grade: expect\n\
         tens of milliseconds of slop between members, not a sample-\n\
         accurate grid. Gaps are places that member was not sending\n\
         (silence, never shifted left). mixdown.wav is everyone summed -\n\
         it plays anywhere; stems/ line up with it and with each other.\n",
        name = bundle
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default(),
        members = players.join(", "),
        sr = sr,
        started = m
            .get("started_millis")
            .and_then(|s| s.as_u64())
            .unwrap_or(0),
    );
    std::fs::write(bundle.join("README.txt"), readme)?;
    // NB: the bundle dir IS the session dir (root/<session>) - never
    // "copy" session.json onto itself, that truncates the manifest.
    // The zip gets the raw manifest we already parsed above.

    let zip_path = out.join(format!(
        "{}.zip",
        bundle
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "jamjar-tape".into())
    ));
    {
        use zip::write::{SimpleFileOptions, ZipWriter};
        let zf = std::fs::File::create(&zip_path)?;
        let mut zw = ZipWriter::new(zf);
        let zopt =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut add = |name: &str, data: &[u8]| -> std::io::Result<()> {
            zw.start_file(name, zopt)
                .map_err(|e| eio(format!("zip {name}: {e}")))?;
            zw.write_all(data)
                .map_err(|e| eio(format!("zip {name}: {e}")))
        };
        add("session.json", manifest_raw.as_bytes())?;
        add(
            "README.txt",
            std::fs::read(bundle.join("README.txt"))?.as_slice(),
        )?;
        add("mixdown.wav", &std::fs::read(bundle.join("mixdown.wav"))?)?;
        for p in &players {
            add(
                &format!("stems/{p}.wav"),
                &std::fs::read(stems_dir.join(format!("{p}.wav")))?,
            )?;
        }
        zw.finish().map_err(|e| eio(format!("zip finish: {e}")))?;
    }

    Ok(Bundle {
        zip: zip_path,
        players,
        intervals: 0,
        frames: frames as u64,
        sample_rate: sr,
    })
}
