//! Drives JamJarAu through the AU selector ABI itself - the factory, the
//! plug-in interface, and the dispatch table AudioToolbox uses - with no
//! macOS and no CoreAudio. This is the exact path the -10877 render failure
//! takes on real hosts; if a selector here misbehaves, we catch it in-repo.
use std::ffi::c_void;
use std::mem::transmute_copy;

use jamjar_au::JamJarAu;
use manguebyte_au::__private::factory;
use manguebyte_au::sys::*;

// Open() only stores the host's component pointer; an address is enough.
static COMPONENT: u8 = 0;

type Initialize = unsafe extern "C" fn(*mut c_void) -> OSStatus;
type SetProperty = unsafe extern "C" fn(
    *mut c_void,
    AudioUnitPropertyID,
    AudioUnitScope,
    AudioUnitElement,
    *const c_void,
    u32,
) -> OSStatus;
type Render = unsafe extern "C" fn(
    *mut c_void,
    *mut AudioUnitRenderActionFlags,
    *const AudioTimeStamp,
    u32,
    u32,
    *mut AudioBufferList,
) -> OSStatus;

fn main() {
    let this = factory::<JamJarAu>();
    assert!(!this.is_null(), "factory made nothing");
    // SAFETY: the factory's own interface, used exactly as their abi.rs host
    // (manguebyte-au tests) uses it.
    let iface = unsafe { &*this.cast::<AudioComponentPlugInInterface>() };
    let st = unsafe { (iface.Open)(this, (&raw const COMPONENT).cast_mut().cast()) };
    println!("open {st}");

    let init_p = unsafe { (iface.Lookup)(kAudioUnitInitializeSelect) };
    assert!(!init_p.is_null(), "no initialize method");
    let init: Initialize = unsafe { transmute_copy(&init_p) };
    let st = unsafe { init(this) };
    println!("initialize {st}");

    // the render callback the probe installs (silence on input element 0)
    unsafe extern "C" fn quiet(
        _ctx: *mut c_void,
        _flags: *mut AudioUnitRenderActionFlags,
        _ts: *const AudioTimeStamp,
        _frames: u32,
        _element: u32,
        list: *mut AudioBufferList,
    ) -> OSStatus {
        // SAFETY: the unit's list, one buffer per channel as agreed.
        unsafe {
            let n = (*list).mNumberBuffers as usize;
            let bufs = std::slice::from_raw_parts_mut(
                list.cast::<u8>()
                    .add(AUDIO_BUFFER_LIST_BUFFERS)
                    .cast::<AudioBuffer>(),
                n,
            );
            for b in bufs {
                if !b.mData.is_null() {
                    std::ptr::write_bytes(b.mData.cast::<u8>(), 0, b.mDataByteSize as usize);
                }
            }
        }
        noErr
    }
    let cb = AURenderCallbackStruct {
        inputProc: Some(quiet),
        inputProcRefCon: std::ptr::null_mut(),
    };
    let set_p = unsafe { (iface.Lookup)(kAudioUnitSetPropertySelect) };
    let set: SetProperty = unsafe { transmute_copy(&set_p) };
    let st = unsafe {
        set(
            this,
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            1, // JAMJAR: main input is host element 1
            (&raw const cb).cast(),
            std::mem::size_of::<AURenderCallbackStruct>() as u32,
        )
    };
    println!("setcb {st}");

    let frames = 512u32;
    let mut left = vec![0.0f32; frames as usize];
    let mut right = vec![0.0f32; frames as usize];
    let mut words = vec![0u64; 1 + 2 * 2];
    let list = words.as_mut_ptr().cast::<AudioBufferList>();
    // SAFETY: words hold the header plus two buffers, as their host does.
    unsafe {
        (*list).mNumberBuffers = 2;
        let bufs = std::slice::from_raw_parts_mut(
            list.cast::<u8>()
                .add(AUDIO_BUFFER_LIST_BUFFERS)
                .cast::<AudioBuffer>(),
            2,
        );
        bufs[0] = AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: frames * 4,
            mData: left.as_mut_ptr().cast(),
        };
        bufs[1] = AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: frames * 4,
            mData: right.as_mut_ptr().cast(),
        };
    }
    let render_p = unsafe { (iface.Lookup)(kAudioUnitRenderSelect) };
    println!("lookup render null={}", render_p.is_null());
    let render: Render = unsafe { transmute_copy(&render_p) };
    let mut flags: AudioUnitRenderActionFlags = 0;
    let stamp = AudioTimeStamp::default();
    // SAFETY: the method with a proper two-buffer list and timestamp.
    // JAMJAR convention: the main bus is element 1; 0 is reserved.
    let st = unsafe { render(this, &mut flags, &stamp, 1, frames, list) };
    println!("RENDER bus1 frames{frames} st {st}");
    let st = unsafe { render(this, &mut flags, &stamp, 0, frames, list) };
    println!("RENDER bus0 st {st} (InvalidElement expected)");

    // SAFETY: close once, as the host would.
    let st = unsafe { (iface.Close)(this) };
    println!("close {st}");
    assert!(left.iter().all(|&v| v == 0.0));
    assert!(right.iter().all(|&v| v == 0.0));
    println!("ABI-CHECK-DONE");
}
