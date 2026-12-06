#!/usr/bin/env bash
# Runtime smoke checks for the devcontainers/ci build. This runs as `vscode`.
set -euo pipefail

expected_prefix="/home/vscode/.npm-global"
actual_prefix="$(npm config get prefix)"
agent_home="/home/vscode/.agent"
workspace_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ "$actual_prefix" != "$expected_prefix" ]]; then
    echo "ERROR: npm global prefix is '$actual_prefix', expected '$expected_prefix'." >&2
    exit 1
fi

if [[ ! -w "$expected_prefix" ]]; then
    echo "ERROR: npm global prefix '$expected_prefix' is not writable by $(id -un)." >&2
    exit 1
fi

if [[ ! -d "$agent_home" || ! -w "$agent_home" ]]; then
    echo "ERROR: agent home '$agent_home' is missing or not writable by $(id -un)." >&2
    exit 1
fi

# Every vendor-default path must resolve inside the one durable agent volume.
while read -r link target; do
    if [[ ! -L "$link" ]]; then
        echo "ERROR: expected '$link' to be a symlink into '$target'." >&2
        exit 1
    fi
    if [[ "$(readlink -f "$link")" != "$(readlink -f "$target")" ]]; then
        echo "ERROR: '$link' resolves to '$(readlink -f "$link")', expected '$target'." >&2
        exit 1
    fi
done <<EOF
/home/vscode/.local/bin $agent_home/bin
/home/vscode/.codex $agent_home/codex
/home/vscode/.claude $agent_home/claude
/home/vscode/.local/share/claude $agent_home/claude-versions
/home/vscode/.local/share/opencode $agent_home/opencode-data
/home/vscode/.local/state/opencode $agent_home/opencode-state
/home/vscode/.config/opencode $agent_home/opencode-config
/home/vscode/.opencode $agent_home/opencode
/home/vscode/.npm-global $agent_home/npm-global
EOF

# These are named volumes in devcontainer.json. Post-create must transfer them
# from Docker's root ownership to the remote user before a plain local
# `npm install` writes dependency trees.
for dependency_dir in \
    "$workspace_root/node_modules" \
    "$workspace_root/clients/browser/node_modules"; do
    if [[ ! -d "$dependency_dir" || ! -w "$dependency_dir" ]]; then
        echo "ERROR: local npm dependency directory '$dependency_dir' is not writable by $(id -un)." >&2
        exit 1
    fi
done

# Prove the actual `npm install --global` operation succeeds without sudo and
# without registry access by installing a generated local fixture package.
smoke_dir="$(mktemp -d)"
trap 'rm -rf "$smoke_dir"' EXIT
printf '%s\n' '{"name":"signal-fish-npm-permission-smoke","version":"1.0.0","bin":{"signal-fish-npm-permission-smoke":"index.js"}}' >"$smoke_dir/package.json"
printf '%s\n' '#!/usr/bin/env node' 'process.stdout.write("npm prefix writable\n");' >"$smoke_dir/index.js"
chmod 0755 "$smoke_dir/index.js"
npm install --global --ignore-scripts "$smoke_dir"
signal-fish-npm-permission-smoke
npm uninstall --global --ignore-scripts signal-fish-npm-permission-smoke >/dev/null

for command_name in codex claude opencode nanocoder zai-mcp-server; do
    if ! command -v "$command_name" >/dev/null 2>&1; then
        echo "ERROR: expected agent tool '$command_name' is not on PATH." >&2
        exit 1
    fi
done

for command_name in codex claude opencode; do
    expected_path="/home/vscode/.local/bin/$command_name"
    actual_path="$(command -v "$command_name")"
    if [[ "$(readlink -f "$actual_path")" != "$(readlink -f "$expected_path")" ]]; then
        echo "ERROR: '$command_name' resolves to '$actual_path', expected '$expected_path'." >&2
        exit 1
    fi
done

# Native CLIs must run without the nvm-managed Node directory. This exercises
# the stripped PATH that broke the old npm/Node wrappers in editor shells.
if ! env -i PATH="/home/vscode/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    bash -c 'codex --version >/dev/null && claude --version >/dev/null && opencode --version >/dev/null'; then
    echo "ERROR: native agent CLIs cannot run without the nvm Node directory on PATH." >&2
    exit 1
fi

# Nanocoder still uses Node; prove the node shim beside it resolves in a
# non-interactive shell. zai-mcp-server has no stable --version contract, so
# check its launcher separately instead of masking every failure.
if ! env -i PATH="/home/vscode/.npm-global/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    bash -c 'nanocoder --version >/dev/null && node --version >/dev/null'; then
    echo "ERROR: Nanocoder or the node shim cannot run from the npm bin directory." >&2
    exit 1
fi
if ! env -i PATH="/home/vscode/.npm-global/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    bash -c 'command -v zai-mcp-server >/dev/null && node --version >/dev/null'; then
    echo "ERROR: zai-mcp-server is not available from the npm bin directory." >&2
    exit 1
fi

# gh must exist without a token, so a credential-free CI build catches a
# missing binary. The PATH entry must be the live .env.local wrapper, and git
# must take github.com credentials from it.
if [[ "$(readlink -f "$(command -v gh)")" != "$(readlink -f "$workspace_root/.devcontainer/gh-env.sh")" ]]; then
    echo "ERROR: gh on PATH is not the .devcontainer/gh-env.sh wrapper." >&2
    exit 1
fi
if ! gh --version >/dev/null 2>&1; then
    echo "ERROR: the GitHub CLI is not installed behind the gh wrapper." >&2
    exit 1
fi
if ! git config --global --get-all credential.https://github.com.helper |
    grep -qxF '!/home/vscode/.local/bin/gh auth git-credential'; then
    echo "ERROR: git does not use the gh wrapper for github.com credentials." >&2
    exit 1
fi
if [[ -n "${GITHUB_PERSONAL_ACCESS_TOKEN:-${GITHUB_MCP_PAT:-}}" ]]; then
    if ! gh auth status --hostname github.com >/dev/null 2>&1; then
        echo "ERROR: gh is not authenticated even though a GitHub token is present." >&2
        exit 1
    fi
fi

test -x /usr/local/bin/github-mcp-server
test -x /home/vscode/.local/bin/signal-fish-zai-mcp-headers

python3 "$workspace_root/scripts/test_zai_mcp.py"

# Exercise the user-facing health command as well as the underlying checks.
if ! bash "$workspace_root/scripts/agent-cli.sh" verify >/dev/null; then
    echo "ERROR: scripts/agent-cli.sh verify failed." >&2
    exit 1
fi

echo "Agent tooling runtime smoke checks passed."
