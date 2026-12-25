# jamjar hub: builds a small static-linked-against-distro-libs image.
# Runtime needs only libopus (hub decodes intervals to record stems).
FROM rust:1-slim-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends libopus-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release -p jamjar-hub

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends libopus0 ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/jamjar-hub /usr/local/bin/
COPY --from=build /src/target/release/jamjar-pkg /usr/local/bin/
VOLUME /data
EXPOSE 9443
ENTRYPOINT ["jamjar-hub", "--addr", "0.0.0.0:9443", "--dir", "/data"]
