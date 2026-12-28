#!/usr/bin/env python3
"""Run the repository Python format, lint, and type checks.

Usage:
    uv run --frozen python scripts/check-python.py [--fix]

The project environment from ``pyproject.toml`` supplies Ruff and mypy.
``--fix`` applies Ruff formatting and safe lint fixes before the type check.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Sequence

ROOT = Path(__file__).resolve().parents[1]


def run_tool(name: str, arguments: Sequence[str]) -> int:
    """Run one pinned tool from the active environment and report its status."""
    executable = shutil.which(name)
    if executable is None:
        message = (
            f"[python] {name}: not found; run 'uv sync --frozen' before this check"
        )
        print(message, file=sys.stderr, flush=True)
        return 127

    command = [executable, *arguments]
    print(f"[python] {name}: {' '.join(arguments)}", flush=True)
    return subprocess.run(command, cwd=ROOT, check=False).returncode


def build_commands(fix: bool) -> list[tuple[str, list[str]]]:
    """Return the ordered tool commands for check or fix mode."""
    if fix:
        return [
            ("ruff", ["check", "--fix", "."]),
            ("ruff", ["format", "."]),
            ("mypy", []),
        ]
    return [
        ("ruff", ["format", "--check", "."]),
        ("ruff", ["check", "."]),
        ("mypy", []),
    ]


def main(argv: Sequence[str] | None = None) -> int:
    """Run every Python tool check and return a non-zero status on failure."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fix",
        action="store_true",
        help="apply Ruff formatting and safe lint fixes",
    )
    options = parser.parse_args(list(argv) if argv is not None else None)

    failed = False
    for tool, arguments in build_commands(options.fix):
        status = run_tool(tool, arguments)
        if status != 0:
            print(f"[python] {tool}: failed with exit code {status}", file=sys.stderr)
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
