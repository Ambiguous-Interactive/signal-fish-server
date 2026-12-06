#!/usr/bin/env bash
# Signal Fish Server — Post-start health check (runs on EVERY container start)
#
# The durable agent volume keeps native Codex, Claude Code, and OpenCode
# installed across rebuilds. This hook performs only an offline path/version
# check; it never installs or updates a CLI during attach. Set
# SIGNAL_FISH_AGENT_AUTOUPDATE=1 to opt into the locked updater at launch.
# Everything here is best-effort so a tooling failure cannot block the editor.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck source=lib-agent-tools.sh
. "$SCRIPT_DIR/lib-agent-tools.sh"

# Bound only marker-owned project scratch data. Keep this independent of the
# agent health check and cap work so storage maintenance cannot delay editor use.
if ! is_truthy "${SIGNAL_FISH_SKIP_STORAGE_CLEANUP:-0}"; then
    if ! timeout 8s python3 "$SCRIPT_DIR/../scripts/dev-storage.py" clean --apply; then
        echo "[post-start] Warning: scratch cleanup did not finish; continuing."
    fi
fi

if is_truthy "${SIGNAL_FISH_SKIP_AGENT_REFRESH:-0}"; then
    echo "[post-start] SIGNAL_FISH_SKIP_AGENT_REFRESH is set; skipping agent CLI health check."
    exit 0
fi

echo ""
echo "============================================"
echo "  Signal Fish Server — Checking agent CLIs"
echo "============================================"
echo ""

if ! prepare_agent_home; then
    echo "[post-start] Warning: durable agent home is not ready."
fi

# Local configuration goes first; it never touches the registry.
if ! configure_user_npm_prefix; then
    echo "[post-start] Warning: could not configure the user-owned npm prefix."
fi

# Regenerate the gh wrapper link and git's github.com credential helper. This
# is offline: the wrapper reads .env.local on each use and stores no token.
if ! wire_github_cli; then
    echo "[post-start] Warning: GitHub CLI wiring failed; gh and git push may prompt."
fi

if ! configure_codex_mcp_servers; then
    echo "[post-start] Warning: Codex MCP configuration failed; continuing."
fi

if ! verify_agent_clis; then
    echo "[post-start] Warning: one or more agent CLIs are missing or misplaced."
    echo "[post-start] Repair with: agent-cli install"
fi

if is_truthy "${SIGNAL_FISH_AGENT_AUTOUPDATE:-0}"; then
    echo "[post-start] SIGNAL_FISH_AGENT_AUTOUPDATE is set; updating agent CLIs."
    if ! update_agent_clis; then
        echo "[post-start] Warning: agent CLI update failed; the installed versions remain."
    fi
fi

echo ""
echo "[post-start] Agent CLI health check complete (post-start performs no installs)."
