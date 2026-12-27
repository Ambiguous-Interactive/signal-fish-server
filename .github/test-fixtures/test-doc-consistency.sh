#!/usr/bin/env bash
# Test Script for Documentation Consistency Changelog Gate
#
# Exercises the is_internal_path() classification and changelog gate logic
# in scripts/check-doc-consistency.sh using --changed-files to pass
# explicit file lists (no git staging required).
#
# NOTE: The checker also runs version sync (gate 1), changelog format
# (gate 2), and protocol anti-drift (gate 3) against real repo files,
# so this script must be run from the repository root.
#
# Usage:
#   ./.github/test-fixtures/test-doc-consistency.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || echo "$SCRIPT_DIR/../..")
CHECKER="$REPO_ROOT/scripts/check-doc-consistency.sh"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

if [ ! -x "$CHECKER" ]; then
    echo -e "${RED}[FAIL]${NC} $CHECKER not found or not executable"
    exit 1
fi

TESTS_PASSED=0
TESTS_FAILED=0

# ---------------------------------------------------------------------------
# Assertion helpers
# ---------------------------------------------------------------------------

# Assert that the checker exits 0 for a given --changed-files list.
# Usage: assert_gate_passes <test_name> <file1> [file2 ...]
assert_gate_passes() {
    local test_name="$1"
    shift
    local output
    if output=$("$CHECKER" --changed-files "$@" 2>&1); then
        echo -e "${GREEN}[PASS]${NC} $test_name"
        TESTS_PASSED=$((TESTS_PASSED + 1))
    else
        echo -e "${RED}[FAIL]${NC} $test_name: expected pass but checker exited non-zero"
        echo "  Output (last 5 lines):"
        echo "$output" | tail -5 | sed 's/^/    /'
        TESTS_FAILED=$((TESTS_FAILED + 1))
    fi
}

# Assert that the checker exits non-zero and output matches a pattern.
# Usage: assert_gate_fails <test_name> <expected_pattern> <file1> [file2 ...]
assert_gate_fails() {
    local test_name="$1"
    local expected_pattern="$2"
    shift 2
    local output
    if output=$("$CHECKER" --changed-files "$@" 2>&1); then
        echo -e "${RED}[FAIL]${NC} $test_name: expected failure but checker exited 0"
        TESTS_FAILED=$((TESTS_FAILED + 1))
    else
        if grep -qiE "$expected_pattern" <<< "$output"; then
            echo -e "${GREEN}[PASS]${NC} $test_name"
            TESTS_PASSED=$((TESTS_PASSED + 1))
        else
            echo -e "${RED}[FAIL]${NC} $test_name: failed but missing expected pattern '$expected_pattern'"
            echo "  Output (last 5 lines):"
            echo "$output" | tail -5 | sed 's/^/    /'
            TESTS_FAILED=$((TESTS_FAILED + 1))
        fi
    fi
}

# Assert that the checker exits 0 with --skip-changelog-gate.
# Usage: assert_skip_passes <test_name> <file1> [file2 ...]
assert_skip_passes() {
    local test_name="$1"
    shift
    local output
    if output=$("$CHECKER" --skip-changelog-gate --changed-files "$@" 2>&1); then
        if grep -qiE "changelog gate skipped" <<< "$output"; then
            echo -e "${GREEN}[PASS]${NC} $test_name"
            TESTS_PASSED=$((TESTS_PASSED + 1))
        else
            echo -e "${RED}[FAIL]${NC} $test_name: passed but missing 'changelog gate skipped' message"
            TESTS_FAILED=$((TESTS_FAILED + 1))
        fi
    else
        echo -e "${RED}[FAIL]${NC} $test_name: expected pass with --skip-changelog-gate but checker exited non-zero"
        echo "  Output (last 5 lines):"
        echo "$output" | tail -5 | sed 's/^/    /'
        TESTS_FAILED=$((TESTS_FAILED + 1))
    fi
}

# Run tests from the repo root so gates 1-3 can find real files.
cd "$REPO_ROOT"

echo ""
echo "=========================================="
echo "  Doc Consistency Changelog Gate Tests"
echo "=========================================="

# ===================================================================
# Section 1: Internal path classification (each should PASS alone)
# ===================================================================
echo ""
echo -e "${YELLOW}--- Internal path classification ---${NC}"

