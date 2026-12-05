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
import subprocess
import tomllib
from pathlib import Path
from typing import Any

CONFIG_PATH = Path(".lychee.toml")
REQUIRED_FIELDS = ("max_concurrency", "accept", "exclude", "timeout", "user_agent")
PLACEHOLDER_URLS = ("http://localhost", "http://127.0.0.1", "ws://localhost", "mailto:")
COMMON_EXCLUDES = ("target/", ".git/", "third_party/", "node_modules/")
QUOTED_BOOLEAN_VALUES = frozenset({"true", "false"})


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


def _load_config() -> dict[str, Any] | None:
    """Read the configuration, or return ``None`` for an unreadable file."""
    try:
        with CONFIG_PATH.open("rb") as handle:
            return tomllib.load(handle)
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
        return None


def _string_list(value: object) -> list[str]:
    """Return the string entries of a TOML array, ignoring other values."""
    if not isinstance(value, list):
        return []
    return [item for item in value if isinstance(item, str)]


def _matches(pattern: str, url: str) -> bool:
    """Match one exclude regex, treating an invalid regex as no match."""
    try:
        return re.search(pattern, url) is not None
    except re.error:
        return False


def _is_non_negative_integer(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _literal(value: object) -> str:
    """Render a TOML value for a diagnostic without changing its meaning."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, (int, float)):
        return str(value)
    return repr(value)


def _has_quoted_boolean(value: object) -> bool:
    """Detect a string scalar that should be a TOML boolean.

    Plain array entries are skipped: a string such as ``"true"`` can be a
    legitimate exclude pattern. Scalar fields in tables and array tables are
    still inspected.
    """
    if isinstance(value, dict):
        return any(_has_quoted_boolean(item) for item in value.values())
    if isinstance(value, list):
        return any(
            _has_quoted_boolean(item)
            for item in value
            if isinstance(item, (dict, list))
        )
    return isinstance(value, str) and value in QUOTED_BOOLEAN_VALUES


def _test_lychee_syntax(checker: Checker) -> bool:
    """Run the tool's own parser when lychee is available."""
    if shutil.which("lychee") is None:
        checker.warn("lychee is not installed (cannot test configuration)")
        checker.warn("Install with: cargo install lychee")
        return True

    checker.info("Testing configuration syntax...")
    result = subprocess.run(
        ["lychee", "--dump", str(CONFIG_PATH)],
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


def _check_common_mistakes(checker: Checker, config: dict[str, Any]) -> None:
    checker.info("Checking for common configuration mistakes...")
    if _has_quoted_boolean(config):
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
    if timeout < 5:
        checker.warn(f"Timeout is very short ({timeout} seconds)")
        checker.warn("Consider increasing to at least 10 seconds")
    elif timeout > 60:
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
    elif concurrency > 100:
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


def main() -> int:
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

    config = _load_config()
    if config is None:
        checker.error("Configuration has syntax errors")
        checker.error("Run: lychee --dump .lychee.toml")
        return 1

    _check_required_fields(checker, config)
    _check_placeholder_exclusions(checker, config)
    _check_common_mistakes(checker, config)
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
