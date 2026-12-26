# syntax=docker/dockerfile:1
#
# Multi-arch build. amd64/arm64 use the pinned Rust image and distroless.
# riscv64 has no prebuilt Rust or distroless image, so it builds on Debian
# trixie (which ships riscv64) with rustup installed at build time:
#
#   podman build --platform linux/riscv64 \
#     --build-arg BUILDER_BASE=docker.io/library/debian:trixie-slim \
#     --build-arg RUNTIME_BASE=docker.io/library/debian:trixie-slim \
#     -t acp-bridge:riscv64 .
ARG BUILDER_BASE=docker.io/library/rust:1.99.0-slim-bookworm
ARG RUNTIME_BASE=gcr.io/distroless/cc-debian12:nonroot

# Stage 1: build
FROM ${BUILDER_BASE} AS builder

WORKDIR /build
COPY . .

# The toolchain channel comes from rust-toolchain.toml (single source of
# truth). The Rust image ships cargo + gcc; a plain Debian base (the riscv64
# leg) needs rustup first.
# libc6-dev is listed explicitly: with --no-install-recommends, gcc's
# Recommends are skipped and Scrt1.o/crti.o (from libc6-dev) would be missing,
# so linking would fail on a plain Debian base. TLS is rustls (aws-lc-rs), so
# no openssl/libssl-dev is needed; aws-lc-sys needs cmake, perl, and a C++
# compiler.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl gcc g++ libc6-dev pkg-config cmake perl \
    && rm -rf /var/lib/apt/lists/* \
    && if ! command -v cargo >/dev/null 2>&1; then \
           CHANNEL="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"; \
           curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
               | sh -s -- -y --profile minimal --default-toolchain "$CHANNEL"; \
       fi \
    && export PATH="$HOME/.cargo/bin:$PATH" \
    && cargo build --release \
    && strip target/release/acp-bridge

# Stage 2: minimal runtime base (distroless/cc has no riscv64 variant — see
# above). Holds the image config shared by both final stages.
# Runs rootless as a non-root user; the binary is PID 1 in exec form and
# installs its own SIGTERM handler, so signals reach the app and telemetry
# is flushed on shutdown.
FROM ${RUNTIME_BASE} AS runtime-base

USER 65532:65532
EXPOSE 9090
ENTRYPOINT ["/usr/local/bin/acp-bridge"]

# Stage 3a: package a prebuilt binary dropped at prebuilt/<bin> in the build
# context. The cd pipeline compiles each target once (binaries job) and
# reuses the result here, so this stage pulls no toolchain and stays fast.
# Built explicitly with --target package; not the default target.
FROM runtime-base AS package
COPY prebuilt/acp-bridge /usr/local/bin/acp-bridge

# Stage 3b: full build from source — the default target for local builds.
FROM runtime-base AS runtime
COPY --from=builder /build/target/release/acp-bridge /usr/local/bin/acp-bridge
