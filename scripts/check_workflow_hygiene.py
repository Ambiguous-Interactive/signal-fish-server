#!/usr/bin/env python3
"""Validate GitHub Actions workflow files for common misconfigurations.

The shell entrypoint ``scripts/check-workflow-hygiene.sh`` keeps the public
interface. This module owns discovery, checks, diagnostics, and exit codes.
Python 3.10 or newer is required.

Checks:
    1. Language-specific cache setup matches the project type.
    2. Nightly Rust toolchains are not stale.
    3. Workflows document their nightly toolchain.
    4. Workflow self-validation infrastructure exists.
    5. Dependency audit workflows exist.
    6. Jobs define timeouts.
    7. Workflow files end with a newline.
    8. Remote action references use explicit version tags.
    9. Cargo commands use ``--locked`` where supported.
    10. Automation does not run unpinned external tooling.
    11. Workflows do not use moving Rust toolchain aliases.
    12. Windows jobs use ``shell: bash`` for Bash syntax.
    13. Docker publish metadata is derived from the repository owner.
    14. ``rust-cache`` steps in pull-request workflows gate cache writes.

Exit codes:
    0 = all checks passed, or warnings only
    1 = one or more critical errors
"""

from __future__ import annotations

import calendar
import datetime as dt
import os
import re
import subprocess
import sys
from collections.abc import Iterator, Sequence
from dataclasses import dataclass, field
from pathlib import Path

EXIT_OK = 0
EXIT_VIOLATION = 1

WORKFLOW_PATTERNS = (".github/workflows/*.yml", ".github/workflows/*.yaml")
DOCKER_PUBLISH_WORKFLOW = ".github/workflows/docker-publish.yml"

NIGHTLY_STALENESS_WARN_DAYS = 180
NIGHTLY_STALENESS_ERROR_DAYS = 365

# Commands that are exempt from the --locked requirement:
#   - cargo audit: reads Cargo.lock directly and does not support --locked
#   - cargo fmt: formatter only, does not resolve dependencies
#   - cargo publish: intentionally resolves from the registry
#   - cargo install: installs tools, not the project
#   - cargo machete: static Cargo.toml analysis
#   - cargo sbom: cargo-sbom does not support --locked
#   - cargo clean: output-only
#   - cargo init/new/search/login/owner/yank: registry or scaffolding commands
#   - cargo bench: benchmarking, not a correctness gate
#   - cargo fuzz: cargo-fuzz rejects --locked on `cargo fuzz run`
# cargo-mutants is not exempt: it forwards --locked through --cargo-arg.
LOCKED_EXEMPT_COMMANDS = (
    "audit|fmt|publish|install|machete|sbom|clean|init|new|search|login|owner|yank|"
    "bench|fuzz"
)

PIP_CACHE = re.compile(r"^\s*cache\s*:\s*['\"]?pip['\"]?(\s*(#.*)?)?$")
NPM_CACHE = re.compile(r"^\s*cache\s*:\s*['\"]?(?:npm|yarn)['\"]?(\s*(#.*)?)?$")
NIGHTLY_DATE = re.compile(r"toolchain:\s*nightly-(\d{4})-(\d{2})-(\d{2})")
NIGHTLY_DOCUMENTATION = re.compile(
    r"[Nn]ightly.*[Vv]ersion|[Ll]ast [Uu]pdated|[Uu]pdate [Cc]riteria|"
    r"[Nn]ightly [Tt]oolchain [Ss]trategy"
)
USES_KEY = re.compile(r"^[ \t-]*uses:[ \t]*([^#\s]+)")
ACTION_NAME = re.compile(r"^[^/]+/[^/]+(?:/[^/]+)*$")
SHARED_REVIEW_WORKFLOW = re.compile(
    r"^Ambiguous-Interactive/review-tools/\.github/workflows/"
    r"(?:openai-review|agent-metrics)\.yml$"
)
COMMIT_REF = re.compile(r"^[0-9a-f]{40}$")
MOVING_REFS = frozenset({"stable", "beta", "nightly", "main", "master", "latest"})
VERSION_REF = re.compile(r"^v[0-9][0-9A-Za-z.+-]*$")

NPX_INVOCATION = re.compile(r"^\s*npx(?:\s|$)|[;&|]\s*npx(?:\s|$)")
LATEST_IMAGE_REF = re.compile(
    r"[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)+:[Ll][Aa][Tt][Ee][Ss][Tt]"
)
MOVING_TOOLCHAIN_ALIAS = re.compile(
    r"^\s*toolchain:\s*[\"']?(?:stable|beta|nightly)[\"']?\s*$"
)
PULL_REQUEST_TRIGGER = re.compile(
    r"^[ \t]*pull_request:[ \t]*$"
    r"|^[ \t]*-[ \t]*pull_request(?:[ \t]|$)"
    r"|^[ \t]*on:[ \t]*pull_request(?:[ \t]|$)"
    r"|^[ \t]*on:[ \t]*\[[^]]*pull_request",
    re.MULTILINE,
)
CARGO_INVOCATION = re.compile(r"(?:^|[\s(){}|&;])cargo\s(?:\+[^\s]+\s+)?([a-z-]+)")
CARGO_VERSION_PROBE = re.compile(
    r"(?:^|\s)cargo\s+(?:\+[^\s]+\s+)?(?:-V|--version|version)(?:\s|$)"
)
CARGO_SUBCOMMAND_VERSION_PROBE = re.compile(
    r"(?:^|\s)cargo\s+(?:\+[^\s]+\s+)?[a-z-]+\s+(?:-V|--version)(?:\s|$)"
)
SAVE_IF_EVENT_GATE = r"github\.event_name!=(?:'pull_request'|\"pull_request\")"
SAVE_IF_REPO_GATE = (
    r"github\.event\.pull_request\.head\.repo\.full_name==github\.repository"
)
SAVE_IF_GATE = re.compile(
    rf"^\(?(?:{SAVE_IF_EVENT_GATE}\|\|{SAVE_IF_REPO_GATE}"
    rf"|{SAVE_IF_REPO_GATE}\|\|{SAVE_IF_EVENT_GATE})\)?$"
)
BASH_SYNTAX = (
    re.compile(r"\$\(|\$\{|\[\[|;;|>&[0-9]"),
    re.compile(r"if\s.*;.*then", re.DOTALL),
    re.compile(r"esac"),
    re.compile(r"set -[euo]"),
    re.compile(r"\|\s*(?:grep|sed|awk) "),
    re.compile(r"/dev/null"),
)


