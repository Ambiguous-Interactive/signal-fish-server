#!/usr/bin/env bash
# Claude Code VS Code panel wrapper.
#
# The extension invokes its configured wrapper with the bundled CLI path as the
# first argument when that path is present. Drop that path and run the durable
# native CLI instead, so the panel and terminal share one installation.
set -euo pipefail

native_claude="${SIGNAL_FISH_CLAUDE_BIN:-/home/vscode/.local/bin/claude}"

if (($# > 0)); then
    case "$1" in
    */resources/native-binary/claude | */resources/native-binary/claude.exe)
        shift
        ;;
    esac
fi

exec "$native_claude" "$@"
