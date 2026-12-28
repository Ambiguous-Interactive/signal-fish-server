#!/usr/bin/env bash
# check-dependabot-config.sh
#
# Validates .github/dependabot.yml for comment-config consistency.
#
# The typed Python module scripts/check_dependabot_config.py owns the checks:
#   1. No relative PR-limit terminology (Higher/Moderate/Lower) in comments.
#   2. Every update entry has open-pull-requests-limit explicitly defined.
#   3. If a comment contains an inline numeric PR limit, it matches the
#      configured open-pull-requests-limit for that entry.
#
# This entrypoint keeps the public command-line path and exit codes.
# Python 3.11 or newer is required.
#
# Usage:
#   ./scripts/check-dependabot-config.sh
#
# Exit codes:
#   0 = All checks passed
#   1 = One or more validation errors found
#   2 = Config file not found or Python 3.11 or newer is unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_dependabot_config.py" "$@"
    fi
done

echo "ERROR: Python 3.11 or newer is required for the Dependabot config check." >&2
exit 2
