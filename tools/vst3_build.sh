#!/usr/bin/env bash
# Build the jamjar VST3 bundle (+ headless check) against the MIT VST3 SDK.
# First run clones the SDK into $VST3SDK_PATH (default ~/.vst3sdk).
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck disable=SC1091
source "$REPO/tools/env.sh"
export PATH="$HOME/.cargo/bin:$PATH"

SDK="${VST3SDK_PATH:-$HOME/.vst3sdk}"
# The SDK runs moduleinfo + the official validator as post-build steps, so
# the Rust core must already sit inside the bundle when they fire.
if [ ! -f "$SDK/CMakeLists.txt" ]; then
  echo "cloning Steinberg VST3 SDK (MIT) into $SDK (~2 min)"
  git clone --depth 1 https://github.com/steinbergmedia/vst3sdk.git "$SDK"
  git -C "$SDK" submodule update --init --depth 1
fi

# Rust core (shared lib the shell links against and ships next to itself).
# nodelete: the session's net thread must never outlive its code mapping.
RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-z,nodelete" cargo build -q --release -p jamjar-vst3core

cmake -S "$REPO/vst3" -B "$REPO/target/vst3" \
  -DCMAKE_BUILD_TYPE=Release \
  -DVST3SDK_PATH="$SDK" \
  -DJAMJAR_CORE_DIR="$REPO/target/release" \
  > /tmp/jamjar-vst3-cmake.log 2>&1 || { tail -25 /tmp/jamjar-vst3-cmake.log; exit 1; }

# place the core inside the bundle BEFORE building: the SDK validator runs as
# a post-build step and dlopens the plugin, which needs it next to the .so.
BUNDLE="$REPO/target/vst3/VST3/Release/JamJar.vst3"
case "$(uname -s)" in
  Darwin) CORE_LIB="libjamjar_vst3core.dylib"; SUB_DIR="MacOS" ;;
  MINGW*|MSYS*) CORE_LIB="jamjar_vst3core.dll"; SUB_DIR="x86_64" ;;
  *) CORE_LIB="libjamjar_vst3core.so"; SUB_DIR="x86_64-linux" ;;
esac
mkdir -p "$BUNDLE/Contents/$SUB_DIR"
cp -f "$REPO/target/release/$CORE_LIB" "$BUNDLE/Contents/$SUB_DIR/"

cmake --build "$REPO/target/vst3" -j"$(nproc)" > /tmp/jamjar-vst3-build.log 2>&1 || {
  tail -40 /tmp/jamjar-vst3-build.log; exit 1; }

find "$REPO/target/vst3" -name "JamJar.vst3" -maxdepth 4 | head -2
find "$REPO/target/vst3" -name "jamjar-vst3check" -maxdepth 4 | head -1
echo VST3_BUILD_OK
