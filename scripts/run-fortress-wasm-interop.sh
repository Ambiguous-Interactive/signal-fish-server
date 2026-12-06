#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
if [[ -z "${CI:-}" && -z "${SIGNAL_FISH_SCRATCH_DIR:-}" &&
    -z "${CARGO_TARGET_DIR:-}" && -z "${CARGO_BUILD_BUILD_DIR:-}" && "$(uname -s)" == Linux ]]; then
    exec python3 "${REPO_ROOT}/scripts/dev-storage.py" run-scratch -- bash "${REPO_ROOT}/scripts/run-fortress-wasm-interop.sh" "$@"
fi

readonly FIXTURE_ROOT="${REPO_ROOT}/clients/fortress-wasm"
readonly MANIFEST_PATH="${FIXTURE_ROOT}/Cargo.toml"
readonly GODOT_PROJECT="${FIXTURE_ROOT}/project"
readonly GODOT_BIN_DIR="${GODOT_PROJECT}/bin"
readonly EXPORT_DIR="${GODOT_PROJECT}/build"
readonly ARTIFACT_DIR="${FIXTURE_ROOT}/artifacts"
readonly NIGHTLY="nightly-2026-10-16"
readonly TARGET="wasm32-unknown-emscripten"
readonly EMSDK_VERSION="6.0.12"
readonly GODOT_VERSION="4.7.2"
readonly LIBRARY_NAME="signal_fish_fortress_wasm_interop"
readonly TARGET_DIR="${SIGNAL_FISH_SCRATCH_DIR:-${REPO_ROOT}/target}/fortress-wasm"
readonly SERVER_TARGET="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
readonly COMMON_RUSTFLAGS="-Z unstable-options -C panic=immediate-abort -C link-arg=-sSIDE_MODULE=2 -C llvm-args=-enable-emscripten-cxx-exceptions=0 -Z default-visibility=hidden -Z link-native-libraries=no"

node "${FIXTURE_ROOT}/harness.mjs" self-test

if ! command -v emcc >/dev/null 2>&1; then
    if [[ -n "${EMSDK:-}" && -f "${EMSDK}/emsdk_env.sh" ]]; then
        # shellcheck disable=SC1091
        source "${EMSDK}/emsdk_env.sh" >/dev/null
    else
        printf 'BUSTED: emcc is unavailable and EMSDK is not configured\n' >&2
        exit 1
    fi
fi
if ! emcc --version | head -n 1 | grep -F "${EMSDK_VERSION}" >/dev/null; then
    printf 'BUSTED: Emscripten %s is required\n' "${EMSDK_VERSION}" >&2
    emcc --version >&2
    exit 1
fi

readonly GODOT_BIN="${GDRUST_GODOT_BIN:-${GODOT4_BIN:-godot4}}"
if [[ ! -x "${GODOT_BIN}" ]] && ! command -v "${GODOT_BIN}" >/dev/null 2>&1; then
    printf 'BUSTED: Godot executable not found: %s\n' "${GODOT_BIN}" >&2
    exit 1
fi
if [[ "$("${GODOT_BIN}" --version)" != "${GODOT_VERSION}.stable.official."* ]]; then
    printf 'BUSTED: Godot %s stable is required\n' "${GODOT_VERSION}" >&2
    "${GODOT_BIN}" --version >&2
    exit 1
fi
if ! rustup toolchain list | grep -q "^${NIGHTLY}"; then
    printf 'BUSTED: Rust %s with rust-src must be installed\n' "${NIGHTLY}" >&2
    exit 1
fi

export GDRUST_GODOT_BIN="${GODOT_BIN}"

mkdir -p "${GODOT_BIN_DIR}" "${EXPORT_DIR}" "${ARTIFACT_DIR}"

feature_tree="${ARTIFACT_DIR}/cargo-feature-tree.txt"
cargo +"${NIGHTLY}" tree --manifest-path "${MANIFEST_PATH}" --locked -e features >"${feature_tree}"
grep -F 'signal-fish-client v0.14.0' "${feature_tree}" >/dev/null
grep -F 'signal-fish-client-godot v0.14.0' "${feature_tree}" >/dev/null
grep -F 'fortress-rollback v0.13.0' "${feature_tree}" >/dev/null
grep -F 'godot v0.5.5' "${feature_tree}" >/dev/null
if grep -Eq 'transport-websocket-emscripten|sync-send' "${feature_tree}"; then
    printf 'BUSTED: forbidden raw-WebSocket or Send+Sync feature in released graph\n' >&2
    exit 1
fi

