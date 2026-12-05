#!/usr/bin/env bash
# Shared agent-tooling helpers for the Signal Fish dev container.
#
# Sourced by .devcontainer/post-create.sh (container create/rebuild) and
# .devcontainer/post-start.sh (every container start/launch). It:
#   1. Routes npm global installs through a user-owned prefix
#      (~/.npm-global) so `npm install -g ...` never needs sudo — the
#      nvm-managed Node under /usr/local/share/nvm is root-owned.
#   2. Installs Codex, Claude Code, and OpenCode through their native
#      installers/updaters into one durable agent volume. The vendor default
#      paths (`~/.local/bin`, `~/.codex`, `~/.claude`, `~/.opencode`, and
#      `~/.npm-global`) are symlinked into that volume.
#   3. Installs Nanocoder and the Z.AI Vision MCP server from npm. The npm
#      path is limited to tools that have no standalone native channel.
#   4. Wires the pinned GitHub MCP server and the official Z.AI MCP suite into
#      Codex. The other harnesses are configured via committed files
#      (.vscode/mcp.json, .mcp.json, opencode.json).
#
# Contract: every function returns non-zero on failure and never exits, so
# callers can degrade gracefully (`if ! f; then warn; fi`).

AGENT_TOOLS_LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AGENT_HOME="${SIGNAL_FISH_AGENT_HOME:-${HOME:-}/.agent}"
AGENT_BIN="${AGENT_HOME}/bin"
AGENT_STATE="${AGENT_HOME}/state"

run_with_retries() {
    local max_attempts="$1"
    local initial_delay_seconds="$2"
    shift 2

    local attempt=1
    local delay_seconds="$initial_delay_seconds"
    while true; do
        if "$@"; then
            return 0
        fi

        if ((attempt >= max_attempts)); then
            echo "[setup] ERROR: Command failed after $max_attempts attempts: $*"
            return 1
        fi

        echo "[setup] Command failed (attempt $attempt/$max_attempts); retrying in ${delay_seconds}s..."
        sleep "$delay_seconds"
        attempt=$((attempt + 1))
        if ((delay_seconds < 30)); then
            delay_seconds=$((delay_seconds * 2))
            if ((delay_seconds > 30)); then
                delay_seconds=30
            fi
        fi
    done
}

is_truthy() {
    case "${1:-}" in
    1 | true | TRUE | yes | YES | on | ON)
        return 0
        ;;
    *)
        return 1
        ;;
    esac
}

# Resolve a vendor-default command name to the durable agent bin.
agent_expected_path() {
    case "$1" in
    codex | claude | opencode)
        printf '%s/%s\n' "$AGENT_BIN" "$1"
        ;;
    *)
        return 1
        ;;
    esac
}

