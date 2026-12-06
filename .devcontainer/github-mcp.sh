#!/usr/bin/env bash
# github-mcp.sh - Launch the pinned GitHub MCP server with credentials from
# .env.local when the harness environment has none.
#
# Every harness config (.vscode/mcp.json, .mcp.json, opencode.json, and the
# Codex block written by .devcontainer/lib-agent-tools.sh) execs this wrapper
# instead of the bare binary. Observed with PR #638: an opencode session whose
# environment carried an empty GITHUB_PERSONAL_ACCESS_TOKEN made the server
# device-flow on every call, even though .env.local held a working key.
#
# github-token.sh is the one resolver for this launcher and the `gh` wrapper
# (gh-env.sh): a non-empty GITHUB_PERSONAL_ACCESS_TOKEN or GITHUB_MCP_PAT key
# in .env.local wins over the inherited environment, matching
# .devcontainer/zai-mcp.mjs. With no key in either place the server starts
# exactly as before (its interactive device-authorization fallback), so the
# wrapper never hard-fails a credential-free container. The token is only
# exported to the server process: never echoed, logged, or written.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=github-token.sh
. "${SCRIPT_DIR}/github-token.sh"

github_token_from_env_or_file
export GITHUB_PERSONAL_ACCESS_TOKEN="$SIGNAL_FISH_GITHUB_CLI_TOKEN"
SIGNAL_FISH_GITHUB_CLI_TOKEN=""

exec github-mcp-server "$@"