# Data-driven table: each entry is an internal path that should pass
# without a CHANGELOG.md entry.
INTERNAL_PATHS=(
    # Dot-directories
    ".github/workflows/ci.yml"
    ".githooks/pre-commit"
    ".devcontainer/Dockerfile"
    ".config/cargo-deny.toml"
    ".vscode/settings.json"
    ".claude/settings.json"
    # Source-adjacent directories
    "scripts/check-foo.sh"
    "tests/unit_test.rs"
    "tools/repo-checks/Cargo.toml"
    "tools/repo-checks/Cargo.lock"
    "tools/repo-checks/tests/ownership.rs"
    "benches/encoding/Cargo.toml"
    "benches/encoding/support/flat.rs"
    "benches/encoding/results/baseline/summary.csv"
    "clients/browser/tests/nested/control.js"
    "clients/browser/src/client.test.ts"
    "clients/browser/src/nested/client.test.ts"
    "clients/browser/scripts/test.mjs"
    "clients/native/tests/interop_e2e.rs"
    "clients/fortress/tests/multiprocess.rs"
    "clients/fortress-wasm/tests/deep/fixtures/control.json"
    # Standalone fixture lockfiles
    "clients/native/Cargo.lock"
    "clients/fortress/Cargo.lock"
    "clients/fortress-wasm/Cargo.lock"
    "fuzz/Cargo.lock"
    "third_party/rtc-sctp/Cargo.lock"
    "third_party/rtc/Cargo.lock"
    "third_party/webrtc/Cargo.lock"
    # Standalone compatibility fixture source roots (publish = false)
    "clients/fortress/src/main.rs"
    "clients/fortress/src/nested/peer.rs"
    "clients/fortress-wasm/src/lib.rs"
    "clients/fortress-wasm/src/nested/peer.rs"
    "clients/fortress-wasm/harness.mjs"
    "clients/fortress-wasm/project/main.gd"
    "clients/fortress-wasm/README.md"
    "test-fixtures/data.json"
    ".llm/skills/foo.md"
    "target/debug/binary"
    "progress/notes.md"
    # Test-only production-tree Rust sources
    "src/server_tests.rs"
    "src/main_test.rs"
    "src/server/tests.rs"
    "clients/native/src/engine_close_tests.rs"
    "clients/native/src/engine_task_tests.rs"
    "clients/native/src/engine_test.rs"
    "clients/native/src/nested/receive_tests.rs"
    "clients/native/src/engine/tests.rs"
    "clients/native/src/nested/engine/tests.rs"
    # Dedicated vendored test modules
    "third_party/rtc-sctp/src/association/association_test.rs"
    "third_party/rtc-sctp/src/association/message_selection_test.rs"
    "third_party/rtc-sctp/src/association/retransmission_review_test.rs"
    "third_party/rtc-sctp/src/association/stream_reset_test.rs"
    "third_party/rtc-sctp/src/association/timer_deadline_test.rs"
    "third_party/rtc-sctp/src/chunk/chunk_test.rs"
    "third_party/rtc-sctp/src/endpoint/endpoint_test.rs"
    "third_party/rtc-sctp/src/param/param_test.rs"
    "third_party/rtc-sctp/src/queue/queue_test.rs"
    "third_party/rtc/src/peer_connection/sdp/sdp_test.rs"
    "third_party/rtc/src/rtp_transceiver/fmtp/generic/generic_test.rs"
    "third_party/rtc/src/rtp_transceiver/fmtp/h264/h264_test.rs"
    "third_party/rtc/src/rtp_transceiver/rtp_receiver/rtp_receiver_test.rs"
    "third_party/rtc/src/rtp_transceiver/rtp_sender/rtp_sender_test.rs"
    "third_party/rtc/src/rtp_transceiver/rtp_transceiver_test.rs"
    "third_party/rtc/src/statistics/statistics_test.rs"
    "third_party/webrtc/src/peer_connection/cancellation_tests.rs"
    "third_party/webrtc/src/peer_connection/virtual_clock_tests/handshake_failure_tests.rs"
    # Formal verification tree
    "formal/model.tla"
    # Standalone internal files
    "Cargo.lock"
    "package.json"
    "package-lock.json"
    "PLAN.md"
    "AGENTS.md"
    "CLAUDE.md"
    "pre-push.txt"
    "pre-commit.txt"
    "logs_2025.zip"
    # Linter/tool config (glob patterns)
    "docs/adr/msrv-consistency-enforcement.md"
    ".rumdl.toml"
    ".rumdl-version"
    ".lychee.toml"
    ".lycheecache"
    ".typos.toml"
    ".yamllint.yml"
    # VCS/Docker ignore files
    ".gitignore"
    ".dockerignore"
    # CI/infrastructure docs
    "docs/ci-cd-testing.md"
    "docs/test-suite-analysis-ci-config.md"
    "docs/git-hooks-guide.md"
    "docs/hooks-quick-reference.md"
    "docs/pre-commit-hooks-summary.md"
    "docs/development.md"
    "docs/releasing.md"
    "docs/development/arm-capacity-audit.md"
    # Tool configuration files
    "clippy.toml"
    "deny.toml"
    "tarpaulin.toml"
    "rust-toolchain.toml"
    "mkdocs.yml"
    "requirements-docs.txt"
    "pyproject.toml"
    "uv.lock"
)

