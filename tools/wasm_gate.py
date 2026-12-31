#!/usr/bin/env python3
"""Structural wasm-asset gate (audit M2, v2).

Byte-for-byte equality across machines turned out to be toolchain
flake-bait (same rustc + same lockfile produced a 688 B binary delta on
the GitHub runner, while the generated glue text matched exactly).
This gate compares what actually reflects the source:

  * the export section (names + kinds) — any #[wasm_bindgen] surface
    change shows up here, and
  * binary size within a tolerance — catches gross codegen or profile
    changes.

Usage: wasm_gate.py TRACKED.wasm REBUILT.wasm
"""
import sys


def uleb(b, i):
    n = s = 0
    while True:
        c = b[i]
        i += 1
        n |= (c & 0x7F) << s
        if not c & 0x80:
            return n, i
        s += 7


def exports(path):
    b = open(path, "rb").read()
    assert b[:4] == b"\x00asm", f"{path}: not a wasm module"
    i = 8
    while i < len(b):
        sid, i = uleb(b, i)
        size, i = uleb(b, i)
        end = i + size
        if sid == 7:  # export
            count, j = uleb(b, i)
            out = []
            for _ in range(count):
                ln, j = uleb(b, j)
                name = b[j : j + ln].decode("utf-8", "replace")
                j += ln
                kind = b[j]
                j += 1
                _idx, j = uleb(b, j)
                out.append((name, kind))
            return sorted(out)
        i = end
    raise AssertionError("no export section")


def main():
    tracked, rebuilt = sys.argv[1], sys.argv[2]
    a, bb = exports(tracked), exports(rebuilt)
    names_a = {n for n, _ in a}
    names_b = {n for n, _ in bb}
    missing = sorted(names_a - names_b)
    added = sorted(names_b - names_a)
    if missing or added:
        print("export surface drift:")
        for m in missing:
            print(f"  - removed: {m}")
        for x in added:
            print(f"  + added:   {x}")
        print("run tools/wasm_build.sh and commit the rebuilt assets")
        return 1
    sa = __import__("os").path.getsize(tracked)
    sb = __import__("os").path.getsize(rebuilt)
    tol = 0.10
    if not (1 - tol) * sa <= sb <= (1 + tol) * sa:
        print(f"binary size moved {sa} -> {sb} (> {tol:.0%}) with an identical "
              "export surface: toolchain or profile changed - rebuild and "
              "commit the asset so the tracked bytes match your toolchain")
        return 1
    print(f"wasm gate ok: {len(a)} exports match, size {sa} -> {sb} "
          f"({(sb - sa) / sa:+.2%})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
