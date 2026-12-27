#!/usr/bin/env bash
# check-tooling-parity.sh - Enforce CI/devcontainer tooling parity.
#
# Verifies:
#   1. doc-validation workflow tool versions match devcontainer Dockerfile ARGs.
#   2. Devcontainer installs required modern tooling (yq, taplo, fd).
#   3. Release binaries and image-build caches remain portable and efficient.
#   4. Devcontainer feature set includes Docker CLI support with resilient settings.
#   5. Workspace build/dependency outputs use fast named volumes.
#   6. Devcontainer uses cargo-binstall for heavy cargo tools to keep rebuilds fast.
#   7. Post-create keeps required Rust tool verification and opt-in warm-up behavior.
#   8. Codex, Claude Code, and OpenCode use native installers/updaters backed by
#      one durable ${devcontainerId}-agent volume. Vendor-default paths are
#      symlinked into it. Nanocoder and the Z.AI Vision MCP server remain
#      npm-delivered without sudo. Every harness is wired to GitHub and the
#      official Z.AI MCP suite — including OpenCode's explicit
#      GITHUB_PERSONAL_ACCESS_TOKEN environment pass-through (observed in
#      #496: the opencode-launched server device-flowed even with the token
#      in the container shell). The npm prefix is runtime-only
#      (containerEnv); exporting it via Dockerfile ENV breaks the nvm-based
#      Node feature.
#   9. Launch speed: post-start performs only an offline path/version health
#      check; installs and updates happen on create or through the explicit
#      scripts/agent-cli.sh command.
#  10. The devcontainer image itself is built in CI (devcontainer-build.yml):
#      feature installs only fail at image-build time, so nothing else catches
#      devcontainer-only breakage.
#
# Usage:
#   ./scripts/check-tooling-parity.sh
#   ./scripts/check-tooling-parity.sh --quiet

set -euo pipefail

QUIET=false

for arg in "$@"; do
    case "$arg" in
        --quiet|-q)
            QUIET=true
            ;;
        --help|-h)
            cat <<'USAGE'
Usage: ./scripts/check-tooling-parity.sh [--quiet]

Checks that CI-required tooling and version pins stay synchronized with
the devcontainer configuration.
USAGE
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 2
            ;;
    esac
done

if [ -t 1 ]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    BLUE='\033[0;34m'
    BOLD='\033[1m'
    NC='\033[0m'
else
    RED=''
    GREEN=''
    BLUE=''
    BOLD=''
    NC=''
fi

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || echo ".")
cd "$REPO_ROOT"

DOC_VALIDATION_WORKFLOW=".github/workflows/doc-validation.yml"
CI_WORKFLOW=".github/workflows/ci.yml"
HOOK_BASELINES_WORKFLOW=".github/workflows/hook-baselines.yml"
PYPROJECT_TOML="pyproject.toml"
MUTATION_WORKFLOW=".github/workflows/mutation.yml"
VERIFICATION_NIGHTLY_WORKFLOW=".github/workflows/verification-nightly.yml"
DEVCONTAINER_DOCKERFILE=".devcontainer/Dockerfile"
DEVCONTAINER_JSON=".devcontainer/devcontainer.json"
DEVCONTAINER_POST_CREATE=".devcontainer/post-create.sh"
DEVCONTAINER_POST_START=".devcontainer/post-start.sh"
DEVCONTAINER_AGENT_LIB=".devcontainer/lib-agent-tools.sh"
DEVCONTAINER_GITHUB_TOKEN=".devcontainer/github-token.sh"
DEVCONTAINER_GITHUB_MCP=".devcontainer/github-mcp.sh"
DEVCONTAINER_GH_WRAPPER=".devcontainer/gh-env.sh"
DEVCONTAINER_ZAI_HEADER_HELPER=".devcontainer/zai-mcp-headers.sh"
DEVCONTAINER_RUNTIME_CHECK=".devcontainer/verify-agent-tooling-runtime.sh"
DEVCONTAINER_AGENT_CLI="scripts/agent-cli.sh"
DEVCONTAINER_MIGRATION_SCRIPT="scripts/migrate-agent-state.sh"
DEVCONTAINER_BUILD_WORKFLOW=".github/workflows/devcontainer-build.yml"
VSCODE_MCP_JSON=".vscode/mcp.json"
ROOT_MCP_JSON=".mcp.json"
OPENCODE_JSON="opencode.json"

ERRORS=0

info() {
    if [ "$QUIET" = false ]; then
        printf '%b[INFO]%b %s\n' "$BLUE" "$NC" "$1"
    fi
}

ok() {
    if [ "$QUIET" = false ]; then
        printf '%b[PASS]%b %s\n' "$GREEN" "$NC" "$1"
    fi
}

error_item() {
    ERRORS=$((ERRORS + 1))
    printf '%b[FAIL]%b %s\n' "$RED" "$NC" "$1"
}

require_file() {
    local file="$1"
    if [ ! -f "$file" ]; then
        error_item "Required file is missing: $file"
        return 1
    fi
    ok "Found required file: $file"
    return 0
}