# Replace <link> with a symlink to <target> only when safe. A real directory
# is migrated into an empty target; a non-empty target is never overwritten.
ensure_agent_symlink() {
    local link="$1"
    local target="$2"

    if [[ -L "$link" ]]; then
        if [[ "$(readlink "$link")" = "$target" ]]; then
            return 0
        fi
        rm -f "$link" || return 1
    elif [[ -e "$link" ]]; then
        if [[ -d "$link" && -d "$target" ]]; then
            if [[ -n "$(find "$target" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
                echo "[setup] Warning: refusing to replace non-empty '$link'; target '$target' already has data."
                return 1
            fi
            cp -a "$link/." "$target/" || return 1
            rm -rf "$link" || return 1
        else
            echo "[setup] Warning: refusing to replace '$link' with a symlink to '$target'."
            return 1
        fi
    fi

    mkdir -p "$(dirname "$link")" || return 1
    ln -s "$target" "$link"
}

# Restore a workspace-staged migration backup into an empty agent volume. The
# backup is created by scripts/migrate-agent-state.sh before the old container
# is removed. Existing target data always wins; the backup is left for cleanup.
restore_agent_state_backup() {
    local backup="${AGENT_TOOLS_LIB_DIR}/agent-state-backup"
    local link_spec
    local name
    local source
    local target
    local mappings=(
        "codex:codex"
        "claude:claude"
        "claude-versions:claude-versions"
        "opencode:opencode"
        "opencode-data:opencode-data"
        "opencode-state:opencode-state"
        "opencode-config:opencode-config"
        "npm-global:npm-global"
        "bin:bin"
    )

    if [[ ! -d "$backup" ]]; then
        return 0
    fi

    for link_spec in "${mappings[@]}"; do
        name="${link_spec%%:*}"
        target="${AGENT_HOME}/${link_spec#*:}"
        source="${backup}/${name}"
        if [[ ! -d "$source" ]]; then
            continue
        fi
        if [[ -n "$(find "$target" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
            continue
        fi
        mkdir -p "$target" || return 1
        cp -a "$source/." "$target/" || return 1
        echo "[setup] Restored ${name} from the agent-state migration backup."
    done

    mkdir -p "$AGENT_STATE" || return 1
    date -u +%Y-%m-%dT%H:%M:%SZ >"${AGENT_STATE}/migrated-from-backup" || return 1
}

install_claude_process_wrapper() {
    local source="${AGENT_TOOLS_LIB_DIR}/claude-process-wrapper.sh"
    local target="${AGENT_BIN}/claude-process-wrapper"

    if [[ ! -f "$source" ]]; then
        echo "[setup] Warning: $source is missing; Claude VS Code panel wrapper is unavailable."
        return 1
    fi
    install -m 0755 "$source" "$target"
}

# Create the one durable agent root and point every vendor-default path at it.
# The Dockerfile bakes the same links, so this repairs older containers and
# reused volumes without racing the editor extensions at first attach.
prepare_agent_home() {
    local link_spec
    local link
    local target
    local dir
    local dirs=(
        bin
        codex
        claude
        claude-versions
        opencode
        opencode-data
        opencode-state
        opencode-config
        npm-global
        state
    )
    local links=(
        "${HOME}/.local/bin:${AGENT_HOME}/bin"
        "${HOME}/.codex:${AGENT_HOME}/codex"
        "${HOME}/.claude:${AGENT_HOME}/claude"
        "${HOME}/.local/share/claude:${AGENT_HOME}/claude-versions"
        "${HOME}/.local/share/opencode:${AGENT_HOME}/opencode-data"
        "${HOME}/.local/state/opencode:${AGENT_HOME}/opencode-state"
        "${HOME}/.config/opencode:${AGENT_HOME}/opencode-config"
        "${HOME}/.opencode:${AGENT_HOME}/opencode"
        "${HOME}/.npm-global:${AGENT_HOME}/npm-global"
    )

    if [[ -z "${HOME:-}" ]]; then
        return 0
    fi

    if [[ ! -d "$AGENT_HOME" ]]; then
        if ! mkdir -p "$AGENT_HOME"; then
            echo "[setup] ERROR: could not create agent home '$AGENT_HOME'."
            return 1
        fi
    fi

    if [[ ! -w "$AGENT_HOME" ]]; then
        echo "[setup] Agent home '$AGENT_HOME' is not writable by $(id -un); attempting ownership repair."
        if ! command -v sudo >/dev/null 2>&1 \
            || ! sudo -n true >/dev/null 2>&1 \
            || ! sudo chown -R "$(id -u):$(id -g)" "$AGENT_HOME"; then
            echo "[setup] ERROR: could not make '$AGENT_HOME' writable."
            return 1
        fi
    fi

    for dir in "${dirs[@]}"; do
        if ! mkdir -p "$AGENT_HOME/$dir"; then
            echo "[setup] ERROR: could not create agent directory '$AGENT_HOME/$dir'."
            return 1
        fi
    done
    mkdir -p "$HOME/.config" "$HOME/.local/share" "$HOME/.local/state" || return 1
    restore_agent_state_backup || return 1

    for link_spec in "${links[@]}"; do
        link="${link_spec%%:*}"
        target="${link_spec#*:}"
        if ! ensure_agent_symlink "$link" "$target"; then
            echo "[setup] Warning: could not link '$link' -> '$target'."
            return 1
        fi
    done

    # Keep the maintenance command beside the launchers without copying it.
    if [[ -x "${AGENT_TOOLS_LIB_DIR}/../scripts/agent-cli.sh" ]]; then
        ln -sfn "$(cd "${AGENT_TOOLS_LIB_DIR}/.." && pwd)/scripts/agent-cli.sh" "$AGENT_BIN/agent-cli" || return 1
    fi
    install_claude_process_wrapper || return 1

    case ":${PATH}:" in
    *":${AGENT_BIN}:"*) ;;
    *) export PATH="${AGENT_BIN}:${PATH}" ;;
    esac
    export SIGNAL_FISH_AGENT_HOME="$AGENT_HOME"
    export CLAUDE_CONFIG_DIR="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
    export CODEX_HOME="${CODEX_HOME:-$HOME/.codex}"
    return 0
}

agent_cli_version() {
    local command_name="$1"
    local output
    if ! output="$("$command_name" --version 2>/dev/null)"; then
        return 1
    fi
    printf '%s\n' "$output" | head -n 1
}

# Install Codex from the official standalone installer. The installer verifies
# SHA-256, keeps versioned releases under CODEX_HOME/packages/standalone, and
# updates its own atomic `current` link. CODEX_INSTALL_DIR must stay the
# visible bin directory, never the managed standalone tree.
install_codex_native() {
    local codex_home="${CODEX_HOME:-${HOME:-}/.codex}"

    if [[ -x "$AGENT_BIN/codex" ]] && "$AGENT_BIN/codex" --version >/dev/null 2>&1; then
        echo "[setup] Codex is current: $(agent_cli_version "$AGENT_BIN/codex")"
        return 0
    fi
    if ! command -v curl >/dev/null 2>&1; then
        echo "[setup] ERROR: curl is required to install Codex."
        return 1
    fi

    echo "[setup] Installing Codex CLI with the official standalone installer..."
    if ! run_with_retries 3 3 env \
        CODEX_NON_INTERACTIVE=1 \
        CODEX_INSTALL_DIR="$AGENT_BIN" \
        CODEX_HOME="$codex_home" \
        bash -o pipefail -c 'curl -fsSL https://chatgpt.com/codex/install.sh | sh'; then
        return 1
    fi
    if [[ ! -x "$AGENT_BIN/codex" ]] || ! "$AGENT_BIN/codex" --version >/dev/null 2>&1; then
        echo "[setup] ERROR: Codex installer completed but '$AGENT_BIN/codex' is not runnable."
        return 1
    fi
    echo "[setup] Codex CLI: $(agent_cli_version "$AGENT_BIN/codex")"
}

# Install Claude Code from the official native installer. The installer keeps
# immutable versions under ~/.local/share/claude/versions and manages
# ~/.local/bin/claude as the launcher; CLAUDE_CONFIG_DIR keeps .claude.json in
# the durable config volume.
install_claude_native() {
    local claude_home="${CLAUDE_CONFIG_DIR:-${HOME:-}/.claude}"

    if [[ -x "$AGENT_BIN/claude" ]] && "$AGENT_BIN/claude" --version >/dev/null 2>&1; then
        echo "[setup] Claude Code is current: $(agent_cli_version "$AGENT_BIN/claude")"
        return 0
    fi
    if ! command -v curl >/dev/null 2>&1; then
        echo "[setup] ERROR: curl is required to install Claude Code."
        return 1
    fi

    echo "[setup] Installing Claude Code with the official native installer..."
    export CLAUDE_CONFIG_DIR="$claude_home"
    if ! run_with_retries 3 3 bash -o pipefail -c 'curl -fsSL https://claude.ai/install.sh | bash'; then
        return 1
    fi
    if [[ ! -x "$AGENT_BIN/claude" ]] || ! "$AGENT_BIN/claude" --version >/dev/null 2>&1; then
        echo "[setup] ERROR: Claude installer completed but '$AGENT_BIN/claude' is not runnable."
        return 1
    fi
    echo "[setup] Claude Code: $(agent_cli_version "$AGENT_BIN/claude")"
}

# Install OpenCode V2 from the official installer. The installer writes to
# ~/.opencode/bin; the durable volume is exposed through a symlink, and
# ~/.local/bin/opencode points at the same binary for PATH stability.
install_opencode_native() {
    local opencode_bin="${HOME:-}/.opencode/bin/opencode"

    if [[ -x "$opencode_bin" ]] && "$opencode_bin" --version >/dev/null 2>&1; then
        ln -sfn "$opencode_bin" "$AGENT_BIN/opencode" || return 1
        echo "[setup] OpenCode is current: $(agent_cli_version "$opencode_bin")"
        return 0
    fi
    if ! command -v curl >/dev/null 2>&1; then
        echo "[setup] ERROR: curl is required to install OpenCode."
        return 1
    fi

    echo "[setup] Installing OpenCode CLI with the official native installer..."
    if ! run_with_retries 3 3 bash -o pipefail -c 'curl -fsSL https://opencode.ai/v2/install | bash -s -- --no-modify-path'; then
        return 1
    fi
    if [[ ! -x "$opencode_bin" ]] || ! "$opencode_bin" --version >/dev/null 2>&1; then
        echo "[setup] ERROR: OpenCode installer completed but '$opencode_bin' is not runnable."
        return 1
    fi
    ln -sfn "$opencode_bin" "$AGENT_BIN/opencode" || return 1
    echo "[setup] OpenCode: $(agent_cli_version "$opencode_bin")"
}

# Remove npm copies only after the native binary is verified. The npm prefix
# remains for Nanocoder and the Z.AI MCP server.
migrate_agent_npm_packages() {
    load_node_toolchain || return 1

    if [[ -x "$AGENT_BIN/codex" ]] && "$AGENT_BIN/codex" --version >/dev/null 2>&1 \
        && npm ls --global --depth=0 @openai/codex >/dev/null 2>&1; then
        if ! npm uninstall --global @openai/codex >/dev/null 2>&1; then
            echo "[setup] Warning: could not remove npm-managed Codex."
            return 1
        fi
        echo "[setup] Removed npm-managed Codex; native Codex is active."
    fi

    if [[ -x "$AGENT_BIN/claude" ]] && "$AGENT_BIN/claude" --version >/dev/null 2>&1 \
        && npm ls --global --depth=0 @anthropic-ai/claude-code >/dev/null 2>&1; then
        if ! npm uninstall --global @anthropic-ai/claude-code >/dev/null 2>&1; then
            echo "[setup] Warning: could not remove npm-managed Claude Code."
            return 1
        fi
        echo "[setup] Removed npm-managed Claude Code; native Claude is active."
    fi

    if [[ -x "$AGENT_BIN/opencode" ]] && "$AGENT_BIN/opencode" --version >/dev/null 2>&1 \
        && { npm ls --global --depth=0 @opencode/cli >/dev/null 2>&1 \
            || npm ls --global --depth=0 opencode-ai >/dev/null 2>&1; }; then
        npm uninstall --global @opencode/cli >/dev/null 2>&1 || true
        npm uninstall --global opencode-ai >/dev/null 2>&1 || true
        echo "[setup] Removed npm-managed OpenCode; native OpenCode is active."
    fi

    # Repair the native launcher in case a package-manager uninstall removed a
    # shared bin link. This must never recreate an npm-owned command.
    if [[ -x "$HOME/.opencode/bin/opencode" ]]; then
        ln -sfn "$HOME/.opencode/bin/opencode" "$AGENT_BIN/opencode" || return 1
    fi
    return 0
}

install_agent_clis() {
    local failures=0

    prepare_agent_home || return 1
    install_codex_native || failures=$((failures + 1))
    install_claude_native || failures=$((failures + 1))
    install_opencode_native || failures=$((failures + 1))
    migrate_agent_npm_packages || echo "[setup] Warning: npm agent-package cleanup did not complete."
    write_agent_manifest || true
    verify_agent_clis || failures=$((failures + 1))
    ((failures == 0))
}

# Serialize one-shot installs with the updater. update_agent_clis already owns
# the lock and calls the unlocked install_agent_clis directly.
install_agent_clis_locked() {
    local rc=0

    prepare_agent_home || return 1
    mkdir -p "$AGENT_STATE" || return 1
    exec 8>"${AGENT_STATE}/update.lock"
    if command -v flock >/dev/null 2>&1; then
        if ! flock -n 8; then
            echo "[setup] ERROR: another agent CLI install or update is already running."
            exec 8>&-
            return 1
        fi
    else
        echo "[setup] Warning: flock is unavailable; installs are not serialized."
    fi

    install_agent_clis || rc=$?
    if command -v flock >/dev/null 2>&1; then
        flock -u 8 >/dev/null 2>&1 || true
    fi
    exec 8>&-
    return "$rc"
}

write_agent_manifest() {
    local manifest="${AGENT_STATE}/versions.tsv"
    local tool
    local path
    local version

    mkdir -p "$AGENT_STATE" || return 1
    : >"$manifest" || return 1
    for tool in codex claude opencode; do
        path="$(agent_expected_path "$tool")" || continue
        if [[ -x "$path" ]]; then
            version="$(agent_cli_version "$path" || true)"
            printf '%s\tnative\t%s\t%s\t%s\n' "$tool" "$path" "$version" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >>"$manifest"
        fi
    done
}

# Offline health check for post-start: paths and versions only, no install and
# no network. A mismatch is reported, never repaired during attach.
verify_agent_clis() {
    local failures=0
    local tool
    local actual
    local expected
    local version

    for tool in codex claude opencode; do
        expected="$(agent_expected_path "$tool")" || continue
        actual="$(command -v "$tool" 2>/dev/null || true)"
        if [[ -z "$actual" ]]; then
            echo "[setup] Warning: $tool is not on PATH; run: agent-cli update"
            failures=$((failures + 1))
            continue
        fi
        if [[ "$(readlink -f "$actual")" != "$(readlink -f "$expected")" ]]; then
            echo "[setup] Warning: $tool resolves to '$actual', expected '$expected'; run: agent-cli update"
            failures=$((failures + 1))
            continue
        fi
        if ! version="$(agent_cli_version "$actual")"; then
            echo "[setup] Warning: $tool --version failed; run: agent-cli update"
            failures=$((failures + 1))
            continue
        fi
        if [[ -z "$version" ]]; then
            echo "[setup] Warning: $tool did not report a version; run: agent-cli update"
            failures=$((failures + 1))
            continue
        fi
        echo "[setup] $tool: $version ($actual)"
    done
    ((failures == 0))
}

# Locked, verified update path. Vendor updaters remain the source of truth;
# this wrapper adds serialization, a backup for OpenCode's in-place replacement,
# and a final path/version health check.
update_agent_clis() {
    local force="${1:-0}"
    local failures=0
    local opencode_bin=""
    local opencode_upgrade_failed=0
    local opencode_prev="${AGENT_STATE}/opencode.prev"

    prepare_agent_home || return 1
    mkdir -p "$AGENT_STATE" || return 1

    exec 9>"${AGENT_STATE}/update.lock"
    if command -v flock >/dev/null 2>&1; then
        if ! flock -n 9; then
            echo "[setup] ERROR: another agent CLI update is already running."
            return 1
        fi
    else
        echo "[setup] Warning: flock is unavailable; updates are not serialized."
    fi

    # Repair missing installs only after this process owns the update lock.
    install_agent_clis || true

    if [[ -x "$AGENT_BIN/opencode" ]]; then
        opencode_bin="$(readlink -f "$AGENT_BIN/opencode")"
        cp -a "$opencode_bin" "$opencode_prev" || {
            echo "[setup] ERROR: could not back up the OpenCode binary."
            return 1
        }
    fi

    if command -v pgrep >/dev/null 2>&1 && pgrep -x opencode >/dev/null 2>&1 && [[ "$force" != "1" ]]; then
        echo "[setup] Warning: OpenCode is running; skipping its update (use --force to override)."
    else
        echo "[setup] Updating OpenCode..."
        if ! opencode upgrade --method curl; then
            failures=$((failures + 1))
            opencode_upgrade_failed=1
        elif ! opencode service restart >/dev/null 2>&1; then
            echo "[setup] Warning: could not restart the OpenCode service after update."
        fi
    fi

    echo "[setup] Updating Codex..."
    codex update || failures=$((failures + 1))

    echo "[setup] Updating Claude Code..."
    claude update || failures=$((failures + 1))

    if [[ -n "$opencode_bin" ]] \
        && { ((opencode_upgrade_failed == 1)) || ! "$opencode_bin" --version >/dev/null 2>&1; }; then
        echo "[setup] ERROR: OpenCode update failed; restoring the previous binary."
        if cp -a "$opencode_prev" "$opencode_bin"; then
            chmod 0755 "$opencode_bin" || true
        fi
        if ((opencode_upgrade_failed == 0)); then
            failures=$((failures + 1))
        fi
    fi

    write_agent_manifest || true
    verify_agent_clis || failures=$((failures + 1))
    ((failures == 0))
}

# Point npm's global prefix at a user-owned directory (env, ~/.npmrc, PATH)
# so global package installs never require root.
configure_user_npm_prefix() {
    local npmrc
    local tmp_npmrc
    local npm_prefix="${NPM_CONFIG_PREFIX:-${HOME:-}/.npm-global}"

    if [[ -z "${HOME:-}" ]]; then
        return 0
    fi

    if ! mkdir -p "$npm_prefix"; then
        echo "[setup] ERROR: could not create npm global prefix directory '$npm_prefix'."
        return 1
    fi

    npmrc="${HOME}/.npmrc"
    if ! tmp_npmrc="$(mktemp)"; then
        echo "[setup] Warning: could not create temp file for npm prefix config."
        return 1
    fi

    # Keep any unrelated ~/.npmrc settings, but pin prefix to the user-owned
    # directory (replacing any stale root-owned prefix from the base image).
    # A missing file is the fresh-container case: write only the prefix line.
    # Any other awk failure must not silently replace the user's settings with
    # an empty or truncated file, so it returns before the rewrite below.
    if [[ -f "$npmrc" ]]; then
        if ! awk -v prefix_line="prefix=${npm_prefix}" '
            /^[[:space:]]*prefix[[:space:]]*=/ {
                if (!written) {
                    print prefix_line
                    written = 1
                }
                next
            }
            { print }
            END { if (!written) print prefix_line }
        ' "$npmrc" >"$tmp_npmrc"; then
            echo "[setup] Warning: could not rewrite $npmrc; leaving it unchanged."
            rm -f "$tmp_npmrc"
            return 1
        fi
    else
        printf 'prefix=%s\n' "$npm_prefix" >"$tmp_npmrc"
    fi

    if ! cat "$tmp_npmrc" >"$npmrc"; then
        echo "[setup] Warning: could not update $npmrc with the user-owned npm prefix."
        rm -f "$tmp_npmrc"
        return 1
    fi
    rm -f "$tmp_npmrc"

    export NPM_CONFIG_PREFIX="$npm_prefix"
    # Append, not prepend: the native agent bin (~/.local/bin -> ~/.agent/bin)
    # must win over any stale npm Codex/OpenCode package during migration.
    case ":${PATH}:" in
    *":${npm_prefix}/bin:"*) ;;
    *) export PATH="${PATH}:${npm_prefix}/bin" ;;
    esac
}

