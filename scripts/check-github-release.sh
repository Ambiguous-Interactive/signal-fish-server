#!/usr/bin/env bash
# Classify an absent GitHub Release or fail closed unless its public identity
# and provenance match the already-verified tag, source, and container.
#
# The typed standard-library Python module scripts/check_github_release.py
# owns input validation, the GitHub API probe, metadata checks, release notes
# hashing, and output-file updates. Python 3.11 or newer is required.
# This entrypoint keeps the public command-line path, diagnostics, and exit
# codes:
#   0 = release is absent when allowed, or an existing release matches
#   1 = release metadata disagrees, the response is malformed, the probe failed,
#       or a required existing release is absent
#   2 = invalid input or Python 3.11 or newer is unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_github_release.py" "$@"
    fi
done

echo "ERROR: Python 3.11 or newer is required for the GitHub Release check." >&2
exit 2
