#!/usr/bin/env bash
# check-markdown-link-text.sh
#
# Enforces human-readable link text for internal markdown links.
#
# Policy:
#   Avoid filename-as-label links such as:
#     [testing-core-patterns](./testing-core-patterns.md)
#   Prefer descriptive labels such as:
#     [Core Testing Patterns](./testing-core-patterns.md)
#
# Usage:
#   ./scripts/check-markdown-link-text.sh
#   ./scripts/check-markdown-link-text.sh --files path/a.md path/b.md
#   ./scripts/check-markdown-link-text.sh --fix
#   ./scripts/check-markdown-link-text.sh --fix --files path/a.md
#
# The scanner is scripts/check_markdown_link_text.py. This entrypoint keeps the
# existing caller contract and delegates to Python 3.

set -euo pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(sys.version_info < (3, 8))' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_markdown_link_text.py" "$@"
    fi
done

echo "[ERROR] Python 3.8 or newer is required to run the markdown link text check." >&2
exit 2
