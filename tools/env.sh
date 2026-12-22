# shellcheck disable=SC2034
# Source this before cargo build/test/run on the dev container:
#   . tools/env.sh
export PKG_CONFIG_PATH="$HOME/.local/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export LD_LIBRARY_PATH="$HOME/.local/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export RUSTFLAGS="-C link-arg=-Wl,-rpath,$HOME/.local/lib ${RUSTFLAGS:-}"
export PATH="$HOME/.cargo/bin:$PATH"
