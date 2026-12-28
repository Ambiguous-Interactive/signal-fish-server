# Signal Fish Server — Development Container
# https://github.com/Ambiguous-Interactive/signal-fish-server

FROM mcr.microsoft.com/devcontainers/rust:2-bookworm
# Project MSRV: 1.94.0 — this image must provide >= 1.94

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ARG TARGETARCH
ARG RUST_NIGHTLY=nightly-2026-08-01
ARG ACTIONLINT_VERSION=1.7.12
ARG ACTIONLINT_AMD64_SHA256=8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
ARG ACTIONLINT_ARM64_SHA256=325e971b6ba9bfa504672e29be93c24981eeb1c07576d730e9f7c8805afff0c6
ARG LYCHEE_VERSION=0.24.2
ARG LYCHEE_X86_64_MUSL_SHA256=73657a111819a30c47c08352896796f23d64e4eb2b3ed39b6d32149241566fc5
ARG LYCHEE_AARCH64_MUSL_SHA256=5d0b0e3aeab240f41920c633a6eaf97599be6eedda034b36e858ede7dba5e535
# Official GitHub MCP server (github/github-mcp-server), pinned for reproducible
# builds. Wired into every agent harness via .vscode/mcp.json, .mcp.json,
# opencode.json, and ~/.codex/config.toml (see .devcontainer/post-create.sh).
# SHA256s are the Linux x86_64/arm64 lines of the release's checksums.txt
# (github-mcp-server_2.3.0_checksums.txt), cross-checked against the release
# asset digests.
ARG GITHUB_MCP_VERSION=2.3.0
ARG GITHUB_MCP_X86_64_SHA256=c420926e6a59bf29b18eb80c36f0f48fafb733c3c008bb1d487c294f4d3c6fd7
ARG GITHUB_MCP_ARM64_SHA256=6f79d97406ab6ac5a19f418f25ad5eca2a739f8d651d3b59595cbb90c0b8b648
ARG POWERSHELL_VERSION=7.7.0
ARG POWERSHELL_X64_SHA256=c89d9c682d2c403dfe726f3df948e359675235a5bd6fab535776de69729ca0cb
ARG POWERSHELL_ARM64_SHA256=e59c89776eaa59790d44b3edd14277435225ab08b6e7603763101b89de83d935
# Keep YQ/TAPLO versions in sync with .github/workflows/doc-validation.yml.
ARG YQ_VERSION=v4.54.3
ARG YQ_AMD64_SHA256=129534601871538efe0ba4c5e62a34fb1d5f469bcb975c4fddeb467d82974973
ARG YQ_ARM64_SHA256=89f69310b61b68d1245065a1241d1fc843f7a36cd6103ffd77ad987613bd1b67
ARG TAPLO_CLI_VERSION=0.10.0
# Keep UV_VERSION in sync with .github/workflows/ci.yml and pyproject.toml.
ARG UV_VERSION=0.13.15
ARG UV_X86_64_SHA256=0bfe1e1319fcf977189b2cae1e39de6525f9412714a580b5c6d209d03e7dceab
ARG UV_AARCH64_SHA256=9c7ffc5ef480251577f6388ef1c09b5d717a61df5b23bdbd03ebf63ee9102767

