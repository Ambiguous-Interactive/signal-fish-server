#!/usr/bin/env bash
# Signal Fish Server - npm audit gate
# https://github.com/Ambiguous-Interactive/signal-fish-server
#
# Fails on any npm audit advisory that is not explicitly accepted for the
# audited npm graph. The typed standard-library Python module next to this
# file owns the allowlists, retry policy, report-shape validation, and output.
# Python 3.10 or newer is required.
#
# Usage:
#   bash scripts/npm-audit-gate.sh browser
#   bash scripts/npm-audit-gate.sh encoding
#
# Exit codes:
#   0 = every reported advisory is accepted and every entry still applies
#   1 = unaccepted advisory, stale allowlist entry, or audit failure
#   2 = npm unavailable, invalid usage, or Python 3.10+ unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/npm_audit_gate.py" "$@"
    fi
done

echo "ERROR: Python 3.10 or newer is required for the npm audit gate." >&2
exit 2
