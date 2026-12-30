//! Mirrors a real DAW's host sequence through the selector ABI, so the
//! plug-in's render path is proven on every OS, not just macOS:
//! formats on element 0, render callback on element 0, initialize, then
//! render the main bus with a non-interleaved two-buffer list.
//!
//! THE ORDER OF THE RENDER ARGUMENTS IS THE HOST ABI:
//! (this, actionFlags, timestamp, BUS, NUMBER_OF_FRAMES, ioData).
//! A previous copy of this file — and of tools/auprobe.swift — swapped
//! bus and frames; the unit then saw "bus 512" and correctly answered
//! kAudioUnitErr_InvalidElement, which was mistaken for a plug-in bug.
use std::ffi::c_void;
use std::mem::transmute_copy;

use jamjar_au::JamJarAu;
use manguebyte_au::__private::factory;
use manguebyte_au::sys::*;

static COMPONENT: u8 = 0;

type Open = unsafe extern "C" fn(*mut c_void, *mut c_void) -> OSStatus;
type Lookup = unsafe extern "C" fn(i16) -> *mut c_void;
type SetProperty = unsafe extern "C" fn(
    *mut c_void,
    AudioUnitPropertyID,
    AudioUnitScope,
    AudioUnitElement,
    *const c_void,
    u32,
) -> OSStatus;
type Initialize = unsafe extern "C" fn(*mut c_void) -> OSStatus;
type Render = unsafe extern "C" fn(
    *mut c_void,
    *mut AudioUnitRenderActionFlags,
    *const AudioTimeStamp,
    u32, // bus
    u32, // frames
    *mut AudioBufferList,
) -> OSStatus;

unsafe extern "C" fn quiet(
    _ctx: *mut c_void,
    _flags: *mut AudioUnitRenderActionFlags,
    _ts: *const AudioTimeStamp,
    _frames: u32,
    _element: u32,
    list: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: the unit's own input list, one buffer per channel.
    unsafe {
        let n = (*list).mNumberBuffers as usize;
        let bufs =
            std::slice::from_raw_parts_mut(&raw mut (*list).mBuffers as *mut AudioBuffer, n.max(1));
        for b in bufs.iter_mut() {
            if !b.mData.is_null() {
                std::ptr::write_bytes(b.mData.cast::<u8>(), 0, b.mDataByteSize as usize);
            }
        }
    }
    noErr
}

fn main() {
    let this = factory::<JamJarAu>();
    assert!(!this.is_null());
    // SAFETY: the factory's own plug-in interface, as the framework's host
    // tests use it.
    let iface = unsafe { &*this.cast::<AudioComponentPlugInInterface>() };
    let open: Open = unsafe { transmute_copy(&iface.Open) };
    let lookup: Lookup = unsafe { transmute_copy(&iface.Lookup) };
    println!("open {}", unsafe {
        open(this, (&raw const COMPONENT).cast_mut().cast())
    });

    let sp_p = unsafe { lookup(kAudioUnitSetPropertySelect) };
    assert!(!sp_p.is_null(), "no set-property method");
    let set: SetProperty = unsafe { transmute_copy(&sp_p) };

    // A simple effect keeps its main input and output at element 0.
    let a = AudioStreamBasicDescription {
        mSampleRate: 48000.0,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    let sz = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    println!("setOutFmt el0 {}", unsafe {
        set(
            this,
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Output,
            0,
            (&raw const a).cast(),
            sz,
        )
    });
    println!("setInFmt el0 {}", unsafe {
        set(
            this,
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input,
            0,
            (&raw const a).cast(),
            sz,
        )
    });
    let cb = AURenderCallbackStruct {
        inputProc: Some(quiet),
        inputProcRefCon: std::ptr::null_mut(),
    };
    println!("setcb el0 {}", unsafe {
        set(
            this,
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            0,
            (&raw const cb).cast(),
            std::mem::size_of::<AURenderCallbackStruct>() as u32,
        )
    });

    let init_p = unsafe { lookup(kAudioUnitInitializeSelect) };
    let init: Initialize = unsafe { transmute_copy(&init_p) };
    println!("initialize {}", unsafe { init(this) });

    // non-interleaved stereo ioData, 512 frames, like a host's.
    let frames = 512u32;
    let mut ch0 = vec![1.0f32; frames as usize];
    let mut ch1 = vec![1.0f32; frames as usize];
    let mut words = vec![0u64; 1 + 2 * 2];
    let list = words.as_mut_ptr().cast::<AudioBufferList>();
    // SAFETY: words hold the header plus two buffers.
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
            mData: ch0.as_mut_ptr().cast(),
        };
        bufs[1] = AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: frames * 4,
            mData: ch1.as_mut_ptr().cast(),
        };
    }
    let mut ts = AudioTimeStamp::default();

    let render_p = unsafe { lookup(kAudioUnitRenderSelect) };
    assert!(!render_p.is_null(), "no render method");
    let render: Render = unsafe { transmute_copy(&render_p) };
    // (this, flags, timestamp, BUS, FRAMES, ioData) — as AudioToolbox does.
    let st = unsafe { render(this, std::ptr::null_mut(), &raw mut ts, 0, frames, list) };
    println!("RENDER bus0 st {st}");
    assert_eq!(st, noErr, "the main bus must render");
    let silent = ch0.iter().all(|&v| v == 0.0) && ch1.iter().all(|&v| v == 0.0);
    assert!(silent, "the silent callback must leave silence");
    // A bus the unit does not have must be rejected, not rendered.
    let st = unsafe { render(this, std::ptr::null_mut(), &raw mut ts, 1, frames, list) };
    println!("RENDER bus1 st {st} (no such bus: expect {kAudioUnitErr_InvalidElement})");
    assert_eq!(st, kAudioUnitErr_InvalidElement);
    println!("HOSTSEQ-DONE");
}
