#!/usr/bin/env bash
# macOS: build libopus into ~/.local (no Homebrew). cpal uses CoreAudio,
# so no alsa needed. Run before first cargo build on macOS.
set -euo pipefail
P="$HOME/.local"
mkdir -p "$P/src" && cd "$P/src"
if [ ! -f "$P/lib/libopus.dylib" ]; then
  curl -sL -o opus.tar.gz https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz
  tar xf opus.tar.gz
  if ! command -v cmake >/dev/null; then
    echo "cmake required (xcodebuild alone won't do): install cmake or use:"
    echo "  cd opus-1.5.2 && ./configure --prefix=\"$P\" && make -j8 && make install"
    exit 1
  fi
  cmake -S opus-1.5.2 -B opus-build -DCMAKE_INSTALL_PREFIX="$P" -DCMAKE_BUILD_TYPE=Release > /dev/null
  cmake --build opus-build -j8 > /dev/null && cmake --install opus-build > /dev/null
fi
echo "libopus at $P/lib — now: source tools/env-macos.sh && cargo build --release"
