# shellcheck disable=SC2034
# macOS env for cargo (pairs with tools/macos_setup.sh)
export PKG_CONFIG_PATH="$HOME/.local/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export DYLD_LIBRARY_PATH="$HOME/.local/lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
export RUSTFLAGS="-C link-arg=-Wl,-rpath,$HOME/.local/lib ${RUSTFLAGS:-}"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:/opt/local/bin:$PATH"
