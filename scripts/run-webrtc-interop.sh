#!/usr/bin/env bash
# run-webrtc-interop.sh - Build, lint, and run the native reference client's
# WebRTC interop suite.
#
# The reference client (clients/native/, package
# signal-fish-reference-native) is a standalone crate OUTSIDE the root
# package: its interop tests spawn the REAL signal-fish-server binary plus
# several real client processes, negotiating actual WebRTC sessions (DTLS +
# SCTP data channels over loopback UDP) brokered by the server's v3
# signaling. The harness locates the server binary via the
# SIGNAL_FISH_SERVER_BIN environment variable, which this script builds and
# exports. The interop server config disables TURN and configures zero STUN
# URLs, so the suite performs no external network access.
#
# Usage:
#   bash scripts/run-webrtc-interop.sh             # debug profile (default)
#   bash scripts/run-webrtc-interop.sh --release   # release profile

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
CLIENT_DIR="${REPO_ROOT}/clients/native"

PROFILE_DIR="debug"
CARGO_PROFILE_ARGS=()
case "${1:-}" in
"")
    ;;
--release)
    PROFILE_DIR="release"
    CARGO_PROFILE_ARGS=(--release)
    ;;
--help | -h)
    sed -n '2,17p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
*)
    echo "ERROR: unknown argument '${1}' (supported: --release, --help)" >&2
    exit 1
    ;;
esac

if [[ -z "${CI:-}" && -z "${SIGNAL_FISH_SCRATCH_DIR:-}" &&
    -z "${CARGO_TARGET_DIR:-}" && -z "${CARGO_BUILD_BUILD_DIR:-}" &&
    -z "${NESTED_CARGO_TARGET_DIR:-}" && "$(uname -s)" == Linux ]]; then
    exec python3 "${SCRIPT_DIR}/dev-storage.py" run-scratch -- bash "${SCRIPT_DIR}/run-webrtc-interop.sh" "$@"
fi

