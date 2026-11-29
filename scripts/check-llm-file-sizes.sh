#!/usr/bin/env bash
# LLM File Size Enforcer
#
# Validates that all files in the .llm/ directory are within the maximum
# allowed line count. Large files must be split into focused sub-files.
#
# The 300-line limit ensures each skill file stays focused, scannable, and
# easy for LLM agents to load without exceeding context windows.
#
# Usage:
#   ./scripts/check-llm-file-sizes.sh
#   ./scripts/check-llm-file-sizes.sh --files .llm/skills/foo.md .llm/context.md
#
# Exit codes:
#   0 = All files within the 300-line limit
#   1 = One or more files exceed the limit
#   2 = Invalid usage
#
# The scanner is scripts/check_llm_file_sizes.py. This entrypoint keeps the
# existing caller contract and delegates to Python 3.

set -euo pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(sys.version_info < (3, 8))' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_llm_file_sizes.py" "$@"
    fi
done

echo "ERROR: Python 3.8 or newer is required to check LLM file sizes." >&2
exit 2
