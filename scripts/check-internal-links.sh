#!/usr/bin/env bash
# Validate internal Markdown links without network access.
#
# The checker itself is the typed Python module next to this file. This
# entrypoint keeps the existing path for CI and local callers. The tracked-file
# check catches the class of failures where validation passes locally because
# an uncommitted file exists, but CI fails after a clean checkout.
#
# Exit codes:
#   0 = all internal links are valid
#   1 = one or more broken internal links
#   2 = invalid usage or unreadable input

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 8) else 1)' >/dev/null 2>&1; then
        exec "$python" "$REPO_ROOT/scripts/check_internal_links.py" "$@"
    fi
done

echo "ERROR: Python 3.8 or newer is required for the internal link check." >&2
exit 2
