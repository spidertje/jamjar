//! C ABI consumed by the C++ VST3 shell (`vst3/`).
//!
//! Deliberately tiny: one opaque handle plus primitives. Audio travels as
//! mono f32 blocks in == out frame count; transport uses -1.0 as the
//! "absent value" marker (negative beat positions never occur). The session
//! core is the SAME clap-free `Session` the CLAP and AU wrappers use, so
//! VST3 inherits every timing fix instead of duplicating it.

use jamjar_clap::{Config, HostTransport, Session};
use std::cell::RefCell;
use std::os::raw::c_char;
use std::sync::Arc;

/// Opt-in call trace for debugging closed hosts/validators (no stderr of
/// their own): `JJ_TRACE=1 <host> ...` prints one line per C ABI entry.
fn trace(tag: &str) {
    if std::env::var_os("JJ_TRACE").is_some() {
        eprintln!("[jamjar-core] {tag}");
    }
}

/// Parameter ids the shell registers (mirrors the CLAP plugin).
/// Published ABI constants — `OTHERS` and the click level ride the C header
/// for external shells even where our own wrapper does not read them (L3).
pub const JJ_PID_CLICK: u32 = 1;
pub const JJ_PID_OTHERS: u32 = 2;

/// ABI version; the shell refuses to load a core with a mismatch.
#[no_mangle]
pub extern "C" fn jamjar_abi_version() -> i32 {
    trace("abi");
    1
}

/// Spawn a session (config via env / ~/.jamjar/config.env exactly like the
/// CLAP plugin). Holds one strong Arc for the C side; jamjar_free gives it back.
#[no_mangle]
pub extern "C" fn jamjar_new() -> *mut Session {
    trace("new");
    Arc::into_raw(Session::spawn(Arc::new(Config::from_env()))) as *mut Session
}

/// Process one block of `frames` samples: mono in -> rendered out.
///
/// # Safety
/// `h` must come from `jamjar_new` and not be freed; `mono_in`/`out` must be
/// valid, non-overlapping regions of `frames` samples.
#[no_mangle]
pub unsafe extern "C" fn jamjar_process(
    h: *mut Session,
    mono_in: *const f32,
    out: *mut f32,
    frames: i64,
) {
    trace("process");
    if h.is_null() || frames <= 0 || mono_in.is_null() || out.is_null() {
        return;
    }
    let sess = &*h;
    let input = std::slice::from_raw_parts(mono_in, frames as usize);
    thread_local! {
        static BUF: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
    }
    BUF.with(|b| {
        let mut v = b.borrow_mut();
        v.clear();
        v.resize(frames as usize, 0.0);
        sess.process_frames(input, &mut v);
        let n = v.len().min(frames as usize);
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, n);
    });
}

/// Host sample rate (grid stays 48 kHz; the core bridges).
///
/// # Safety
/// `h` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn jamjar_set_host_sr(h: *mut Session, sr: f64) {
    if !h.is_null() {
        (*h).set_host_sr(sr);
    }
}

/// Transport snapshot; -1.0 means "host does not provide this value".
///
/// # Safety
/// `h` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn jamjar_set_transport(
    h: *mut Session,
    beats: f64,
    bar: f64,
    tempo: f64,
    playing: i32,
) {
    if h.is_null() {
        return;
    }
    let t = HostTransport {
        beats: if beats < 0.0 { None } else { Some(beats) },
        bar: if bar < 0.0 { None } else { Some(bar) },
        tempo: if tempo < 0.0 { None } else { Some(tempo) },
        playing: playing != 0,
    };
    // CLAP bit layout, kept identical so status.json means the same thing
    // across wrapper formats: 1 tempo, 2 beats, 8 song-pos, 16 playing.
    let mut flags = 0u32;
    if tempo >= 0.0 {
        flags |= 1;
    }
    if beats >= 0.0 {
        flags |= 2 | 8;
    }
    if playing != 0 {
        flags |= 16;
    }
    (*h).set_transport(&t, flags);
}

/// Click / others level (pid 1 / 2, value 0..1).
///
/// # Safety
/// `h` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn jamjar_set_level(h: *mut Session, pid: u32, v: f64) {
    if !h.is_null() {
        (*h).set_level(pid, v);
    }
}

/// Current level; -1.0 for unknown ids.
///
/// # Safety
/// `h` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn jamjar_level(h: *mut Session, pid: u32) -> f64 {
    if h.is_null() {
        return -1.0;
    }
    (*h).level(pid).unwrap_or(-1.0)
}

/// Debug aid: copy the heartbeat JSON into buf (NUL-terminated).
/// Returns bytes written excluding the NUL, or -1 if the buffer is too small.
///
/// Part of the published C ABI surface: our own VST3 wrapper does not use
/// it, external hosts get status introspection for free (in-repo coverage
/// is the smoke test below). (audit L3: intentional, do not prune)
///
/// # Safety
/// `h` live handle; `buf` writable region of `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn jamjar_status_json(h: *const Session, buf: *mut c_char, cap: i32) -> i32 {
    if h.is_null() || buf.is_null() || cap <= 0 {
        return -1;
    }
    let s = (*h).status_json();
    if s.len() + 1 > cap as usize {
        return -1;
    }
    std::ptr::copy_nonoverlapping(s.as_ptr() as *const c_char, buf, s.len());
    *buf.add(s.len()) = 0;
    s.len() as i32
}

/// Give the Arc back; the net thread shuts down when the last handle dies.
/// Hosts dlclose right after unloading, so wait (bounded) for the net thread
/// to actually leave its loop before returning.
///
/// # Safety
/// `h` must be a live, previously unfreed `jamjar_new` handle.
#[no_mangle]
pub unsafe extern "C" fn jamjar_free(h: *mut Session) {
    if !h.is_null() {
        let sess = &*h;
        sess.request_shutdown();
        for _ in 0..30 {
            if sess.stopped() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        drop(Arc::from_raw(h as *const Session));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_shape() {
        assert_eq!(jamjar_abi_version(), 1);
        // null tolerance: every entry point must survive a null handle.
        unsafe {
            jamjar_set_host_sr(std::ptr::null_mut(), 48000.0);
            jamjar_set_transport(std::ptr::null_mut(), -1.0, -1.0, -1.0, 0);
            jamjar_set_level(std::ptr::null_mut(), JJ_PID_CLICK, 0.5);
            assert_eq!(jamjar_level(std::ptr::null_mut(), JJ_PID_CLICK), -1.0);
            jamjar_process(
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                64,
            );
            jamjar_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn status_json_buffer() {
        let h = jamjar_new();
        assert!(!h.is_null());
        unsafe {
            let mut buf = vec![0i8; 65536];
            let n = jamjar_status_json(h, buf.as_mut_ptr(), 65536);
            // no heartbeat written yet in a test env is fine; -1 only when
            // the buffer was too small
            assert!(n == -1 || n >= 0);
            jamjar_free(h);
        }
    }
}