def _color(code: str) -> str:
    """Return an ANSI color code only when stdout is a terminal."""
    return code if sys.stdout.isatty() else ""


RED = _color("\033[0;31m")
GREEN = _color("\033[0;32m")
YELLOW = _color("\033[1;33m")
BLUE = _color("\033[0;34m")
NC = _color("\033[0m")


@dataclass
class Reporter:
    """Collect diagnostics and the section counters."""

    errors: int = 0
    warnings: int = 0

    def error(self, message: str) -> None:
        self.errors += 1
        print(f"{RED}[ERROR]{NC} {message}")

    def warn(self, message: str) -> None:
        self.warnings += 1
        print(f"{YELLOW}[WARN]{NC} {message}")

    def info(self, message: str) -> None:
        print(f"{BLUE}[INFO]{NC} {message}")

    def success(self, message: str) -> None:
        print(f"{GREEN}[OK]{NC} {message}")


@dataclass
class RemoteActionSite:
    """Sites that reference one remote action key."""

    sites: list[str] = field(default_factory=list)


def _read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8", errors="replace")


def _read_lines(path: Path) -> list[str]:
    """Split only at source line endings, like the shell ``read`` loop."""
    text = _read_text(path).replace("\r\n", "\n")
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    return lines


def _indent_level(line: str) -> int:
    return len(line) - len(line.lstrip(" \t"))


