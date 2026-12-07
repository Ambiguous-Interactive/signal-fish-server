#!/usr/bin/env bash
# Replay the checked-in delivery-contract trace fixtures through TLC.
#
# Each positive fixture must replay to its end. Each negative fixture must
# deadlock at its exact event index, which names the action the model refuses.
# The nightly wrapper (run-delivery-trace-validation.sh) runs this script after
# it replays the captured production traces, and the formal-verification
# workflow runs it on pull requests.
#
# Usage: bash scripts/run-delivery-trace-fixtures.sh [output-dir]

set -euo pipefail

if [ "$#" -gt 1 ]; then
    echo "Usage: bash scripts/run-delivery-trace-fixtures.sh [output-dir]" >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TRACE_DIR="$SCRIPT_DIR/../formal/traces"
KEEP_OUTPUT=false
if [ "$#" -eq 1 ]; then
    OUTPUT_DIR="$1"
    mkdir -p "$OUTPUT_DIR"
    if [ -n "$(find "$OUTPUT_DIR" -mindepth 1 -maxdepth 1 -print -quit)" ]; then
        echo "ERROR: output directory must be empty: $OUTPUT_DIR" >&2
        exit 2
    fi
    OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
    KEEP_OUTPUT=true
else
    OUTPUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/signal-fish-delivery-fixtures.XXXXXX")"
fi

cleanup() {
    if [ "$KEEP_OUTPUT" = false ]; then
        rm -rf "$OUTPUT_DIR"
    fi
}
trap cleanup EXIT

deadlock_reached_at_index() {
    local log_path="$1"
    local expected_index="$2"
    awk -v expected="$expected_index" '
        /^Error: Deadlock reached\.$/ { saw_deadlock = 1 }
        saw_deadlock && /^\/\\ i = [0-9]+$/ { final_index = $4 }
        END { exit !(saw_deadlock && final_index == expected) }
    ' "$log_path"
}

replay_positive() {
    local name="$1"
    local description="$2"
    python3 "$SCRIPT_DIR/generate-delivery-contract-trace.py" \
        --input "$TRACE_DIR/$name.jsonl" \
        --output-dir "$OUTPUT_DIR/$name" >/dev/null
    if ! bash "$SCRIPT_DIR/run-tla-model-check.sh" --tla-dir "$OUTPUT_DIR/$name" \
        >"$OUTPUT_DIR/$name.log" 2>&1; then
        echo "ERROR: $description trace did not replay" >&2
        cat "$OUTPUT_DIR/$name.log" >&2
        exit 1
    fi
    echo "OK   $description trace replayed"
}

replay_negative() {
    local name="$1"
    local index="$2"
    local description="$3"
    local status
    python3 "$SCRIPT_DIR/generate-delivery-contract-trace.py" \
        --input "$TRACE_DIR/$name.jsonl" \
        --output-dir "$OUTPUT_DIR/$name" >/dev/null
    set +e
    bash "$SCRIPT_DIR/run-tla-model-check.sh" --tla-dir "$OUTPUT_DIR/$name" \
        >"$OUTPUT_DIR/$name.log" 2>&1
    status=$?
    set -e
    if [ "$status" -eq 0 ] || ! deadlock_reached_at_index "$OUTPUT_DIR/$name.log" "$index"; then
        echo "ERROR: $description trace did not deadlock at i = $index" >&2
        cat "$OUTPUT_DIR/$name.log" >&2
        exit 1
    fi
    echo "OK   $description trace deadlocked at i = $index as expected"
}

replay_positive coalesced-live-write "coalesced live-write"
# Captured from the recorder by
# websocket::connection::tests::live_selection_coalesces_and_traces_a_traced_connection.
replay_positive recorder-coalesced-capture "recorder-captured coalesced write"
replay_negative slow-consumer-close-flush-invalid 5 "slow-consumer close-flush"
replay_negative post-queue-close-live-drain-invalid 5 "post-QueueClose live-drain"
replay_negative writer-feed-after-drain-invalid 7 "feed-after-drain"
replay_negative writer-feed-over-max-batch-invalid 34 "feed-over-MaxBatch"
replay_negative writer-feed-after-close-request-invalid 5 "feed-after-close-request"
replay_negative queue-close-mid-drain-invalid 7 "QueueClose-mid-drain"
