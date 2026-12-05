#!/usr/bin/env bash
# Workflow Hygiene Checker
#
# Validates GitHub Actions workflow files for common issues and misconfigurations.
# Catches problems before they cause CI failures.
#
# The typed Python module scripts/check_workflow_hygiene.py owns the checks.
# This entrypoint keeps the public command-line path and exit codes:
#   0 = All checks passed or warnings only
#   1 = Critical errors found
#   2 = Invalid usage or missing prerequisites

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
    echo "ERROR: python3 is required to run the workflow hygiene checker" >&2
    exit 2
fi

exec python3 "$SCRIPT_DIR/check_workflow_hygiene.py" "$@"
