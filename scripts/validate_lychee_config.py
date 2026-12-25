#!/usr/bin/env python3
"""Validate ``.lychee.toml`` configuration.

Usage:
    python3 scripts/validate_lychee_config.py

The shell entrypoint ``scripts/validate-lychee-config.sh`` keeps the public
interface. This module owns parsing, checks, diagnostics, and exit codes.
Python 3.11 or newer is required because the standard-library ``tomllib``
reader supplies exact TOML semantics.

Exit codes:
    0 = configuration is valid; warnings may be present
    1 = configuration errors found
"""

from __future__ import annotations

import json
import re
import shutil
import signal
import subprocess
import sys
import tomllib
from pathlib import Path
from types import FrameType
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
CONFIG_PATH = REPO_ROOT / ".lychee.toml"
REQUIRED_FIELDS = ("max_concurrency", "accept", "exclude", "timeout", "user_agent")
PLACEHOLDER_URLS = ("http://localhost", "http://127.0.0.1", "ws://localhost", "mailto:")
COMMON_EXCLUDES = ("target/", ".git/", "third_party/", "node_modules/")
TIMEOUT_SHORT_SECONDS = 5
TIMEOUT_LONG_SECONDS = 60
MAX_CONCURRENCY_WARN = 100
MATCH_TIMEOUT_SECONDS = 0.25

# Lychee compiles exclusion patterns with the Rust regex crate. Python's re
# module accepts several constructs that crate rejects, so a pattern that only
# Python understands must not mark a placeholder as excluded. Such patterns
# produce the same warning as the previous grep -E checker and as Lychee.
# Rust regex does accept \u007F, \u{7F}, \U0000007F, and \U{7F}, so those
# escapes stay allowed and must not join this list.
UNPORTABLE_PATTERN_PARTS = (
    re.compile(r"\(\?(?:[=!]|<[=!])"),  # lookahead and lookbehind
    re.compile(r"\(\?>"),  # atomic group
    re.compile(r"\(\?\("),  # conditional group
    re.compile(r"\(\?#"),  # comment group
    re.compile(r"\(\?P="),  # named backreference
    re.compile(r"\(\?[aiLmsux-]*[aL]"),  # Python-only inline flags
    re.compile(r"\\[0-9]"),  # numeric backreference or octal escape
    re.compile(r"\\N\{"),  # Python named Unicode escape
    re.compile(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}"),  # surrogate escape
    re.compile(r"\\U0000[dD][89a-fA-F][0-9a-fA-F]{3}"),  # surrogate escape
    re.compile(r"[*+?}][+]"),  # possessive quantifier
    re.compile(r"\[\[:"),  # POSIX character class
    re.compile(r"\\Z"),  # Python-only end-of-text anchor
)

INLINE_FLAG_GROUP = re.compile(r"\(\?([aiLmsux]*)(?:-([imsx]*))?[:)]")

QUOTED_BOOLEAN_ASSIGNMENT = re.compile(
    r"""^[ \t]*[^=#\n]+=[ \t]*(?:"true"|'true'|"false"|'false')[ \t]*(?:#.*)?$""",
    re.MULTILINE,
)


class Checker:
    """Print diagnostics and track the shell checker's result counters."""

    def __init__(self) -> None:
        self.errors = 0
        self.warnings = 0

    def info(self, message: str) -> None:
        print(f"\033[1;34m[INFO]\033[0m  {message}")

    def warn(self, message: str) -> None:
        print(f"\033[1;33m[WARN]\033[0m  {message}")
        self.warnings += 1

    def error(self, message: str) -> None:
        print(f"\033[1;31m[ERROR]\033[0m {message}")
        self.errors += 1

    def success(self, message: str) -> None:
        print(f"\033[1;32m[OK]\033[0m    {message}")


def _read_config_text() -> str | None:
    """Read the configuration, or return ``None`` for an unreadable file."""
    try:
        return CONFIG_PATH.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return None


def _parse_config(source: str) -> dict[str, Any] | None:
    """Parse the configuration, or return ``None`` for invalid TOML."""
    try:
        return tomllib.loads(source)
    except tomllib.TOMLDecodeError:
        return None


def _string_list(value: object) -> list[str]:
    """Return the string entries of a TOML array, ignoring other values."""
    if not isinstance(value, list):
        return []
    return [item for item in value if isinstance(item, str)]


def _has_class_set_operation(pattern: str) -> bool:
    """Detect a Rust character-class set operation.

    ``&&``, ``~~``, and ``--`` are literals outside a character class, so a
    URL such as ``https://example--host`` must still match. Only the same
    text inside a class changes meaning.
    """
    in_class = False
    index = 0
    while index < len(pattern):
        char = pattern[index]
        if char == "\\":
            index += 2
            continue
        if in_class:
            if char == "]":
                in_class = False
            elif pattern.startswith(("&&", "~~", "--"), index):
                return True
        elif char == "[":
            in_class = True
        index += 1
    return False


def _has_enabled_verbose_mode(pattern: str) -> bool:
    """Detect enabled verbose mode, where whitespace rules differ by engine."""
    return any(
        "x" in (match.group(1) or "") for match in INLINE_FLAG_GROUP.finditer(pattern)
    )