for path in "${INTERNAL_PATHS[@]}"; do
    assert_gate_passes "Internal: $path" "$path"
done

# ===================================================================
# Section 2: Non-internal path classification (each should FAIL alone)
# ===================================================================
echo ""
echo -e "${YELLOW}--- Non-internal path classification ---${NC}"

# Data-driven table: each entry is a non-internal path that should
# trigger a changelog gate failure when CHANGELOG.md is absent.
NON_INTERNAL_PATHS=(
    "tools/repo-checks-extra/runtime.rs"
    "tools/production/runtime.rs"
    "clients/fortress-wasm/project/other.gd"
    "clients/fortress-wasm/harness.mjs.bak"
    "clients/fortress-wasm/project/main.gd.bak"
    # Vendored production and near-matching paths still need release notes
    "third_party/rtc-sctp/src/queue/reassembly_queue.rs"
    "third_party/rtc-sctp/src/queue/queue_test.rs.bak"
    "third_party/rtc-sctp/src/tests/runtime.rs"
    "third_party/rtc-sctp/src_like/queue_test.rs"
    "third_party/rtc-sctp/Cargo.toml"
    "third_party/rtc/src/queue/reassembly_queue.rs"
    "third_party/rtc/src/queue/queue_test.rs.bak"
    "third_party/rtc/src/tests/runtime.rs"
    "third_party/rtc/src_like/queue_test.rs"
    "third_party/rtc/Cargo.toml"
    "third_party/webrtc/src/queue/reassembly_queue.rs"
    "third_party/webrtc/src/queue/queue_test.rs.bak"
    "third_party/webrtc/src/tests/runtime.rs"
    "third_party/webrtc/src_like/queue_test.rs"
    "third_party/webrtc/Cargo.toml"
    "third_party/rtc-other/src/queue_test.rs"
    "third_party/rtc-other/Cargo.lock"
    "third_party/webrtc/Cargo.lock.bak"
    # Production source code
    "src/main.rs"
    "clients/native/src/client.rs"
    "clients/native/src/engine.rs"
    "clients/native/src/engine_tests.rs.bak"
    "clients/native/src/nested/tests/runtime.rs.bak"
    "clients/native/src/tests/runtime.rs"
    "clients/native/src/nested/tests/runtime.rs"
    "clients/native/tests_like/runtime.rs"
    "clients/native/Tests/control.rs"
    "clients/native/Cargo.toml"
    "clients/browser/src/client.js"
    "clients/browser/src/client.ts"
    "clients/browser/src/client.test.ts.bak"
    "clients/browser/Src/client.test.ts"
    "clients/browser/src_like/client.test.ts"
    "clients/browser/scripts/build.mjs"
    "clients/browser/scripts/test.mjs.bak"
    "clients/other/src/main.rs"
    "clients/fortress/Cargo.toml"
    "clients/fortress-wasm/Cargo.toml"
    "clients/fortress-other/src/main.rs"
    "clients/fortress-wasm-extra/src/lib.rs"
    "clients/fortress/src_like/main.rs"
    "clients/fortress-wasm/src_like/lib.rs"
    "clients/fortress/Src/main.rs"
    "clients/fortress-wasm/Src/lib.rs"
    "src/server.rs"
    "build.rs"
    "benches/benchmark.rs"
    "benches/encoding-extra/runtime.rs"
    "benches/Encoding/support/model.rs"
    # Project manifests
    "Cargo.toml"
    "clients/browser/package.json"
    "clients/browser/package-lock.json"
    "package.json.bak"
    # User-facing docs
    "README.md"
    "docs/guide.md"
    "docs/releasing-guide.md"
    "docs/library-usage.md"
    "docs/testing-guide.md"
    # Deployment artifacts
    "Dockerfile"
    "docker-compose.yml"
    "config.example.json"
    # Legal
    "LICENSE"
)

for path in "${NON_INTERNAL_PATHS[@]}"; do
    assert_gate_fails "Non-internal: $path" "non-internal changes without CHANGELOG" "$path"
done

# ===================================================================
# Section 3: Changelog gate behavior
# ===================================================================
echo ""
echo -e "${YELLOW}--- Changelog gate behavior ---${NC}"