install_bash_nvm_compatibility_block() {
    local nvm_dir="$1"
    local bashrc="${HOME:-}/.bashrc"
    local tmp_bashrc

    if [[ -z "${HOME:-}" ]]; then
        return 0
    fi

    if ! touch "$bashrc"; then
        echo "[setup] Warning: could not update $bashrc with the npm prefix compatibility block."
        return 0
    fi

    if ! tmp_bashrc="$(mktemp)"; then
        echo "[setup] Warning: could not create temp file for npm prefix compatibility block."
        return 0
    fi

    cat >"$tmp_bashrc" <<EOF
# >>> signal-fish npm prefix + nvm compatibility >>>
# User-owned npm global prefix so \`npm install -g\` never needs sudo.
export NPM_CONFIG_PREFIX="\${NPM_CONFIG_PREFIX:-\$HOME/.npm-global}"
# Native agent binaries win over npm fallbacks.
case ":\$PATH:" in
    *":\$HOME/.local/bin:"*) ;;
    *) export PATH="\$HOME/.local/bin:\$PATH" ;;
esac
case ":\$PATH:" in
    *":\$NPM_CONFIG_PREFIX/bin:"*) ;;
    *) export PATH="\$PATH:\$NPM_CONFIG_PREFIX/bin" ;;