# System dependencies for building with mold linker, TLS, validation tooling,
# and the native libraries required by the PowerShell/.NET runtime on Debian 12.
RUN apt-get update -o Acquire::Retries=5 \
    && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends -o Acquire::Retries=5 \
    mold \
    clang \
    pkg-config \
    libssl-dev \
    curl \
    git \
    ca-certificates \
    gawk \
    libgssapi-krb5-2 \
    libicu72 \
    libssl3 \
    libstdc++6 \
    fd-find \
    ripgrep \
    shellcheck \
    valgrind \
    musl-tools \
    tzdata \
    yamllint \
    zlib1g \
    default-jre-headless \
    python3-z3 \
    && ln -sf /usr/bin/fdfind /usr/local/bin/fd \
    && apt-get autoremove -y && apt-get clean -y \
    && rm -rf /var/lib/apt/lists/*

# Use the shared retrying, checksum-verified downloader for pinned GitHub
# release assets. It keeps the browser route first and falls back to the
# official API when GitHub returns a transient error.
COPY scripts/download-verified.sh /usr/local/bin/download-verified.sh
RUN chmod 0755 /usr/local/bin/download-verified.sh

# Non-Debian dev tools: install pinned upstream release binaries with checksum
# verification. This keeps rebuilds fast and supports both linux/amd64 and linux/arm64.
RUN set -eux; \
    export DOWNLOAD_VERIFIED_MAX_TIME=600; \
    case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
    amd64) \
    actionlint_arch="amd64"; \
    actionlint_sha256="$ACTIONLINT_AMD64_SHA256"; \
    lychee_target="x86_64-unknown-linux-musl"; \
    lychee_sha256="$LYCHEE_X86_64_MUSL_SHA256"; \
    github_mcp_arch="x86_64"; \
    github_mcp_sha256="$GITHUB_MCP_X86_64_SHA256"; \
    powershell_arch="x64"; \
    powershell_sha256="$POWERSHELL_X64_SHA256"; \
    yq_arch="amd64"; \
    yq_sha256="$YQ_AMD64_SHA256"; \
    uv_arch="x86_64"; \
    uv_sha256="$UV_X86_64_SHA256"; \
    ;; \
    arm64) \
    actionlint_arch="arm64"; \
    actionlint_sha256="$ACTIONLINT_ARM64_SHA256"; \
    lychee_target="aarch64-unknown-linux-musl"; \
    lychee_sha256="$LYCHEE_AARCH64_MUSL_SHA256"; \
    github_mcp_arch="arm64"; \
    github_mcp_sha256="$GITHUB_MCP_ARM64_SHA256"; \
    powershell_arch="arm64"; \
    powershell_sha256="$POWERSHELL_ARM64_SHA256"; \
    yq_arch="arm64"; \
    yq_sha256="$YQ_ARM64_SHA256"; \
    uv_arch="aarch64"; \
    uv_sha256="$UV_AARCH64_SHA256"; \
    ;; \
    *) \
    echo "Unsupported target architecture: ${TARGETARCH:-$(dpkg --print-architecture)}" >&2; \
    exit 1; \
    ;; \
    esac; \
    tmp_dir="$(mktemp -d)"; \
    cd "$tmp_dir"; \
    actionlint_archive="actionlint_${ACTIONLINT_VERSION}_linux_${actionlint_arch}.tar.gz"; \
    download-verified.sh "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT_VERSION}/${actionlint_archive}" "${actionlint_sha256}" "${actionlint_archive}"; \
    tar -xzf "$actionlint_archive" actionlint; \
    install -m 0755 actionlint /usr/local/bin/actionlint; \
    lychee_archive="lychee-${lychee_target}.tar.gz"; \
    lychee_dir="lychee-${lychee_target}"; \
    download-verified.sh "https://github.com/lycheeverse/lychee/releases/download/lychee-v${LYCHEE_VERSION}/${lychee_archive}" "${lychee_sha256}" "${lychee_archive}"; \
    tar -xzf "$lychee_archive" "${lychee_dir}/lychee"; \
    install -m 0755 "${lychee_dir}/lychee" /usr/local/bin/lychee; \
    github_mcp_archive="github-mcp-server_Linux_${github_mcp_arch}.tar.gz"; \
    download-verified.sh "https://github.com/github/github-mcp-server/releases/download/v${GITHUB_MCP_VERSION}/${github_mcp_archive}" "${github_mcp_sha256}" "${github_mcp_archive}"; \
    tar -xzf "$github_mcp_archive" github-mcp-server; \
    install -m 0755 github-mcp-server /usr/local/bin/github-mcp-server; \
    yq_binary="yq_linux_${yq_arch}"; \
    download-verified.sh "https://github.com/mikefarah/yq/releases/download/${YQ_VERSION}/${yq_binary}" "${yq_sha256}" "${yq_binary}"; \
    install -m 0755 "$yq_binary" /usr/local/bin/yq; \
    uv_archive="uv-${uv_arch}-unknown-linux-gnu.tar.gz"; \
    download-verified.sh "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/${uv_archive}" "${uv_sha256}" "${uv_archive}"; \
    tar -xzf "$uv_archive"; \
    install -m 0755 "uv-${uv_arch}-unknown-linux-gnu/uv" /usr/local/bin/uv; \
    install -m 0755 "uv-${uv_arch}-unknown-linux-gnu/uvx" /usr/local/bin/uvx; \
    powershell_archive="powershell-${POWERSHELL_VERSION}-linux-${powershell_arch}.tar.gz"; \
    download-verified.sh "https://github.com/PowerShell/PowerShell/releases/download/v${POWERSHELL_VERSION}/${powershell_archive}" "${powershell_sha256}" "${powershell_archive}"; \
    mkdir -p /opt/microsoft/powershell/7; \
    tar -xzf "$powershell_archive" -C /opt/microsoft/powershell/7; \
    chmod 0755 /opt/microsoft/powershell/7/pwsh; \
    ln -sf /opt/microsoft/powershell/7/pwsh /usr/local/bin/pwsh; \
    cd /; \
    rm -rf "$tmp_dir"

# Build-time smoke checks for developer tooling expected by hooks and scripts.
RUN set -eux; \
    fd --version; \
    rg --version; \
    shellcheck --version; \
    valgrind --version; \
    actionlint -version; \
    lychee --version; \
    github-mcp-server --version; \
    yq --version; \
    uv --version; \
    uvx --version; \
    yamllint --version; \
    gawk --version; \
    awk 'BEGIN { print "awk ok" }'; \
    java -version; \
    python3 -c 'import z3; print("z3", z3.get_version_string())'; \
    pwsh -NoLogo -NoProfile -Command '$PSVersionTable.PSEdition; $PSVersionTable.PSVersion.ToString()'

# The base image makes the shared Cargo and rustup roots writable by vscode.
# Install developer toolchains as the final non-root user so ownership is
# correct without a recursive chown layer that duplicates the toolchains.
#
# Agent CLI state lives in one project-scoped volume mounted at
# /home/vscode/.agent. The vendor-default paths are symlinked into that volume
# so native installers and VS Code extensions resolve the same state without
# changing vendor defaults. The image pre-creates the target directories so a
# fresh named volume inherits vscode ownership instead of root.
#
# NEVER set NPM_CONFIG_PREFIX (or PREFIX) via ENV here. Devcontainer features
# install in layers appended AFTER this Dockerfile, and the nvm-based Node
# feature aborts its install when NPM_CONFIG_PREFIX is already set in the
# build environment ("nvm is not compatible with the NPM_CONFIG_PREFIX
# environment variable"), failing every no-cache image build. The prefix is
# runtime-only: devcontainer.json containerEnv + configure_user_npm_prefix.
ARG AGENT_HOME=/home/vscode/.agent
ENV PATH="/home/vscode/.local/bin:/home/vscode/.npm-global/bin:${PATH}"

USER vscode

RUN set -eux; \
    mkdir -p \
    "$AGENT_HOME/bin" \
    "$AGENT_HOME/codex" \
    "$AGENT_HOME/claude" \
    "$AGENT_HOME/claude-versions" \
    "$AGENT_HOME/opencode" \
    "$AGENT_HOME/opencode-data" \
    "$AGENT_HOME/opencode-state" \
    "$AGENT_HOME/opencode-config" \
    "$AGENT_HOME/npm-global" \
    "$AGENT_HOME/state" \
    /home/vscode/.config \
    /home/vscode/.local/share \
    /home/vscode/.local/state; \
    migrate_agent_dir() { \
        source_dir="$1"; \
        target_dir="$2"; \
        if [ -d "$source_dir" ] && [ ! -L "$source_dir" ]; then \
            cp -a "$source_dir/." "$target_dir/"; \
        fi; \
        rm -rf "$source_dir"; \
    }; \
    migrate_agent_dir /home/vscode/.local/bin "$AGENT_HOME/bin"; \
    migrate_agent_dir /home/vscode/.codex "$AGENT_HOME/codex"; \
    migrate_agent_dir /home/vscode/.claude "$AGENT_HOME/claude"; \
    migrate_agent_dir /home/vscode/.local/share/claude "$AGENT_HOME/claude-versions"; \
    migrate_agent_dir /home/vscode/.local/share/opencode "$AGENT_HOME/opencode-data"; \
    migrate_agent_dir /home/vscode/.local/state/opencode "$AGENT_HOME/opencode-state"; \
    migrate_agent_dir /home/vscode/.config/opencode "$AGENT_HOME/opencode-config"; \
    migrate_agent_dir /home/vscode/.opencode "$AGENT_HOME/opencode"; \
    migrate_agent_dir /home/vscode/.npm-global "$AGENT_HOME/npm-global"; \
    ln -s /home/vscode/.agent/bin /home/vscode/.local/bin; \
    ln -s /home/vscode/.agent/codex /home/vscode/.codex; \
    ln -s /home/vscode/.agent/claude /home/vscode/.claude; \
    ln -s /home/vscode/.agent/claude-versions /home/vscode/.local/share/claude; \
    ln -s /home/vscode/.agent/opencode-data /home/vscode/.local/share/opencode; \
    ln -s /home/vscode/.agent/opencode-state /home/vscode/.local/state/opencode; \
    ln -s /home/vscode/.agent/opencode-config /home/vscode/.config/opencode; \
    ln -s /home/vscode/.agent/opencode /home/vscode/.opencode; \
    ln -s /home/vscode/.agent/npm-global /home/vscode/.npm-global

# The Claude VS Code panel passes its bundled CLI path as an argument. This
# wrapper drops that path and runs the durable native CLI instead.
COPY --chown=vscode:vscode .devcontainer/claude-process-wrapper.sh /home/vscode/.agent/bin/claude-process-wrapper
RUN chmod 0755 /home/vscode/.agent/bin/claude-process-wrapper

# Rust components
RUN rustup component add \
    rustfmt \
    clippy \
    rust-src \
    llvm-tools-preview

# Nightly toolchain — required only to RUN the coverage-guided fuzz crate
# (fuzz/, libFuzzer needs -Zsanitizer). Kept minimal and out of the pinned
# stable build path; see ADR-0003 and fuzz/README.md.
RUN rustup toolchain install "$RUST_NIGHTLY" --profile minimal --component rust-src

# Increase Cargo resilience for transient network failures during no-cache image builds.
ENV CARGO_NET_RETRY=10
ENV CARGO_HTTP_TIMEOUT=120

# Cargo tools (installed globally, available to all users). Heavy tools go on
# the cargo-binstall path (prebuilt binaries) to keep no-cache rebuilds fast.
# BuildKit caches retain registry metadata and compilation outputs across layer
# invalidations without baking those caches into the final image.
# cargo-mutants (mutation testing) and cargo-fuzz (coverage-guided fuzzing) back
# the mutation.yml / fuzz.yml CI jobs; keep them in dev/CI parity.
# cargo-nextest is pinned to the exact version the CI lanes install:
# .config/nextest.toml encodes per-profile timeout and filter semantics that
# drift between nextest versions (issue #597).
# cargo-binstall resolves releases through the unauthenticated GitHub API. A
# degraded API response silently falls back to compiling from source; the musl
# source build is doomed on this image (openssl-sys has no vendored OpenSSL),
# which turns a transient flake into a multi-minute hard failure (issue #599).
# Every amd64-musl tool in the list below has a prebuilt artifact (GitHub
# release or QuickInstall), so the amd64 build disables the source-compile
# strategy and fails fast instead. arm64 keeps source fallback: cargo-watch
# ships no aarch64-musl release artifact.
RUN --mount=type=cache,id=signal-fish-cargo-registry-v2,target=/usr/local/cargo/registry,sharing=locked,uid=1000,gid=1000 \
    --mount=type=cache,id=signal-fish-cargo-git-v2,target=/usr/local/cargo/git,sharing=locked,uid=1000,gid=1000 \
    --mount=type=cache,id=signal-fish-cargo-install-target-${TARGETARCH}-v2,target=/tmp/cargo-install-target,sharing=locked,uid=1000,gid=1000 \
    export CARGO_TARGET_DIR=/tmp/cargo-install-target \
    && binstall_args=() \
    && case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
    amd64) cargo_binstall_target="x86_64-unknown-linux-musl"; binstall_args+=(--disable-strategies compile) ;; \
    arm64) cargo_binstall_target="aarch64-unknown-linux-musl" ;; \
    *) \
    echo "Unsupported target architecture: ${TARGETARCH:-$(dpkg --print-architecture)}" >&2; \
    exit 1; \
    ;; \
    esac \
    && rustup target add "$cargo_binstall_target" \
    && cargo install --locked cargo-binstall \
    && cargo binstall --no-confirm --locked --target "$cargo_binstall_target" "${binstall_args[@]}" \
    cargo-deny \
    cargo-tarpaulin \
    cargo-watch \
    cargo-expand \
    cargo-llvm-cov \
    cargo-nextest@0.9.152 \
    cargo-mutants@27.1.0 \
    cargo-fuzz \
    && cargo install --locked taplo-cli --version "$TAPLO_CLI_VERSION" \
    && taplo --version \
    && cargo-deny --version \
    && cargo-tarpaulin --version \
    && cargo-watch --version \
    && cargo-expand --version \
    && cargo llvm-cov --version \
    && cargo-nextest --version \
    && cargo mutants --version \
    && cargo fuzz --help >/dev/null

# Install rumdl separately so a pin change reuses the other tool layers.
COPY .rumdl-version /tmp/signal-fish-rumdl-version
RUN --mount=type=cache,id=signal-fish-cargo-registry-v2,target=/usr/local/cargo/registry,sharing=locked,uid=1000,gid=1000 \
    case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
    amd64) rumdl_target="x86_64-unknown-linux-musl" ;; \
    arm64) rumdl_target="aarch64-unknown-linux-musl" ;; \
    *) echo "Unsupported rumdl architecture" >&2; exit 1 ;; \
    esac \
    && BINSTALL_STRATEGIES=crate-meta-data cargo binstall --no-confirm --locked --target "$rumdl_target" "rumdl@$(cat /tmp/signal-fish-rumdl-version)" \
    && rumdl --version

# Cache mounts above are external to the image. Remove any registry state
# inherited from the base image so the final development image stays lean.
RUN rm -rf /usr/local/cargo/registry/cache \
    /usr/local/cargo/registry/src \
    /usr/local/cargo/git

# Mold linker configuration — works on both x86_64 and aarch64
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
