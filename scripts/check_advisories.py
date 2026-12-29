#!/usr/bin/env python3
"""Run cargo-deny advisory checks for the repository.

The shell entrypoint ``scripts/check-advisories.sh`` keeps the existing path,
arguments, output, and exit codes. This module owns argument parsing,
repository-root resolution, cargo-deny invocation, and reporting.

Exit codes:
    0 = no advisories found
    1 = active advisories detected or tool error
    2 = cargo-deny not installed or usage error
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Sequence

RED = "\033[0;31m"
GREEN = "\033[0;32m"
BLUE = "\033[0;34m"
RESET = "\033[0m"

ADVISORY_CHECK_COMMAND = ("cargo", "deny", "check", "advisories")
FULL_CHECK_COMMAND = ("cargo", "deny", "--all-features", "check")
VERSION_COMMAND = ("cargo", "deny", "--version")
DENY_CONFIG = Path("deny.toml")


def program_name() -> str:
    """Return the invoking entrypoint name for usage text."""
    return os.environ.get(
        "SIGNAL_FISH_ADVISORIES_PROGRAM", "scripts/check-advisories.sh"
    )


def usage() -> str:
    """Return the command usage text."""
    return (
        f"Usage: {program_name()} [--full]\n"
        "\n"
        "Options:\n"
        "  --full    Run all cargo-deny checks (advisories, licenses, bans, sources)\n"
        "  --help    Show this help message\n"
    )


class UsageError(Exception):
    """Raised when an unknown command-line option is given."""

    def __init__(self, option: str) -> None:
        super().__init__(option)
        self.option = option


@dataclass(frozen=True)
class Options:
    """Parsed command-line options."""

    full: bool = False


def parse_arguments(arguments: Sequence[str]) -> Options | None:
    """Parse options. Return ``None`` when help was requested."""
    full = False
    for argument in arguments:
        if argument == "--full":
            full = True
        elif argument in ("--help", "-h"):
            return None
        else:
            raise UsageError(argument)
    return Options(full=full)


def color_enabled() -> bool:
    """Return whether stdout is a terminal and supports ANSI color."""
    return sys.stdout.isatty()


class Reporter:
    """Print color-aware advisory check messages."""

    def __init__(self, color: bool) -> None:
        self.color = color

    def paint(self, code: str, text: str) -> str:
        """Wrap text in an ANSI color when color output is enabled."""
        if not self.color:
            return text
        return f"{code}{text}{RESET}"

    def info(self, message: str) -> None:
        """Print an informational line."""
        print(f"{self.paint(BLUE, '[INFO]')} {message}", flush=True)

    def success(self, message: str) -> None:
        """Print a successful outcome line."""
        print(f"{self.paint(GREEN, '[OK]')} {message}", flush=True)

    def failure(self, message: str) -> None:
        """Print a failure line."""
        print(f"{self.paint(RED, '[FAIL]')} {message}", flush=True)


def ensure_repository_root() -> None:
    """Move to the Git repository root, or keep the current directory."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError:
        return
    if result.returncode != 0:
        return
    repository = (result.stdout or "").rstrip("\r\n")
    if repository:
        os.chdir(repository)


def run_command(command: Sequence[str]) -> int:
    """Run a command with inherited output and return its exit status."""
    try:
        return subprocess.run(command, check=False).returncode
    except OSError as error:
        print(f"{command[0]}: {error.strerror or error}", file=sys.stderr)
        return 127


def cargo_deny_version() -> str:
    """Return the cargo-deny version text, or ``unknown`` on failure."""
    try:
        result = subprocess.run(
            VERSION_COMMAND,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError:
        return "unknown"
    output = (result.stdout or "").rstrip("\n")
    if result.returncode != 0:
        return f"{output}\nunknown" if output else "unknown"
    return output


def print_install_instructions(reporter: Reporter) -> None:
    """Print instructions for installing cargo-deny."""
    reporter.failure("cargo-deny is not installed.")
    print()
    print("Install it with one of:")
    print("  cargo install cargo-deny")
    print("  cargo binstall cargo-deny")
    print()
    print("Or run the full CI check with:")
    print(
        "  docker run --rm -v $(pwd):/src -w /src "
        "embarkstudios/cargo-deny check advisories"
    )


def print_advisory_guidance(reporter: Reporter) -> None:
    """Print repair guidance after advisories are detected."""
    print()
    reporter.failure("RUSTSEC advisories detected in dependency tree.")
    print()
    print("To resolve:")
    print("  1. Update the affected dependency to a patched version")
    print(
        "  2. Replace with a maintained alternative "
        "(e.g., rustls-pemfile -> rustls-pki-types)"
    )
    print(
        "  3. If non-exploitable, add a documented ignore in deny.toml with expiry date:"
    )
    print()
    print("     [advisories]")
    print("     ignore = [")
    print("         # RUSTSEC-YYYY-NNNN: <justification>. Revisit by YYYY-MM-DD.")
    print('         "RUSTSEC-YYYY-NNNN",')
    print("     ]")


def main(arguments: Sequence[str] | None = None) -> int:
    """Run the advisory checker and return its process exit code."""
    argv = list(sys.argv[1:] if arguments is None else arguments)
    try:
        options = parse_arguments(argv)
    except UsageError as error:
        print(f"Unknown option: {error.option}")
        print("Use --help for usage information")
        return 2
    if options is None:
        sys.stdout.write(usage())
        return 0

    ensure_repository_root()
    reporter = Reporter(color=color_enabled())

    if shutil.which("cargo-deny") is None:
        print_install_instructions(reporter)
        return 2

    reporter.info(f"cargo-deny version: {cargo_deny_version()}")

    if not DENY_CONFIG.is_file():
        reporter.failure("deny.toml not found at repository root.")
        print("Create it with: cargo deny init")
        return 1

    failed = 0
    reporter.info("Checking for RUSTSEC advisories...")
    if run_command(ADVISORY_CHECK_COMMAND) == 0:
        reporter.success("No RUSTSEC advisories found.")
    else:
        print_advisory_guidance(reporter)
        failed = 1

    if options.full:
        print()
        reporter.info("Running full cargo-deny checks (licenses, bans, sources)...")
        if run_command(FULL_CHECK_COMMAND) == 0:
            reporter.success("All cargo-deny checks passed.")
        else:
            reporter.failure("cargo-deny checks failed.")
            failed = 1

    return failed


if __name__ == "__main__":
    raise SystemExit(main())
