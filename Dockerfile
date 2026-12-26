# ── Stage 1: Build ────────────────────────────────────────────────
FROM rust:1.96-slim-trixie AS builder

# Install SQLite dev headers (required by sqlx) and libheif dev (for HEIC conversion)
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    libsqlite3-dev libheif-dev pkg-config && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy dependency manifests first (layer caching)
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src

# Build the binary (sqlx needs to find migrations at build time for offline mode)
RUN cargo build --release

# ── Stage 2: Runtime ──────────────────────────────────────────────
FROM debian:trixie-slim

# Runtime libraries and utilities for workspace automations.
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        libsqlite3-0 \
        libheif1 \
        ca-certificates \
        openssh-client \
        curl \
        wget \
        jq \
        python3 \
        python3-requests \
        python3-venv \
        git \
        rsync \
        unzip \
        zip \
        iputils-ping \
        dnsutils && \
    apt-get clean && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy the release binary
COPY --from=builder /app/target/release/nerdbot /usr/local/bin/nerdbot

RUN groupadd --gid 1000 nerdbot && useradd --uid 1000 --gid 1000 --create-home nerdbot && \
    install -d -m 0700 -o nerdbot -g nerdbot /data /workspace
USER 1000:1000

ENTRYPOINT ["nerdbot"]
CMD ["--config", "/config/config.toml"]
