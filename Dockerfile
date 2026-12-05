# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.100.0

FROM rust:${RUST_VERSION}-bookworm AS builder

ARG HSR_FEATURES=""

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN set -eux; \
    if [ -n "${HSR_FEATURES}" ]; then \
      cargo build --release --locked -p hermes-cli --features "${HSR_FEATURES}"; \
    else \
      cargo build --release --locked -p hermes-cli; \
    fi; \
    strip /src/target/release/hsr

FROM debian:trixie-slim AS runtime

ARG IMAGE_SOURCE="https://github.com/tsrman/hermes-rs"

LABEL org.opencontainers.image.title="hermes-rs (hsr)" \
      org.opencontainers.image.description="Standalone Rust CLI and HTTP/SSE Runs API gateway for Hermes Agent" \
      org.opencontainers.image.source="${IMAGE_SOURCE}" \
      org.opencontainers.image.licenses="MIT"

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl tzdata; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 hsr; \
    useradd --uid 10001 --gid 10001 --home-dir /home/hsr --create-home --shell /usr/sbin/nologin hsr; \
    mkdir -p /data/profile /workspace; \
    chown -R 10001:10001 /data /workspace /home/hsr; \
    chmod 0700 /data/profile

COPY --from=builder --chmod=0755 /src/target/release/hsr /usr/local/bin/hsr

USER 10001:10001

ENV HOME=/home/hsr \
    HSR_HOME=/data/profile \
    API_SERVER_HOST=0.0.0.0 \
    API_SERVER_PORT=8642

WORKDIR /workspace

VOLUME ["/data/profile", "/workspace"]

EXPOSE 8642

STOPSIGNAL SIGTERM

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["sh", "-c", "curl -fsS http://127.0.0.1:${API_SERVER_PORT:-8642}/health >/dev/null"]

ENTRYPOINT ["hsr"]
CMD ["gateway", "run", "--host", "0.0.0.0"]
