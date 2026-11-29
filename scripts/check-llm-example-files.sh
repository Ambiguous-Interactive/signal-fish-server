#!/usr/bin/env bash
# LLM Skill Example Extraction Checker
#
# Enforces the repository policy that skills must not embed in-file example
# sections. Detailed examples belong in a skill's `references/` directory and
# must be linked from its `SKILL.md` entrypoint.
#
# Usage:
#   ./scripts/check-llm-example-files.sh
#   ./scripts/check-llm-example-files.sh --files .llm/skills/foo/SKILL.md
#
# Exit codes:
#   0 = Pass (no inline example sections found)
#   1 = Violations found
#   2 = Invalid usage
#
# The scanner is scripts/check_llm_example_files.py. This entrypoint keeps the
# existing caller contract and delegates to Python 3.

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(sys.version_info < (3, 8))' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_llm_example_files.py" "$@"
    fi
done

echo "ERROR: Python 3 is required to check LLM example files." >&2
exit 2
