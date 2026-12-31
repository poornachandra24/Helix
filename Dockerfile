# Multi-stage build for Helix CLI
FROM rust:slim-bookworm AS builder

# Install build dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    libopenblas-dev \
    gfortran \
    g++ \
    make \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/helix

# Create dummy files to cache Cargo dependencies
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && touch src/lib.rs

# Pre-compile dependencies
RUN cargo build --release --locked

# Copy actual source code
COPY . .

# Re-touch dummy files to ensure they are rebuilt with actual code
RUN touch src/main.rs src/lib.rs

# Build the release binary
RUN cargo build --release --locked

# Final runtime stage
FROM debian:bookworm-slim

# Install runtime dependencies (OpenBLAS, CA certificates for TLS, git for worktrees and /undo)
RUN apt-get update && apt-get install -y \
    libopenblas0 \
    ca-certificates \
    git \
    && rm -rf /var/lib/apt/lists/*

# Copy binary from builder
COPY --from=builder /usr/src/helix/target/release/helix /usr/local/bin/helix

WORKDIR /workspace
ENTRYPOINT ["/usr/local/bin/helix"]
