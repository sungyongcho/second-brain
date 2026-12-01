# syntax=docker/dockerfile:1
#
# Optional minimal image: the `second-brain` CLI and its stdio MCP server, plus `git`.
# The loopback viewer (`second-brain ui`) is for native hosts only: the image is built without it
# (`--no-default-features`), so the command does not exist here and no port is exposed.
#
#   docker build -t second-brain .
#   docker volume create sb-data
#   docker run --rm -v sb-data:/data second-brain init-vault /data/vault
#   docker run --rm -v sb-data:/data second-brain index
#   docker run --rm -i -v sb-data:/data second-brain mcp      # stdio MCP for a local client

FROM rust:1-slim-bookworm AS builder
WORKDIR /src
COPY . .
# Remap build paths so no builder path is embedded in the binary.
ENV RUSTFLAGS="--remap-path-prefix=/src=. --remap-path-prefix=/usr/local/cargo=cargo"
# The same for the bundled SQLite's C code, as CI and the release build do.
ENV CFLAGS="-ffile-prefix-map=/src=. -ffile-prefix-map=/usr/local/cargo=cargo"
RUN cargo build --release --locked -p second-brain --no-default-features \
    && install -m 0755 target/release/second-brain /usr/local/bin/second-brain \
    && strip /usr/local/bin/second-brain

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /data --shell /usr/sbin/nologin second-brain \
    && mkdir -p /data/vault /data/state \
    && chown -R second-brain:second-brain /data \
    && chmod 0700 /data /data/vault /data/state
COPY --from=builder /usr/local/bin/second-brain /usr/local/bin/second-brain
USER second-brain
ENV HOME=/data \
    GIT_CONFIG_NOSYSTEM=1
WORKDIR /data
VOLUME ["/data"]
ENTRYPOINT ["second-brain", "--vault", "/data/vault", "--state", "/data/state"]
CMD ["mcp"]
