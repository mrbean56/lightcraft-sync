# syntax=docker/dockerfile:1.7
#
# LightCraft Sync hub. Multi-stage: build the release binary, then run it from a slim base.
# Build for the platform you are on (buildx: docker buildx build --platform linux/arm64 … runs the
# builder under QEMU) or cross-compile by passing --build-arg CARGO_TARGET.
#
#   docker build -f packaging/docker/Dockerfile -t lightcraft-sync:0.22.0-sync.1 .
#
ARG RUST_VERSION=1.95

FROM rust:${RUST_VERSION}-bookworm AS build
ARG CARGO_TARGET=
ARG CARGO_BUILD_JOBS=4
WORKDIR /src
ENV CARGO_TERM_COLOR=never \
    CARGO_NET_GIT_FETCH_WITH_CLI=true \
    CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
# Manifests first, so a source-only change does not invalidate the dependency layer.
COPY Cargo.toml Cargo.lock ./
COPY .cargo ./.cargo
COPY build-support ./build-support
COPY apps ./apps
COPY crates ./crates
COPY xtask ./xtask
RUN mkdir -p /out && if [ -n "$CARGO_TARGET" ]; then \
        cargo build --release --locked -p lightcraft-sync --target "$CARGO_TARGET" && \
        cp "target/$CARGO_TARGET/release/lightcraft-sync" /out/lightcraft-sync; \
    else \
        cargo build --release --locked -p lightcraft-sync && \
        cp target/release/lightcraft-sync /out/lightcraft-sync; \
    fi

FROM debian:bookworm-slim AS runtime
# gosu drops from root to the runtime UID/GID; passwd provides groupmod/usermod for PUID/PGID.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates gosu passwd \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 1000 lightcraft-sync \
    && useradd --system --uid 1000 --gid lightcraft-sync --home-dir /data --shell /usr/sbin/nologin lightcraft-sync

ARG CARGO_TARGET=
COPY --from=build /out/lightcraft-sync /usr/local/bin/lightcraft-sync
COPY packaging/docker/entrypoint.sh /usr/local/bin/docker-entrypoint
RUN chmod 0755 /usr/local/bin/lightcraft-sync /usr/local/bin/docker-entrypoint

ENV LCS_DATA=/data \
    LCS_LISTEN=0.0.0.0:7991 \
    LCS_NAME=lightcraft-sync \
    LCS_ADMIN_LISTEN=0.0.0.0:7990

# 7991 is the sync protocol (TLS + WebSocket). 7990 is the admin web UI; it binds all interfaces
# inside the container so the published port reaches it, and the publish address decides who can
# connect (docs/configuration.md).
VOLUME ["/data"]
EXPOSE 7991 7990

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["lightcraft-sync", "health"]

ENTRYPOINT ["/usr/local/bin/docker-entrypoint"]
# `serve` (the default) runs the hub; any other lightcraft-sync subcommand can be passed instead,
# e.g. `docker run --rm -it -v …:/data image pair pin`.
CMD ["serve"]