esac
export NVM_DIR="\${NVM_DIR:-$nvm_dir}"
if [ -d "\$NVM_DIR/current/bin" ]; then
    case ":\$PATH:" in
        *":\$NVM_DIR/current/bin:"*) ;;
        *) export PATH="\$NVM_DIR/current/bin:\$PATH" ;;
    esac
fi
# <<< signal-fish npm prefix + nvm compatibility <<<

EOF

    if ! awk '
        $0 == "# >>> signal-fish npm prefix + nvm compatibility >>>" { skip = 1; next }
        $0 == "# <<< signal-fish npm prefix + nvm compatibility <<<" { skip = 0; next }
        $0 == "# >>> signal-fish nvm compatibility >>>" { skip = 1; next }
        $0 == "# <<< signal-fish nvm compatibility <<<" { skip = 0; next }
        $0 == "# >>> signal-fish nvm PATH fallback >>>" { skip = 1; next }
        $0 == "# <<< signal-fish nvm PATH fallback <<<" { skip = 0; next }
        !skip { print }
    ' "$bashrc" >>"$tmp_bashrc"; then
        echo "[setup] Warning: could not prepare npm prefix compatibility block."
        rm -f "$tmp_bashrc"
        return 0
    fi

    if ! cat "$tmp_bashrc" >"$bashrc"; then
        echo "[setup] Warning: could not write npm prefix compatibility block to $bashrc."
        rm -f "$tmp_bashrc"
        return 0
    fi

    rm -f "$tmp_bashrc"
}

