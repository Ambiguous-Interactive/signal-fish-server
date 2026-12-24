# Multi-stage, multi-architecture Dockerfile for Signal Fish Server
# Optimized with cargo-chef for dependency caching.
# Zero external runtime dependencies (no database, no cloud services).
#
# Multi-arch strategy (issue #122): the published image is a single manifest
# list covering linux/amd64, linux/arm64, and linux/arm/v7 so ARM consumers
# (AWS Graviton, Ampere, Raspberry Pi, Apple Silicon under Docker) can pull it.
# The expensive Rust compile is CROSS-COMPILED, not emulated: the
# `chef`/`planner`/`builder` stages pin themselves to the native build host
# (`--platform=$BUILDPLATFORM`) and cross-compile to the target architecture
# buildx injects via $TARGETARCH / $TARGETVARIANT. Only the small `runtime`
# stage runs on the target platform (for `useradd` + a 2-package `apt-get`),
# which buildx executes under QEMU in seconds — the multi-minute Rust build
# never touches emulation.
#
# Supported platforms and their Rust target triples / cross linkers are defined
# in the `builder` stage's arch map below. Keep that map in lockstep with the
# `platforms:` list in .github/workflows/docker-publish.yml and with
# REQUIRED_CONTAINER_PLATFORMS in tests/ci_config_tests.rs.

# Stage 1: Chef - Install cargo-chef for dependency management.
# Pinned to the native build platform so `cargo install` runs without emulation.
# Using bookworm (Debian 12); cross GCC toolchains are available in its repos.
FROM --platform=$BUILDPLATFORM rust:1.94-bookworm AS chef
# Pin cargo-chef to an explicit version (not "latest") for reproducible builds.
# 0.1.78 is the latest stable and trims lints from the generated recipe.json.
# Note: `cargo chef cook` may still emit benign
# `warning: edition is set on library/binary/benchmark ... which is deprecated`
# lines under cargo 1.91. These come from the cargo-chef skeleton's target
# tables, NOT our Cargo.toml (which sets `edition` only in [package]); the build
# succeeds regardless. See .llm/context-docs-and-ci-pitfalls.md.
RUN cargo install cargo-chef --version 0.1.78 --locked
WORKDIR /app

# Stage 2: Planner - Analyze dependencies (host-native; recipe.json is
# architecture-independent so this runs once regardless of target arch).
FROM --platform=$BUILDPLATFORM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY benches ./benches
COPY build.rs ./
RUN cargo chef prepare --recipe-path recipe.json

# PGO (issue #1931). This empty stage keeps a build generic. A release replaces
# it with a named build context of <rust-triple>.profdata files
# (`--build-context pgo=<dir>`): a target with a profile (amd64, arm64) builds
# with -Cprofile-use, and a target without one (arm/v7) stays generic.
# .github/workflows/pgo-profile.yml trains these profiles. It builds
# instrumented binaries with this Dockerfile (`--build-arg PGO_GENERATE=1
# --target binary`) on the runner type that builds the release image, runs them
# on native hosts, and merges their profiles. A profile matches only a build
# with the same source, rustc release, and build host architecture, so the
# image cannot use the profiles of the release binaries.
FROM scratch AS pgo

# Stage 3: Builder - Cross-compile to $TARGETARCH on the native build host.
FROM --platform=$BUILDPLATFORM chef AS builder

# buildx injects these automatically: TARGET* describe the image being built,
# BUILDARCH describes the host this builder runs on. We compare them to decide
# whether to link natively (`cc`) or install + use a cross GCC toolchain. This
# keeps the build correct on an amd64 CI runner (the GitHub default, where
# arm64/armv7 are cross targets) AND on an arm64 host (where amd64 is the cross
# target), rather than hard-coding which arch is "native".
ARG BUILDARCH
ARG TARGETARCH
ARG TARGETVARIANT

