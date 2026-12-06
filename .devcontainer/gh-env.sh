#!/usr/bin/env bash
# gh-env.sh - Run the real GitHub CLI with the token from .env.local.
#
# wire_github_cli (lib-agent-tools.sh) links this file as ~/.local/bin/gh in
# the durable agent volume, ahead of the real `gh` on PATH, and points git's
# github.com credential helper at `<link> auth git-credential`. Each call reads
# the token again through github-token.sh, the same resolver as the GitHub MCP
# launcher, so a changed .env.local applies to the next command. An explicit
# GH_TOKEN or GITHUB_TOKEN from the caller wins. The token goes only into the
# real gh's environment: it is never printed, logged, stored, or an argument.
set -euo pipefail

self="$(readlink -f "${BASH_SOURCE[0]}")"
# shellcheck source=github-token.sh
. "$(dirname "$self")/github-token.sh"

real_gh=""
IFS=: read -r -a path_entries <<< "${PATH:-}"
for dir in "${path_entries[@]}"; do
    candidate="${dir:-.}/gh"
    if [[ -f "$candidate" && -x "$candidate" && "$(readlink -f "$candidate")" != "$self" ]]; then
        real_gh="$candidate"
        break
    fi
done
if [[ -z "$real_gh" ]]; then
    echo "gh: the GitHub CLI is not installed. Rebuild the dev container." >&2
    exit 127
fi

if [[ -z "${GH_TOKEN:-}" && -z "${GITHUB_TOKEN:-}" ]]; then
    github_token_from_env_or_file
    if [[ -n "$SIGNAL_FISH_GITHUB_CLI_TOKEN" ]]; then
        export GH_TOKEN="$SIGNAL_FISH_GITHUB_CLI_TOKEN"
    fi
    SIGNAL_FISH_GITHUB_CLI_TOKEN=""
fi

exec "$real_gh" "$@"
