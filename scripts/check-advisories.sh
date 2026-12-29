#!/usr/bin/env bash
# Signal Fish Server - Dependency Advisory Checker
# https://github.com/Ambiguous-Interactive/signal-fish-server
#
# Runs cargo-deny advisory checks to catch RUSTSEC advisories before pushing.
# This script mirrors the CI deny job locally so developers catch issues early.
#
# The checker is scripts/check_advisories.py. This entrypoint keeps the
# existing path, arguments, output, and exit codes.
# Python 3.11 or newer is required.
#
# Usage:
#   ./scripts/check-advisories.sh           # Run advisory checks
#   ./scripts/check-advisories.sh --full    # Run all cargo-deny checks
#
# Exit codes:
#   0 = No advisories found
#   1 = Active advisories detected or tool error
#   2 = cargo-deny not installed (with install instructions) or usage error

set -euo pipefail

CHECKER_NAME=${BASH_SOURCE[0]}
SOURCE_PATH=$CHECKER_NAME
while [ -L "$SOURCE_PATH" ]; do
    SOURCE_DIR=$(CDPATH='' cd -- "$(dirname -- "$SOURCE_PATH")" && pwd -P)
    SOURCE_PATH=$(readlink "$SOURCE_PATH")
    case "$SOURCE_PATH" in
        /*) ;;
        *) SOURCE_PATH="$SOURCE_DIR/$SOURCE_PATH" ;;
    esac
done
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$SOURCE_PATH")" && pwd -P)

usage() {
    printf 'Usage: %s [--full]\n\n' "$CHECKER_NAME"
    printf 'Options:\n'
    printf '  --full    Run all cargo-deny checks (advisories, licenses, bans, sources)\n'
    printf '  --help    Show this help message\n'
}

export SIGNAL_FISH_ADVISORIES_PROGRAM="$CHECKER_NAME"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_advisories.py" "$@"
    fi
done

# Keep help and usage handling available when no Python interpreter is installed.
for argument in "$@"; do
    case "$argument" in
        --full) ;;
        --help | -h)
            usage
            exit 0
            ;;
        *)
            printf 'Unknown option: %s\n' "$argument"
            printf 'Use --help for usage information\n'
            exit 2
            ;;
    esac
done

echo "ERROR: Python 3.11 or newer is required for the advisory check." >&2
exit 2
