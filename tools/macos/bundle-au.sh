#!/usr/bin/env bash
# Assemble JamJar.component (Audio Unit v2 bundle) from a release build.
# Run on macOS after:  cargo build --release -p jamjar-au
# Cross-built slices are lipo'd into a universal binary automatically when
# both target/*/release/libjamjar_au.dylib exist.
set -euo pipefail
cd "$(dirname "$0")/../.."
OUT=${1:-dist}
COMP="$OUT/JamJar.component"
BIN="$COMP/Contents/MacOS/jamjar-au"

rm -rf "$COMP"
mkdir -p "$COMP/Contents/MacOS" "$COMP/Contents/Resources"

# Info.plist: generated from the plugin's own identity (any OS can emit it)
cargo run -q --release -p jamjar-au --bin aupack > "$COMP/Contents/Info.plist"

A=target/aarch64-apple-darwin/release/libjamjar_au.dylib
X=target/x86_64-apple-darwin/release/libjamjar_au.dylib
if [[ -f $A && -f $X ]]; then
    lipo -create "$A" "$X" -output "$BIN"
elif [[ -f $A ]]; then
    cp "$A" "$BIN"
elif [[ -f $X ]]; then
    cp "$X" "$BIN"
elif [[ -f target/release/libjamjar_au.dylib ]]; then
    cp target/release/libjamjar_au.dylib "$BIN"
else
    echo "no libjamjar_au.dylib found — run: cargo build --release -p jamjar-au" >&2
    exit 1
fi

# ad-hoc signature: loads locally; quarantine on downloaded copies is handled
# by install-au.sh
codesign --force --sign - "$COMP" >/dev/null

SUB=$(plutil -extract AudioComponents.0.subtype raw "$COMP/Contents/Info.plist")
MAN=$(plutil -extract AudioComponents.0.manufacturer raw "$COMP/Contents/Info.plist")
echo "built $COMP (aufx $SUB $MAN)"
