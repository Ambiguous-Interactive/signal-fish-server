#!/usr/bin/env bash
# Train a PGO profile for the release server on this host (issue #1931).
#
# Usage: scripts/pgo-train.sh <rust-target-triple> <output.profdata>
#
# Run it on a native host of the triple. It builds an instrumented release
# server with the release features (scripts/release-binary-features.sh), runs
# the capacity runner cells C2, C4 and C16 of issue #1921 at seed 2 against that
# server, and merges the profiles with llvm-profdata from the toolchain's
# llvm-tools-preview component. Each cell runs with server.core_runtimes off and
# on, so that the profile covers both (issue #2021). Then build with the
# profile:
#
#   scripts/pgo-build.sh <output.profdata> --locked --release \
#     --features tls,core-runtimes --target <triple>
#
# A profile matches only a build with the same source, target, rustc release,
# and build host architecture: train it again for every release, and build on
# the same host architecture. scripts/pgo-build.sh builds with a profile and
# checks that the profile covers the server. Environment:
#   PGO_TRAIN_SERVER      an instrumented server (-Cprofile-generate) to train,
#                         built elsewhere for <triple> from this source; the
#                         script then builds only the capacity runner. The
#                         image profiles use this: pgo-profile.yml builds their
#                         servers with the Dockerfile.
#   PGO_TRAIN_TARGET_DIR  Cargo target dir of the instrumented server
#                         (default: target/pgo-instrumented).
#   PGO_TRAIN_PORT        server port (default: 3536). The server listens on
#                         all interfaces with authentication off, so use a host
#                         where other machines cannot reach this port.
set -euo pipefail

usage() {
    printf 'usage: %s <rust-target-triple> <output.profdata>\n' "$0" >&2
    exit 2
}