# Expose the nvm-managed Node toolchain from the user-owned npm prefix. The
# npm-delivered tools (Nanocoder and Z.AI MCP) still use `#!/usr/bin/env node`;
# a node symlink beside their bin shims survives a rebuilt PATH that drops the
# nvm directory. Idempotent: repairs a wrong link, creates a missing one, and
# never clobbers a real (non-symlink) file.
install_node_shims() {
    local nvm_dir="$1"
    local bin_dir
    local tool
    local target
    local link
    local shim_tools=(node npm npx corepack)

    if [[ -z "${NPM_CONFIG_PREFIX:-}" || ! -d "$nvm_dir/current/bin" ]]; then
        return 0
    fi

    bin_dir="${NPM_CONFIG_PREFIX}/bin"
    if ! mkdir -p "$bin_dir"; then
        echo "[setup] Warning: could not create '$bin_dir' for Node shims."
        return 1
    fi

    for tool in "${shim_tools[@]}"; do
        target="$nvm_dir/current/bin/$tool"
        link="$bin_dir/$tool"

        if [[ ! -e "$target" ]]; then
            continue
        fi
        if [[ -e "$link" && ! -L "$link" ]]; then
            continue
        fi
        if [[ -L "$link" && "$(readlink "$link")" = "$target" ]]; then
            continue
        fi
        if ! ln -sfn "$target" "$link"; then
            echo "[setup] Warning: could not link Node shim '$link' -> '$target'."
            return 1
        fi
    done
}

load_node_toolchain() {
    local nvm_dir="${NVM_DIR:-/usr/local/share/nvm}"

    if [[ "${_SIGNAL_FISH_NODE_TOOLCHAIN_READY:-0}" = "1" ]]; then
        return 0
    fi

    configure_user_npm_prefix || true

    # Use the version-pinned nvm `current` symlink directly. Sourcing nvm.sh
    # aborts with "nvm is not compatible with NPM_CONFIG_PREFIX" (our sudo-free
    # global prefix), so it must not be used to build PATH here.
    if [[ -d "$nvm_dir/current/bin" ]]; then
        case ":${PATH}:" in
        *":$nvm_dir/current/bin:"*) ;;
        *) export PATH="$nvm_dir/current/bin:$PATH" ;;
        esac
    fi

    install_bash_nvm_compatibility_block "$nvm_dir"
    install_node_shims "$nvm_dir" || true

    if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
        echo "[setup] ERROR: Node.js and npm are required for Nanocoder and the Z.AI MCP server."
        echo "[setup] Rebuild the dev container so the Node devcontainer feature is applied."
        return 1
    fi

    _SIGNAL_FISH_NODE_TOOLCHAIN_READY=1
}