class _RegexTimeout(Exception):
    """Stop a pathological exclusion match without ending the checker."""


def _search_with_timeout(pattern: str, url: str) -> bool:
    """Run one match with a small wall-clock bound where signals exist."""
    if not hasattr(signal, "SIGALRM") or not hasattr(signal, "setitimer"):
        return re.search(pattern, url) is not None

    def _raise_timeout(_signum: int, _frame: FrameType | None) -> None:
        raise _RegexTimeout

    previous = signal.getsignal(signal.SIGALRM)
    try:
        signal.signal(signal.SIGALRM, _raise_timeout)
    except ValueError:
        return re.search(pattern, url) is not None
    try:
        signal.setitimer(signal.ITIMER_REAL, MATCH_TIMEOUT_SECONDS)
        return re.search(pattern, url) is not None
    except _RegexTimeout:
        return False
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def _matches(pattern: str, url: str) -> bool:
    """Match one exclude regex that both Python and Lychee can interpret.

    An invalid or portability-uncertain pattern is treated as no match. That
    keeps the advisory exclusion check conservative: it may warn about a valid
    exclusion, but it never claims coverage that Lychee does not have.
    """
    if any(part.search(pattern) for part in UNPORTABLE_PATTERN_PARTS):
        return False
    if _has_class_set_operation(pattern) or _has_enabled_verbose_mode(pattern):
        return False
    try:
        return _search_with_timeout(pattern, url)
    except (re.error, RecursionError, OverflowError):
        return False


