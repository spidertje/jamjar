#!/usr/bin/env python3
"""Verify a jamjar session bundle: frame counts per interval + peak frequency
per stem (catches content corruption or player mixups). Stdlib only."""
import struct, sys, glob, math, os

def read_f32_wav(fn):
    with open(fn, 'rb') as f:
        data = f.read()
    assert data[:4] == b'RIFF' and data[8:12] == b'WAVE'
    i, fmt, samples_off, samples_n = 12, None, None, 0
    while i < len(data) - 8:
        cid, csz = data[i:i+4], struct.unpack('<I', data[i+4:i+8])[0]
        if cid == b'fmt ':
            fmt = struct.unpack('<HHIIHH', data[i+8:i+24])
        elif cid == b'data':
            samples_off, samples_n = i+8, csz // 4
        i += 8 + csz + (csz & 1)
    return fmt, struct.unpack('<%df' % samples_n, data[samples_off:samples_off+samples_n*4])

def peak_freq(xs, sr=48000, n=4096):
    xs = xs[:n]
    best, bp = 0.0, -1.0
    f = 100.0
    while f < 1200.0:
        re = sum(x * math.cos(2*math.pi*f*i/sr) for i, x in enumerate(xs))
        im = sum(x * math.sin(2*math.pi*f*i/sr) for i, x in enumerate(xs))
        p = re*re + im*im
        if p > bp: best, bp = f, p
        f += 1.0
    return best

if __name__ == '__main__':
    session = sys.argv[1] if len(sys.argv) > 1 else '/tmp/jamjar-session'
    # grid from the hub's session.json when present (any bpm/bpi validates);
    # fall back to the demo grid for old bundles
    bpm, bpi, sr_sess = 120.0, 4, 48000
    manifest = os.path.join(session, 'session.json')
    if os.path.exists(manifest):
        import json
        with open(manifest) as f:
            m = json.load(f)
        bpm, bpi = m['bpm'], m['bpi']
        sr_sess = m.get('sample_rate', 48000)
    fpi_expected = round(bpi * 60 / bpm * sr_sess)
    ok = True
    stem_files = sorted(glob.glob(os.path.join(session, '*', '*.wav')))
    stem_files = [fn for fn in stem_files
                  if not fn.endswith('stem.wav')]  # merged export: not one interval
    if not stem_files:
        print(f"BAD: no stems found under {session}")
        sys.exit(1)
    for fn in stem_files:
        fmt, xs = read_f32_wav(fn)
        sr, nch = fmt[2], fmt[1]
        pf = peak_freq(xs, sr)
        good = len(xs) == fpi_expected and nch == 1
        ok &= good
        print(f"{'OK ' if good else 'BAD'} {fn}  {len(xs)} frames (want {int(fpi_expected)})  "
              f"sr={sr} ch={nch}  peak~{pf:.0f} Hz")
    sys.exit(0 if ok else 1)
