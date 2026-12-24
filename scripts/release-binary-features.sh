#!/usr/bin/env bash
# Select binary features from the exact source being released. An absent marker
# deliberately preserves historical releases' default-feature binary contract.

set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "Usage: $0 <Cargo.toml>" >&2
    exit 2
fi
if [ ! -f "$1" ]; then
    echo "ERROR: Cargo manifest not found: $1" >&2
    exit 2
fi

MANIFEST=$1
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
FEATURES=""

# add_feature <marker> <Cargo feature>: add the feature when the source sets the
# marker to true.
add_feature() {
    local marker status
    # Exit 1 is an absent marker (historical releases keep the default feature
    # contract). Any other failure (usage, missing file, invalid TOML,
    # non-scalar) must stop the selector instead of silently disabling the
    # marker.
    set +e
    marker=$(bash "$SCRIPT_DIR/read-toml-string.sh" \
        "$MANIFEST" "$1" package.metadata.signal-fish-release)
    status=$?
    set -e
    if [ "$status" -eq 1 ]; then
        marker=""
    elif [ "$status" -ne 0 ]; then
        exit "$status"
    fi

    case "$marker" in
        true)
            FEATURES="${FEATURES:+$FEATURES,}$2"
            ;;
        "" | false) ;;
        *)
            echo "ERROR: unsupported package.metadata.signal-fish-release $1 value: $marker" >&2
            exit 1
            ;;
    esac
}

add_feature built-in-tls tls
add_feature core-runtimes core-runtimes
printf '%s\n' "${FEATURES:+--features $FEATURES}"
