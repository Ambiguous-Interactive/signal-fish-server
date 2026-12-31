#!/usr/bin/env bash
# Fail closed unless a crates.io version is absent or matches the exact source.
#
# The typed standard-library Python module scripts/check_crates_io_release.py
# owns input validation, the crates.io API probe, download checksum checks,
# Cargo VCS metadata validation, and output-file updates. Python 3.11 or newer
# is required. This entrypoint keeps the public command-line path, diagnostics,
# and exit codes:
#   0 = the version is absent or the existing crate matches the source
#   1 = the probe failed, the response was malformed, or metadata disagreed
#   2 = invalid input or Python 3.11 or newer is unavailable

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null && pwd -P)"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
        exec "$python" "$SCRIPT_DIR/check_crates_io_release.py" "$@"
    fi
done

echo "ERROR: Python 3.11 or newer is required for the crates.io release check." >&2
exit 2