# Strip an optional tag/version suffix from an npm spec:
# "@nanocollective/nanocoder@latest" -> "@nanocollective/nanocoder";
# a bare package name (scoped or not) passes through unchanged.
npm_spec_package_name() {
    local spec="$1"
    local pkg="${spec%@*}"

    # A bare scoped package ("@openai/codex") strips to "" at its leading '@'.
    if [[ -z "$pkg" ]]; then
        pkg="$spec"
    fi
    printf '%s\n' "$pkg"
}

# Latest version the registry reports for <spec> (empty on any failure, e.g.
# when offline or a custom spec tag does not resolve).
npm_registry_latest_version() {
    local spec="$1"
    npm view "$spec" version 2>/dev/null | tr -d '\r' | tail -n 1
}

# Version of <pkg> installed under the current global prefix (empty if absent).
# Parsed from `npm ls --json` rather than `<binary> --version` so the check does
# not depend on any CLI's version output format.
npm_global_installed_version() {
    local pkg="$1"
    local package_state="${2:-}"

    if [[ -z "$package_state" ]]; then
        package_state="$(npm ls --global --json --depth=0 2>/dev/null)"
    fi

    # The package name is appended AFTER the -e script, so node exposes it as
    # process.argv[1] (argv[0] is the node executable). Note: some historical
    # node versions put the literal "[eval]" at argv[1] instead — if that ever
    # resurfaces, this lookup must switch to process.argv.slice(2).
    printf '%s' "$package_state" | node -e '
        let raw = "";
        process.stdin.setEncoding("utf8");
        process.stdin.on("data", (chunk) => { raw += chunk; });
        process.stdin.on("end", () => {
            try {
                const deps = JSON.parse(raw).dependencies || {};
                const entry = deps[process.argv[1]];
                process.stdout.write(
                    entry && typeof entry.version === "string" ? entry.version : ""
                );
            } catch {
                process.stdout.write("");
            }
        });
    ' "$pkg" 2>/dev/null
}

# Return a package field from the top-level object emitted by `npm outdated`.
npm_outdated_package_field() {
    local package_state="$1"
    local pkg="$2"
    local field="$3"

    printf '%s' "$package_state" | node -e '
        let raw = "";
        process.stdin.setEncoding("utf8");
        process.stdin.on("data", (chunk) => { raw += chunk; });
        process.stdin.on("end", () => {
            try {
                const entry = JSON.parse(raw)[process.argv[1]];
                const value = entry && entry[process.argv[2]];
                process.stdout.write(typeof value === "string" ? value : "");
            } catch {
                process.stdout.write("");
            }
        });
    ' "$pkg" "$field" 2>/dev/null
}

npm_json_is_object() {
    node -e '
        let raw = "";
        process.stdin.setEncoding("utf8");
        process.stdin.on("data", (chunk) => { raw += chunk; });
        process.stdin.on("end", () => {
            try {
                const parsed = JSON.parse(raw);
                process.exit(parsed && typeof parsed === "object" && !Array.isArray(parsed) ? 0 : 1);
            } catch {
                process.exit(1);
            }
        });
    ' >/dev/null 2>&1
}

# install_npm_global_cli <binary> <npm-spec> [max_attempts]
#
# Installs or upgrades <binary> from npm, but only when the installed version
# differs from what the registry reports: the version-check fast path keeps a
# post-start refresh to one bulk registry probe instead of four full reinstalls
# on every container launch. An unreachable registry never blocks
# startup — an installed CLI is kept as-is, and an absent CLI skips the
# otherwise-doomed install attempts (every launch would otherwise pay the full
# retry/backoff cost for an install that cannot reach the registry).
install_npm_global_cli() {
    local binary="$1"
    local spec="$2"
    local max_attempts="${3:-5}"
    local known_latest="${4:-}"
    local known_installed="${5:-}"

    load_node_toolchain || return 1

    local pkg
    local installed
    local latest
    pkg="$(npm_spec_package_name "$spec")"
    if [[ -n "$known_latest" ]]; then
        installed="$known_installed"
        latest="$known_latest"
    else
        installed="$(npm_global_installed_version "$pkg")"
        latest="$(npm_registry_latest_version "$spec")"
    fi

    if [[ -z "$latest" ]]; then
        if [[ -n "$installed" ]]; then
            echo "[setup] Registry unreachable; keeping installed ${binary} (${installed})."
        else
            echo "[setup] Registry unreachable and ${binary} is not installed; skipping install (rerun post-create when online)."
        fi
        return 0
    fi

    # Current version alone is not enough: a package can be recorded while
    # its bin link is gone (for example a sibling package's uninstall removed
    # a shared bin shim). Reinstall a "current" install whose binary cannot
    # be resolved, so the recorded state matches a working command.
    if [[ -n "$latest" && "$latest" = "$installed" ]] \
        && command -v "$binary" >/dev/null 2>&1; then
        echo "[setup] ${binary} is current (v${installed}); skipping reinstall."
        return 0
    fi

    echo "[setup] Installing ${binary} CLI from npm: ${spec} (${installed:-absent} -> ${latest:-latest})"
    # npm runs lifecycle scripts by default; --allow-scripts is an unknown,
    # deprecation-warned config there. The postinstall that selects the
    # platform binary runs on its own, and --include=optional is what ships
    # the per-platform package. Revisit only if npm ever gates lifecycle
    # scripts by default.
    if ! run_with_retries "$max_attempts" 3 npm install --global --include=optional "$spec"; then
        return 1
    fi

    if ! command -v "$binary" >/dev/null 2>&1; then
        echo "[setup] ERROR: ${binary} install completed, but '${binary}' is not on PATH."
        echo "[setup] npm global prefix: $(npm prefix --global 2>/dev/null || echo unknown)"
        return 1
    fi

    echo "[setup] ${binary} CLI version:"
    "$binary" --version 2>/dev/null || true
}

install_nanocoder_cli() {
    install_npm_global_cli "nanocoder" "${NANOCODER_NPM_SPEC:-@nanocollective/nanocoder@latest}"
}