SERVER_TARGET="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
if [[ "${SERVER_TARGET}" != /* && ! "${SERVER_TARGET}" =~ ^[a-zA-Z]: ]]; then
    SERVER_TARGET="${REPO_ROOT}/${SERVER_TARGET}"
fi
CLIENT_TARGET="${NESTED_CARGO_TARGET_DIR:-${CLIENT_DIR}/target}"
if [[ -n "${SIGNAL_FISH_SCRATCH_DIR:-}" ]]; then
    CLIENT_TARGET="${SIGNAL_FISH_SCRATCH_DIR}/native-client"
fi
if [[ "${CLIENT_TARGET}" != /* && ! "${CLIENT_TARGET}" =~ ^[a-zA-Z]: ]]; then
    CLIENT_TARGET="${REPO_ROOT}/${CLIENT_TARGET}"
fi

echo "==> Verifying the native client lockfile is in sync (fast --locked precheck)"
# A stale clients/native/Cargo.lock makes every --locked build below fail late
# with a cryptic "lock file needs to be updated" error -- after a multi-minute
# cold compile. `cargo metadata --locked` reproduces that exact lock check up
# front via dependency resolution only (no compilation; it may fetch the index
# on a cold cache, but the build below would anyway), so drift fails fast with
# an actionable fix instead of burning a full build first.
if ! (cd "${CLIENT_DIR}" && cargo metadata --locked --format-version 1 >/dev/null); then
    echo "ERROR: clients/native/Cargo.lock is out of date with clients/native/Cargo.toml." >&2
    echo "       Regenerate and commit it before re-running:" >&2
    echo "         cargo update -p signal-fish-server --manifest-path clients/native/Cargo.toml  # after a root version bump" >&2
    echo "         cargo generate-lockfile --manifest-path clients/native/Cargo.toml             # for other dependency changes" >&2
    exit 1
fi

echo "==> Building the server binary (${PROFILE_DIR})"
(cd "${REPO_ROOT}" && cargo build --locked --bin signal-fish-server "${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}")

SERVER_BIN="${SERVER_TARGET}/${PROFILE_DIR}/signal-fish-server"
if [ ! -f "${SERVER_BIN}" ]; then
    echo "ERROR: expected server binary at ${SERVER_BIN} after the build" >&2
    exit 1
fi

cd "${CLIENT_DIR}"
export CARGO_TARGET_DIR="${CLIENT_TARGET}"
if [[ -n "${SIGNAL_FISH_SCRATCH_DIR:-}" ]]; then
    export CARGO_BUILD_BUILD_DIR="${CLIENT_TARGET}"
fi

echo "==> Checking reference-client formatting"
cargo fmt --check

echo "==> Linting the reference client (clippy, zero warnings)"
cargo clippy --locked --all-targets -- -D warnings

# Dependency lint does not inspect this standalone package's test targets (#1224).
# Reuse the native graph and existing job instead of adding another workflow.
echo "==> Linting vendored SCTP tests (clippy, zero warnings)"
cargo clippy --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --all-targets -- -D warnings

echo "==> Verifying WebRTC event retention and driver cancellation"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib peer_connection::

echo "==> Verifying public channel recovery after SCTP handshake loss"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib sctp_handshake_loss_ --features runtime-mock

echo "==> Verifying native link recovery after handshake retry exhaustion"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib dtls_handshake_loss_ --features runtime-mock

echo "==> Verifying native reset retry exhaustion"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib sctp_reset_loss_ --features runtime-mock

echo "==> Verifying resumed receive credit without unrelated timers"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib resumed_receive_window_ --features runtime-mock

echo "==> Verifying native fatal socket recovery"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib fatal_socket_loss_ --features runtime-mock

echo "==> Verifying native terminal capacity wakeups"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/webrtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib data_channel::tests

echo "==> Verifying RTC peer close retires channel handles"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib peer_close_retires_all_channel_states

echo "==> Verifying RTC channel statistics retention"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib statistics

echo "==> Verifying the local RTC channel-mode repair"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib remote_dcep_

echo "==> Verifying RTC SCTP drain and endpoint retirement"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib peer_connection::handler::sctp::tests

echo "==> Verifying RTC channel reset ordering"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib stream_reset_

echo "==> Verifying RTC application send accounting"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib transport_control_ack_preserves_pending_gameplay_accounting
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib empty_message_credit_preserves_unreleased_successor_bytes

echo "==> Verifying RTC timer-only send credit release"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib timer_abandonment_

echo "==> Verifying RTC handshake failure recovery"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib sctp_handshake_failure_

echo "==> Verifying RTC terminal handshake timeout state"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib dtls_retry_exhaustion_

echo "==> Verifying RTC negotiated stream allocation"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib data_channel::registry::tests
echo "==> Verifying failed RTC channel creation rollback"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib create_data_channel_failure_
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib post_connected_channel_
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib deferred_channel_failures_
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib stream_count_boundary

echo "==> Verifying the local SCTP stream reset repair"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib reset

echo "==> Verifying SCTP retransmission receive credit"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib retransmission_credit

echo "==> Verifying zero-budget SCTP write rejection"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib zero_fragment_budget

echo "==> Verifying SCTP chunk-array admission and fragment allocation"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib chunk_array_applies_message_limit
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib packetization_reserves_only_the_required_fragment_slots

echo "==> Verifying RTC SCTP snapshot conversion"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib association_stats_

echo "==> Verifying SCTP outbound evidence and ordered lifetime expiry"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib outbound_evidence
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib expired_ordered_prefix
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib serial_window
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib expired_ordered_backlog
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib drain_readiness

echo "==> Verifying graceful SCTP shutdown and final packet recovery"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib shutdown
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib payload_queue_gap_ack

echo "==> Verifying bounded SCTP fragment reassembly work"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib reassembly_

echo "==> Verifying SCTP application byte release accounting"
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib data_channel_credit_tracks_ppid
cargo test --locked --manifest-path "${REPO_ROOT}/third_party/rtc-sctp/Cargo.toml" \
    --target-dir "${CLIENT_TARGET}" --lib bytes_array_

echo "==> Running the reference-client test suite (unit + multi-process interop)"
SIGNAL_FISH_SERVER_BIN="${SERVER_BIN}" cargo test --locked "${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}"

echo "==> WebRTC interop suite passed"
