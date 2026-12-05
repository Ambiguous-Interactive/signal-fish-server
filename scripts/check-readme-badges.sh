#!/usr/bin/env bash
# check-readme-badges.sh - Enforce consistent Shields.io badge styling in README files
#
# Ensures every rendered img.shields.io badge URL in the target markdown file
# includes `style=for-the-badge` so badges render consistently. URLs inside
# fenced code blocks, inline code spans, and HTML comments are examples, not
# rendered badges, so they do not count.
#
# By default this script does not require any minimum number of Shields badges.
# Use --require-at-least-one to enforce that policy explicitly.
#
# Usage:
#   ./scripts/check-readme-badges.sh            # Check README.md
#   ./scripts/check-readme-badges.sh README.md  # Check a specific markdown file
#   ./scripts/check-readme-badges.sh --require-at-least-one README.md
#
# The scanner is scripts/check_readme_badges.py. This entrypoint keeps the
# existing path for CI, hooks, and local callers.
#
# Exit codes:
#   0 - All Shields badge URLs include style=for-the-badge
#   1 - One or more policy violations (missing style or required badges absent)
#   2 - Usage error (missing file)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"

# Keep standalone help available when no Python interpreter is installed.
# `-- --help` is a filename, so only a single help argument qualifies.
if [ "$#" -eq 1 ]; then
    case "$1" in
        -h | --help)
            cat <<'EOF'
Usage:
  ./scripts/check-readme-badges.sh [--require-at-least-one] [README.md]

Options:
  --require-at-least-one  Fail if no Shields badge URLs are found.
  -h, --help              Show this help text.
EOF
            exit 0
            ;;
    esac
fi

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 8) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_readme_badges.py" "$@"
    fi
done

echo "ERROR: Python 3.8 or newer is required for the README badge check." >&2
exit 2