install_zai_vision_mcp() {
    install_npm_global_cli "zai-mcp-server" "${ZAI_MCP_NPM_SPEC:-@z_ai/mcp-server@latest}"
}

# Refresh the npm-delivered tools that have no standalone native installer.
# Codex, Claude Code, and OpenCode are native now; they are installed by
# install_agent_clis and updated by scripts/agent-cli.sh, never by this path.
refresh_agent_npm_tools() {
    local binaries=(nanocoder zai-mcp-server)
    local specs=(
        "${NANOCODER_NPM_SPEC:-@nanocollective/nanocoder@latest}"
        "${ZAI_MCP_NPM_SPEC:-@z_ai/mcp-server@latest}"
    )
    local packages=()
    local installed_state
    local outdated_state
    local registry_available=1
    local failures=0
    local index
    local spec

    load_node_toolchain || return 1

    for spec in "${specs[@]}"; do
        packages+=("$(npm_spec_package_name "$spec")")
    done

    if ! installed_state="$(npm ls --global --json --depth=0 2>/dev/null)"; then
        : # npm can return non-zero while still emitting usable package JSON.
    fi
    if ! printf '%s' "$installed_state" | npm_json_is_object; then
        installed_state='{"dependencies":{}}'
    fi

    # Scope the query so unrelated global packages do not add launch latency.
    if ! outdated_state="$(npm outdated --global --json "${packages[@]}" 2>/dev/null)"; then
        : # npm returns non-zero when packages are outdated.
    fi
    if ! printf '%s' "$outdated_state" | npm_json_is_object; then
        registry_available=0
    fi

    for index in "${!binaries[@]}"; do
        local binary="${binaries[$index]}"
        local spec="${specs[$index]}"
        local pkg
        local installed
        local latest

        pkg="$(npm_spec_package_name "$spec")"
        installed="$(npm_global_installed_version "$pkg" "$installed_state")"

        if ((registry_available == 0)); then
            if [[ -n "$installed" ]]; then
                echo "[setup] Registry unreachable; keeping installed ${binary} (${installed})."
            else
                echo "[setup] Registry unreachable and ${binary} is not installed; skipping install (rerun post-create when online)."
            fi
            continue
        fi

        latest="$(npm_outdated_package_field "$outdated_state" "$pkg" latest)"
        if [[ -n "$installed" && -z "$latest" ]]; then
            latest="$installed"
        fi

        if ! install_npm_global_cli "$binary" "$spec" 5 "$latest" "$installed"; then
            failures=$((failures + 1))
        fi
    done

    ((failures == 0))
}

