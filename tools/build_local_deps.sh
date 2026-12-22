#!/usr/bin/env bash
# Build libopus + alsa-lib into ~/.local (no root in this container).
set -euo pipefail
P=$HOME/.local
mkdir -p "$P/src" && cd "$P/src"
[ -f "$P/lib/libopus.so" ] || {
  curl -sL -o opus.tar.gz https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz
  tar xf opus.tar.gz
  cmake -S opus-1.5.2 -B opus-build -DCMAKE_INSTALL_PREFIX="$P" -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=ON > /dev/null
  cmake --build opus-build -j4 > /dev/null && cmake --install opus-build > /dev/null
}
[ -f "$P/lib/libasound.so" ] || {
  curl -sL -o alsa.tar.bz2 https://www.alsa-project.org/files/pub/lib/alsa-lib-1.2.10.tar.bz2
  python3 -c "import tarfile; tarfile.open('alsa.tar.bz2','r:bz2').extractall('.')"
  cd alsa-lib-1.2.10
  ./configure --prefix="$P" --disable-python --with-config-dir="$P/share/alsa" > /dev/null
  make -j4 > /dev/null && make install > /dev/null
}
echo "PREFIX pkgconfig:"; ls "$P/lib/pkgconfig" | grep -E "opus|asound"
echo DONE
