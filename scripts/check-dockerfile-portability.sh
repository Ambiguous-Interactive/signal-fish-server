#!/usr/bin/env bash
# check-dockerfile-portability.sh - Validate shell portability in Dockerfile RUN commands
#
# Dockerfiles default to /bin/sh (typically dash) for RUN commands. This script
# detects bash-specific constructs that will fail or behave unexpectedly under
# /bin/sh unless a SHELL directive overrides the default.
#
# The checker itself is the typed Python module next to this file. This
# entrypoint keeps the existing path for local callers, CI, and focused tests.
#
# Checks performed:
#   1. Brace expansion ({a,b}) in RUN commands
#   2. Bash-style test brackets [[ ]]
#   3. Arrays (var=(a b c))
#   4. 'source' instead of '.' for sourcing files
#   5. Process substitution <() or >()
#   6. find commands missing -type f when targeting files by extension
#   7. Active SHELL scope for each RUN command
#   8. Shell source in bare RUN heredoc bodies
#   9. Quoted literal text and comments, except substitutions in double quotes
#
# Usage:
#   ./scripts/check-dockerfile-portability.sh                    # Check all Dockerfiles
#   ./scripts/check-dockerfile-portability.sh --quiet            # Suppress success messages
#   ./scripts/check-dockerfile-portability.sh --files FILE...    # Check specific files only
#
# Exit codes:
#   0 = All Dockerfiles pass portability checks, or warnings only
#   1 = One or more portability issues found
#   2 = Invalid usage or Python 3.8 or newer is unavailable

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
REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || echo ".")
cd "$REPO_ROOT"

export SIGNAL_FISH_CHECKER_NAME="$CHECKER_NAME"

usage() {
    cat <<EOF
Usage: $CHECKER_NAME [--quiet] [--files FILE...]

Options:
  --quiet         Suppress success messages
  --files FILE... Check only the specified files (must be last option)
  --help          Show this help

Checks Dockerfiles in the repository for shell portability
issues in RUN commands.
EOF
}

for argument in "$@"; do
    case "$argument" in
        --files) break ;;
        --help|-h)
            usage
            exit 0
            ;;
        --quiet|-q) ;;
        *) break ;;
    esac
done

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(sys.version_info < (3, 8))' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_dockerfile_portability.py" "$@"
    fi
done

echo "ERROR: Python 3.8 or newer is required for the Dockerfile portability check." >&2
exit 2
