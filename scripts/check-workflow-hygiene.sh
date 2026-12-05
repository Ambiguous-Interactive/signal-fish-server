#!/usr/bin/env bash
# Workflow Hygiene Checker
#
# Validates GitHub Actions workflow files for common issues and misconfigurations.
# Catches problems before they cause CI failures.
#
# The typed Python module scripts/check_workflow_hygiene.py owns the checks.
# Python 3.10 or newer is required.
# This entrypoint keeps the public command-line path and exit codes:
#   0 = All checks passed or warnings only
#   1 = Critical errors found
#   2 = Invalid usage or missing prerequisites

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 10) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_workflow_hygiene.py" "$@"
    fi
done

echo "ERROR: Python 3.10 or newer is required for the workflow hygiene check." >&2
exit 2