extract_workflow_env_value() {
    local key="$1"
    local file="$2"

    awk -v key="$key" '
        BEGIN { in_env = 0 }
        /^env:[[:space:]]*$/ { in_env = 1; next }
        in_env && /^[^[:space:]]/ { in_env = 0 }
        in_env {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            if (line ~ ("^" key ":")) {
                sub(("^" key ":[[:space:]]*"), "", line)
                sub(/[[:space:]]+#.*$/, "", line)
                gsub(/^"|"$/, "", line)
                print line
                exit
            }
        }
    ' "$file"
}

extract_docker_arg_value() {
    local key="$1"
    local file="$2"

    sed -nE "s/^ARG ${key}=([^[:space:]]+).*$/\\1/p" "$file" | head -n 1
}

assert_equal() {
    local label="$1"
    local expected
    local actual

    expected=$(printf '%s' "$2" | tr -d '\r')
    actual=$(printf '%s' "$3" | tr -d '\r')

    if [ "$expected" = "$actual" ]; then
        ok "$label matches: $actual"
    else
        error_item "$label mismatch (expected: $expected, actual: $actual)"
    fi
}

assert_contains_literal() {
    local file="$1"
    local needle="$2"
    local description="$3"

    if grep -Fq -- "$needle" "$file"; then
        ok "$description"
    else
        error_item "$description (missing literal: $needle in $file)"
    fi
}

assert_not_contains_literal() {
    local file="$1"
    local needle="$2"
    local description="$3"

    if grep -Fq -- "$needle" "$file"; then
        error_item "$description (unexpected literal: $needle in $file)"
    else
        ok "$description"
    fi
}

info "Validating CI/devcontainer tooling parity"

require_file "$DOC_VALIDATION_WORKFLOW"
require_file "$CI_WORKFLOW"
require_file "$MUTATION_WORKFLOW"
require_file "$VERIFICATION_NIGHTLY_WORKFLOW"
require_file "$DEVCONTAINER_DOCKERFILE"
require_file "$DEVCONTAINER_JSON"
require_file "$DEVCONTAINER_POST_CREATE"
require_file "$DEVCONTAINER_POST_START"
require_file "$DEVCONTAINER_AGENT_LIB"
require_file "$DEVCONTAINER_ZAI_HEADER_HELPER"
require_file "$DEVCONTAINER_RUNTIME_CHECK"
require_file "$DEVCONTAINER_AGENT_CLI"
require_file "$DEVCONTAINER_MIGRATION_SCRIPT"
require_file "$DEVCONTAINER_BUILD_WORKFLOW"
require_file "$VSCODE_MCP_JSON"
require_file "$ROOT_MCP_JSON"
require_file "$OPENCODE_JSON"

WORKFLOW_YQ_VERSION=$(extract_workflow_env_value "YQ_VERSION" "$DOC_VALIDATION_WORKFLOW")
DOCKERFILE_YQ_VERSION=$(extract_docker_arg_value "YQ_VERSION" "$DEVCONTAINER_DOCKERFILE")
WORKFLOW_TAPLO_VERSION=$(extract_workflow_env_value "TAPLO_CLI_VERSION" "$DOC_VALIDATION_WORKFLOW")
DOCKERFILE_TAPLO_VERSION=$(extract_docker_arg_value "TAPLO_CLI_VERSION" "$DEVCONTAINER_DOCKERFILE")
WORKFLOW_UV_VERSION=$(extract_workflow_env_value "UV_VERSION" "$CI_WORKFLOW")
HOOK_BASELINES_UV_VERSION=$(extract_workflow_env_value "UV_VERSION" "$HOOK_BASELINES_WORKFLOW")
DOCKERFILE_UV_VERSION=$(extract_docker_arg_value "UV_VERSION" "$DEVCONTAINER_DOCKERFILE")
PROJECT_UV_VERSION=$(sed -nE 's/^required-version = "([^"]+)"$/\1/p' "$PYPROJECT_TOML" 2>/dev/null | head -n 1)

if [ -z "$WORKFLOW_YQ_VERSION" ]; then
    error_item "Could not extract YQ_VERSION from $DOC_VALIDATION_WORKFLOW"
fi
if [ -z "$DOCKERFILE_YQ_VERSION" ]; then
    error_item "Could not extract ARG YQ_VERSION from $DEVCONTAINER_DOCKERFILE"
fi
if [ -z "$WORKFLOW_TAPLO_VERSION" ]; then
    error_item "Could not extract TAPLO_CLI_VERSION from $DOC_VALIDATION_WORKFLOW"
fi
if [ -z "$DOCKERFILE_TAPLO_VERSION" ]; then
    error_item "Could not extract ARG TAPLO_CLI_VERSION from $DEVCONTAINER_DOCKERFILE"
fi
if [ -z "$WORKFLOW_UV_VERSION" ]; then
    error_item "Could not extract UV_VERSION from $CI_WORKFLOW"
fi
if [ -z "$HOOK_BASELINES_UV_VERSION" ]; then
    error_item "Could not extract UV_VERSION from $HOOK_BASELINES_WORKFLOW"
fi
if [ -z "$DOCKERFILE_UV_VERSION" ]; then
    error_item "Could not extract ARG UV_VERSION from $DEVCONTAINER_DOCKERFILE"
fi
if [ -z "$PROJECT_UV_VERSION" ]; then
    error_item "Could not extract tool.uv required-version from $PYPROJECT_TOML"
fi

if [ -n "$WORKFLOW_YQ_VERSION" ] && [ -n "$DOCKERFILE_YQ_VERSION" ]; then
    assert_equal "YQ version parity" "$WORKFLOW_YQ_VERSION" "$DOCKERFILE_YQ_VERSION"
fi
if [ -n "$WORKFLOW_TAPLO_VERSION" ] && [ -n "$DOCKERFILE_TAPLO_VERSION" ]; then
    assert_equal "TAPLO version parity" "$WORKFLOW_TAPLO_VERSION" "$DOCKERFILE_TAPLO_VERSION"
fi
if [ -n "$WORKFLOW_UV_VERSION" ] && [ -n "$DOCKERFILE_UV_VERSION" ]; then
    assert_equal "uv version parity" "$WORKFLOW_UV_VERSION" "$DOCKERFILE_UV_VERSION"
fi
if [ -n "$WORKFLOW_UV_VERSION" ] && [ -n "$HOOK_BASELINES_UV_VERSION" ]; then
    assert_equal "hook-baselines uv version parity" "$WORKFLOW_UV_VERSION" "$HOOK_BASELINES_UV_VERSION"
fi
if [ -n "$WORKFLOW_UV_VERSION" ] && [ -n "$PROJECT_UV_VERSION" ]; then
    assert_equal "uv project required-version parity" "$WORKFLOW_UV_VERSION" "$PROJECT_UV_VERSION"
fi

# cargo-nextest pin parity (#597): the devcontainer must install the exact
# version the CI lanes pin — .config/nextest.toml encodes per-profile timeout
# and filter semantics that drift between nextest versions. Every lane and
# the Dockerfile must each carry exactly one identical pin.
NEXTTEST_DOCKERFILE_PIN=$(grep -Eo 'cargo-nextest@[0-9]+\.[0-9]+\.[0-9]+' \
    "$DEVCONTAINER_DOCKERFILE" | sort -u || true)
if [ "$(printf '%s' "$NEXTTEST_DOCKERFILE_PIN" | grep -c .)" -ne 1 ]; then
    error_item "Expected exactly one cargo-nextest pin in $DEVCONTAINER_DOCKERFILE, found: ${NEXTTEST_DOCKERFILE_PIN:-none}"
fi
for NEXTTEST_WORKFLOW in "$CI_WORKFLOW" "$MUTATION_WORKFLOW" "$VERIFICATION_NIGHTLY_WORKFLOW"; do
    NEXTTEST_WORKFLOW_PIN=$(grep -Eo 'cargo-nextest@[0-9]+\.[0-9]+\.[0-9]+' \
        "$NEXTTEST_WORKFLOW" | sort -u || true)
    if [ "$(printf '%s' "$NEXTTEST_WORKFLOW_PIN" | grep -c .)" -ne 1 ]; then
        error_item "Expected exactly one cargo-nextest pin in $NEXTTEST_WORKFLOW, found: ${NEXTTEST_WORKFLOW_PIN:-none}"
    else
        assert_equal "cargo-nextest pin parity ($NEXTTEST_WORKFLOW)" \
            "$NEXTTEST_DOCKERFILE_PIN" "$NEXTTEST_WORKFLOW_PIN"
    fi
done

assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "fd-find" "Devcontainer installs fd-find"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -sf /usr/bin/fdfind /usr/local/bin/fd" "Devcontainer maps fdfind to fd"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'yq_linux_${yq_arch}' "Devcontainer installs yq from pinned release binaries"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'cargo install --locked taplo-cli --version "$TAPLO_CLI_VERSION"' "Devcontainer installs pinned taplo-cli"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo install --locked cargo-binstall" "Devcontainer installs cargo-binstall"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo binstall --no-confirm --locked" "Devcontainer uses cargo-binstall for heavy cargo tools"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "Acquire::Retries=5" "Devcontainer apt operations enable retry hardening"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "download-verified.sh" "Devcontainer release-binary downloads use the verified downloader"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "DOWNLOAD_VERIFIED_MAX_TIME=600" "Devcontainer release-binary downloads keep a bounded download timeout"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ENV CARGO_NET_RETRY=10" "Devcontainer configures Cargo network retries"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ENV CARGO_HTTP_TIMEOUT=120" "Devcontainer configures Cargo HTTP timeout"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'lychee_target="x86_64-unknown-linux-musl"' "Devcontainer uses portable x86_64 MUSL lychee binary"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'lychee_target="aarch64-unknown-linux-musl"' "Devcontainer uses portable aarch64 MUSL lychee binary"
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" 'lychee_target="x86_64-unknown-linux-gnu"' "Devcontainer avoids glibc-sensitive x86_64 lychee binary"
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" 'lychee_target="aarch64-unknown-linux-gnu"' "Devcontainer avoids glibc-sensitive aarch64 lychee binary"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "signal-fish-cargo-registry" "Devcontainer retains Cargo registry downloads in a BuildKit cache"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "signal-fish-cargo-install-target" "Devcontainer retains Cargo tool compilation outputs in a BuildKit cache"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'cargo_binstall_target="x86_64-unknown-linux-musl"' "Devcontainer uses portable x86_64 MUSL Cargo tool binaries"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'cargo_binstall_target="aarch64-unknown-linux-musl"' "Devcontainer uses portable aarch64 MUSL Cargo tool binaries"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'cargo binstall --no-confirm --locked --target "$cargo_binstall_target"' "Devcontainer applies the portable target to cargo-binstall"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "musl-tools" "Devcontainer keeps musl-tools for the arm64 source-compile fallback"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" 'rustup target add "$cargo_binstall_target"' "Devcontainer installs the MUSL Rust standard library for binstall fallback"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "USER vscode" "Devcontainer installs Rust tooling as the non-root runtime user"
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" "chown -R vscode:vscode /usr/local/cargo /usr/local/rustup" "Devcontainer avoids a large recursive ownership layer"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-deny --version" "Devcontainer smoke checks cargo-deny"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-tarpaulin --version" "Devcontainer smoke checks cargo-tarpaulin"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-watch --version" "Devcontainer smoke checks cargo-watch"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-expand --version" "Devcontainer smoke checks cargo-expand"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo llvm-cov --version" "Devcontainer smoke checks cargo-llvm-cov"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-nextest --version" "Devcontainer smoke checks cargo-nextest"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo mutants --version" "Devcontainer smoke checks cargo-mutants via cargo plugin entrypoint"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo fuzz --help" "Devcontainer smoke checks cargo-fuzz via cargo plugin entrypoint"
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" "cargo-mutants --version" "Devcontainer avoids unsupported direct cargo-mutants --version smoke check"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "fd --version;" "Devcontainer smoke checks fd"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "yq --version;" "Devcontainer smoke checks yq"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "astral-sh/uv/releases/download" "Devcontainer installs pinned uv release binaries"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "uv --version;" "Devcontainer smoke checks uv"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "taplo --version" "Devcontainer smoke checks taplo"
assert_contains_literal "$DEVCONTAINER_JSON" "ghcr.io/devcontainers/features/docker-outside-of-docker:1" "Devcontainer enables Docker CLI feature"
assert_contains_literal "$DEVCONTAINER_JSON" '"moby": false' "Devcontainer uses Docker CE path for docker-outside-of-docker reliability"
assert_contains_literal "$DEVCONTAINER_JSON" 'source=${devcontainerId}-cargo-target,target=${containerWorkspaceFolder}/target,type=volume' "Devcontainer uses a named volume for Cargo build outputs"
assert_contains_literal "$DEVCONTAINER_JSON" 'source=${devcontainerId}-root-node-modules,target=${containerWorkspaceFolder}/node_modules,type=volume' "Devcontainer uses a named volume for root Node dependencies"
assert_contains_literal "$DEVCONTAINER_JSON" 'source=${devcontainerId}-browser-node-modules,target=${containerWorkspaceFolder}/clients/browser/node_modules,type=volume' "Devcontainer uses a named volume for browser-client Node dependencies"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "prepare_worktree_cache_dirs" "Post-create initializes named-volume ownership"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "configure_git_safe_directory" "Post-create trusts the bind-mounted workspace for Git"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "safe.directory" "Post-create handles Git dubious-ownership protection"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "verify_required_rust_tools" "Post-create verifies required Rust tools"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! refresh_agent_npm_tools; then" "Post-create treats agent npm tool refresh failures as non-fatal"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! configure_codex_mcp_servers; then" "Post-create wires GitHub and Z.AI MCP servers into Codex"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! prepare_worktree_cache_dirs; then" "Post-create treats named-volume setup failures as non-fatal"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! configure_git_safe_directory; then" "Post-create treats Git safe-directory failures as non-fatal"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! verify_required_rust_tools; then" "Post-create treats Rust tool verification failures as non-fatal"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "if ! make_project_scripts_executable; then" "Post-create treats executable-bit normalization failures as non-fatal"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "run_with_retries 3 5 cargo fetch" "Post-create retries cargo dependency prefetch"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "is_truthy" "Post-create supports standard truthy warm-up values"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "cargo-mutants" "Post-create required-tools list includes cargo-mutants"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "cargo-fuzz" "Post-create required-tools list includes cargo-fuzz"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "cargo mutants --version" "Post-create validates cargo-mutants via cargo plugin entrypoint"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "cargo fuzz --help" "Post-create validates cargo-fuzz via cargo plugin entrypoint"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "SIGNAL_FISH_WARM_CARGO_CHECK" "Post-create uses opt-in cargo warm-up"

# Agent CLIs + GitHub/Z.AI MCP wiring (one durable volume, native channels).
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ARG GITHUB_MCP_VERSION=" "Devcontainer pins the GitHub MCP server version"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "install -m 0755 github-mcp-server /usr/local/bin/github-mcp-server" "Devcontainer installs the GitHub MCP server binary"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "github-mcp-server --version" "Devcontainer smoke checks the GitHub MCP server"
# nvm (used by ghcr.io/devcontainers/features/node) aborts its install when
# NPM_CONFIG_PREFIX or PREFIX is already set, and devcontainer features install
# in layers appended AFTER the Dockerfile: a build-time ENV export therefore
# fails every no-cache image build ("nvm is not compatible with the
# NPM_CONFIG_PREFIX environment variable"). The user-owned prefix is enforced
# at runtime only: devcontainer.json containerEnv + configure_user_npm_prefix.
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" "ENV NPM_CONFIG_PREFIX" "Devcontainer Dockerfile never exports NPM_CONFIG_PREFIX at build time (breaks the nvm Node feature install)"
assert_not_contains_literal "$DEVCONTAINER_DOCKERFILE" "ENV PREFIX=" "Devcontainer Dockerfile never exports PREFIX at build time (breaks the nvm Node feature install)"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ARG AGENT_HOME=/home/vscode/.agent" "Devcontainer defines one durable agent home"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/bin /home/vscode/.local/bin" "Devcontainer links launchers into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/codex /home/vscode/.codex" "Devcontainer links Codex home into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/claude /home/vscode/.claude" "Devcontainer links Claude config into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/claude-versions /home/vscode/.local/share/claude" "Devcontainer links Claude versions into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/opencode-data /home/vscode/.local/share/opencode" "Devcontainer links OpenCode data into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/opencode-state /home/vscode/.local/state/opencode" "Devcontainer links OpenCode state into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/opencode-config /home/vscode/.config/opencode" "Devcontainer links OpenCode config into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/opencode /home/vscode/.opencode" "Devcontainer links OpenCode install into the agent volume"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "ln -s /home/vscode/.agent/npm-global /home/vscode/.npm-global" "Devcontainer links npm globals into the agent volume"
assert_contains_literal "$DEVCONTAINER_JSON" 'source=${devcontainerId}-agent,target=/home/vscode/.agent,type=volume' "Devcontainer mounts one durable agent volume"
assert_contains_literal "$DEVCONTAINER_JSON" '"NPM_CONFIG_PREFIX": "/home/vscode/.npm-global"' "Devcontainer containerEnv overrides the root-owned npm prefix"
assert_contains_literal "$DEVCONTAINER_JSON" '"CLAUDE_CONFIG_DIR": "/home/vscode/.claude"' "Claude config is rooted in the durable agent volume"
assert_contains_literal "$DEVCONTAINER_JSON" '"CODEX_HOME": "/home/vscode/.codex"' "Codex home is rooted in the durable agent volume"
assert_contains_literal "$DEVCONTAINER_JSON" '"claudeCode.claudeProcessWrapper": "/home/vscode/.local/bin/claude-process-wrapper"' "Claude VS Code uses the argument-adapting native wrapper"
assert_contains_literal "$DEVCONTAINER_DOCKERFILE" "COPY --chown=vscode:vscode .devcontainer/claude-process-wrapper.sh" "Devcontainer ships the Claude VS Code wrapper"
for fragment in 'resources/native-binary/claude' 'shift' 'exec "$native_claude" "$@"'; do
    assert_contains_literal ".devcontainer/claude-process-wrapper.sh" "$fragment" "Claude wrapper adapts the extension argument"
done
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_claude_process_wrapper" "Agent tooling library repairs the Claude wrapper"
assert_contains_literal "$DEVCONTAINER_JSON" '"postStartCommand": "bash .devcontainer/post-start.sh"' "Devcontainer checks agent CLIs on every container start"
assert_contains_literal "$DEVCONTAINER_JSON" '"waitFor": "updateContentCommand"' "Devcontainer attaches before post-create network work"
assert_contains_literal "$DEVCONTAINER_JSON" '"GITHUB_PERSONAL_ACCESS_TOKEN"' "Devcontainer passes the GitHub token into the container environment"
assert_contains_literal "$DEVCONTAINER_JSON" '"Z_AI_API_KEY"' "Devcontainer passes the Z.AI API key into the container environment"
assert_contains_literal "$DEVCONTAINER_JSON" '"Z_AI_MODE": "ZAI"' "Devcontainer selects the Z.AI service mode"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "prepare_agent_home" "Post-create prepares the durable agent home"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "install_agent_clis_locked" "Post-create installs the native agent CLIs under the update lock"
assert_contains_literal "$DEVCONTAINER_POST_START" "verify_agent_clis" "Post-start verifies agent CLIs offline"
assert_not_contains_literal "$DEVCONTAINER_POST_START" "refresh_agent_npm_tools" "Post-start never reinstalls npm agent tools"
assert_contains_literal "$DEVCONTAINER_POST_START" 'timeout 8s python3 "$SCRIPT_DIR/../scripts/dev-storage.py" clean --apply' "Post-start bounds owned scratch cleanup"
assert_contains_literal "$DEVCONTAINER_POST_START" 'SIGNAL_FISH_SKIP_STORAGE_CLEANUP' "Scratch cleanup has an independent opt-out"
assert_contains_literal "$DEVCONTAINER_POST_START" "configure_codex_mcp_servers" "Post-start re-applies the Codex GitHub and Z.AI MCP wiring"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_codex_native" "Agent tooling library installs native Codex"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_claude_native" "Agent tooling library installs native Claude Code"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_opencode_native" "Agent tooling library installs native OpenCode"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "prepare_agent_home" "Agent tooling library prepares the durable volume"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_agent_clis_locked" "Agent tooling library serializes one-shot installs"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "verify_agent_clis" "Agent tooling library verifies native paths offline"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "migrate_agent_npm_packages" "Agent tooling library removes old npm agent packages"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "codex update" "Agent tooling library updates Codex natively"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "claude update" "Agent tooling library updates Claude natively"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "opencode upgrade --method curl" "Agent tooling library updates OpenCode natively"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "opencode service restart" "Agent tooling library restarts the OpenCode service after update"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "elif ! opencode service restart" "Restart happens only after a successful OpenCode upgrade"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "opencode_upgrade_failed" "Agent tooling library restores OpenCode after a nonzero upgrade"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "restoring the previous binary" "Agent tooling library reports OpenCode rollback"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "flock" "Agent tooling library serializes updates"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" '$AGENT_BIN/agent-cli' "Agent tooling library exposes the maintenance command on PATH"
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" "github_token_from_env_or_file" "One resolver reads the GitHub token without printing it"
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" "GITHUB_MCP_PAT" "GitHub token resolver accepts the env-file token key"
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" "parseEnv" "GitHub token resolver uses dotenv semantics for inline comments"
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" ".find((value)" "GitHub token parsing selects the first non-empty key"
assert_contains_literal "$DEVCONTAINER_GITHUB_MCP" "github_token_from_env_or_file" "GitHub MCP launcher uses the shared token resolver"
assert_contains_literal "$DEVCONTAINER_GH_WRAPPER" "github_token_from_env_or_file" "gh wrapper uses the shared token resolver on each call"
assert_contains_literal "$DEVCONTAINER_GH_WRAPPER" "export GH_TOKEN" "gh wrapper passes the token only through the environment"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "wire_github_cli" "Agent tooling library wires gh and git through the wrapper"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "auth git-credential" "git uses the gh wrapper for github.com credentials"
assert_not_contains_literal "$DEVCONTAINER_AGENT_LIB" "gh auth login" "gh stores no copy of the token"
assert_contains_literal "$DEVCONTAINER_POST_CREATE" "wire_github_cli" "Post-create wires gh and git"
assert_contains_literal "$DEVCONTAINER_POST_START" "wire_github_cli" "Post-start regenerates the gh and git wiring offline"
assert_contains_literal "$DEVCONTAINER_JSON" "ghcr.io/devcontainers/features/github-cli:1" "Devcontainer installs the GitHub CLI"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "gh --version" "Runtime check proves gh exists without a token"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "gh auth status --hostname github.com" "Runtime check verifies GitHub CLI authentication"
assert_contains_literal "$DEVCONTAINER_AGENT_CLI" "update_agent_clis" "Agent CLI command exposes the locked updater"
assert_contains_literal "$DEVCONTAINER_AGENT_CLI" "verify_agent_clis" "Agent CLI command exposes the offline health check"
assert_contains_literal "$DEVCONTAINER_AGENT_CLI" "refresh_agent_npm_tools" "Agent CLI install also installs the npm-delivered tools"
for fragment in 'export_state' 'restore_agent_state_backup' 'chmod 0700' 'clean'; do
    assert_contains_literal "$DEVCONTAINER_MIGRATION_SCRIPT" "$fragment" "Agent state migration provides $fragment"
done
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "restore_agent_state_backup" "Agent tooling library restores the first-rebuild backup"
assert_contains_literal ".gitignore" ".devcontainer/agent-state-backup/" "Agent state backup stays out of Git"
assert_contains_literal ".dockerignore" ".devcontainer/agent-state-backup/" "Agent state backup stays out of Docker builds"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "install_nanocoder_cli" "Agent tooling library installs Nanocoder"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" '@z_ai/mcp-server@latest' "Agent tooling library installs the latest Z.AI Vision MCP server"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "NPM_CONFIG_PREFIX" "Agent tooling library enforces the user-owned npm prefix"
assert_not_contains_literal "$DEVCONTAINER_AGENT_LIB" "@openai/codex@latest" "Agent tooling library never installs Codex from npm"
assert_not_contains_literal "$DEVCONTAINER_AGENT_LIB" "@opencode/cli@latest" "Agent tooling library never installs OpenCode from npm"
assert_not_contains_literal "$DEVCONTAINER_AGENT_LIB" "migrate_opencode_to_v2" "Agent tooling library has no legacy OpenCode npm migration"
assert_contains_literal "$VSCODE_MCP_JSON" '"github"' "VS Code/Copilot MCP config registers the GitHub server"
assert_contains_literal "$VSCODE_MCP_JSON" "github-mcp.sh" "VS Code/Copilot launches GitHub MCP through the dotenv-aware launcher"
assert_contains_literal "$ROOT_MCP_JSON" '"github"' "Claude Code/Nanocoder MCP config registers the GitHub server"
assert_contains_literal "$ROOT_MCP_JSON" "github-mcp.sh" "Claude Code/Nanocoder launches GitHub MCP through the dotenv-aware launcher"
assert_contains_literal "$OPENCODE_JSON" '"github"' "OpenCode config registers the GitHub MCP server"
assert_contains_literal "$OPENCODE_JSON" "github-mcp.sh" "OpenCode launches GitHub MCP through the dotenv-aware launcher"
# OpenCode V2 groups servers under mcp.servers; a name directly under mcp is
# the V1 layout, and `enabled` is the V1-only key (V2 inverts it as `disabled`).
assert_contains_literal "$OPENCODE_JSON" '"servers"' "OpenCode config uses the V2 mcp.servers grouping"
assert_not_contains_literal "$OPENCODE_JSON" '"enabled"' "OpenCode config avoids the V1-only enabled key"
assert_not_contains_literal "$OPENCODE_JSON" '"protocol"' "OpenCode config keeps the default classic MCP handshake (no protocol key)"
assert_contains_literal "$OPENCODE_JSON" '"type": "local"' "OpenCode config registers GitHub MCP as a local server"
# Observed in #496: the opencode-launched github-mcp-server device-flowed
# every session even with the token present in the container shell, so the
# config must forward it explicitly or the server starts unauthenticated.
assert_contains_literal "$OPENCODE_JSON" '"environment"' "OpenCode config declares an MCP server environment"
assert_contains_literal "$OPENCODE_JSON" '"GITHUB_PERSONAL_ACCESS_TOKEN": "{env:GITHUB_PERSONAL_ACCESS_TOKEN}"' "OpenCode config forwards the GitHub token into the MCP server environment"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "[mcp_servers.github]" "Agent tooling library registers the Codex GitHub MCP server table"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "migrate_managed_github_env" "Agent tooling library migrates its older Codex GitHub MCP block"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" 'env_vars = ["GITHUB_PERSONAL_ACCESS_TOKEN"]' "Codex explicitly forwards the GitHub token to GitHub MCP"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "github-mcp.sh" "Codex GitHub MCP routes through the dotenv-aware launcher"
# PR #638: the harness env can carry an empty GITHUB_PERSONAL_ACCESS_TOKEN
# while .env.local holds a working key; the launcher must prefer the file key
# (zai-mcp.mjs precedence) and still reach the pinned binary.
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" "../.env.local" "GitHub token resolver loads the repository credential file"
assert_contains_literal "$DEVCONTAINER_GITHUB_TOKEN" 'token="${GITHUB_PERSONAL_ACCESS_TOKEN:-${GITHUB_MCP_PAT:-}}"' "GitHub token resolver keeps the inherited env as fallback"
assert_contains_literal "$DEVCONTAINER_GITHUB_MCP" "github-token.sh" "GitHub MCP launcher sources the shared token resolver"
assert_contains_literal ".devcontainer/github-mcp.sh" "exec github-mcp-server" "GitHub MCP launcher execs the pinned server binary"

assert_contains_literal "$DEVCONTAINER_JSON" '"--env-file"' "Devcontainer imports runtime credentials from an env file"
assert_contains_literal "$DEVCONTAINER_JSON" '${localWorkspaceFolder}/.env.local' "Devcontainer loads the workspace credential file"
assert_contains_literal "$DEVCONTAINER_JSON" '${containerEnv:Z_AI_API_KEY:}' "VS Code inherits the container Z.AI key"
for config in "$VSCODE_MCP_JSON" "$ROOT_MCP_JSON" "$OPENCODE_JSON"; do
    assert_contains_literal "$config" "zai-mcp.mjs" "Every frontend uses the dotenv-aware Z.AI launcher"
done
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "configure-zai-mcp.py" "Codex setup migrates managed Z.AI entries"
assert_contains_literal ".devcontainer/zai-mcp.mjs" "parseEnv" "Z.AI credentials use a data-only dotenv parser"
assert_contains_literal ".devcontainer/zai-mcp.mjs" "../.env.local" "Z.AI startup loads the repository credential file"
assert_contains_literal ".devcontainer/zai-mcp.mjs" "values.Z_AI_API_KEY ?? environment.Z_AI_API_KEY" "File credentials take precedence over stale inherited values"
assert_contains_literal ".devcontainer/zai-mcp.mjs" "/home/vscode/.npm-global/bin/zai-mcp-server" "Vision uses the preinstalled binary"
for endpoint in web_search_prime web_reader zread; do
    assert_contains_literal ".devcontainer/zai-mcp.mjs" "https://api.z.ai/api/mcp/$endpoint/mcp" "Shared launcher registers Z.AI $endpoint"
done
assert_contains_literal "$DEVCONTAINER_ZAI_HEADER_HELPER" "Authorization" "Legacy header helper remains available"

# Launch speed: post-start is an offline health check. The npm-delivered tools
# still use one bulk registry probe on create, never an unconditional reinstall.
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "npm_registry_latest_version" "Agent tooling library probes the npm registry for the latest version"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "npm_global_installed_version" "Agent tooling library reads the installed version via npm"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "npm outdated --global --json" "Agent tooling library batches the create-time registry check"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "known_installed" "Agent tooling library reuses bulk installed-version state"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "skipping reinstall" "Agent tooling library skips reinstall when an npm tool is current"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "Registry unreachable; keeping installed" "Agent tooling library keeps installed npm tools when the registry is unreachable"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" '[[ -z "$latest" ]]' "Agent tooling library gates every offline path behind a single registry probe"
assert_contains_literal "$DEVCONTAINER_AGENT_LIB" "skipping install (rerun post-create when online)" "Agent tooling library skips the doomed install of an absent npm tool when offline"
assert_contains_literal "$DEVCONTAINER_POST_START" "SIGNAL_FISH_SKIP_AGENT_REFRESH" "Post-start health check stays skippable for constrained environments"
assert_contains_literal "$DEVCONTAINER_POST_START" "SIGNAL_FISH_AGENT_AUTOUPDATE" "Automatic updates are explicit opt-in"

# Nanocoder reads project .mcp.json via the `transport` key while Claude Code
# requires `type`; both keys must stay present for the two harnesses to share
# the same committed file.
assert_contains_literal "$ROOT_MCP_JSON" '"type": "stdio"' "Claude Code MCP config keeps the stdio type key"
assert_contains_literal "$ROOT_MCP_JSON" '"transport": "stdio"' "Nanocoder MCP config keeps the stdio transport key"

# Devcontainer lifecycle scripts run on every container create/start, so they
# must stay shellcheck-clean via scripts/validate-ci.sh.
assert_contains_literal "scripts/validate-ci.sh" ".devcontainer/*.sh" "validate-ci shellchecks the devcontainer lifecycle scripts"

# The devcontainer image is exercised end-to-end by devcontainer-build.yml:
# feature installs fail at image-build time (see the nvm/NPM_CONFIG_PREFIX
# guard above), so no other check catches devcontainer-only breakage. The
# workflow must keep building the image on .devcontainer changes and on a
# schedule so upstream base-image/feature drift cannot go unnoticed.
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "devcontainers/ci@" "CI builds the devcontainer image via devcontainers/ci"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "push: never" "Devcontainer CI build validates without publishing"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "'.devcontainer/**'" "Devcontainer CI build triggers on devcontainer changes"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "cron:" "Devcontainer CI build runs on a schedule to catch upstream image/feature drift"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "node --version" "Devcontainer CI build smoke-checks the Node feature at runtime"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "/home/vscode/.npm-global" "Devcontainer CI build verifies the user-owned npm prefix directory"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "/home/vscode/.agent" "Devcontainer CI build verifies the durable agent volume"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "agent symlink layout verified" "Devcontainer CI build verifies the agent symlink layout"
assert_contains_literal "$DEVCONTAINER_BUILD_WORKFLOW" "verify-agent-tooling-runtime.sh" "Devcontainer CI runs the agent-tooling runtime smoke check"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "npm install --global" "Runtime smoke check proves global npm installs work without sudo"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "agent_home=\"/home/vscode/.agent\"" "Runtime smoke check verifies the durable agent volume"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "for command_name in codex claude opencode" "Runtime smoke check verifies every native CLI path"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "native agent CLIs cannot run without the nvm Node directory" "Runtime smoke check proves native CLIs are Node-independent"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" '$workspace_root/node_modules' "Runtime smoke check verifies the root local npm dependency volume"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" '$workspace_root/clients/browser/node_modules' "Runtime smoke check verifies the browser local npm dependency volume"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "scripts/test_zai_mcp.py" "Runtime smoke check exercises Z.AI auth regression tests"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "zai-mcp-server" "Runtime smoke check verifies the Z.AI Vision MCP binary"
assert_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "command -v zai-mcp-server" "Runtime smoke check handles zai-mcp-server without masking failures"
assert_not_contains_literal "$DEVCONTAINER_RUNTIME_CHECK" "|| true" "Runtime smoke check never masks a command failure"

if [ "$ERRORS" -gt 0 ]; then
    echo ""
    printf '%b%bFAILED%b: %d tooling parity issue(s)\n' "$BOLD" "$RED" "$NC" "$ERRORS"
    exit 1
fi

if [ "$QUIET" = false ]; then
    echo ""
    printf '%b%bALL PASSED%b: tooling parity is synchronized\n' "$BOLD" "$GREEN" "$NC"
fi
