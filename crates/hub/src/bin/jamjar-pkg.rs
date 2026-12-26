//! jamjar-pkg <session dir> [--out DIR] [--click]
//!
//! Turns a hub-recorded session directory into a bundle: grid-aligned
//! stems per player, reference click, 16-bit mixdown preview, minimal
//! REAPER project (open = everything aligned), all zipped as <name>.zip.

use jamjar_hub::package::{self, BundleOpts};
use std::path::PathBuf;

fn die(msg: String) -> ! {
    eprintln!("jamjar-pkg: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut session: Option<PathBuf> = None;
    let mut out = PathBuf::from(".");
    let mut opts = BundleOpts::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--out" => {
                out = PathBuf::from(
                    args.next()
                        .unwrap_or_else(|| die("--out needs a value".into())),
                )
            }
            "--click" => opts.include_click_in_mix = true,
            "-h" | "--help" => {
                println!("usage: jamjar-pkg <session dir> [--out DIR] [--click]");
                return;
            }
            s if session.is_none() && !s.starts_with('-') => session = Some(PathBuf::from(s)),
            s => die(format!("unexpected argument: {s}")),
        }
    }
    let session = session
        .unwrap_or_else(|| die("usage: jamjar-pkg <session dir> [--out DIR] [--click]".into()));
    match package::package(&session, &out, &opts) {
        Ok(b) => {
            println!(
                "packaged {} players, {} intervals ({:.1} s) -> {}",
                b.players.len(),
                b.intervals,
                b.frames as f64 / b.sample_rate as f64,
                b.zip.display()
            );
            for p in b.players {
                println!("  stem: {p}");
            }
        }
        Err(e) => die(e.to_string()),
    }
}
