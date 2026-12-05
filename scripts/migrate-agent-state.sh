#!/usr/bin/env bash
# Stage or restore agent CLI state across the first devcontainer rebuild.
#
# Run `export` in the OLD container before rebuilding. It writes a gitignored,
# 0700 backup under .devcontainer/agent-state-backup. The new container's
# post-create restores that backup into the empty agent volume. Run `clean`
# after verifying the new container, because the backup contains credentials.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../.devcontainer/lib-agent-tools.sh
. "$SCRIPT_DIR/../.devcontainer/lib-agent-tools.sh"

backup="${AGENT_TOOLS_LIB_DIR}/agent-state-backup"

usage() {
    cat <<'USAGE'
Usage:
  scripts/migrate-agent-state.sh export [--force]
  scripts/migrate-agent-state.sh restore
  scripts/migrate-agent-state.sh clean

export   Stage old agent state before a rebuild (refuses a non-empty backup
         unless --force is supplied).
restore  Copy the backup into the empty agent volume.
clean    Remove the backup after the new container is verified.
USAGE
}

export_state() {
    local force="${1:-0}"
    local mapping
    local name
    local source
    local target
    local mappings=(
        "codex:$HOME/.codex"
        "claude:$HOME/.claude"
        "claude-versions:$HOME/.local/share/claude"
        "opencode:$HOME/.opencode"
        "opencode-data:$HOME/.local/share/opencode"
        "opencode-state:$HOME/.local/state/opencode"
        "opencode-config:$HOME/.config/opencode"
        "npm-global:$HOME/.npm-global"
        "bin:$HOME/.local/bin"
    )

    if [[ -d "$backup" && -n "$(find "$backup" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" && "$force" != "1" ]]; then
        echo "ERROR: $backup already has data; pass --force to replace it." >&2
        return 1
    fi

    mkdir -p "$backup"
    chmod 0700 "$backup"
    for mapping in "${mappings[@]}"; do
        name="${mapping%%:*}"
        source="${mapping#*:}"
        if [[ -L "$source" ]]; then
            echo "Skipping $name: already a symlink into the new agent volume."
            continue
        fi
        if [[ ! -d "$source" ]]; then
            continue
        fi
        target="$backup/$name"
        rm -rf "$target"
        mkdir -p "$target"
        cp -a "$source/." "$target/"
        echo "Staged $name."
    done
    echo "Agent state staged in $backup. Rebuild the container, then verify and run: scripts/migrate-agent-state.sh clean"
}

case "${1:-export}" in
export)
    shift || true
    force=0
    if [[ "${1:-}" == "--force" ]]; then
        force=1
    elif [[ $# -gt 0 ]]; then
        echo "Unknown option: $1" >&2
        usage >&2
        exit 2
    fi
    export_state "$force"
    ;;
restore)
    restore_agent_state_backup
    ;;
clean)
    rm -rf "$backup"
    echo "Removed $backup."
    ;;
--help | -h | help)
    usage
    ;;
*)
    echo "Unknown command: $1" >&2
    usage >&2
    exit 2
    ;;
esac