# Read one key from a dotenv-style file without printing the value. Only the
# fallback path uses this; Node parseEnv is preferred because it handles quotes
# and inline comments exactly like the Z.AI launcher.
read_github_token_key() {
    local key="$1"
    local env_file="$2"
    local value

    value="$(
        grep -E "^(export )?${key}=" "$env_file" 2>/dev/null |
            tail -n 1 | cut -d= -f2- | tr -d '\r' || true
    )"
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    if [[ "$value" == \"*\" ]]; then
        value="${value#\"}"
        value="${value%%\"*}"
    elif [[ "$value" == \'*\' ]]; then
        value="${value#\'}"
        value="${value%%\'*}"
    else
        value="${value%%[[:space:]]#*}"
        value="${value%"${value##*[![:space:]]}"}"
    fi
    printf '%s' "$value"
}

# Read a GitHub token from the environment or .env.local into a private shell
# variable. It is never printed, logged, or passed as a command-line argument.
SIGNAL_FISH_GITHUB_CLI_TOKEN=""
github_token_from_env_or_file() {
    local token="${GITHUB_PERSONAL_ACCESS_TOKEN:-${GITHUB_MCP_PAT:-}}"
    local env_file="${AGENT_TOOLS_LIB_DIR}/../.env.local"
    local file_token=""

    if [[ -f "$env_file" ]]; then
        if command -v node >/dev/null 2>&1; then
            # Match the Z.AI launcher's dotenv semantics (quotes and inline
            # comments). The value is captured by the caller, never printed.
            file_token="$(
                node -e '
                    const { parseEnv } = require("node:util");
                    const { readFileSync } = require("node:fs");
                    const values = parseEnv(readFileSync(process.argv[1], "utf8"));
                    const token = [
                        values.GITHUB_PERSONAL_ACCESS_TOKEN,
                        values.GITHUB_MCP_PAT,
                    ].find((value) => typeof value === "string" && value.length > 0);
                    process.stdout.write(token ?? "");
                ' "$env_file" 2>/dev/null || true
            )"
        else
            local primary
            local fallback
            primary="$(read_github_token_key GITHUB_PERSONAL_ACCESS_TOKEN "$env_file")"
            fallback="$(read_github_token_key GITHUB_MCP_PAT "$env_file")"
            if [[ -n "$primary" ]]; then
                file_token="$primary"
            elif [[ -n "$fallback" ]]; then
                file_token="$fallback"
            fi
        fi
        if [[ -n "$file_token" ]]; then
            token="$file_token"
        fi
    fi
    SIGNAL_FISH_GITHUB_CLI_TOKEN="$token"
}

# Wire the GitHub CLI from the same env-file credential that feeds the MCP
# launcher. gh stores the token in its 0600 hosts.yml; nothing is printed.
configure_github_cli() {
    local token

    if ! command -v gh >/dev/null 2>&1; then
        return 0
    fi

    github_token_from_env_or_file
    token="$SIGNAL_FISH_GITHUB_CLI_TOKEN"
    SIGNAL_FISH_GITHUB_CLI_TOKEN=""

    if [[ -z "$token" ]]; then
        if gh auth status --hostname github.com >/dev/null 2>&1; then
            gh auth setup-git --hostname github.com >/dev/null 2>&1 || true
        else
            echo "[setup] GitHub CLI is not authenticated; no token in the environment or .env.local."
        fi
        return 0
    fi

    # A configured token always wins over a stale gh login.
    if printf '%s\n' "$token" | gh auth login --with-token --hostname github.com >/dev/null 2>&1; then
        # Make plain `git push` use the same credential helper as gh.
        gh auth setup-git --hostname github.com >/dev/null 2>&1 || true
        echo "[setup] GitHub CLI authenticated from the environment or .env.local."
        return 0
    fi
    echo "[setup] Warning: GitHub CLI authentication failed."
    return 1
}

install_zai_mcp_header_helper() {
    local helper_dir="${HOME:-}/.local/bin"
    local helper_path="${helper_dir}/signal-fish-zai-mcp-headers"
    local helper_source="${AGENT_TOOLS_LIB_DIR}/zai-mcp-headers.sh"

    if [[ -z "${HOME:-}" ]]; then
        return 0
    fi

    if [[ ! -f "$helper_source" ]]; then
        echo "[setup] Warning: $helper_source is missing; Z.AI remote MCP headers cannot be configured."
        return 1
    fi

    if ! mkdir -p "$helper_dir"; then
        echo "[setup] Warning: could not create $helper_dir."
        return 1
    fi

    if ! install -m 0700 "$helper_source" "$helper_path"; then
        echo "[setup] Warning: could not install the Z.AI MCP header helper to $helper_path."
        return 1
    fi
}

# Point Codex at the pinned GitHub MCP server and the official Z.AI Vision,
# Web Search, Web Reader, and Zread servers. Idempotent: each missing table is
# appended once, while any pre-existing user-managed table is left untouched.
# The shared startup launcher reads .env.local without persisting credentials.
configure_codex_mcp_servers() {
    local codex_dir="${CODEX_HOME:-${HOME:-}/.codex}"
    local config_toml
    local tmp_toml
    local changed=0
    local migrate_managed_github_env=0

    if [[ ! -x /usr/local/bin/github-mcp-server ]]; then
        echo "[setup] Warning: /usr/local/bin/github-mcp-server not found; writing Codex config, but GitHub MCP will remain unavailable."
        echo "[setup] Rebuild the dev container to install the pinned GitHub MCP server."
    fi

    if [[ -z "${HOME:-}" ]]; then
        return 0
    fi

    if [[ -z "${Z_AI_API_KEY:-}" ]]; then
        echo "[setup] Warning: Z_AI_API_KEY is empty; all four Z.AI MCP servers require it."
        echo "[setup] Set it in .env.local, then restart the MCP servers."
        echo "[setup] Diagnose with: python3 scripts/check-zai-mcp.py --live"
    fi

    # Retain the helper for older user-managed configurations.
    if ! install_zai_mcp_header_helper; then
        return 1
    fi

    if ! mkdir -p "$codex_dir"; then
        echo "[setup] Warning: could not create $codex_dir."
        return 1
    fi

    config_toml="$codex_dir/config.toml"
    if ! touch "$config_toml"; then
        echo "[setup] Warning: could not write $config_toml."
        return 1
    fi

    if ! tmp_toml="$(mktemp)"; then
        echo "[setup] Warning: could not create temp file for Codex MCP config."
        return 1
    fi

    # Older managed blocks pointed at the bare server binary (before the
    # dotenv-aware launcher, and before Codex gained env_vars support).
    # Repair only our marker-owned block; a user-authored
    # [mcp_servers.github] table remains untouched.
    if grep -Fq '# >>> signal-fish github mcp >>>' "$config_toml" \
        && ! grep -Fq 'github-mcp.sh' "$config_toml"; then
        migrate_managed_github_env=1
        changed=1
    fi

    # Remove marker-owned Z.AI blocks before regenerating the shared launcher.
    # User-authored tables remain untouched.
    if ! python3 "${AGENT_TOOLS_LIB_DIR}/configure-zai-mcp.py" "$config_toml"; then
        return 1
    fi

    awk -v migrate_github="$migrate_managed_github_env" '
        $0 == "# >>> signal-fish github mcp >>>" { managed = 1; if (migrate_github) next }
        managed && migrate_github && $0 == "# <<< signal-fish github mcp <<<" { managed = 0; pending_blank = 1; next }
        managed && migrate_github { next }
        pending_blank && $0 == "" { pending_blank = 0; next }
        { pending_blank = 0; print }
        $0 == "# <<< signal-fish github mcp <<<" { managed = 0 }
    ' "$config_toml" >"$tmp_toml"

    # Decide against the REWRITTEN output. After a migration pass the
    # original file still holds the old managed table, so appending while
    # reading it strips GitHub MCP for a full launch until a second run
    # self-heals (PR #638 review).
    if ! grep -Eq '^[[:space:]]*\[mcp_servers\.github\]' "$tmp_toml"; then
        changed=1
        cat >>"$tmp_toml" <<EOF

# >>> signal-fish github mcp >>>
[mcp_servers.github]
command = "bash"
args = ["${AGENT_TOOLS_LIB_DIR}/github-mcp.sh", "stdio"]
env_vars = ["GITHUB_PERSONAL_ACCESS_TOKEN"]
# <<< signal-fish github mcp <<<
EOF
    fi

    if ((changed == 0)); then
        rm -f "$tmp_toml"
        return 0
    fi

    if ! cat "$tmp_toml" >"$config_toml"; then
        echo "[setup] Warning: could not write Codex MCP configuration to $config_toml."
        rm -f "$tmp_toml"
        return 1
    fi
    rm -f "$tmp_toml"

    echo "[setup] Codex GitHub and Z.AI MCP servers configured in $config_toml."
}

# Backwards-compatible entry point retained for local automation that sourced
# older versions of this library.
configure_codex_github_mcp() {
    configure_codex_mcp_servers
}
