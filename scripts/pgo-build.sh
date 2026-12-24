#!/usr/bin/env bash
# Build with a PGO profile and check that the profile covers the server
# (issue #1931).
#
# Usage: scripts/pgo-build.sh <profile.profdata> <cargo build arguments...>
#
# Example, with a profile from scripts/pgo-train.sh:
#
#   scripts/pgo-build.sh x86_64.profdata --locked --release \
#     --features tls,core-runtimes --target x86_64-unknown-linux-gnu
#
# The script runs `cargo build` with RUSTFLAGS="-Cprofile-use=<profile>
# -Cllvm-args=-pgo-warn-missing-function
# -Cllvm-args=-no-pgo-warn-mismatch-comdat-weak=false". The last two flags make
# LLVM warn for each function that the profile does not cover, and for each hash
# mismatch, also in COMDAT and weak functions; they do not change the code. A
# profile from the same source, target, rustc release, and build host
# architecture covers every function of the server crate, so any such warning
# there means that the profile was not used, and the script fails. The
# Dockerfile runs the same check.
set -euo pipefail

if [[ $# -lt 2 ]]; then
    printf 'usage: %s <profile.profdata> <cargo build arguments...>\n' "$0" >&2
    exit 2
fi
profile=$1
shift
[[ -s $profile ]] || { printf 'pgo-build: %s is not a profile\n' "$profile" >&2; exit 2; }
profile=$(cd "$(dirname "$profile")" && pwd)/$(basename "$profile")
# The check reads the human-readable warnings, which JSON diagnostics replace.
for arg in "$@"; do
    case $arg in
    --message-format | --message-format=*)
        printf 'pgo-build: %s hides the warnings that the check reads\n' "$arg" >&2
        exit 2
        ;;
    esac
done

log=$(mktemp)
trap 'rm -f "$log"' EXIT

# RUSTFLAGS replaces any [target] rustflags from Cargo config, as in
# scripts/pgo-train.sh. CARGO_TERM_COLOR=never keeps the warnings greppable.
env -u CARGO_ENCODED_RUSTFLAGS CARGO_TERM_COLOR=never \
    RUSTFLAGS="-Cprofile-use=$profile -Cllvm-args=-pgo-warn-missing-function -Cllvm-args=-no-pgo-warn-mismatch-comdat-weak=false" \
    cargo build "$@" 2>&1 | tee "$log"

if grep -E '^warning: signal_fish_server\.[0-9a-f]+-cgu\.[0-9]+: .* count discarded$' "$log" >/dev/null; then
    count=$(grep -c -E '^warning: signal_fish_server\.[0-9a-f]+-cgu\.[0-9]+: .* count discarded$' "$log")
    printf 'pgo-build: %s does not cover this source: %s server functions have no profile data\n' "$profile" "$count" >&2
    exit 1
fi
printf 'pgo-build: built with %s; it covers every server function\n' "$profile"