def _is_non_negative_integer(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _toml_key(key: str) -> str:
    if re.fullmatch(r"[A-Za-z0-9_-]+", key):
        return key
    return json.dumps(key)


def _literal(value: object) -> str:
    """Render a TOML value for a diagnostic without changing its meaning."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, list):
        return "[" + ", ".join(_literal(item) for item in value) + "]"
    if isinstance(value, dict):
        entries = ", ".join(
            f"{_toml_key(str(key))} = {_literal(item)}" for key, item in value.items()
        )
        return "{" + entries + "}"
    return repr(value)


def _has_boolean_string_value(value: object) -> bool:
    """Detect a string scalar that decodes to a quoted boolean.

    Direct array entries are skipped: a string such as ``"true"`` can be a
    legitimate exclude pattern. Scalar fields in tables and array tables are
    inspected.
    """
    if isinstance(value, dict):
        return any(_has_boolean_string_value(item) for item in value.values())
    if isinstance(value, list):
        return any(
            _has_boolean_string_value(item)
            for item in value
            if isinstance(item, (dict, list))
        )
    return isinstance(value, str) and value in {"true", "false"}


def _mask_comments_and_multiline_strings(source: str) -> str:
    """Remove comments and multiline string bodies before the source scan.

    A triple quote inside a comment must not start a multiline mask, and a
    hash inside a single-line string must not start a comment. The scanner
    tracks both string forms so only real code and single-line strings reach
    the quoted-boolean pattern.
    """
    masked: list[str] = []
    index = 0
    while index < len(source):
        char = source[index]
        if char == "#":
            while index < len(source) and source[index] != "\n":
                index += 1
            continue
        if source.startswith('"""', index) or source.startswith("'''", index):
            delimiter = source[index : index + 3]
            index += 3
            while index < len(source):
                if delimiter == '"""' and source[index] == "\\":
                    index += 2
                    continue
                if source.startswith(delimiter, index):
                    index += 3
                    break
                index += 1
            masked.append("\n")
            continue
        if char in ('"', "'"):
            quote = char
            masked.append(char)
            index += 1
            while index < len(source):
                current = source[index]
                masked.append(current)
                index += 1
                if current == "\\" and quote == '"':
                    if index < len(source):
                        masked.append(source[index])
                        index += 1
                    continue
                if current in (quote, "\n"):
                    break
            continue
        masked.append(char)
        index += 1
    return "".join(masked)


def _has_quoted_boolean(source: str, config: dict[str, Any]) -> bool:
    """Detect a single-line quoted boolean assignment.

    The parsed value gate excludes text that is only a multiline string
    fragment. Multiline bodies are also masked before the source scan so an
    unrelated decoded boolean string cannot expose assignment-like text in
    another multiline string.
    """
    if not _has_boolean_string_value(config):
        return False
    return (
        QUOTED_BOOLEAN_ASSIGNMENT.search(_mask_comments_and_multiline_strings(source))
        is not None
    )


def _test_lychee_syntax(checker: Checker) -> bool:
    """Run the tool's own parser when lychee is available."""
    lychee = shutil.which("lychee")
    if lychee is None:
        checker.warn("lychee is not installed (cannot test configuration)")
        checker.warn("Install with: cargo install lychee")
        return True

    checker.info("Testing configuration syntax...")
    # Fixed local tool and absolute paths; no caller-controlled arguments.
    result = subprocess.run(
        [lychee, "--config", str(CONFIG_PATH), "--dump", str(CONFIG_PATH)],
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if result.returncode != 0:
        checker.error("Configuration has syntax errors")
        checker.error("Run: lychee --dump .lychee.toml")
        return False
    checker.success("Configuration syntax is valid")
    return True


def _check_required_fields(checker: Checker, config: dict[str, Any]) -> None:
    checker.info("Checking required fields...")
    for field in REQUIRED_FIELDS:
        if field in config:
            checker.success(f"Found: {field}")
        else:
            checker.error(f"Missing required field: {field}")


def _check_placeholder_exclusions(checker: Checker, config: dict[str, Any]) -> None:
    checker.info("Checking placeholder URL exclusions...")
    patterns = _string_list(config.get("exclude"))
    for url in PLACEHOLDER_URLS:
        if any(_matches(pattern, url) for pattern in patterns):
            checker.success(f"Excludes: {url}")
        else:
            checker.warn(f"Missing exclusion for: {url}")


def _check_common_mistakes(
    checker: Checker, config: dict[str, Any], source: str
) -> None:
    checker.info("Checking for common configuration mistakes...")
    if _has_quoted_boolean(source, config):
        checker.error("Boolean values should not be quoted")
        checker.error('Use: field = true (not field = "true")')

    for field in ("exclude", "accept"):
        if field in config and not isinstance(config[field], list):
            checker.error(f"{field} must be an array with brackets []")


def _check_timeout(checker: Checker, config: dict[str, Any]) -> None:
    if "timeout" not in config:
        return
    timeout = config["timeout"]
    if not _is_non_negative_integer(timeout):
        checker.error(f"timeout must be an integer, got: {_literal(timeout)}")
        return
    if timeout < TIMEOUT_SHORT_SECONDS:
        checker.warn(f"Timeout is very short ({timeout} seconds)")
        checker.warn("Consider increasing to at least 10 seconds")
    elif timeout > TIMEOUT_LONG_SECONDS:
        checker.warn(f"Timeout is very long ({timeout} seconds)")
        checker.warn("Consider reducing to 30-60 seconds")
    else:
        checker.success(f"Timeout is reasonable ({timeout} seconds)")


def _check_max_concurrency(checker: Checker, config: dict[str, Any]) -> None:
    if "max_concurrency" not in config:
        return
    concurrency = config["max_concurrency"]
    if not _is_non_negative_integer(concurrency):
        checker.error(
            f"max_concurrency must be an integer, got: {_literal(concurrency)}"
        )
        return
    if concurrency < 1:
        checker.error("max_concurrency must be at least 1")
    elif concurrency > MAX_CONCURRENCY_WARN:
        checker.warn(f"max_concurrency is very high ({concurrency})")
        checker.warn("Consider reducing to 10-50 to avoid rate limiting")
    else:
        checker.success(f"max_concurrency is reasonable ({concurrency})")


def _check_exclude_paths(checker: Checker, config: dict[str, Any]) -> None:
    checker.info("Checking exclude_path entries...")
    if "exclude_path" not in config:
        checker.warn("No exclude_path configuration found")
        checker.warn("Consider adding exclude_path for target/, .git/, etc.")
        return
    checker.success("Found exclude_path configuration")
    paths = _string_list(config["exclude_path"])
    for path in COMMON_EXCLUDES:
        if path in paths:
            checker.success(f"Excludes: {path}")
        else:
            checker.warn(f"Consider excluding: {path}")


def configure_stdio() -> None:
    """Keep UTF-8 diagnostics writable under a narrow console encoding."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        try:
            reconfigure(encoding="utf-8", errors="replace")
        except (LookupError, ValueError):
            pass


def main() -> int:
    configure_stdio()
    checker = Checker()
    print("=========================================")
    print("Lychee Configuration Validation")
    print("=========================================")
    print()

    checker.info("Checking for .lychee.toml...")
    if not CONFIG_PATH.is_file():
        checker.error(".lychee.toml not found")
        checker.error("Create .lychee.toml with link checker configuration")
        return 1
    checker.success(".lychee.toml found")

    if not _test_lychee_syntax(checker):
        return 1

    source = _read_config_text()
    if source is None:
        checker.error("Configuration has syntax errors")
        checker.error("Run: lychee --dump .lychee.toml")
        return 1
    config = _parse_config(source)
    if config is None:
        checker.error("Configuration has syntax errors")
        checker.error("Run: lychee --dump .lychee.toml")
        return 1

    _check_required_fields(checker, config)
    _check_placeholder_exclusions(checker, config)
    _check_common_mistakes(checker, config, source)
    _check_timeout(checker, config)
    _check_max_concurrency(checker, config)
    _check_exclude_paths(checker, config)

    print()
    print("=========================================")
    print("Validation Summary")
    print("=========================================")

    if checker.errors > 0:
        print(
            f"\033[0;31m✗ Validation failed with {checker.errors} error(s) "
            f"and {checker.warnings} warning(s)\033[0m"
        )
        return 1
    if checker.warnings > 0:
        print(
            f"\033[1;33m⚠ Validation passed with {checker.warnings} warning(s)\033[0m"
        )
        return 0
    print("\033[0;32m✓ All validations passed\033[0m")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
