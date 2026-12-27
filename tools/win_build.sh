#!/usr/bin/env bash
# Build Windows (x86_64-pc-windows-gnu) artifacts: jamjar_clap.dll, hub/sim/
# client/clapcheck .exe. No root needed: unpacks Debian mingw-w64 packages and
# cross-builds a static libopus under $WINBUILD (default ~/.winbuild).
#
# Usage: tools/win_build.sh   (from anywhere)
# Verified on Debian 13 trixie amd64 2026-12-23 (deb set pinned below).
set -euo pipefail
WINBUILD="${WINBUILD:-$HOME/.winbuild}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"

DEBS=(
  pool/main/b/binutils-mingw-w64/binutils-mingw-w64-x86-64_2.44-3+12+b1_amd64.deb
  pool/main/g/gcc-mingw-w64/gcc-mingw-w64-base_14.2.0-19+27+b1_amd64.deb
  pool/main/g/gcc-mingw-w64/gcc-mingw-w64-x86-64-posix_14.2.0-19+27+b1_amd64.deb
  pool/main/g/gcc-mingw-w64/gcc-mingw-w64-x86-64-posix-runtime_14.2.0-19+27+b1_amd64.deb
  pool/main/m/mingw-w64/mingw-w64-common_12.0.0-5_all.deb
  pool/main/m/mingw-w64/mingw-w64-x86-64-dev_12.0.0-5_all.deb
)

if [ ! -x "$WINBUILD/root/usr/bin/x86_64-w64-mingw32-gcc-14-posix" ]; then
  mkdir -p "$WINBUILD/debs" "$WINBUILD/root"
  for f in "${DEBS[@]}"; do
    b="$(basename "$f")"
    [ -f "$WINBUILD/debs/$b" ] || curl -sSfL -o "$WINBUILD/debs/$b" "https://deb.debian.org/debian/$f"
    dpkg-deb -x "$WINBUILD/debs/$b" "$WINBUILD/root"
  done
  ln -sf x86_64-w64-mingw32-gcc-14-posix "$WINBUILD/root/usr/bin/x86_64-w64-mingw32-gcc"
fi

cat > "$WINBUILD/toolchain-mingw.cmake" <<EOF
set(CMAKE_SYSTEM_NAME Windows)
set(CMAKE_SYSTEM_PROCESSOR x86_64)
set(CMAKE_C_COMPILER $WINBUILD/root/usr/bin/x86_64-w64-mingw32-gcc)
set(CMAKE_FIND_ROOT_PATH $WINBUILD/root/usr/x86_64-w64-mingw32)
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
EOF

# static libopus for windows (audiopus-sys finds it via pkg-config)
OPUSSRC="${OPUSSRC:-$HOME/.local/src/opus-1.5.2}"
if [ ! -f "$WINBUILD/opus-win/lib/libopus.a" ]; then
  cmake -S "$OPUSSRC" -B "$WINBUILD/opus-win-build" \
    -DCMAKE_TOOLCHAIN_FILE="$WINBUILD/toolchain-mingw.cmake" \
    -DBUILD_SHARED=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_TESTING=OFF \
    -DCMAKE_INSTALL_PREFIX="$WINBUILD/opus-win" >/dev/null
  cmake --build "$WINBUILD/opus-win-build" -j"$(nproc)" >/dev/null
  cmake --install "$WINBUILD/opus-win-build" >/dev/null
fi

# cargo linker config (idempotent append to the global config)
if ! grep -q 'x86_64-pc-windows-gnu' "$HOME/.cargo/config.toml" 2>/dev/null; then
  printf '\n[target.x86_64-pc-windows-gnu]\nlinker = "x86_64-w64-mingw32-gcc"\nar = "x86_64-w64-mingw32-ar"\n' >> "$HOME/.cargo/config.toml"
fi

"$HOME/.cargo/bin/rustup" target add x86_64-pc-windows-gnu

export PATH="$WINBUILD/root/usr/bin:$PATH"
export PKG_CONFIG_PATH="$WINBUILD/opus-win/lib/pkgconfig"
export PKG_CONFIG_ALLOW_CROSS=1
cd "$REPO"
# hub is a server-side program; its ureq+tokio-rustls combo yields two ring
# units under resolver v2 and loses the -l flag on mingw — not worth chasing
# when nobody runs the hub on Windows. Ship the players only.
cargo build --release --target x86_64-pc-windows-gnu -p jamjar-client -p jamjar-sim -p jamjar-clap
ls -la target/x86_64-pc-windows-gnu/release/*.{dll,exe}
