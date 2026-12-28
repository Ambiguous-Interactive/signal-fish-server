#!/usr/bin/env bash
# Documentation + changelog consistency checks.
#
# Enforces:
# 1) Selected project version references are synchronized with Cargo.toml package version.
# 2) CHANGELOG.md follows Keep a Changelog structure and link conventions.
# 3) Non-internal changed files are accompanied by a CHANGELOG.md update.
#    Rust diffs confined to a file's trailing test module are internal work:
#    tests never change user-visible behavior, so they never require an entry
#    (issue #722 — the changelog records user-visible changes only).
# 4) Public protocol/.llm references do not drift from canonical wire samples.
# 5) [Unreleased] bullets stay user-visible: no "Tests:"/"CI:" release notes.
# 6) [Unreleased] entries stay on one physical line (no manual wrapping).
#
# Usage:
#   ./scripts/check-doc-consistency.sh
#   ./scripts/check-doc-consistency.sh --staged
#   ./scripts/check-doc-consistency.sh --changed-files <file1> <file2> ...
#   ./scripts/check-doc-consistency.sh [--skip-changelog-gate] [--staged|--changed-files ...]

set -euo pipefail

# Color output (disable if not a TTY)
if [ -t 1 ]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[1;33m'
    BLUE='\033[0;34m'
    NC='\033[0m'
else
    RED=''
    GREEN=''
    YELLOW=''
    BLUE=''
    NC=''
fi

ERRORS=0
WARNINGS=0
VERSION_DRIFT=0
CHANGED_MODE=none
SKIP_CHANGELOG_GATE=0
DIFF_BASE=

# [Unreleased] bullets must describe user-visible change only (issue #722).
# Test and CI work is real but never user-visible; its evidence lives in
# tests, pull requests, and issues rather than in release notes. POSIX ERE
# (bash =~ is case-sensitive, so both cases are spelled out; the PowerShell
# mirror $script:ChangelogForbiddenBulletRes in scripts/hooks/pre-commit.ps1
# matches case-insensitively). The prefix tolerates indentation and markup
# wrappers so `- **Tests:** ...` cannot slip through. Lockstep is kept by
# tests/doc_consistency_policy_tests.rs.
CHANGELOG_FORBIDDEN_BULLET_RE='^[[:space:]]*-+[[:space:]]*[*_"`]*[[:space:]]*([Tt]ests?|[Cc][Ii])[[:space:]]*:'

# Bash 3.2 needs the + expansion below to iterate empty arrays under set -u.
declare -a CHANGED_FILES=()

action_error() {
    echo -e "${RED}[ERROR]${NC} $1"
    ERRORS=$((ERRORS + 1))
}

action_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
    WARNINGS=$((WARNINGS + 1))
}

action_info() {
    echo -e "${BLUE}[INFO]${NC} $1"
}

action_ok() {
    echo -e "${GREEN}[OK]${NC} $1"
}

usage() {
    cat <<'USAGE'
Usage:
  ./scripts/check-doc-consistency.sh
  ./scripts/check-doc-consistency.sh --staged
  ./scripts/check-doc-consistency.sh --changed-files <file1> <file2> ...
  ./scripts/check-doc-consistency.sh [--diff-base <rev>] [--skip-changelog-gate] [--staged|--changed-files ...]

Options:
  --diff-base <rev>      Git revision the --changed-files list is diffed
                         against (for example "BASE...HEAD"). Enables the
                         test-module-only exemption of the changelog gate;
                         without it, changed-file mode treats every
                         non-internal Rust file as production.
  --skip-changelog-gate  Skip the changelog-required gate (check 3). All other
                         consistency checks still run. Intended for automated
                         PRs (e.g. dependabot) where changelog entries are not
                         expected.
USAGE
}

# Parse args
while [ "$#" -gt 0 ]; do
    case "$1" in
        --staged)
            CHANGED_MODE=staged
            shift
            ;;
        --skip-changelog-gate)
            SKIP_CHANGELOG_GATE=1
            shift
            ;;
        --diff-base)
            if [ "$#" -le 1 ] || [[ "$2" == --* ]]; then
                action_error "--diff-base requires a Git revision argument"
                usage
                exit 2
            fi
            DIFF_BASE="$2"
            shift 2
            ;;
        --changed-files)
            CHANGED_MODE=explicit
            shift
            if [ "$#" -eq 0 ]; then
                action_error "--changed-files requires at least one file path"
                usage
                exit 2
            fi
            while [ "$#" -gt 0 ]; do
                if [[ "$1" == --* ]]; then
                    action_error "Unexpected flag '$1' after --changed-files (flags like --skip-changelog-gate must come before --changed-files)"
                    usage
                    exit 2
                fi
                CHANGED_FILES+=("$1")
                shift
            done
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            action_error "Unknown argument: $1"
            usage
            exit 2
            ;;
    esac
done

# Find repository root
REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || echo ".")
cd "$REPO_ROOT"

action_info "Doc consistency check"
action_info "Repository: $REPO_ROOT"