# Each arch maps to a Rust target triple, a cross GCC + cross libc dev package,
# and the cross linker binary. The cross libc dev package (which provides the C
# runtime startup objects Scrt1.o / crti.o) is only a recommends of the cross
# GCC, so under `--no-install-recommends` it must be named explicitly or linking
# fails with "cannot find Scrt1.o". `$cross_pkg` is intentionally word-split by
# apt-get. When TARGETARCH == BUILDARCH the build is native: we skip the cross
# toolchain entirely and link with the image's own `cc`.
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu;      cross_pkg="gcc-x86-64-linux-gnu libc6-dev-amd64-cross"; cross_linker=x86_64-linux-gnu-gcc; ;; \
      arm64) triple=aarch64-unknown-linux-gnu;     cross_pkg="gcc-aarch64-linux-gnu libc6-dev-arm64-cross"; cross_linker=aarch64-linux-gnu-gcc; ;; \
      arm) \
        case "$TARGETVARIANT" in \
          v7) triple=armv7-unknown-linux-gnueabihf; cross_pkg="gcc-arm-linux-gnueabihf libc6-dev-armhf-cross"; cross_linker=arm-linux-gnueabihf-gcc; ;; \
          *) echo "Unsupported arm variant: '${TARGETVARIANT:-<none>}' (only v7)" >&2; exit 1; ;; \
        esac; ;; \
      *) echo "Unsupported TARGETARCH: '$TARGETARCH'" >&2; exit 1; ;; \
    esac; \
    if [ "$TARGETARCH" = "$BUILDARCH" ]; then \
      linker=cc; \
    else \
      apt-get update; \
      apt-get install -y --no-install-recommends $cross_pkg; \
      rm -rf /var/lib/apt/lists/*; \
      linker="$cross_linker"; \
    fi; \
    rustup target add "$triple"; \
    echo "$triple" > /tmp/rust-triple; \
    mkdir -p /app/.cargo; \
    printf '[target.%s]\nlinker = "%s"\n' "$triple" "$linker" > /app/.cargo/config.toml

# Copy the recipe from planner stage
COPY --from=planner /app/recipe.json recipe.json

# Set only by pgo-profile.yml: build an instrumented server for PGO training.
ARG PGO_GENERATE=

# Build dependencies ONLY for the target triple - this layer is cached until
# Cargo.toml/Cargo.lock (and thus recipe.json) change. The dependency and
# application layers set the same RUSTFLAGS, so cargo reuses the cooked
# dependencies.
RUN --mount=type=bind,from=pgo,target=/pgo \
    set -eu; \
    triple="$(cat /tmp/rust-triple)"; \
    if [ -n "$PGO_GENERATE" ]; then \
      export RUSTFLAGS="-Cprofile-generate=/tmp/pgo-raw"; \
    elif [ -f "/pgo/$triple.profdata" ]; then \
      export RUSTFLAGS="-Cprofile-use=/pgo/$triple.profdata -Cllvm-args=-pgo-warn-missing-function -Cllvm-args=-no-pgo-warn-mismatch-comdat-weak=false"; \
    fi; \
    SIGNAL_FISH_CARGO_CHEF_SKELETON=1 cargo chef cook --release --locked --features tls,core-runtimes --target "$triple" --recipe-path recipe.json

# Copy actual source code
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY benches ./benches

# Build the application for the target triple - only recompiles when source
# changes. Copy the produced binary to a fixed, arch-independent path so the
# runtime stage's COPY does not need to know the triple. With a PGO profile,
# -pgo-warn-missing-function makes LLVM warn for each function that the profile
# does not cover, and -no-pgo-warn-mismatch-comdat-weak=false makes it also
# warn for a hash mismatch in a COMDAT or weak function. The profile comes from
# this exact source, so any such warning in the server crate means that the
# profile was not used, and the build fails.
RUN --mount=type=bind,from=pgo,target=/pgo \
    set -eu; \
    triple="$(cat /tmp/rust-triple)"; \
    profile="/pgo/$triple.profdata"; \
    if [ -n "$PGO_GENERATE" ]; then \
      export RUSTFLAGS="-Cprofile-generate=/tmp/pgo-raw"; \
      cargo build --release --locked --features tls,core-runtimes --target "$triple"; \
    elif [ -f "$profile" ]; then \
      export RUSTFLAGS="-Cprofile-use=/pgo/$triple.profdata -Cllvm-args=-pgo-warn-missing-function -Cllvm-args=-no-pgo-warn-mismatch-comdat-weak=false"; \
      if ! cargo build --release --locked --features tls,core-runtimes --target "$triple" 2> /tmp/cargo-build.log; then \
        cat /tmp/cargo-build.log >&2; \
        exit 1; \
      fi; \
      cat /tmp/cargo-build.log >&2; \
      if grep -E '^warning: signal_fish_server\.[0-9a-f]+-cgu\.[0-9]+: .* count discarded$' /tmp/cargo-build.log; then \
        echo "PGO: $profile does not cover this source" >&2; \
        exit 1; \
      fi; \
      echo "PGO: built $triple with $profile"; \
    else \
      cargo build --release --locked --features tls,core-runtimes --target "$triple"; \
    fi; \
    cp "target/$triple/release/signal-fish-server" /app/signal-fish-server

# The server binary alone, for `--target binary --output type=local,dest=<dir>`.
# pgo-profile.yml exports the instrumented binaries this way.
FROM scratch AS binary
COPY --from=builder /app/signal-fish-server /signal-fish-server

# Stage 4: Runtime image (slim Debian).
# NOT pinned to $BUILDPLATFORM: buildx builds this stage once per target
# platform and pulls the architecture-appropriate debian:bookworm-slim base.
# The only target-arch execution here is `useradd` + a 2-package `apt-get`,
# which runs under QEMU in seconds.
FROM debian:bookworm-slim AS runtime

# Create non-root user
RUN useradd -m -u 10001 appuser

# Install minimal runtime dependencies for TLS and health checks only
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Copy the built binary (fixed path set in the builder stage)
COPY --from=builder /app/signal-fish-server ./signal-fish-server

# Expose the WebSocket signaling server port (TCP)
EXPOSE 3536

# Probe both supported listener modes. HTTPS uses -k only for this in-container
# liveness check because deployments commonly mount a certificate whose public
# name is not "localhost"; clients must still perform normal verification. An
# mTLS deployment can point SF_HEALTHCHECK_CURL_CONFIG at a readable
# curl config containing its client certificate and key.
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config "${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}" https://localhost:3536/v2/health || exit 1

# Use non-root
USER appuser

# Runtime environment. The image deliberately ships NO server configuration
# via ENV (issue #515): env overrides have final precedence over every config
# source, so an image-level security default silently inverts the compiled
# fail-closed default for deployments that do not override it. Operators who
# need different values set them at runtime (env vars or a mounted
# config.json); compiled defaults are the secure posture (app-ID allowlist
# enforcement and metrics auth both on).
ENV RUST_LOG=info

# Run the server
CMD ["./signal-fish-server"]
