import AVFoundation

func four(_ s: String) -> UInt32 { s.utf8.reduce(0) { ($0 << 8) | UInt32($1) } }

func silenceCb(_ inContext: UnsafeMutableRawPointer?, _ actionFlags: UnsafeMutablePointer<AudioUnitRenderActionFlags>?, _ timeStamp: UnsafePointer<AudioTimeStamp>?, _ frameCount: UInt32, _ inputElement: UInt32, _ ioData: UnsafeMutablePointer<AudioBufferList>?) -> OSStatus {
    if let d = ioData, let p = d.pointee.mBuffers.mData {
        memset(p, 0, Int(d.pointee.mBuffers.mDataByteSize))
    }
    return noErr
}

func asbd() -> AudioStreamBasicDescription {
    var a = AudioStreamBasicDescription()
    a.mSampleRate = 48000
    a.mFormatID = kAudioFormatLinearPCM
    a.mFormatFlags = kLinearPCMFormatFlagIsFloat | kLinearPCMFormatFlagIsPacked
    a.mChannelsPerFrame = 2
    a.mBitsPerChannel = 32
    a.mBytesPerFrame = 8
    a.mFramesPerPacket = 1
    a.mBytesPerPacket = 8
    return a
}

func makeList(_ nbuf: Int, _ frames: Int) -> (UnsafeMutableRawPointer, [UnsafeMutableRawPointer]) {
    let size = MemoryLayout<AudioBufferList>.size + (nbuf - 1) * MemoryLayout<AudioBuffer>.size
    let raw = UnsafeMutableRawPointer.allocate(byteCount: size, alignment: 16)
    raw.initializeMemory(as: UInt8.self, repeating: 0, count: size)
    let hdr = raw.assumingMemoryBound(to: AudioBufferList.self)
    hdr.pointee.mNumberBuffers = UInt32(nbuf)
    var ptrs: [UnsafeMutableRawPointer] = []
    for i in 0..<nbuf {
        let p = UnsafeMutableRawPointer.allocate(byteCount: frames * 4, alignment: 16)
        ptrs.append(p)
        let b = raw.advanced(by: MemoryLayout<AudioBufferList>.size - MemoryLayout<AudioBuffer>.size + i * MemoryLayout<AudioBuffer>.size).assumingMemoryBound(to: AudioBuffer.self)
        b.pointee.mNumberChannels = 1
        b.pointee.mDataByteSize = UInt32(frames * 4)
        b.pointee.mData = p
    }
    return (raw, ptrs)
}

func attempt(_ label: String, _ cbEl: UInt32?, _ renderEl: UInt32, _ nbuf: Int, _ setFmt: Bool) {
    var desc = AudioComponentDescription(componentType: four("aufx"), componentSubType: four("pui2"), componentManufacturer: four("Hmkl"), componentFlags: 0, componentFlagsMask: 0)
    guard let comp = AudioComponentFindNext(nil, &desc) else { print(label, "comp not found"); return }
    var cd = AudioComponentDescription()
    if AudioComponentGetDescription(comp, &cd) == noErr { print(label, "ver", cd.componentVersion) }
    var au: AudioUnit?
    var st = AudioComponentInstanceNew(comp, &au)
    guard st == noErr, let au = au else { print(label, "instance", st); return }
    var cnt: UInt32 = 999
    var sz = UInt32(MemoryLayout<UInt32>.size)
    AudioUnitGetProperty(au, kAudioUnitProperty_ElementCount, kAudioUnitScope_Input, 0, &cnt, &sz)
    print(label, "inputCount", cnt)
    sz = UInt32(MemoryLayout<UInt32>.size)
    AudioUnitGetProperty(au, kAudioUnitProperty_ElementCount, kAudioUnitScope_Output, 0, &cnt, &sz)
    print(label, "outputCount", cnt)
    if let cbEl = cbEl {
        var cb = AURenderCallbackStruct(inputProc: silenceCb, inputProcRefCon: nil)
        st = AudioUnitSetProperty(au, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, cbEl, &cb, UInt32(MemoryLayout<AURenderCallbackStruct>.size))
        print(label, "setcb element", cbEl, "st", st)
    }
    if setFmt {
        var a = asbd()
        st = AudioUnitSetProperty(au, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0, &a, UInt32(MemoryLayout<AudioStreamBasicDescription>.size))
        print(label, "setOutFmt st", st)
        st = AudioUnitSetProperty(au, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &a, UInt32(MemoryLayout<AudioStreamBasicDescription>.size))
        print(label, "setInFmt st", st)
    }
    st = AudioUnitInitialize(au)
    if st != noErr { print(label, "init", st); return }
    let frames = 512
    let (raw, ptrs) = makeList(nbuf, frames)
    var ts = AudioTimeStamp()
    st = AudioUnitRender(au, nil, &ts, UInt32(frames), renderEl, raw.assumingMemoryBound(to: AudioBufferList.self))
    print(label, "RENDER element", renderEl, "buffers", nbuf, "st", st)
    if st != noErr {
        var last: OSStatus = 0
        sz = UInt32(MemoryLayout<OSStatus>.size)
        AudioUnitGetProperty(au, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0, &last, &sz)
        print(label, "lastRenderErr", last)
    }
    for p in ptrs { p.deallocate() }
    raw.deallocate()
    AudioUnitUninitialize(au)
    AudioComponentInstanceDispose(au)
}

attempt("A-nocb-el0-1b", nil, 0, 1, false)
attempt("B-cb0-el0-1b", 0, 0, 1, false)
attempt("C-cb0-el0-2b", 0, 0, 2, false)
attempt("D-cb0-el0-2b-fmt", 0, 0, 2, true)
attempt("E-cb1-el1-2b-fmt", 1, 1, 2, true)
attempt("F-cb1-el0-2b-fmt", 1, 0, 2, true)
print("PROBE-DONE")