read_cargo_package_version() {
    awk '
        BEGIN { in_package = 0 }
        /^\[package\][[:space:]]*$/ { in_package = 1; next }
        /^\[[^]]+\][[:space:]]*$/ { if (in_package == 1) in_package = 0 }
        in_package == 1 {
            if ($0 ~ /^[[:space:]]*version[[:space:]]*=[[:space:]]*"/) {
                line = $0
                sub(/^[[:space:]]*version[[:space:]]*=[[:space:]]*"/, "", line)
                sub(/".*$/, "", line)
                print line
                exit
            }
        }
    ' Cargo.toml
}

CARGO_VERSION=$(read_cargo_package_version || true)
if [ -z "$CARGO_VERSION" ]; then
    action_error "Could not parse [package].version from Cargo.toml"
else
    action_ok "Cargo package version: $CARGO_VERSION"
fi

# ---------------------------------------------------------------------------
# 1) Version sync checks
# ---------------------------------------------------------------------------
# Every doc that quotes the crate as a dependency (`signal-fish-server = "X"` or
# `signal-fish-server = { version = "X" }`) must pin the SAME version as the
# Cargo.toml [package].version. Discovery is a filesystem SUPERSET scan, not a
# hand-maintained file list: any tracked Markdown doc that quotes the version is
# covered automatically and can never drift silently -- the exact class of bug
# that broke six CI jobs after the 0.2.0 -> 0.3.0 bump. Generated/vendored trees
# are skipped so a stale rendered copy of an example cannot false-positive.

# Dependency-line shape: `signal-fish-server =` followed by a quote (`"X"`) or a
# brace table (`{ version = "X" }`). Anchoring on the value start avoids matching
# prose that merely mentions the crate name. Single source of truth for the
# discovery scan and the per-file validator below.
SFS_DEP_PATTERN='signal-fish-server[[:space:]]*=[[:space:]]*["{]'

# The canonical usage doc must always exist and carry an example, so the scan can
# never pass vacuously if it is renamed or loses its dependency snippet.
CANONICAL_USAGE_DOC="docs/library-usage.md"
GETTING_STARTED_DOC="docs/getting-started.md"
CONFIG_EXAMPLE_URL_PREFIX="https://raw.githubusercontent.com/Ambiguous-Interactive/signal-fish-server"
CONFIG_EXAMPLE_URL_PATTERN="${CONFIG_EXAMPLE_URL_PREFIX}/v(0|[1-9][0-9]*)[.](0|[1-9][0-9]*)[.](0|[1-9][0-9]*)/config[.]example[.]json"

validate_signal_fish_dependency_versions() {
    local file="$1"
    while IFS= read -r line; do
        # Allow placeholders in template docs.
        if [[ "$line" == *"<version>"* ]]; then
            continue
        fi

        local observed=""
        observed=$(printf '%s\n' "$line" \
            | sed -nE 's/.*signal-fish-server[[:space:]]*=[[:space:]]*\{[^}]*version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p')
        if [ -z "$observed" ]; then
            observed=$(printf '%s\n' "$line" \
                | sed -nE 's/.*signal-fish-server[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p')
        fi

        if [ -z "$observed" ]; then
            # Versionless path/git/workspace/registry examples cannot be
            # auto-synced when Cargo.toml changes, so they are rejected just
            # like malformed dependency examples. Use an explicit current
            # version or the `<version>` placeholder in template docs.
            action_error "$file contains a signal-fish-server dependency line without a parseable version: $line"
            continue
        fi

        if [ "$observed" != "$CARGO_VERSION" ]; then
            action_error "$file has stale signal-fish-server version '$observed' (expected '$CARGO_VERSION' from Cargo.toml)"
            VERSION_DRIFT=1
        fi
    done < <(grep -E "$SFS_DEP_PATTERN" "$file" || true)
}

# All first-party Markdown docs, discovered from the filesystem (works in the
# non-git fixture harness too) and excluding generated, vendored, fixture, and
# root session-note trees. NUL-delimited (-print0) for path-safety on GNU
# and BSD/macOS find. The version filter is applied per-file in the loop with a
# plain `grep -qE`; we deliberately avoid `grep -Z` here because BSD/macOS grep
# treats `-Z` as zgrep (decompress), not GNU's --null -- the same portable idiom
# used by check-internal-links.sh.
#
# `.llm` is intentionally NOT pruned: it is first-party agent guidance, and a
# dependency example there should drift-fail just like docs/ or README.md.
find_markdown_docs() {
    find . \
        \( -type d \( -path './progress' \
        -o -name 'target' \
        -o -name 'third_party' \
        -o -name 'node_modules' \
        -o -name 'site' \
        -o -name '.git' \
        -o -name 'test-fixtures' \
        -o -name 'mutants.out' \) \) -prune \
        -o -type f -name '*.md' -print0
}

if [ -n "$CARGO_VERSION" ]; then
    # Canonical usage doc must exist and carry a version example.
    if [ ! -f "$CANONICAL_USAGE_DOC" ]; then
        action_error "Missing required file: $CANONICAL_USAGE_DOC"
    elif ! grep -qE "$SFS_DEP_PATTERN" "$CANONICAL_USAGE_DOC"; then
        action_error "$CANONICAL_USAGE_DOC must contain a signal-fish-server dependency example"
    fi

    # Superset scan: validate the pinned version in EVERY doc that quotes it.
    canonical_seen=0
    while IFS= read -r -d '' doc; do
        grep -qE "$SFS_DEP_PATTERN" "$doc" || continue
        [ "${doc#./}" = "$CANONICAL_USAGE_DOC" ] && canonical_seen=1
        validate_signal_fish_dependency_versions "$doc"
    done < <(find_markdown_docs)

    # Discovery sanity: if the canonical doc quotes a version but the scan missed
    # it, filesystem discovery is broken -- fail loud rather than pass vacuously
    # (mirrors the REQUIRED_NESTED_LOCK assertion in the lockfile guard).
    if grep -qE "$SFS_DEP_PATTERN" "$CANONICAL_USAGE_DOC" 2>/dev/null \
        && [ "$canonical_seen" -eq 0 ]; then
        action_error "version scan did not discover $CANONICAL_USAGE_DOC despite its dependency example; doc discovery is broken"
    fi

    if [ ! -f ".llm/context.md" ]; then
        action_error "Missing required file: .llm/context.md"
    else
        expected_context_line="- **Version:** $CARGO_VERSION"
        context_without_cr=$(tr -d '\r' < .llm/context.md)
        if grep -Fqx -- "$expected_context_line" <<< "$context_without_cr"; then
            action_ok ".llm/context.md version line matches Cargo.toml"
        else
            action_error ".llm/context.md must contain exact line: $expected_context_line"
            VERSION_DRIFT=1
        fi
    fi

    if [ ! -f "$GETTING_STARTED_DOC" ]; then
        action_error "Missing required file: $GETTING_STARTED_DOC"
    else
        config_url_count=0
        while IFS= read -r config_url; do
            [ -z "$config_url" ] && continue
            config_url_count=$((config_url_count + 1))
            observed_version=${config_url#"$CONFIG_EXAMPLE_URL_PREFIX/v"}
            observed_version=${observed_version%/config.example.json}
            if [ "$observed_version" != "$CARGO_VERSION" ]; then
                action_error "$GETTING_STARTED_DOC has stale release config URL version '$observed_version' (expected '$CARGO_VERSION' from Cargo.toml)"
                VERSION_DRIFT=1
            fi
        done < <(grep -Eo "$CONFIG_EXAMPLE_URL_PATTERN" "$GETTING_STARTED_DOC" || true)
        if [ "$config_url_count" -ne 1 ]; then
            action_error "$GETTING_STARTED_DOC must contain exactly one versioned config.example.json release URL (found: $config_url_count)"
            VERSION_DRIFT=1
        fi
    fi
fi

# ---------------------------------------------------------------------------
# 2) CHANGELOG keep-a-changelog structure checks
# ---------------------------------------------------------------------------
validate_changelog() {
    local file="CHANGELOG.md"
    if [ ! -f "$file" ]; then
        action_error "Missing required file: CHANGELOG.md"
        return
    fi

    # Read once with carriage returns stripped, then match against this content
    # instead of the raw file. `$`-anchored patterns (e.g. '^## \[Unreleased\]$')
    # would otherwise fail to match a CRLF-checked-out CHANGELOG (Windows/WSL2
    # under `* text=auto`), and we must not depend on a particular grep build's
    # platform-specific CRLF handling. Mirrors the .llm/context.md check above.
    local changelog
    changelog="$(tr -d '\r' < "$file")"

    if ! grep -q "Keep a Changelog" <<< "$changelog"; then
        action_error "CHANGELOG.md must reference Keep a Changelog"
    fi

    local unreleased_count
    unreleased_count=$(grep -c '^## \[Unreleased\]$' <<< "$changelog" || true)
    if [ "$unreleased_count" -ne 1 ]; then
        action_error "CHANGELOG.md must contain an exact '## [Unreleased]' heading exactly once (found: $unreleased_count)"
    fi

    if grep -q '^## Unreleased$' <<< "$changelog"; then
        action_error "Use '## [Unreleased]' (bracketed) instead of '## Unreleased'"
    fi

    # Validate unreleased section headings.
    local in_unreleased=0
    local line
    while IFS= read -r line; do
        if [[ "$line" =~ ^##[[:space:]]+\[Unreleased\]$ ]]; then
            in_unreleased=1
            continue
        fi

        if [[ "$line" =~ ^##[[:space:]]+\[.*\] ]]; then
            in_unreleased=0
            continue
        fi

        if [ "$in_unreleased" -eq 1 ] && [[ "$line" =~ ^###[[:space:]]+(.+)$ ]]; then
            section="${BASH_REMATCH[1]}"
            case "$section" in
                Added|Changed|Deprecated|Removed|Fixed|Security)
                    ;;
                *)
                    action_error "CHANGELOG.md has non-keep-a-changelog section under [Unreleased]: '$section'"
                    ;;
            esac
        fi
    done <<< "$changelog"

    # Disallow undated current-version headers.
    if [ -n "$CARGO_VERSION" ]; then
        if grep -q "^## \[$CARGO_VERSION\]$" <<< "$changelog"; then
            action_error "CHANGELOG.md has undated current-version header '## [$CARGO_VERSION]'. Use '## [$CARGO_VERSION] - YYYY-MM-DD' only at release cutover."
        fi

        if grep -q "^## \[$CARGO_VERSION\][[:space:]]*-[[:space:]]*" <<< "$changelog"; then
            # Dated is acceptable.
            :
        elif grep -q "^## \[$CARGO_VERSION\]" <<< "$changelog"; then
            action_error "CHANGELOG.md has malformed current-version header for $CARGO_VERSION"
        fi
    fi

    local first_bracketed_heading
    first_bracketed_heading=$(grep -E '^## \[' <<< "$changelog" | head -n 1 || true)
    if [ "$first_bracketed_heading" != '## [Unreleased]' ]; then
        action_error "CHANGELOG.md [Unreleased] must be the first bracketed section"
    fi

    is_real_changelog_date() {
        local value="$1"
        local year month day max_day
        if [[ ! "$value" =~ ^([0-9]{4})-([0-9]{2})-([0-9]{2})$ ]]; then
            return 1
        fi
        year=$((10#${BASH_REMATCH[1]}))
        month=$((10#${BASH_REMATCH[2]}))
        day=$((10#${BASH_REMATCH[3]}))
        if ((year < 1 || month < 1 || month > 12 || day < 1)); then
            return 1
        fi
        case "$month" in
            2)
                max_day=28
                if ((year % 400 == 0 || (year % 4 == 0 && year % 100 != 0))); then
                    max_day=29
                fi
                ;;
            4|6|9|11) max_day=30 ;;
            *) max_day=31 ;;
        esac
        ((day <= max_day))
    }

    semver_is_greater() {
        local lhs="$1"
        local rhs="$2"
        local lhs_major lhs_minor lhs_patch rhs_major rhs_minor rhs_patch
        IFS=. read -r lhs_major lhs_minor lhs_patch <<< "$lhs"
        IFS=. read -r rhs_major rhs_minor rhs_patch <<< "$rhs"
        if ((10#$lhs_major != 10#$rhs_major)); then
            ((10#$lhs_major > 10#$rhs_major))
        elif ((10#$lhs_minor != 10#$rhs_minor)); then
            ((10#$lhs_minor > 10#$rhs_minor))
        else
            ((10#$lhs_patch > 10#$rhs_patch))
        fi
    }

    # Parse every bracketed level-two heading, not just valid ones, so malformed
    # releases cannot disappear from the comparison chain.
    local -a versions=()
    local heading version release_date seen_version
    local release_heading_pattern='^## \[((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))\] - ([0-9]{4}-[0-9]{2}-[0-9]{2})$'
    while IFS= read -r heading; do
        [ -z "$heading" ] && continue
        if [ "$heading" = '## [Unreleased]' ]; then
            continue
        fi
        if [[ "$heading" =~ $release_heading_pattern ]]; then
            version="${BASH_REMATCH[1]}"
            release_date="${BASH_REMATCH[5]}"
        else
            action_error "CHANGELOG.md has malformed release heading: '$heading'"
            continue
        fi

        if ! is_real_changelog_date "$release_date"; then
            action_error "CHANGELOG.md release [$version] has invalid calendar date $release_date"
        fi
        # Bash 3.2 (the macOS system Bash) reports a declared-but-empty array as
        # unbound under `set -u`. Do not expand the array before its first item.
        if [ "${#versions[@]}" -gt 0 ]; then
            for seen_version in "${versions[@]}"; do
                if [ "$seen_version" = "$version" ]; then
                    action_error "CHANGELOG.md has duplicate dated release section for $version"
                fi
            done
        fi
        versions+=("$version")
    done < <(grep -E '^## \[' <<< "$changelog" || true)

    if [ "${#versions[@]}" -eq 0 ]; then
        action_warn "No dated release sections found in CHANGELOG.md"
        return
    fi

    local index
    for ((index = 1; index < ${#versions[@]}; index++)); do
        if ! semver_is_greater "${versions[index - 1]}" "${versions[index]}"; then
            action_error "CHANGELOG.md release sections must be in strictly descending semantic-version order (${versions[index - 1]} before ${versions[index]})"
        fi
    done

    local latest_version="${versions[0]}"

    local unreleased_ref
    unreleased_ref=$(grep -E '^\[Unreleased\]:' <<< "$changelog" | sed -E 's/^\[Unreleased\]:[[:space:]]*(\S+).*$/\1/' || true)
    if [ -z "$unreleased_ref" ]; then
        action_error "CHANGELOG.md must define a [Unreleased]: link reference"
    else
        if [[ ! "$unreleased_ref" =~ /compare/v${latest_version}\.\.\.HEAD([#?].*)?$ ]]; then
            action_error "[Unreleased] link must compare from v${latest_version}...HEAD (found: $unreleased_ref)"
        fi
    fi

    # Validate a single, contiguous comparison chain using repository files
    # alone. Checkout depth and fetched tags must never alter this result.
    local release_ref release_ref_lines release_ref_count previous_version linked_previous
    for ((index = 0; index < ${#versions[@]}; index++)); do
        version="${versions[index]}"
        release_ref_lines=$(grep -E "^\[$version\]:" <<< "$changelog" || true)
        release_ref_count=$(awk 'NF { count++ } END { print count + 0 }' <<< "$release_ref_lines")
        if [ "$release_ref_count" -ne 1 ]; then
            action_error "CHANGELOG.md must define exactly one [$version]: link reference (found: $release_ref_count)"
            action_error "CHANGELOG.md must define a [$version]: link reference"
            continue
        fi
        release_ref=$(sed -E "s/^\[$version\]:[[:space:]]*(\\S+).*$/\\1/" <<< "$release_ref_lines")

        if [ "$index" -eq "$((${#versions[@]} - 1))" ]; then
            if [[ ! "$release_ref" =~ /releases/tag/v${version}([#?].*)?$ ]]; then
                action_error "CHANGELOG.md oldest release [$version] must link directly to /releases/tag/v$version (found: $release_ref)"
            fi
            continue
        fi

        previous_version="${versions[index + 1]}"
        if [[ "$release_ref" =~ /compare/v([0-9]+\.[0-9]+\.[0-9]+)\.\.\.v${version}([#?].*)?$ ]]; then
            linked_previous="${BASH_REMATCH[1]}"
            if [[ " ${versions[*]} " != *" $linked_previous "* ]]; then
                action_error "[$version] compare link references unknown previous version v$linked_previous (link: $release_ref)"
            fi
        fi
        if [[ ! "$release_ref" =~ /compare/v${previous_version}\.\.\.v${version}([#?].*)?$ ]]; then
            action_error "[$version] link must compare adjacent releases v$previous_version...v$version (found: $release_ref)"
        fi
    done
}

# [Unreleased] entries must describe user-visible change only (issue #722):
# the changelog is the release-notes source, so test and CI work must stay
# out of it no matter which gate forced a changelog touch. Released sections
# are frozen history and are not re-linted.
validate_unreleased_user_visibility() {
    local file="CHANGELOG.md"
    local in_unreleased=0
    local line
    while IFS= read -r line; do
        case "$line" in
            "## [Unreleased]")
                in_unreleased=1
                continue
                ;;
            "## ["*)
                in_unreleased=0
                continue
                ;;
        esac
        [ "$in_unreleased" -eq 1 ] || continue
        if [[ "$line" =~ ${CHANGELOG_FORBIDDEN_BULLET_RE} ]]; then
            action_error "CHANGELOG.md [Unreleased] bullet is not user-visible (issue #722: no test/CI entries): $line"
        fi
    done < <(tr -d '\r' < "$file")
}

# [Unreleased] entries must each stay on one physical line (issue #2059):
# manual wrapping splits release notes and makes entries harder to scan.
# Released sections are frozen history and are cleaned in bounded batches.
validate_unreleased_single_line_layout() {
    local file="CHANGELOG.md"
    local in_unreleased=0
    local line_number=0
    local line
    while IFS= read -r line; do
        line_number=$((line_number + 1))
        case "$line" in
            "## [Unreleased]")
                in_unreleased=1
                continue
                ;;
            "## ["*)
                in_unreleased=0
                continue
                ;;
        esac
        [ "$in_unreleased" -eq 1 ] || continue
        if [[ "$line" =~ ^[[:space:]]*$ ]]; then
            continue
        fi
        case "$line" in
            "### "*|"- "*)
                continue
                ;;
        esac
        action_error "CHANGELOG.md [Unreleased] line $line_number must stay on one line (no wrapped text): $line"
    done < <(tr -d '\r' < "$file")
}

validate_changelog
validate_unreleased_user_visibility
validate_unreleased_single_line_layout

# ---------------------------------------------------------------------------
# 3) Protocol quick-reference anti-drift checks
# ---------------------------------------------------------------------------
validate_protocol_stale_tokens() {
    local file="$1"
    if [ ! -f "$file" ]; then
        action_error "Missing required file: $file"
        return
    fi

    # Removed/stale names from older protocol revisions.
    local stale
    for stale in "server_version" "CreateRoom" "SetReady" "RoomCreated" "AuthorityGranted"; do
        if grep -q "$stale" "$file"; then
            action_error "$file still references stale protocol token '$stale'"
        fi
    done

}

validate_protocol_authenticated_payload_shape() {
    local file="$1"
    if [ ! -f "$file" ]; then
        action_error "Missing required file: $file"
        return
    fi

    if ! grep -q '"app_name"' "$file"; then
        action_error "$file must include Authenticated payload field 'app_name'"
    fi
    if ! grep -q '"rate_limits"' "$file"; then
        action_error "$file must include Authenticated payload field 'rate_limits'"
    fi
}

validate_protocol_sample_reference() {
    local markdown_file="$1"
    local sample_reference="$2"
    if [ ! -f "$markdown_file" ]; then
        action_error "Missing required file: $markdown_file"
        return
    fi

    if ! grep -Fq "$sample_reference" "$markdown_file"; then
        action_error "$markdown_file must reference canonical protocol sample: $sample_reference (derived from PROTOCOL_SAMPLE_FILES in scripts/check-doc-consistency.sh)"
    fi
}

validate_rust_client_game_data_formats() {
    local file="docs/guides/rust-client.md"
    if [ ! -f "$file" ]; then
        action_error "Missing required file: $file"
        return
    fi

    local enum_count
    enum_count=$(grep -c 'pub enum GameDataEncoding' "$file" || true)
    if [ "$enum_count" -eq 0 ]; then
        action_error "$file must define GameDataEncoding in its Rust samples"
        return
    fi

    local diagnostics
    diagnostics=$(awk '
        /pub enum GameDataEncoding[[:space:]]*\{/ {
            in_enum = 1
            depth = 1
            block += 1
            has_json = 0
            has_message_pack = 0
            has_opt_in_binary = 0
            next
        }
        in_enum {
            if ($0 ~ /^[[:space:]]*[A-Z][A-Za-z0-9_]*[[:space:],]*$/) {
                line = $0
                sub(/^[[:space:]]*/, "", line)
                sub(/[[:space:],]*$/, "", line)
                if (line == "Json") {
                    has_json = 1
                } else if (line == "MessagePack") {
                    has_message_pack = 1
                } else if (line == "Rkyv" || line == "Protobuf") {
                    has_opt_in_binary = 1
                }
            }

            text = $0
            opens = gsub(/\{/, "{", text)
            text = $0
            closes = gsub(/\}/, "}", text)
            depth += opens - closes
            if (depth <= 0) {
                # Issue #627: Rkyv/Protobuf are opt-in server knobs, so a
                # client guide may list them only alongside the defaults that
                # every server advertises (Json + MessagePack).
                if (!has_json) {
                    print "GameDataEncoding sample " block " must include Json"
                }
                if (!has_message_pack) {
                    print "GameDataEncoding sample " block " must include MessagePack"
                }
                if (has_opt_in_binary && (!has_json || !has_message_pack)) {
                    print "GameDataEncoding sample " block " must not list opt-in Rkyv or Protobuf without the default Json and MessagePack variants"
                }
                in_enum = 0
            }
        }
    ' "$file")

    while IFS= read -r diagnostic; do
        if [ -n "$diagnostic" ]; then
            action_error "$file $diagnostic"
        fi
    done <<< "$diagnostics"
}

PROTOCOL_SAMPLE_V2_CLIENT=".llm/code-samples/protocol/v2-client-messages.jsonl"
PROTOCOL_SAMPLE_V2_SERVER=".llm/code-samples/protocol/v2-server-messages.jsonl"
PROTOCOL_SAMPLE_FILES=(
    "$PROTOCOL_SAMPLE_V2_CLIENT"
    "$PROTOCOL_SAMPLE_V2_SERVER"
    ".llm/code-samples/protocol/v3-client-messages.jsonl"
    ".llm/code-samples/protocol/v3-server-messages.jsonl"
)

validate_protocol_stale_tokens "README.md"
validate_protocol_stale_tokens ".llm/context.md"

for sample_file in "${PROTOCOL_SAMPLE_FILES[@]}"; do
    validate_protocol_stale_tokens "$sample_file"
done

validate_protocol_authenticated_payload_shape "$PROTOCOL_SAMPLE_V2_SERVER"
validate_rust_client_game_data_formats

for sample_file in "${PROTOCOL_SAMPLE_FILES[@]}"; do
    validate_protocol_sample_reference "docs/protocol.md" "$sample_file"
    validate_protocol_sample_reference ".llm/context.md" "${sample_file#.llm/}"
done

# ---------------------------------------------------------------------------
# 4) Changelog-required gate for non-internal changed files
# ---------------------------------------------------------------------------

# Test-module-only diff detection: a non-internal Rust file whose changed
# lines all sit inside the file-final test module carries only unit-test
# work. Tests and their seams never change user-visible behavior, so they
# never warrant a changelog entry (issue #722: the changelog records
# user-visible changes only). The exemption requires the file-final layout
# convention on BOTH sides of the diff: the last top-level `#[cfg(test)]`
# marker opens the test module and no top-level item follows it. Additions
# are keyed on the new-file marker; deletions are keyed on the old-file
# marker, and a base file whose items continue past the module forfeits the
# exemption — deleting that trailing production code is a production change.
file_diff_is_test_only() {
    local path="$1"
    case "$path" in
        *.rs) ;;
        *)
            return 1
            ;;
    esac

    local diff_cmd old_content_cmd new_content_cmd
    case "$CHANGED_MODE" in
        staged)
            diff_cmd=(git diff --cached -U0 -- "$path")
            # Hunks and content must describe the same trees: the index
            # against HEAD.
            new_content_cmd=(git show ":$path")
            old_content_cmd=(git show "HEAD:$path")
            ;;
        explicit)
            # Without a diff base (ad-hoc local invocations, fixtures) the
            # changed-file mode cannot see hunks; fall back to treating the
            # file as production. An "A...B" pair diffs from the merge base,
            # so the old-content read must use that merge base, not A's tip.
            [ -n "$DIFF_BASE" ] || return 1
            diff_cmd=(git diff "$DIFF_BASE" -U0 -- "$path")
            local old_rev="$DIFF_BASE"
            new_content_cmd=(cat "$path")
            if [[ "$DIFF_BASE" == *"..."* ]]; then
                local left_rev="${DIFF_BASE%%...*}" right_rev="${DIFF_BASE##*...}"
                old_rev="$(git merge-base "${left_rev:-HEAD}" "${right_rev:-HEAD}" 2>/dev/null || true)"
                new_content_cmd=(git show "${right_rev:-HEAD}:$path")
            elif [[ "$DIFF_BASE" == *".."* ]]; then
                old_rev="${DIFF_BASE%%..*}"
                local right_rev="${DIFF_BASE##*..}"
                old_rev="${old_rev:-HEAD}"
                new_content_cmd=(git show "${right_rev:-HEAD}:$path")
            fi
            [ -n "$old_rev" ] || return 1
            old_content_cmd=(git show "${old_rev}:$path")
            ;;
        *)
            return 1
            ;;
    esac

    local diff_output
    diff_output="$("${diff_cmd[@]}" 2>/dev/null || true)"
    [ -n "$diff_output" ] || return 1
    # File mode changes are production changes even when all text edits are docs.
    if grep -Eq '^(old|new) mode ' <<< "$diff_output"; then
        return 1
    fi
    grep -q '^@@ ' <<< "$diff_output" || return 1

    local new_content old_content
    new_content="$("${new_content_cmd[@]}" 2>/dev/null || true)"
    old_content="$("${old_content_cmd[@]}" 2>/dev/null || true)"
    [ -n "$new_content" ] || return 1
    [ -n "$old_content" ] || return 1

    if printf '%s\0%s' "$old_content" "$new_content" | pwsh -NoLogo -NoProfile -NonInteractive -File \
        "$(dirname "${BASH_SOURCE[0]}")/check-rust-documentation.ps1"; then
        return 0
    fi

    # File-final layout convention: the last top-level `#[cfg(test)]` marker
    # opens the test module and no top-level item follows it. Between the
    # marker and the module, blank lines, attributes, and comments may
    # appear. After the module opens, only blank lines, indented lines, and
    # closing punctuation may continue at column 0 — anything else (a later
    # item, keyword- or macro-led) means the module is not file-final and
    # the file forfeits the exemption.
    content_layout_marker_line() {
        local content="$1"
        local marker_line
        marker_line="$(grep -n '^#\[cfg(test)\][[:space:]]*$' <<< "$content" | tail -n 1 | cut -d: -f1 || true)"
        [ -n "$marker_line" ] || return 1

        local saw_module=0
        local line_number=0
        local line
        while IFS= read -r line || [ -n "$line" ]; do
            line_number=$((line_number + 1))
            [ "$line_number" -gt "$marker_line" ] || continue
            if [ "$saw_module" -eq 0 ]; then
                case "$line" in
                    ""|" "*|"#"*|"//"*|"/*"|"*"*)
                        continue
                        ;;
                    mod\ *)
                        saw_module=1
                        continue
                        ;;
                    *)
                        return 1
                        ;;
                esac
            else
                case "$line" in
                    ""|" "*|"}"*|")"*|";"*|"//"*|"/*"|"*"*|"#"*)
                        continue
                        ;;
                    *)
                        return 1
                        ;;
                esac
            fi
        done <<< "$content"
        [ "$saw_module" -eq 1 ] || return 1
    }

    content_layout_marker_line "$new_content" || return 1

    # The old side keys the deletion rule. When the base file had a test
    # module, it must also satisfy the file-final convention and deletions
    # are keyed on the old marker. When it had none, there is no test region
    # to delete from and every non-blank deletion is a production change.
    local old_marker_line
    old_marker_line="$(grep -n '^#\[cfg(test)\][[:space:]]*$' <<< "$old_content" | tail -n 1 | cut -d: -f1 || true)"
    if [ -n "$old_marker_line" ]; then
        content_layout_marker_line "$old_content" || return 1
    fi

    # Any non-blank changed line outside the test-module region keeps the
    # file in scope: additions are keyed on the new-file marker, deletions
    # on the old-file marker. Walk the hunk bodies tracking absolute line
    # numbers (each "@@ -o[,n] +s[,len] @@" header reports the first body
    # line on both sides), so a hunk that merely begins with the blank
    # separators ahead of an added test module still qualifies while any
    # production edit refuses.
    local marker_line
    marker_line="$(grep -n '^#\[cfg(test)\][[:space:]]*$' <<< "$new_content" | tail -n 1 | cut -d: -f1 || true)"
    [ -n "$marker_line" ] || return 1

    local new_line=0 old_line=0
    local in_diff=0
    local changed_line content
    while IFS= read -r changed_line; do
        case "$changed_line" in
            "@@"*)
                [[ "$changed_line" =~ -([0-9]+) ]] || return 1
                old_line="${BASH_REMATCH[1]}"
                [[ "$changed_line" =~ \+([0-9]+) ]] || return 1
                new_line="${BASH_REMATCH[1]}"
                in_diff=1
                continue
                ;;
            *)
                [ "$in_diff" -eq 1 ] || continue
                ;;
        esac
        case "$changed_line" in
            "\\"*)
                # "\ No newline at end of file"
                continue
                ;;
            "+"*)
                content="${changed_line#+}"
                if [ -n "${content//[[:space:]]/}" ] && [ "$new_line" -lt "$marker_line" ]; then
                    return 1
                fi
                new_line=$((new_line + 1))
                ;;
            "-"*)
                content="${changed_line#-}"
                if [ -n "${content//[[:space:]]/}" ]; then
                    if [ -z "$old_marker_line" ]; then
                        # The base file had no test module: every deletion
                        # removes production code.
                        return 1
                    fi
                    if [ "$old_line" -lt "$old_marker_line" ]; then
                        return 1
                    fi
                fi
                old_line=$((old_line + 1))
                ;;
            "")
                new_line=$((new_line + 1))
                old_line=$((old_line + 1))
                ;;
        esac
    done <<< "$diff_output"
    return 0
}

# Internal path patterns for changelog gate: paths that never require a CHANGELOG entry.
# The dep-detect step in .github/workflows/ci.yml uses a superset of these patterns
# (adding Cargo.toml and CHANGELOG.md) to skip changelog checks for dependency bumps.
# Cargo.lock is internal here (lockfile-only changes need no changelog), while
# Cargo.toml and CHANGELOG.md are non-internal (they warrant a changelog entry).
is_internal_path() {
    local path="$1"
    case "$path" in
        .github/*|.githooks/*|.devcontainer/*|.config/*|.vscode/*|.claude/*)
            return 0
            ;;
        scripts/*|tests/*|test-fixtures/*|formal/*|.llm/*|target/*|progress/*|tools/repo-checks/*)
            return 0
            ;;
        clients/browser/src/*.test.ts|clients/browser/scripts/test.mjs)
            return 0
            ;;
        clients/browser/tests/*|clients/native/tests/*|clients/fortress/tests/*|clients/fortress-wasm/tests/*)
            return 0
            ;;
        benches/encoding/*)
            return 0
            ;;
        # Standalone compatibility fixture sources (both packages publish = false).
        clients/fortress/src/*|clients/fortress-wasm/src/*|clients/fortress-wasm/harness.mjs|clients/fortress-wasm/project/main.gd|clients/fortress-wasm/README.md)
            return 0
            ;;
        # Standalone fixture lockfiles do not affect the release graph.
        clients/native/Cargo.lock|clients/fortress/Cargo.lock|clients/fortress-wasm/Cargo.lock|fuzz/Cargo.lock)
            return 0
            ;;
        third_party/rtc-sctp/Cargo.lock|third_party/rtc/Cargo.lock|third_party/webrtc/Cargo.lock)
            return 0
            ;;
        src/*_tests.rs|src/*_test.rs|src/*/tests.rs|clients/native/src/*_tests.rs|clients/native/src/*_test.rs|clients/native/src/*/tests.rs)
            return 0
            ;;
        third_party/rtc-sctp/src/*_tests.rs|third_party/rtc-sctp/src/*_test.rs|third_party/rtc-sctp/src/*/tests.rs|third_party/rtc/src/*_tests.rs|third_party/rtc/src/*_test.rs|third_party/rtc/src/*/tests.rs|third_party/webrtc/src/*_tests.rs|third_party/webrtc/src/*_test.rs|third_party/webrtc/src/*/tests.rs)
            return 0
            ;;
        docs/ci-cd-*|docs/test-*|docs/git-hooks-*|docs/hooks-*|docs/pre-commit-*|docs/development.md|docs/development/*|docs/releasing.md|docs/adr/msrv-consistency-enforcement.md)
            return 0
            ;;
        Cargo.lock|package.json|package-lock.json|PLAN.md|AGENTS.md|CLAUDE.md|pre-push.txt|pre-commit.txt|logs_*.zip)
            return 0
            ;;
        .markdownlint*|.rumdl.toml|.rumdl-version|.lychee.toml|.lycheecache|.typos.toml|.yamllint.yml)
            return 0
            ;;
        .gitignore|.dockerignore)
            return 0
            ;;
        clippy.toml|deny.toml|tarpaulin.toml|rust-toolchain.toml|mkdocs.yml|requirements-docs.txt|pyproject.toml|uv.lock)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

collect_changed_files() {
    if [ "$CHANGED_MODE" = "staged" ]; then
        CHANGED_FILES=()
        while IFS= read -r changed_file; do
            CHANGED_FILES+=("$changed_file")
        done < <(git diff --cached --name-only --diff-filter=ACMRTUXB)
    fi
}

collect_changed_files

if [ "$SKIP_CHANGELOG_GATE" -eq 1 ]; then
    action_info "Changelog gate skipped (--skip-changelog-gate)"
elif [ "$CHANGED_MODE" != "none" ]; then
    action_info "Evaluating changelog gate for changed files mode: $CHANGED_MODE"

    local_has_changelog=0
    for path in ${CHANGED_FILES[@]+"${CHANGED_FILES[@]}"}; do
        if [ "$path" = "CHANGELOG.md" ]; then
            local_has_changelog=1
            break
        fi
    done

    declare -a NON_INTERNAL_CHANGED=()
    declare -a REFACTOR_PATHS=()
    for path in ${CHANGED_FILES[@]+"${CHANGED_FILES[@]}"}; do
        if [ "$path" = ".github/internal-refactor.json" ]; then
            refactor_mode="Comparison"
            [ "$CHANGED_MODE" = "staged" ] && refactor_mode="Staged"
            if refactor_output=$(pwsh -NoLogo -NoProfile -NonInteractive -File \
                scripts/check-internal-refactor.ps1 -Mode "$refactor_mode" -DiffBase "$DIFF_BASE"); then
                while IFS= read -r refactor_path; do
                    [ -z "$refactor_path" ] || REFACTOR_PATHS+=("$refactor_path")
                done <<< "$refactor_output"
            else
                action_error "Invalid internal-refactor declaration"
            fi
            break
        fi
    done
    local_exempted_test_only=0
    for path in ${CHANGED_FILES[@]+"${CHANGED_FILES[@]}"}; do
        [ -z "$path" ] && continue
        [ "$path" = "CHANGELOG.md" ] && continue
        if is_internal_path "$path"; then
            continue
        fi
        declared_refactor=0
        for refactor_path in ${REFACTOR_PATHS[@]+"${REFACTOR_PATHS[@]}"}; do
            [ "$refactor_path" != "$path" ] || declared_refactor=1
        done
        [ "$declared_refactor" -eq 0 ] || continue
        if file_diff_is_test_only "$path"; then
            local_exempted_test_only=$((local_exempted_test_only + 1))
            continue
        fi
        NON_INTERNAL_CHANGED+=("$path")
    done

    if [ "${#NON_INTERNAL_CHANGED[@]}" -gt 0 ] && [ "$local_has_changelog" -ne 1 ]; then
        action_error "Detected non-internal changes without CHANGELOG.md update:"
        for path in "${NON_INTERNAL_CHANGED[@]}"; do
            # Format note: "  - path  (reason)" prefix is used by
            # tests/doc_consistency_script_tests.rs must_not_contain assertions
            # to distinguish error-listed files from diagnostic help text.
            echo "  - $path  (not matched by is_internal_path)"
        done
        echo ""
        echo "See is_internal_path() in scripts/check-doc-consistency.sh for internal path patterns."
        echo ""
        echo "Add a Keep a Changelog entry under '## [Unreleased]' for user-facing impact."
        echo "For reviewed internal changes such as dev-only allocation probes, declare the exact"
        echo "before and after blobs in .github/internal-refactor.json."
        echo "See docs/development.md#internal-refactors-without-release-notes."
        echo "Rust diffs confined to a file's trailing test module (every changed line inside"
        echo "the module, on both sides of the diff) classify as internal and need no entry;"
        echo "pass --diff-base in changed-files mode so the gate can see hunks."
    elif [ "${#NON_INTERNAL_CHANGED[@]}" -gt 0 ]; then
        action_ok "CHANGELOG.md updated alongside non-internal changes"
    elif [ "$local_exempted_test_only" -gt 0 ]; then
        action_ok "Non-internal changes are test-module-only; no CHANGELOG.md entry required"
    else
        action_ok "No non-internal changed files detected for changelog gate"
    fi
fi

echo
if [ "$ERRORS" -gt 0 ]; then
    if [ "$VERSION_DRIFT" -ne 0 ]; then
        action_info "Crate version drift detected. Cargo.toml [package].version is the single source of truth."
        action_info "The Signal Fish pre-commit hook auto-syncs these docs on commit; to fix the working tree now run:"
        action_info "  pwsh -NoLogo -NoProfile -NonInteractive -File scripts/hooks/pre-commit.ps1 -Worktree"
    fi
    action_error "Doc consistency checks failed with $ERRORS error(s) and $WARNINGS warning(s)"
    exit 1
fi

if [ "$WARNINGS" -gt 0 ]; then
    action_warn "Doc consistency checks passed with $WARNINGS warning(s)"
else
    action_ok "Doc consistency checks passed"
fi

exit 0
