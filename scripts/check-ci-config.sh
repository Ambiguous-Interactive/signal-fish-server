#!/usr/bin/env bash
# CI configuration validator — catches common issues before pushing to CI.
#
# The checker itself is the typed Python module next to this file. This
# entrypoint keeps the existing path for local callers and focused tests.
#
# Exit codes:
#   0 = all checks passed, or warnings only
#   1 = one or more errors
#   2 = Python 3.8 or newer is unavailable

set -euo pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)
cd "$REPO_ROOT"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(sys.version_info < (3, 8))' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_ci_config.py" "$@"
    fi
done

echo "ERROR: Python 3.8 or newer is required for the CI config check." >&2
exit 2
