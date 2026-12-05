#!/usr/bin/env bash
# validate-lychee-config.sh - Validate .lychee.toml configuration
#
# The typed Python module scripts/validate_lychee_config.py owns the checks.
# Python 3.11 or newer is required for the standard-library TOML reader.
# The shell entrypoint keeps the public command-line path, output, and exit
# codes:
#   0 - Configuration is valid (warnings may be present)
#   1 - Configuration errors found
#   2 - Python 3.11 or newer is unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." >/dev/null && pwd -P)"
cd "$REPO_ROOT"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import tomllib' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/validate_lychee_config.py" "$@"
    fi
done

echo "ERROR: Python 3.11 or newer is required for the Lychee configuration check." >&2
exit 2