def _leading_spaces(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _trim(value: str) -> str:
    return value.strip(" \t")


def _remove_leading_whitespace(value: str, count: int) -> str:
    index = 0
    while index < count and index < len(value) and value[index] in " \t":
        index += 1
    return value[index:]


def _run_git(
    args: Sequence[str], timeout: float = 15.0
) -> subprocess.CompletedProcess[bytes] | None:
    """Run git through bash so fixture PATH shims behave on every platform."""
    try:
        return subprocess.run(
            ["bash", "-c", 'exec git "$@"', "--", *args],
            capture_output=True,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None


def _git_text(args: Sequence[str], timeout: float = 15.0) -> str | None:
    result = _run_git(args, timeout=timeout)
    if result is None or result.returncode != 0:
        return None
    # Command substitution removes trailing newlines, not path spaces.
    return result.stdout.decode("utf-8", "replace").rstrip("\n")


def _git_available() -> bool:
    try:
        result = subprocess.run(
            ["bash", "-c", "command -v git"],
            capture_output=True,
            check=False,
        )
    except OSError:
        return False
    return result.returncode == 0


def _repo_root() -> Path:
    root = _git_text(["rev-parse", "--show-toplevel"])
    return Path(root) if root else Path(".")


def _workflows() -> list[Path]:
    found: list[Path] = []
    for pattern in WORKFLOW_PATTERNS:
        for path in sorted(Path().glob(pattern)):
            # Shell globs skip dot-prefixed entries; pathlib globs do not.
            if path.is_file() and not path.name.startswith("."):
                found.append(path)
    return found


def _git_ls_files(pattern: str) -> list[str]:
    result = _run_git(["ls-files", "-z", "--", pattern])
    if result is None or result.returncode != 0:
        return []
    return [
        item for item in result.stdout.decode("utf-8", "replace").split("\0") if item
    ]


def _is_truthy(value: str) -> bool:
    return value in {"1", "true", "TRUE", "yes", "YES", "on", "ON"}


def _one_month_ago(today: dt.date) -> dt.date:
    year = today.year
    month = today.month - 1
    if month == 0:
        year -= 1
        month = 12
    day = min(today.day, calendar.monthrange(year, month)[1])
    return dt.date(year, month, day)


def build_allowed_first_party_image_refs() -> list[str]:
    """Return the first-party image references that may use ``:latest``."""
    allowed = [
        "ghcr.io/ambiguous-interactive/signal-fish-server",
        "ambiguous-interactive/signal-fish-server",
        "ghcr.io/ambiguousinteractive/signal-fish-server",
        "ambiguousinteractive/signal-fish-server",
    ]
    remote_url = _git_text(["remote", "get-url", "origin"])
    if remote_url:
        slug = _github_slug(remote_url)
        if slug is not None:
            owner, repo = slug
            allowed.extend(
                [
                    f"ghcr.io/{owner.lower()}/{repo.lower()}",
                    f"{owner.lower()}/{repo.lower()}",
                ]
            )
    return list(dict.fromkeys(allowed))


def _github_slug(remote_url: str) -> tuple[str, str] | None:
    match = re.fullmatch(
        r"git@github\.com:([^/]+)/([^/.]+?)(?:\.git)?", remote_url
    ) or re.fullmatch(r"https?://github\.com/([^/]+)/([^/.]+?)(?:\.git)?", remote_url)
    if match is None:
        return None
    return match.group(1), match.group(2)


def _is_allowed_first_party_latest_image(
    image_ref: str, allowed: Sequence[str]
) -> bool:
    return image_ref in allowed


def check_language_caches(reporter: Reporter) -> None:
    """Reject cache configuration for languages the project does not use."""
    reporter.info("Checking for language-specific caching mismatches...")

    is_rust = Path("Cargo.toml").is_file()
    is_python = any(
        Path(manifest).is_file()
        for manifest in (
            "requirements.txt",
            "requirements-docs.txt",
            "Pipfile",
            "pyproject.toml",
        )
    )
    is_node = Path("package.json").is_file()
    if not is_node:
        is_node = any(Path(path).is_file() for path in _git_ls_files("*/package.json"))

    reporter.info("Project type detection:")
    reporter.info(f"  Rust: {str(is_rust).lower()}")
    reporter.info(f"  Python: {str(is_python).lower()}")
    reporter.info(f"  Node: {str(is_node).lower()}")
    print()

    local_errors = 0
    for workflow in _workflows():
        lines = _read_lines(workflow)
        if not is_python and any(PIP_CACHE.search(line) for line in lines):
            reporter.error(
                f"{workflow.name}: Uses Python pip cache but no Python project "
                "files found"
            )
            reporter.error(
                "  Remove 'cache: pip' or add comment explaining why it's needed"
            )
            local_errors += 1
        if not is_node and any(NPM_CACHE.search(line) for line in lines):
            reporter.error(
                f"{workflow.name}: Uses Node cache but no package.json found"
            )
            reporter.error(
                "  Remove cache configuration or add comment explaining why it's needed"
            )
            local_errors += 1

    if local_errors == 0:
        reporter.success("No language-specific caching mismatches found")
    print()


def check_nightly_staleness(reporter: Reporter) -> None:
    """Warn or fail when a pinned nightly toolchain is old."""
    reporter.info("Checking for stale nightly Rust toolchains...")
    today = dt.date.today()
    for workflow in _workflows():
        for line in _read_lines(workflow):
            match = NIGHTLY_DATE.search(line)
            if match is None:
                continue
            date_text = f"{match.group(1)}-{match.group(2)}-{match.group(3)}"
            try:
                nightly_date = dt.date.fromisoformat(date_text)
            except ValueError:
                reporter.warn(
                    f"{workflow.name}: Could not parse nightly date: {date_text}"
                )
                continue

            # Match the shell's integer division, which truncates toward zero.
            now_epoch = dt.datetime.now().timestamp()
            midnight_epoch = dt.datetime.combine(nightly_date, dt.time.min).timestamp()
            age_days = int((now_epoch - midnight_epoch) / 86400)
            reporter.info(
                f"{workflow.name}: nightly-{date_text} is {age_days} days old"
            )
            suggestion = _one_month_ago(today).isoformat()
            if age_days > NIGHTLY_STALENESS_ERROR_DAYS:
                reporter.error(
                    f"{workflow.name}: Nightly toolchain is over 1 year old "
                    f"({age_days} days)"
                )
                reporter.error(f"  Update toolchain to nightly-{suggestion}")
                reporter.error(
                    "  See .llm/skills/msrv-management/SKILL.md for update procedure"
                )
            elif age_days > NIGHTLY_STALENESS_WARN_DAYS:
                reporter.warn(
                    f"{workflow.name}: Nightly toolchain is over 6 months old "
                    f"({age_days} days)"
                )
                reporter.warn(f"  Consider updating to nightly-{suggestion}")
            else:
                reporter.success(
                    f"{workflow.name}: Nightly toolchain is recent (< 6 months old)"
                )
    print()


def check_nightly_documentation(reporter: Reporter) -> None:
    """Require an explanatory comment near a nightly toolchain declaration."""
    reporter.info("Checking for nightly toolchain documentation...")
    for workflow in _workflows():
        lines = _read_lines(workflow)
        if not any("toolchain: nightly" in line for line in lines):
            continue
        documented = any(NIGHTLY_DOCUMENTATION.search(line) for line in lines[:80])
        if documented:
            reporter.success(f"{workflow.name}: Nightly toolchain is documented")
        else:
            reporter.warn(
                f"{workflow.name}: Uses nightly toolchain but lacks documentation"
            )
            reporter.warn(
                "  Add comment explaining why nightly is needed and when to update it"
            )
            reporter.warn(
                "  See .github/workflows/unused-deps.yml for example documentation"
            )
    print()


def check_self_validation(reporter: Reporter) -> None:
    """Require actionlint, yamllint, and shellcheck coverage."""
    reporter.info("Checking for workflow self-validation...")
    has_actionlint = Path(".github/workflows/actionlint.yml").is_file()
    has_yaml_lint = Path(".github/workflows/yaml-lint.yml").is_file()
    has_shellcheck = any(
        "shellcheck" in _read_text(workflow) for workflow in _workflows()
    )

    if has_actionlint:
        reporter.success("actionlint workflow found (.github/workflows/actionlint.yml)")
    else:
        reporter.warn("No actionlint workflow found")
        reporter.warn("  Consider adding actionlint to validate GitHub Actions syntax")

    if has_yaml_lint:
        reporter.success("YAML lint workflow found (.github/workflows/yaml-lint.yml)")
    else:
        reporter.warn("No YAML lint workflow found")
        reporter.warn("  Consider adding yamllint to validate YAML syntax")

    if has_shellcheck:
        reporter.success("Shellcheck found in workflows")
    else:
        reporter.warn("No shellcheck found in workflows")
        reporter.warn("  Consider adding shellcheck to validate inline shell scripts")
    print()


def check_dependency_audits(reporter: Reporter) -> None:
    """Report whether dependency audit workflows are present."""
    reporter.info("Checking for dependency audit workflows...")
    texts = [_read_text(workflow) for workflow in _workflows()]
    has_deny = any("cargo-deny" in text for text in texts)
    has_machete = any("cargo-machete" in text for text in texts)
    has_udeps = any("cargo-udeps" in text for text in texts)

    if has_deny:
        reporter.success("cargo-deny workflow found (security/license auditing)")
    else:
        reporter.warn("No cargo-deny workflow found")
        reporter.warn("  Consider adding cargo-deny for security and license auditing")

    if has_machete:
        reporter.success("cargo-machete workflow found (unused dependency detection)")
    else:
        reporter.warn("No cargo-machete workflow found")
        reporter.warn("  Consider adding cargo-machete to detect unused dependencies")

    if has_udeps:
        reporter.success(
            "cargo-udeps workflow found (advanced unused dependency detection)"
        )
    else:
        reporter.info("No cargo-udeps workflow found (optional)")
    print()


def check_timeouts(reporter: Reporter) -> None:
    """Warn when a workflow with jobs has no job timeout."""
    reporter.info("Checking for job timeouts...")
    workflows_without_timeout = 0
    for workflow in _workflows():
        lines = _read_lines(workflow)
        timeout_count = sum(1 for line in lines if "timeout-minutes:" in line)
        if any(line.startswith("jobs:") for line in lines) and timeout_count == 0:
            reporter.warn(
                f"{workflow.name}: No timeout-minutes found "
                "(consider adding to prevent hung jobs)"
            )
            workflows_without_timeout += 1
    if workflows_without_timeout == 0:
        reporter.success("All workflows have timeout configurations")
    print()


def check_trailing_newline(reporter: Reporter) -> None:
    """Require a final newline in every workflow file."""
    reporter.info("Checking workflow files for trailing newline...")
    missing = 0
    for workflow in _workflows():
        data = workflow.read_bytes()
        if not data:
            reporter.error(f"{workflow.name}: File is empty")
            missing += 1
            continue
        if data[-1:] != b"\n":
            reporter.error(f"{workflow.name}: Missing trailing newline at end of file")
            reporter.error(
                "  Fix: add a newline after the last line "
                "(yamllint rule: new-line-at-end-of-file)"
            )
            missing += 1
    if missing == 0:
        reporter.success("All workflow files have a trailing newline")
    print()


def _strip_surrounding_quotes(value: str) -> str:
    if value.endswith('"'):
        value = value[:-1]
    if value.startswith('"'):
        value = value[1:]
    if value.endswith("'"):
        value = value[:-1]
    if value.startswith("'"):
        value = value[1:]
    return value


def _shared_commit_has_version_tag(repo: str, commit: str) -> bool:
    result = _run_git(
        ["ls-remote", "--tags", f"https://github.com/{repo}.git", "refs/tags/v*"]
    )
    if result is None or result.returncode != 0:
        return False
    for line in result.stdout.decode("utf-8", "replace").splitlines():
        fields = line.split()
        if (
            len(fields) >= 2
            and fields[0] == commit
            and re.match(r"refs/tags/v[0-9]", fields[1])
        ):
            return True
    return False


def check_action_refs(reporter: Reporter) -> None:
    """Reject malformed, mutable, and commit-hash action references."""
    reporter.info("Checking GitHub Actions reference format policy...")
    valid_ref_count = 0
    hash_ref_count = 0
    floating_ref_count = 0
    invalid_ref_count = 0
    malformed_ref_count = 0
    missing_tag_ref_count = 0
    remote_sites: dict[str, RemoteActionSite] = {}

    for workflow in _workflows():
        for line_number, line in enumerate(_read_lines(workflow), start=1):
            match = USES_KEY.match(line)
            if match is None:
                continue
            value = _strip_surrounding_quotes(match.group(1).replace("\r", ""))
            if value.startswith("./") or value.startswith("docker://"):
                continue
            if "@" not in value:
                reporter.error(
                    f"{workflow.name}:{line_number}: Malformed remote action "
                    f"reference: {value}"
                )
                reporter.error(
                    "  Expected owner/repo@ref (for example actions/checkout@v6.0.3)."
                )
                malformed_ref_count += 1
                continue

            action_name, _, ref = value.partition("@")
            if not action_name or not ref:
                reporter.error(
                    f"{workflow.name}:{line_number}: Malformed remote action "
                    f"reference: {value}"
                )
                reporter.error(
                    "  Expected non-empty owner/repo and ref in owner/repo@ref."
                )
                malformed_ref_count += 1
                continue

            if ACTION_NAME.fullmatch(action_name) is None:
                reporter.error(
                    f"{workflow.name}:{line_number}: Malformed remote action "
                    f"reference: {value}"
                )
                reporter.error(
                    "  Expected owner/repo@ref (owner/repo may include an "
                    "optional action subpath)."
                )
                malformed_ref_count += 1
                continue

            if SHARED_REVIEW_WORKFLOW.fullmatch(action_name) and COMMIT_REF.fullmatch(
                ref
            ):
                valid_ref_count += 1
                key = f"Ambiguous-Interactive/review-tools@{ref}"
                remote_sites.setdefault(key, RemoteActionSite()).sites.append(
                    f"{workflow.name}:{line_number} {action_name}@{ref}"
                )
                continue

            if COMMIT_REF.fullmatch(ref):
                reporter.error(
                    f"{workflow.name}:{line_number}: Action uses commit hash ref "
                    f"(disallowed): {action_name}@{ref}"
                )
                hash_ref_count += 1
                continue

            if ref in MOVING_REFS:
                reporter.error(
                    f"{workflow.name}:{line_number}: Action uses moving "
                    f"channel/branch ref (disallowed): {action_name}@{ref}"
                )
                reporter.error(
                    "  Use an explicit version tag instead (for example @v2.5.0)."
                )
                floating_ref_count += 1
                continue

            if VERSION_REF.fullmatch(ref):
                valid_ref_count += 1
                parts = action_name.split("/")
                repo = f"{parts[0]}/{parts[1]}"
                key = f"{repo}@{ref}"
                remote_sites.setdefault(key, RemoteActionSite()).sites.append(
                    f"{workflow.name}:{line_number} {action_name}@{ref}"
                )
            else:
                reporter.error(
                    f"{workflow.name}:{line_number}: Action uses invalid ref "
                    f"format: {action_name}@{ref}"
                )
                reporter.error(
                    "  Allowed refs: vX, vX.Y, vX.Y.Z (optionally with "
                    "prerelease/build suffix)."
                )
                invalid_ref_count += 1

    if (
        hash_ref_count == 0
        and floating_ref_count == 0
        and invalid_ref_count == 0
        and malformed_ref_count == 0
    ):
        reporter.success(
            f"All {valid_ref_count} GitHub Actions use explicit version tags "
            "or approved shared workflow commits"
        )

    if _is_truthy(os.environ.get("SIGNAL_FISH_CHECK_ACTION_REF_TAGS", "0")):
        reporter.info("Checking GitHub Actions version tags exist upstream...")
        if not _git_available():
            reporter.error(
                "Cannot validate GitHub Actions tags because git is not available"
            )
        else:
            for key, site in remote_sites.items():
                action_repo, _, action_ref = key.partition("@")
                if COMMIT_REF.fullmatch(action_ref):
                    if not _shared_commit_has_version_tag(action_repo, action_ref):
                        reporter.error(
                            "Shared workflow commit has no version tag upstream: "
                            f"{action_repo}@{action_ref}"
                        )
                        missing_tag_ref_count += 1
                    continue

                tag_ref = f"refs/tags/{action_ref}"
                result = _run_git(
                    [
                        "ls-remote",
                        "--exit-code",
                        "--tags",
                        f"https://github.com/{action_repo}.git",
                        tag_ref,
                    ]
                )
                if result is None or result.returncode != 0:
                    reporter.error(
                        f"GitHub Actions tag does not exist upstream: "
                        f"{action_repo}@{action_ref}"
                    )
                    for referenced_at in site.sites:
                        reporter.error(f"  referenced at {referenced_at}")
                    missing_tag_ref_count += 1

            if missing_tag_ref_count == 0:
                reporter.success(
                    "All checked GitHub Actions version tags exist upstream"
                )
    else:
        reporter.info(
            "Skipping live GitHub Actions tag existence check "
            "(set SIGNAL_FISH_CHECK_ACTION_REF_TAGS=1 to enable)"
        )
    print()


def extract_run_blocks(lines: Sequence[str]) -> Iterator[tuple[int, str]]:
    """Yield ``(start_line, content)`` for each workflow ``run`` block."""
    in_run_block = False
    run_start_line = 0
    run_key_indent = 0
    run_block_indent = -1
    run_content = ""

    for line_number, line in enumerate(lines, start=1):
        trimmed = line.lstrip(" \t")
        current_indent = _indent_level(line)

        if in_run_block:
            if trimmed != "" and current_indent <= run_key_indent:
                yield run_start_line, run_content
                in_run_block = False
                run_content = ""
                run_block_indent = -1
            else:
                if trimmed != "":
                    if run_block_indent < 0:
                        run_block_indent = current_indent
                    content_line = _remove_leading_whitespace(line, run_block_indent)
                else:
                    content_line = ""
                if run_content == "":
                    run_content = content_line
                else:
                    run_content = f"{run_content}\n{content_line}"
                continue

        if re.match(r"run:[ \t]*[|>]", trimmed):
            in_run_block = True
            run_start_line = line_number
            run_key_indent = current_indent
            run_block_indent = -1
            run_content = ""
            continue

        if re.match(r"run:[ \t]*[^|>]", trimmed):
            inline = re.sub(r"^run:[ \t]*", "", trimmed)
            yield line_number, inline

    if in_run_block:
        yield run_start_line, run_content


def normalize_run_commands(run_block: str) -> Iterator[str]:
    """Join backslash continuations into logical shell commands."""
    continued = False
    logical = ""
    for line in run_block.split("\n"):
        if continued:
            line = line.lstrip(" \t")
            logical = f"{logical} {line}"
        else:
            logical = line
        if re.search(r"\\[ \t]*$", line):
            logical = re.sub(r"\\[ \t]*$", "", logical)
            continued = True
        else:
            yield logical
            continued = False
            logical = ""
    if continued and logical != "":
        yield logical


def split_shell_statements(logical_command: str) -> Iterator[str]:
    """Split one logical command on standalone shell control operators."""
    statement = ""
    index = 0
    length = len(logical_command)
    while index < length:
        current = logical_command[index]
        next_char = logical_command[index + 1] if index + 1 < length else ""
        previous = logical_command[index - 1] if index > 0 else ""

        if current == ";":
            if statement:
                yield statement
                statement = ""
            index += 1
            continue

        if current == "|":
            if statement:
                yield statement
                statement = ""
            if next_char in {"|", "&"}:
                index += 1
            index += 1
            continue

        if current == "&":
            if next_char == "&":
                if statement:
                    yield statement
                    statement = ""
                index += 2
                continue
            if previous == ">" or next_char == ">":
                statement += current
                index += 1
                continue
            if statement:
                yield statement
                statement = ""
            index += 1
            continue

        statement += current
        index += 1

    if statement:
        yield statement


def check_cargo_locked(reporter: Reporter) -> None:
    """Require ``--locked`` on cargo commands that resolve dependencies."""
    reporter.info("Checking for cargo commands missing --locked...")
    missing_locked = 0
    exempt = re.compile(rf"^({LOCKED_EXEMPT_COMMANDS})$")

    for workflow in _workflows():
        lines = _read_lines(workflow)
        for start_line, run_block in extract_run_blocks(lines):
            for logical_command in normalize_run_commands(run_block):
                for raw_statement in split_shell_statements(logical_command):
                    statement = raw_statement.strip()
                    if not statement or statement.startswith("#"):
                        continue
                    match = CARGO_INVOCATION.search(statement)
                    if match is None:
                        continue
                    subcommand = match.group(1)

                    if subcommand == "sbom" and "--locked" in statement:
                        reporter.error(
                            f"{workflow.name}:{start_line}: cargo sbom does not "
                            "support --locked"
                        )
                        reporter.error(f"  Command: {statement}")
                        continue

                    if (
                        subcommand == "llvm-cov"
                        and re.search(r"llvm-cov\s+report", statement)
                        and re.search(r"--all-features|--workspace", statement)
                    ):
                        reporter.error(
                            f"{workflow.name}:{start_line}: cargo llvm-cov "
                            "report does not accept --all-features/--workspace"
                        )
                        reporter.error(f"  Command: {statement}")
                        continue

                    if exempt.fullmatch(subcommand):
                        continue

                    if subcommand == "miri" and re.search(r"miri\s+setup", statement):
                        continue

                    if CARGO_VERSION_PROBE.search(
                        statement
                    ) or CARGO_SUBCOMMAND_VERSION_PROBE.search(statement):
                        continue

                    if "--locked" not in statement:
                        reporter.warn(
                            f"{workflow.name}:{start_line}: 'cargo {subcommand}' "
                            "missing --locked flag"
                        )
                        reporter.warn(f"  Command: {statement}")
                        missing_locked += 1

    if missing_locked == 0:
        reporter.success("All cargo build/test/check commands use --locked")
    print()


def check_unpinned_tooling(reporter: Reporter, allowed_images: Sequence[str]) -> None:
    """Reject ``npx`` and mutable third-party image tags in automation."""
    reporter.info(
        "Checking automation files for unpinned external tooling execution..."
    )
    violations = 0
    candidates: list[Path] = []
    for pattern in (
        "scripts/*.sh",
        ".githooks/*",
        ".github/workflows/*.yml",
        ".github/workflows/*.yaml",
    ):
        candidates.extend(sorted(Path().glob(pattern)))
    candidates = [
        path for path in candidates if path.is_file() and not path.name.startswith(".")
    ]

    for candidate in candidates:
        candidate_name = candidate.as_posix()
        # The checker itself contains the policy patterns; never scan it.
        if candidate_name in {
            "scripts/check-workflow-hygiene.sh",
            "scripts/check_workflow_hygiene.py",
        }:
            continue

        candidate_lines = _read_lines(candidate)
        npx_lines = [
            (line_number, line)
            for line_number, line in enumerate(candidate_lines, start=1)
            if NPX_INVOCATION.search(line)
        ]
        if npx_lines:
            reporter.error(
                f"{candidate_name}: Uses npx invocation in automation "
                "(on-demand package execution is disallowed)"
            )
            for line_number, line in npx_lines:
                print(f"  {line_number}:{line}")
            violations += 1

        for line_number, line in enumerate(candidate_lines, start=1):
            image_match = LATEST_IMAGE_REF.search(line)
            if image_match is None:
                continue
            image_ref = image_match.group(0)[: -len(":latest")]
            if _is_allowed_first_party_latest_image(image_ref, allowed_images):
                continue
            reporter.error(
                f"{candidate_name}:{line_number}: Uses mutable Docker tag "
                f"':latest' for external image '{image_ref}'"
            )
            violations += 1

    if violations == 0:
        reporter.success("No unpinned external tooling execution patterns found")
    print()


def check_moving_toolchains(reporter: Reporter) -> None:
    """Reject moving Rust toolchain aliases in workflows."""
    reporter.info("Checking workflows for moving Rust toolchain aliases...")
    violations = 0
    for workflow in _workflows():
        for line_number, line in enumerate(_read_lines(workflow), start=1):
            if MOVING_TOOLCHAIN_ALIAS.match(line) is None:
                continue
            reporter.error(
                f"{workflow.name}:{line_number}: Uses moving Rust toolchain "
                f"alias in workflow: {line}"
            )
            reporter.error(
                "  Use a pinned toolchain (e.g., 1.88.0 or nightly-2026-08-01), "
                "or omit toolchain to use rust-toolchain.toml."
            )
            violations += 1
    if violations == 0:
        reporter.success("No moving Rust toolchain aliases found in workflows")
    print()


def _has_bash_syntax(content: str) -> bool:
    return any(pattern.search(content) for pattern in BASH_SYNTAX)


@dataclass
class _WindowsJobState:
    in_job: bool = False
    is_windows_job: bool = False
    in_steps: bool = False
    in_step: bool = False
    step_has_shell_bash: bool = False
    step_run_line: int = 0
    step_run_content: str = ""
    step_name: str = ""
    in_run_block: bool = False
    run_block_indent: int = -1


def _windows_job_violations(lines: Sequence[str]) -> list[str]:
    """Return Bash-syntax violations for Windows jobs without shell: bash."""
    violations: list[str] = []
    state = _WindowsJobState()
    in_jobs = False

    def flush_step(force: bool = False) -> None:
        if (
            state.in_step
            and state.step_run_content != ""
            and not state.step_has_shell_bash
            and (force or state.is_windows_job)
            and _has_bash_syntax(state.step_run_content)
        ):
            label = state.step_name or f"line {state.step_run_line}"
            violations.append(
                f'Step "{label}" uses Bash syntax without shell: bash '
                f"(line {state.step_run_line})"
            )
        state.in_step = False

    for line_number, line in enumerate(lines, start=1):
        if line.startswith("jobs:"):
            in_jobs = True
            continue
        if in_jobs and line and not line.startswith(" "):
            in_jobs = False

        if in_jobs and re.match(r"^  [a-zA-Z_-]+:", line):
            # A new job line precedes the leave-job branch, so flush here.
            flush_step()
            state = _WindowsJobState(in_job=True)
            continue

        if not state.in_job:
            continue

        current_indent = _indent_level(line)
        if current_indent <= 2 and line.strip() != "":
            flush_step()
            state.in_job = False
            continue

        if re.search(r"os:.*windows", line):
            state.is_windows_job = True
        if re.search(r"runs-on:.*windows", line):
            state.is_windows_job = True

        if re.search(r"^[ \t]*steps:", line):
            state.in_steps = True
            continue

        if not state.in_steps or not state.is_windows_job:
            continue

        if re.match(r"^[ \t]*- ", line):
            flush_step()
            state.in_step = True
            state.step_has_shell_bash = False
            state.step_run_line = 0
            state.step_run_content = ""
            state.step_name = ""
            state.in_run_block = False
            state.run_block_indent = -1

            name_match = re.match(r".*- name:[ \t]*(.*)$", line)
            if name_match is not None:
                state.step_name = name_match.group(1)
            if re.search(r"run:[ \t]*[|>]", line):
                state.in_run_block = True
                state.step_run_line = line_number
            elif re.search(r"run:[ \t]*[^|>]", line):
                state.step_run_line = line_number
                state.step_run_content = re.sub(r".*run:[ \t]*", "", line)
            continue

        if not state.in_step:
            continue

        if not state.in_run_block:
            name_match = re.search(r"^[ \t]*name:[ \t]*(.*)$", line)
            if name_match is not None:
                state.step_name = name_match.group(1)
            if re.search(r"^[ \t]*shell:[ \t]*bash", line):
                state.step_has_shell_bash = True
            if re.search(r"^[ \t]*run:[ \t]*[|>]", line):
                state.in_run_block = True
                state.step_run_line = line_number
            elif re.search(r"^[ \t]*run:[ \t]*[^|>]", line):
                state.step_run_line = line_number
                state.step_run_content = re.sub(r".*run:[ \t]*", "", line)
        else:
            if line.strip() == "":
                state.step_run_content += "\n"
                continue
            if state.run_block_indent < 0:
                state.run_block_indent = _indent_level(line)
            if _indent_level(line) < state.run_block_indent:
                state.in_run_block = False
                if re.search(r"^[ \t]*shell:[ \t]*bash", line):
                    state.step_has_shell_bash = True
            else:
                state.step_run_content += f"\n{line}"

    flush_step(force=True)
    return violations


def check_windows_bash(reporter: Reporter) -> None:
    """Require explicit ``shell: bash`` for Bash syntax in Windows jobs."""
    reporter.info(
        "Checking Windows jobs for Bash syntax without explicit shell: bash..."
    )
    violations = 0
    for workflow in _workflows():
        for violation in _windows_job_violations(_read_lines(workflow)):
            reporter.error(f"{workflow.name}: {violation}")
            violations += 1
    if violations == 0:
        reporter.success("All Windows job steps with Bash syntax specify shell: bash")
    print()


def extract_named_workflow_step(lines: Sequence[str], step_name: str) -> list[str]:
    """Return the lines of one named workflow step."""
    found = False
    step_indent = 0
    collected: list[str] = []
    for line in lines:
        trimmed = line.lstrip(" \t")
        if not found and trimmed == f"- name: {step_name}":
            found = True
            step_indent = _leading_spaces(line)
        elif (
            found and _leading_spaces(line) == step_indent and trimmed.startswith("- ")
        ):
            break
        if found:
            collected.append(line)
    return collected


def check_docker_publish(reporter: Reporter) -> None:
    """Require owner-derived GHCR image naming in the publish workflow."""
    reporter.info("Checking Docker publish workflow GHCR image naming...")
    violations = 0
    workflow = Path(DOCKER_PUBLISH_WORKFLOW)
    if workflow.is_file():
        step = extract_named_workflow_step(
            _read_lines(workflow), "Prepare Docker metadata"
        )
        if not step:
            reporter.error(
                f"{DOCKER_PUBLISH_WORKFLOW}: Missing the local Prepare Docker "
                "metadata step"
            )
            violations += 1
        else:
            live = [line for line in step if re.match(r"^[ \t]*#", line) is None]
            if any(
                re.search(
                    r"^[ \t]*IMAGE:[ \t]*ghcr\.io/"
                    r"[A-Za-z0-9._-]+/[A-Za-z0-9._.-]+",
                    line,
                )
                for line in live
            ):
                reporter.error(
                    f"{DOCKER_PUBLISH_WORKFLOW}: Uses a hard-coded GHCR image "
                    "name in metadata generation"
                )
                reporter.error(
                    "  Derive the image name from repository owner/name and "
                    "reference the image step output."
                )
                violations += 1

            if not any(
                re.search(
                    r"^[ \t]*IMAGE:[ \t]*\$\{\{[ \t]*steps\."
                    r"[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+[ \t]*\}\}",
                    line,
                )
                for line in live
            ):
                reporter.error(
                    f"{DOCKER_PUBLISH_WORKFLOW}: local metadata generation "
                    "must use a derived image step output"
                )
                violations += 1

            if any(
                re.search(
                    r"docker/metadata-action|api\.github\.com|"
                    r"(?:^|[ \t])gh[ \t]+api(?:[ \t]|$)|"
                    r"(?:^|[ \t])curl[ \t]+",
                    line,
                )
                for line in live
            ):
                reporter.error(
                    f"{DOCKER_PUBLISH_WORKFLOW}: local metadata step must not "
                    "use repository API or network metadata lookups"
                )
                violations += 1

    if violations == 0:
        reporter.success("Docker publish workflow uses owner-derived GHCR image naming")
    print()


def _strip_inline_comment(value: str) -> str:
    out: list[str] = []
    in_single = False
    in_double = False
    previous = " "
    for index, char in enumerate(value):
        if char == "'" and not in_double:
            in_single = not in_single
            out.append(char)
            previous = char
            continue
        if char == '"' and not in_single:
            in_double = not in_double
            out.append(char)
            previous = char
            continue
        if (
            char == "#"
            and not in_single
            and not in_double
            and (index == 0 or previous.isspace())
        ):
            break
        out.append(char)
        previous = char
    return _trim("".join(out))


def _normalize_save_if(value: str) -> str:
    normalized = re.sub(r"\s+", "", _strip_inline_comment(value).lower())
    if (
        len(normalized) >= 2
        and normalized[0] == normalized[-1]
        and normalized[0] in {'"', "'"}
    ):
        normalized = normalized[1:-1]
    return normalized


def _classify_save_if(value: str) -> int:
    normalized = _normalize_save_if(value)
    if normalized in {"false", "${{false}}", "0", "${{0}}"}:
        return 3
    if normalized.startswith("${{") and normalized.endswith("}}"):
        normalized = normalized[3:-2]
    if SAVE_IF_GATE.fullmatch(normalized):
        return 2
    return 1


@dataclass
class _RustCacheState:
    in_cache_step: bool = False
    cache_line: int = 0
    save_if_state: int = 0
    save_if_preview: str = ""
    collecting_save_if: bool = False
    save_if_expression: str = ""
    save_if_indent: int = -1


def _rust_cache_records(lines: Sequence[str]) -> list[tuple[int, int, str]]:
    """Return ``(line, state, preview)`` for each rust-cache step."""
    records: list[tuple[int, int, str]] = []
    state = _RustCacheState()

    def finalize_multiline() -> None:
        if not state.collecting_save_if:
            return
        state.save_if_preview = _normalize_save_if(state.save_if_expression)
        state.save_if_state = _classify_save_if(state.save_if_expression)
        state.collecting_save_if = False
        state.save_if_expression = ""
        state.save_if_indent = -1

    def flush_step() -> None:
        if not state.in_cache_step:
            return
        finalize_multiline()
        records.append((state.cache_line, state.save_if_state, state.save_if_preview))
        state.in_cache_step = False
        state.save_if_state = 0
        state.save_if_preview = ""
        state.cache_line = 0

    for line_number, line in enumerate(lines, start=1):
        if re.match(r"^[ \t]*-[ \t]", line):
            flush_step()

        if state.collecting_save_if:
            current_indent = _leading_spaces(line)
            if line.strip() == "" or current_indent > state.save_if_indent:
                save_if_line = _strip_inline_comment(line)
                if save_if_line:
                    state.save_if_expression = (
                        f"{state.save_if_expression} {save_if_line}"
                        if state.save_if_expression
                        else save_if_line
                    )
                continue
            finalize_multiline()

        if re.search(r"^[ \t-]*uses:[ \t]*Swatinem/rust-cache@", line):
            if state.in_cache_step:
                flush_step()
            state.in_cache_step = True
            state.cache_line = line_number
            state.save_if_state = 0
            state.save_if_preview = ""
            continue

        if state.in_cache_step and re.match(r"^[ \t]*save-if:[ \t]*", line):
            state.save_if_state = 1
            value = _trim(re.sub(r"^[ \t]*save-if:[ \t]*", "", line))
            indicator = _strip_inline_comment(value)
            if re.fullmatch(r"[|>][0-9+-]*", indicator.lower()):
                state.collecting_save_if = True
                state.save_if_indent = _leading_spaces(line)
                state.save_if_expression = ""
                state.save_if_preview = ""
            else:
                state.save_if_preview = _normalize_save_if(value)
                state.save_if_state = _classify_save_if(value)

    flush_step()
    return records


def check_rust_cache(reporter: Reporter) -> None:
    """Require fork-safe rust-cache writes in pull-request workflows."""
    reporter.info("Checking pull_request workflows for rust-cache save-if gating...")
    violations = 0
    gated_steps = 0
    restore_only_steps = 0

    for workflow in _workflows():
        lines = _read_lines(workflow)
        if PULL_REQUEST_TRIGGER.search("\n".join(lines)) is None:
            continue
        for cache_line, save_if_state, preview in _rust_cache_records(lines):
            if save_if_state == 2:
                gated_steps += 1
            elif save_if_state == 3:
                restore_only_steps += 1
            elif save_if_state == 1:
                reporter.error(
                    f"{workflow.name}:{cache_line}: rust-cache save-if must gate "
                    "fork PR writes"
                )
                reporter.error(
                    "  Use event_name + head.repo.full_name checks, or disable "
                    "writes with save-if: false."
                )
                if preview:
                    reporter.error(
                        f"  Detected save-if expression (normalized): {preview}"
                    )
                violations += 1
            else:
                reporter.error(
                    f"{workflow.name}:{cache_line}: rust-cache step in "
                    "pull_request workflow must define with.save-if"
                )
                reporter.error(
                    "  Use save-if to skip cache writes on untrusted fork PRs "
                    "(restore still works)."
                )
                violations += 1

    if violations == 0:
        reporter.success(
            "All pull_request rust-cache steps define safe save-if policies "
            f"({gated_steps} fork-gated, {restore_only_steps} restore-only)"
        )
    print()


def main() -> int:
    reporter = Reporter()
    root = _repo_root()
    try:
        os.chdir(root)
    except OSError as exc:
        print(
            f"{RED}[ERROR]{NC} Cannot change to repository root '{root}': {exc}",
            file=sys.stderr,
        )
        return 2

    print(f"{BLUE}Workflow Hygiene Checker{NC}")
    print(f"Repository: {root}")
    print()

    allowed_images = build_allowed_first_party_image_refs()
    check_language_caches(reporter)
    check_nightly_staleness(reporter)
    check_nightly_documentation(reporter)
    check_self_validation(reporter)
    check_dependency_audits(reporter)
    check_timeouts(reporter)
    check_trailing_newline(reporter)
    check_action_refs(reporter)
    check_cargo_locked(reporter)
    check_unpinned_tooling(reporter, allowed_images)
    check_moving_toolchains(reporter)
    check_windows_bash(reporter)
    check_docker_publish(reporter)
    check_rust_cache(reporter)

    print("==========================================")
    if reporter.errors > 0:
        print(
            f"{RED}[ERROR]{NC} Workflow hygiene check found {reporter.errors} "
            f"error(s) and {reporter.warnings} warning(s)"
        )
        print()
        print("Critical issues must be fixed before merging.")
        print("See error messages above for remediation steps.")
        return EXIT_VIOLATION
    if reporter.warnings > 0:
        print(
            f"{YELLOW}[WARN]{NC} Workflow hygiene check completed with "
            f"{reporter.warnings} warning(s)"
        )
        print()
        print("Warnings are recommendations to improve CI/CD robustness.")
        print("Consider addressing them to prevent future issues.")
        return EXIT_OK
    print(f"{GREEN}[OK]{NC} All workflow hygiene checks passed!")
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
