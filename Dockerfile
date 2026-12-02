# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Cache dependencies first.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs \
    && cargo build --release \
    && rm -rf src

# Build the actual binary with embedded Web UI assets.
COPY src ./src
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked \
    && strip target/release/apm

FROM debian:bookworm-slim

RUN useradd --system --uid 10001 --home-dir /data --create-home --shell /usr/sbin/nologin apm \
    && mkdir -p /data \
    && chown -R apm:apm /data

COPY --from=builder /build/target/release/apm /usr/local/bin/apm

ENV APM_BIND=0.0.0.0 \
    APM_PORT=39271 \
    APM_DB_PATH=/data/apm.db \
    APM_WEB_UI=false \
    APM_MCP_AUTH=true \
    APM_REQUIRE_TLS=false \
    APM_TRUST_PROXY=false \
    APM_ALLOW_AGENT_LIST_PROJECTS=true

VOLUME ["/data"]
EXPOSE 39271

USER apm
WORKDIR /data

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/apm", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/apm"]
CMD ["serve"]
