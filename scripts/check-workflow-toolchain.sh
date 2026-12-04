#!/usr/bin/env bash
# Workflow Toolchain Input Validator
#
# Scans GitHub Actions workflow files for active dtolnay/rust-toolchain usages
# and validates that each one has an explicit `toolchain:` input in its step.
#
# The parser and diagnostics live in scripts/check_workflow_toolchain.py.
#
# Usage:
#   ./scripts/check-workflow-toolchain.sh
#
# Exit codes:
#   0 - All dtolnay/rust-toolchain usages specify a toolchain input
#   1 - One or more usages are missing the toolchain input, or a workflow
#       file could not be read

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
exec python3 "$SCRIPT_DIR/check_workflow_toolchain.py" "$@"
