#!/usr/bin/env bash
# Agent CLI maintenance entrypoint for the Signal Fish dev container.
#
# Usage:
#   scripts/agent-cli.sh install          Install missing agent tools
#   scripts/agent-cli.sh update [--force] Update all native CLIs
#   scripts/agent-cli.sh verify           Offline path/version health check
#   scripts/agent-cli.sh versions         Print the last install/update manifest
set -euo pipefail

resolve_script_dir() {
    local source="${BASH_SOURCE[0]}"
    local source_dir
    while [[ -L "$source" ]]; do
        source_dir="$(cd -P "$(dirname "$source")" && pwd)"
        source="$(readlink "$source")"
        [[ "$source" = /* ]] || source="$source_dir/$source"
    done
    cd -P "$(dirname "$source")" && pwd
}

SCRIPT_DIR="$(resolve_script_dir)"
# shellcheck source=../.devcontainer/lib-agent-tools.sh
. "$SCRIPT_DIR/../.devcontainer/lib-agent-tools.sh"

usage() {
    cat <<'USAGE'
Usage:
  scripts/agent-cli.sh install          Install missing agent tools
  scripts/agent-cli.sh update [--force] Update all native CLIs
  scripts/agent-cli.sh verify           Offline path/version health check
  scripts/agent-cli.sh versions         Print the last install/update manifest
USAGE
}

command="${1:-update}"
shift || true

case "$command" in
install)
    status=0
    if ! install_agent_clis_locked; then
        echo "Warning: one or more native agent CLIs failed to install." >&2
        status=1
    fi
    if ! refresh_agent_npm_tools; then
        echo "Warning: one or more npm-delivered agent tools failed to install." >&2
        status=1
    fi
    exit "$status"
    ;;
update)
    force=0
    while (($# > 0)); do
        case "$1" in
        --force)
            force=1
            shift
            ;;
        --help | -h)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        esac
    done
    update_agent_clis "$force"
    ;;
verify)
    verify_agent_clis
    ;;
versions)
    if [[ ! -f "${AGENT_STATE}/versions.tsv" ]]; then
        write_agent_manifest || exit 1
    fi
    cat "${AGENT_STATE}/versions.tsv"
    ;;
--help | -h | help)
    usage
    ;;
*)
    echo "Unknown command: $command" >&2
    usage >&2
    exit 2
    ;;
esac
