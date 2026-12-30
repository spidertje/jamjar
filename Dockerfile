# jamjar hub: builds a small image linked against distro libs.
# Runtime needs only libopus (hub decodes intervals to record stems).
#
# dashboard: the hub serves the session browser on 9444 by default; extra
# flags append and win (last one counts), e.g.:
#   docker run -p 9443:9443 -p 9444:9444 -e JAMJAR_TOKEN=<session-key> \
#     -v jamjar-data:/data jamjar-hub --bpm 100 --tg-chat <chat-id>
#
# named volumes handle the runtime user's file ownership automatically;
# for a bind mount, chown your host dir to uid 10001 first.
# TLS for internet play: mount certs and pass --cert/--key (docs/INTERNET.md).

# --- build -----------------------------------------------------------------
FROM rust:1-slim-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends libopus-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src

# dependency cache: compile the full dependency tree against stub sources,
# so day-to-day code changes only rebuild jamjar's own crates.
COPY Cargo.toml Cargo.lock ./
# the [patch.crates-io] vendored fork must exist for the manifest to resolve
COPY vendor vendor
COPY crates/engine/Cargo.toml crates/engine/
COPY crates/hub/Cargo.toml crates/hub/
COPY crates/sim/Cargo.toml crates/sim/
COPY crates/client/Cargo.toml crates/client/
COPY crates/play/Cargo.toml crates/play/
COPY crates/live/Cargo.toml crates/live/
COPY crates/plugin/Cargo.toml crates/plugin/
COPY crates/clapcheck/Cargo.toml crates/clapcheck/
COPY crates/au/Cargo.toml crates/au/
COPY crates/wasm/Cargo.toml crates/wasm/
COPY crates/vst3core/Cargo.toml crates/vst3core/
RUN for c in engine hub sim client play live plugin clapcheck au wasm vst3core; do \
        mkdir -p "crates/$c/src/bin"; \
        echo 'pub fn __stub() {}' > "crates/$c/src/lib.rs"; \
        echo 'fn main() {}' > "crates/$c/src/main.rs"; \
    done \
 && cargo build --release --locked -p jamjar-hub

# real sources: only jamjar's crates recompile; deps stay cached
COPY crates crates
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p jamjar-hub

# --- run -------------------------------------------------------------------
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends libopus0 ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin jamjar \
 && mkdir -p /data && chown -R jamjar /data
COPY --from=build /src/target/release/jamjar-hub /usr/local/bin/
COPY --from=build /src/target/release/jamjar-pkg /usr/local/bin/
USER jamjar
WORKDIR /data

# 9443 audio/control (ws or wss) + the live-fold relay on the SAME port over
# UDP, 9444 session browser. Map 9443/udp too or native fold clients fall
# back to the (workable but jitter-prone) WS carrier — browsers always ride WS.
EXPOSE 9443 9443/udp 9444
VOLUME /data

# recording dir persists; dashboard default on -> a useful health signal
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD curl -fsSk -o /dev/null https://127.0.0.1:9444/api/state || exit 1

# session key via -e JAMJAR_TOKEN=... (the built-in demo key is LAN-only);
# room type via -e JAMJAR_MODE=grid|jam|both (default grid; `both` turns the
# web page's two big cards on — docs/LIVE-MODE.md)
ENTRYPOINT ["jamjar-hub", "--addr", "0.0.0.0:9443", "--http", "0.0.0.0:9444", "--dir", "/data"]