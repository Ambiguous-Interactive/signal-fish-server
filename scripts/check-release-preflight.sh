#!/usr/bin/env bash
# Fail closed unless required CI passed on the exact default-branch release commit.
#
# The typed standard-library Python module next to this file owns the release
# preflight policy and GitHub API checks. Python 3.10 or newer is required.
# This entrypoint keeps the public command-line path, diagnostics, and exit
# codes:
#   0 = all required CI checks passed
#   1 = preflight blocked or invalid input
#   2 = Python 3.10 or newer is unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_release_preflight.py" "$@"
    fi
done

echo "ERROR: Python 3.10 or newer is required for the release preflight check." >&2
exit 2