export BINDGEN_EXTRA_CLANG_ARGS_wasm32_unknown_emscripten="--target=wasm32-unknown-emscripten --sysroot=${EMSDK}/upstream/emscripten/cache/sysroot -D__EMSCRIPTEN__"
unset CARGO_ENCODED_RUSTFLAGS
export RUSTFLAGS="${COMMON_RUSTFLAGS}"
if [[ -n "${SIGNAL_FISH_SCRATCH_DIR:-}" ]]; then
    export CARGO_BUILD_BUILD_DIR="${TARGET_DIR}"
fi
cargo +"${NIGHTLY}" build \
    --manifest-path "${MANIFEST_PATH}" \
    --locked \
    --target-dir "${TARGET_DIR}" \
    -Zbuild-std=std \
    --target "${TARGET}" \
    --release
cp "${TARGET_DIR}/${TARGET}/release/${LIBRARY_NAME}.wasm" \
    "${GODOT_BIN_DIR}/${LIBRARY_NAME}.wasm"

"${GODOT_BIN}" --headless --path "${GODOT_PROJECT}" --import
"${GODOT_BIN}" --headless --path "${GODOT_PROJECT}" \
    --export-release Web build/index.html

unset RUSTFLAGS BINDGEN_EXTRA_CLANG_ARGS_wasm32_unknown_emscripten
if [[ -n "${SIGNAL_FISH_SCRATCH_DIR:-}" ]]; then
    export CARGO_BUILD_BUILD_DIR="${SERVER_TARGET}"
fi
(cd "${REPO_ROOT}" && cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --locked --bin signal-fish-server)
SERVER_BIN="$(cd "${REPO_ROOT}" && cd "${SERVER_TARGET}/debug" && pwd)/signal-fish-server"
readonly SERVER_BIN
BUILD_SHA="$(git -C "${REPO_ROOT}" rev-parse HEAD)"
readonly BUILD_SHA

npm --prefix "${REPO_ROOT}/clients/browser" ci
browser_name="${FORTRESS_WASM_BROWSER:-chromium}"
readonly browser_name
case "${browser_name}" in
    chromium | firefox) ;;
    *)
        printf 'BUSTED: unsupported Fortress WASM browser: %s\n' "${browser_name}" >&2
        exit 1
        ;;
esac
if [[ "${INSTALL_PLAYWRIGHT_DEPS:-0}" == "1" ]]; then
    node "${REPO_ROOT}/scripts/install-playwright-browser.mjs" "${browser_name}" --with-deps
else
    node "${REPO_ROOT}/clients/browser/node_modules/playwright-core/cli.js" install "${browser_name}"
fi

# Firefox has no software WebGL fallback of its own: it asks the platform for a
# GL device and, finding none, reports
# `Exhausted GL driver options (FEATURE_FAILURE_WEBGL_EXHAUSTED_DRIVERS)` — which
# aborts the Godot web export at boot on missing WebGL2. Even headless, it
# resolves Mesa's llvmpipe through an X display, so give it one. Chromium needs
# nothing here because it carries SwiftShader.
#
# This is what made the cell environment-dependent: a workstation with DISPLAY
# set passes, a CI runner without one fails. Reproduced exactly by running the
# harness with `env -u DISPLAY`.
harness_launcher=()
if [[ "${browser_name}" == "firefox" ]]; then
    if ! command -v xvfb-run >/dev/null 2>&1; then
        printf 'BUSTED: xvfb-run is required for the Firefox cell\n' >&2
        exit 1
    fi
    harness_launcher=(xvfb-run -a --server-args="-screen 0 1280x1024x24")
fi

timeout --foreground 180s "${harness_launcher[@]}" node "${FIXTURE_ROOT}/harness.mjs" \
    released "${EXPORT_DIR}" "${SERVER_BIN}" "${ARTIFACT_DIR}" "${BUILD_SHA}"
timeout --foreground 180s "${harness_launcher[@]}" node "${FIXTURE_ROOT}/harness.mjs" \
    negative "${EXPORT_DIR}" "${SERVER_BIN}" "${ARTIFACT_DIR}" "${BUILD_SHA}"

timeout --foreground 180s "${harness_launcher[@]}" node "${FIXTURE_ROOT}/harness.mjs" \
    restart "${EXPORT_DIR}" "${SERVER_BIN}" "${ARTIFACT_DIR}" "${BUILD_SHA}"

timeout --foreground 180s "${harness_launcher[@]}" node "${FIXTURE_ROOT}/harness.mjs" \
    sync-close "${EXPORT_DIR}" "${SERVER_BIN}" "${ARTIFACT_DIR}" "${BUILD_SHA}"

timeout --foreground 180s "${harness_launcher[@]}" node "${FIXTURE_ROOT}/harness.mjs" \
    inbound-overflow "${EXPORT_DIR}" "${SERVER_BIN}" "${ARTIFACT_DIR}" "${BUILD_SHA}"

printf 'HEALTHY: released Signal Fish client 0.14.0 satisfies the Godot no-thread WASM healthy gates\n'
