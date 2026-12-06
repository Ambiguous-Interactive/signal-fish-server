#!/usr/bin/env bash
# github-token.sh - The one GitHub token resolver for the dev container.
#
# Sourced by lib-agent-tools.sh, github-mcp.sh (GitHub MCP server), and
# gh-env.sh (the `gh` wrapper that git also uses for github.com credentials).
# A non-empty GITHUB_PERSONAL_ACCESS_TOKEN or GITHUB_MCP_PAT key in repository
# .env.local wins over the inherited environment, so a changed file applies to
# the next launch without a rebuild. Callers read the token into a private
# variable; this file never prints, logs, stores, or passes it as an argument.

SIGNAL_FISH_GITHUB_TOKEN_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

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
    # A quoted value ends at its closing quote; a trailing comment may follow.
    if [[ "$value" == \"* ]]; then
        value="${value#\"}"
        value="${value%%\"*}"
    elif [[ "$value" == \'* ]]; then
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
# shellcheck disable=SC2034 # The sourcing scripts read this variable.
SIGNAL_FISH_GITHUB_CLI_TOKEN=""
github_token_from_env_or_file() {
    local token="${GITHUB_PERSONAL_ACCESS_TOKEN:-${GITHUB_MCP_PAT:-}}"
    local env_file="${SIGNAL_FISH_GITHUB_TOKEN_DIR}/../.env.local"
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
    # shellcheck disable=SC2034 # The sourcing scripts read this variable.
    SIGNAL_FISH_GITHUB_CLI_TOKEN="$token"
}

