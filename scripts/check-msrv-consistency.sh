#!/usr/bin/env bash
# Signal Fish Server - MSRV Consistency Checker
# https://github.com/Ambiguous-Interactive/signal-fish-server
#
# Validates that server configuration files use the Rust version defined in
# Cargo.toml. The Godot/WASM fixture has a separate floor imposed by its exact
# released adapter dependency.
#
# The checker itself is the typed Python module next to this file. This
# entrypoint keeps the existing path for CI and local callers.
#
# This script is run:
# - By CI (`.github/workflows/ci.yml` msrv job)
# - Locally before committing MSRV changes
# - As part of pre-commit hooks (optional)
#
# Exit codes:
#   0 = All checks passed
#   1 = MSRV inconsistency detected
#   2 = Invalid usage or missing files

set -euo pipefail

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || echo ".")
cd "$REPO_ROOT"

for python in python3 python; do
    if command -v "$python" >/dev/null 2>&1 &&
        "$python" -c 'import tomllib' >/dev/null 2>&1; then
        exec "$python" "$REPO_ROOT/scripts/check_msrv_consistency.py"
    fi
done

echo "ERROR: Python 3.11 or newer is required for the MSRV consistency check." >&2
exit 2
