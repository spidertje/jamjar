#!/usr/bin/env bash
# Build the browser lane: engine codec+framing to wasm, with wasm-bindgen
# web glue, straight into the hub's assets (checked in so cargo build and
# the docker image need no wasm toolchain).
set -euo pipefail
cd "$(dirname "$0")/.."
source tools/env.sh
# env.sh's RUSTFLAGS carry native -L/-rpath flags; wasm's rust-lld chokes on
# them, and the wasm target needs no native search paths at all.
# The one value we do set normalizes the build path: embedded panic/metadata
# strings would otherwise differ per machine (/home/runner vs /opt/data) and
# the CI drift gate could never pass byte-for-byte.
export RUSTFLAGS="--remap-path-prefix=$PWD=/jamjar"
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add wasm32-unknown-unknown 2>/dev/null || true
cargo build --release -p jamjar-wasm --target wasm32-unknown-unknown
wasm-bindgen --target web --out-name jamjam \
  --out-dir crates/hub/assets \
  target/wasm32-unknown-unknown/release/jamjar_wasm.wasm
ls -la crates/hub/assets/jamjam*