[[ $# -eq 2 ]] || usage
triple=$1
output=$2
[[ -n $triple && -n $output ]] || usage

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

host=$(rustc -vV | sed -n 's/^host: //p')
if [[ $triple != "$host" ]]; then
    printf 'pgo-train: %s is not this host (%s); train on a native host of the target\n' "$triple" "$host" >&2
    exit 2
fi
profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
if [[ ! -x $profdata ]]; then
    printf 'pgo-train: %s not found; run: rustup component add llvm-tools-preview\n' "$profdata" >&2
    exit 2
fi
for tool in curl jq; do
    command -v "$tool" >/dev/null || { printf 'pgo-train: %s is required\n' "$tool" >&2; exit 2; }
done

feature_args=$(bash scripts/release-binary-features.sh Cargo.toml)
read -r -a features <<<"$feature_args"
target_dir=${PGO_TRAIN_TARGET_DIR:-target/pgo-instrumented}
port=${PGO_TRAIN_PORT:-3536}
work=$(mktemp -d)
raw=$work/raw
mkdir -p "$raw"
server_pid=

stop_server() {
    [[ -n $server_pid ]] || return 0
    kill -TERM "$server_pid" 2>/dev/null || true
    local deadline=$((SECONDS + 60))
    while kill -0 "$server_pid" 2>/dev/null; do
        if ((SECONDS >= deadline)); then
            kill -KILL "$server_pid" 2>/dev/null || true
            printf 'pgo-train: the server did not stop within 60 s\n' >&2
            server_pid=
            return 1
        fi
        sleep 0.2
    done
    wait "$server_pid" 2>/dev/null || true
    server_pid=
}
cleanup() {
    stop_server || true
    rm -rf "$work"
}
trap cleanup EXIT

if [[ -n ${PGO_TRAIN_SERVER:-} ]]; then
    [[ -f $PGO_TRAIN_SERVER && -x $PGO_TRAIN_SERVER ]] || {
        printf 'pgo-train: PGO_TRAIN_SERVER %s is not an executable file\n' "$PGO_TRAIN_SERVER" >&2
        exit 2
    }
    # Train a copy: the capacity runner build below also builds the package
    # binaries, and it would replace a server in target/release.
    server=$work/signal-fish-server
    cp "$PGO_TRAIN_SERVER" "$server"
    printf 'pgo-train: training the instrumented server %s\n' "$PGO_TRAIN_SERVER"
else
    printf 'pgo-train: building the instrumented server for %s\n' "$triple"
    # RUSTFLAGS replaces any [target] rustflags from Cargo config; with --target,
    # build scripts and proc macros stay uninstrumented.
    env -u CARGO_ENCODED_RUSTFLAGS RUSTFLAGS="-Cprofile-generate=$raw" CARGO_TARGET_DIR="$target_dir" \
        cargo build --locked --release "${features[@]}" --target "$triple" --bin signal-fish-server
    server="$target_dir/$triple/release/signal-fish-server"
fi

printf 'pgo-train: building the capacity runner\n'
runner=$(cargo test --locked --release --features tls --test capacity_runner --no-run --message-format=json |
    jq -r 'select(.target.name == "capacity_runner") | .executable // empty' | tail -n 1)
[[ -x $runner ]] || { printf 'pgo-train: capacity runner not found\n' >&2; exit 1; }

# The #1926 profile configuration: no app-ID or metrics authentication, so the
# runner can connect and read metrics.
cat >"$work/config.json" <<EOF
{
  "port": $port,
  "server": { "enable_reconnection": true, "reconnection_window": 300 },
  "security": {
    "enforce_app_id_allowlist": false,
    "require_metrics_auth": false,
    "cors_origins": "*",
    "max_connections": 100000,
    "max_connections_per_ip": 100000
  },
  "protocol": { "sdk_compatibility": { "enforce": false } },
  "logging": { "enable_file_logging": false },
  "session": { "default_topology": "relay" },
  "rate_limit": { "max_room_creations": 1000000 }
}
EOF

wait_for_server() {
    local deadline=$((SECONDS + 60))
    while ((SECONDS < deadline)) && kill -0 "$server_pid" 2>/dev/null; do
        if curl -sf --max-time 2 "http://127.0.0.1:$port/v2/health" >/dev/null; then
            return 0
        fi
        sleep 0.2
    done
    return 1
}

# The #1921 cells: name, server.core_runtimes, rooms, players, payload bytes,
# payload shape, sends per sender per second, send alignment. C16 runs at 250/s,
# the rate a host with 2 vCPUs carries (#1939).
cells=(
    "C2 false 50 2 256 padding 60 tick-aligned"
    "C4 false 25 4 256 float-heavy 30 tick-aligned"
    "C16 false 2 16 1024 padding 250 jittered"
    "C2-cores true 50 2 256 padding 60 tick-aligned"
    "C4-cores true 25 4 256 float-heavy 30 tick-aligned"
    "C16-cores true 2 16 1024 padding 250 jittered"
)
for cell in "${cells[@]}"; do
    read -r name core_runtimes rooms players bytes shape rate alignment <<<"$cell"
    printf 'pgo-train: cell %s\n' "$name"
    env -u RUST_BACKTRACE RUST_LOG=info SIGNAL_FISH_CONFIG_PATH="$work/config.json" \
        SIGNAL_FISH__SERVER__CORE_RUNTIMES="$core_runtimes" \
        LLVM_PROFILE_FILE="$raw/$name-%p.profraw" "$server" >"$work/server-$name.log" 2>&1 &
    server_pid=$!
    if ! wait_for_server; then
        printf 'pgo-train: the server did not start; its log:\n' >&2
        tail -n 20 "$work/server-$name.log" >&2
        exit 1
    fi
    if ! env -u RUST_BACKTRACE RUST_LOG=warn \
        CAPACITY_RUNNER_ENDPOINT="ws://127.0.0.1:$port" CAPACITY_RUNNER_ENCODING=v3-json \
        CAPACITY_RUNNER_CLASS=reliable CAPACITY_RUNNER_SEED=2 \
        CAPACITY_RUNNER_ROOMS="$rooms" CAPACITY_RUNNER_PLAYERS="$players" \
        CAPACITY_RUNNER_PAYLOAD_BYTES="$bytes" CAPACITY_RUNNER_PAYLOAD_SHAPE="$shape" \
        CAPACITY_RUNNER_RATE_PER_SENDER="$rate" CAPACITY_RUNNER_SEND_ALIGNMENT="$alignment" \
        CAPACITY_RUNNER_WARMUP_SECS=2 CAPACITY_RUNNER_DURATION_SECS=10 \
        CAPACITY_RUNNER_OUTPUT_DIR="$work/out-$name" \
        "$runner" --include-ignored --nocapture --exact \
        a_standalone_env_configured_run_writes_artifacts_and_replays >"$work/runner-$name.log" 2>&1; then
        printf 'pgo-train: the capacity runner failed in %s; its log:\n' "$name" >&2
        tail -n 20 "$work/runner-$name.log" >&2
        exit 1
    fi
    grep -o 'valid: [a-z]*' "$work/runner-$name.log" | head -n 1 || true
    rm -rf "$work/out-$name"
    # The server writes its profile when it exits.
    stop_server
    if ! compgen -G "$raw/$name-*.profraw" >/dev/null; then
        printf 'pgo-train: the server wrote no profile in %s\n' "$name" >&2
        exit 1
    fi
done

mkdir -p "$(dirname "$output")"
"$profdata" merge -o "$output" "$raw"/*.profraw
"$profdata" show "$output" | tail -n 3
printf 'pgo-train: wrote %s\n' "$output"