# Table-driven gate tests.
# Format: "expected_result|test_name|file1 file2 ..."
#   expected_result: pass | fail
GATE_TESTS=(
    "pass|Encoding study alone|benches/encoding/Cargo.toml benches/encoding/support/model.rs"
    "fail|Encoding study plus server runtime without CHANGELOG|benches/encoding/support/model.rs src/server.rs"
    "pass|Browser source tests and runner alone|clients/browser/src/client.test.ts clients/browser/src/nested/client.test.ts clients/browser/scripts/test.mjs"
    "fail|Browser tests plus source without CHANGELOG|clients/browser/src/client.test.ts clients/browser/src/client.ts"
    "fail|Browser tests plus build script without CHANGELOG|clients/browser/src/client.test.ts clients/browser/scripts/build.mjs"
    "pass|Compatibility fixture sources alone|clients/fortress/src/main.rs clients/fortress-wasm/src/lib.rs"
    "fail|Fixture plus server runtime without CHANGELOG|clients/fortress/src/main.rs src/server.rs"
    "fail|Fixture plus native runtime without CHANGELOG|clients/fortress-wasm/src/lib.rs clients/native/src/client.rs"
    "fail|Fixture plus browser runtime without CHANGELOG|clients/fortress/src/main.rs clients/browser/src/client.js"
    "fail|Fixture plus manifest without CHANGELOG|clients/fortress/src/main.rs clients/fortress/Cargo.toml"
    "fail|Client tests plus runtime without CHANGELOG|clients/native/tests/interop_e2e.rs clients/native/src/client.rs"
    "pass|Client tests plus runtime with CHANGELOG|clients/native/tests/interop_e2e.rs clients/native/src/client.rs CHANGELOG.md"
    "pass|Only internal files changed|scripts/check-foo.sh .github/workflows/ci.yml tests/unit_test.rs"
    "fail|Non-internal file without CHANGELOG|src/main.rs"
    "pass|Non-internal file with CHANGELOG|src/main.rs CHANGELOG.md"
    "fail|Mix of internal + non-internal without CHANGELOG|scripts/check-foo.sh src/main.rs .github/workflows/ci.yml"
    "pass|Mix of internal + non-internal with CHANGELOG|scripts/check-foo.sh src/main.rs .github/workflows/ci.yml CHANGELOG.md"
    "fail|Multiple non-internal without CHANGELOG|src/main.rs Cargo.toml README.md"
    "pass|Multiple non-internal with CHANGELOG|src/main.rs Cargo.toml README.md CHANGELOG.md"
)

for entry in "${GATE_TESTS[@]}"; do
    IFS='|' read -r expected test_name files <<< "$entry"
    # shellcheck disable=SC2086
    # Word splitting on $files is intentional -- each space-separated
    # token becomes a separate argument to --changed-files.
    if [ "$expected" = "pass" ]; then
        assert_gate_passes "$test_name" $files
    else
        assert_gate_fails "$test_name" "non-internal changes without CHANGELOG" $files
    fi
done

# ===================================================================
# Section 4: --skip-changelog-gate flag
# ===================================================================
echo ""
echo -e "${YELLOW}--- --skip-changelog-gate flag ---${NC}"

assert_skip_passes "Skip gate: Cargo.toml + Cargo.lock (dependency bump scenario)" "Cargo.toml" "Cargo.lock"
assert_skip_passes "Skip gate: non-internal without CHANGELOG" "src/main.rs"
assert_skip_passes "Skip gate: multiple non-internal without CHANGELOG" "src/main.rs" "Cargo.toml" "README.md"
assert_skip_passes "Skip gate: mix of internal + non-internal without CHANGELOG" "scripts/foo.sh" "src/main.rs"

# ===================================================================
# Section 5: Edge cases
# ===================================================================
echo ""
echo -e "${YELLOW}--- Edge cases ---${NC}"

# Deeply nested internal paths.
assert_gate_passes "Deep nested .github" ".github/workflows/deep/nested.yml"
assert_gate_passes "Deep nested scripts" "scripts/sub/dir/deep.sh"
assert_gate_passes "Deep nested .llm" ".llm/skills/sub/deep/file.md"
assert_gate_passes "Deep nested tests" "tests/integration/sub/test.rs"
assert_gate_passes "Deep nested target" "target/release/build/dep/out"
assert_gate_passes "Deep nested .devcontainer" ".devcontainer/features/some-feature/install.sh"

# Verify CHANGELOG.md alone does not cause a failure.
assert_gate_passes "CHANGELOG.md alone" "CHANGELOG.md"

# Verify internal + CHANGELOG.md together passes.
assert_gate_passes "Internal + CHANGELOG.md" "scripts/foo.sh" "CHANGELOG.md"

# ===================================================================
# Summary
# ===================================================================
echo ""
echo "=========================================="
if [ "$TESTS_FAILED" -gt 0 ]; then
    echo -e "${RED}FAILED: $TESTS_FAILED test(s) failed, $TESTS_PASSED passed${NC}"
    exit 1
else
    echo -e "${GREEN}ALL PASSED: $TESTS_PASSED test(s) passed${NC}"
    exit 0
fi
