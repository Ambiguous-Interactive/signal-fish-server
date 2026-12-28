#!/usr/bin/env python3
"""Check that .llm Markdown files stay within the LLM size policy.

Usage:
    python3 scripts/check_llm_file_sizes.py
    python3 scripts/check_llm_file_sizes.py --files <path> [<path> ...]

The shell entrypoint ``scripts/check-llm-file-sizes.sh`` keeps the public
interface and exit codes. Exit 0 means every checked file is within the limit,
exit 1 means at least one file exceeds it, and exit 2 means invalid usage.
"""

from __future__ import annotations

import os
import subprocess
import sys
from dataclasses import dataclass
from enum import Enum, auto
from pathlib import Path
from typing import Sequence

MAX_LINES = 300
WARN_HEADROOM = 5
LLM_DIR = ".llm"
TOP_DIAGNOSTIC_FILES = 8
INDEX_PATHS = frozenset({".llm/skills/index.md", "./.llm/skills/index.md"})

RED = "\033[0;31m"
GREEN = "\033[0;32m"
YELLOW = "\033[1;33m"
BLUE = "\033[0;34m"
RESET = "\033[0m"


class CheckStatus(Enum):
    """Outcome of checking one path."""

    CHECKED = auto()
    SKIPPED = auto()
    MISSING = auto()


@dataclass(frozen=True)
class FileSize:
    """One checked file and its newline-delimited line count."""

    path: str
    lines: int


@dataclass(frozen=True)
class CheckResult:
    """Result of checking one path and whether it violates the limit."""

    status: CheckStatus
    violation: bool = False


class Output:
    """Print policy results and count errors and warnings."""

    def __init__(self, color: bool) -> None:
        self.color = color
        self.errors = 0
        self.warnings = 0

    def tagged(self, tag: str, color: str, message: str) -> str:
        if self.color:
            return f"{color}{tag}{RESET} {message}"
        return f"{tag} {message}"

    def banner(self, message: str, color: str) -> None:
        if self.color:
            print(f"{color}{message}{RESET}")
        else:
            print(message)

    def error(self, message: str) -> None:
        self.errors += 1
        print(self.tagged("[ERROR]", RED, message))

    def warn(self, message: str) -> None:
        self.warnings += 1
        print(self.tagged("[WARN]", YELLOW, message))

    def info(self, message: str) -> None:
        print(self.tagged("[INFO]", BLUE, message))

    def success(self, message: str) -> None:
        print(self.tagged("[OK]", GREEN, message))


def line_count(path: Path) -> int:
    """Count newline-delimited records the same way ``awk END {print NR}`` does."""
    newlines = 0
    total_bytes = 0
    last_byte = b""
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(64 * 1024)
            if not chunk:
                break
            newlines += chunk.count(b"\n")
            total_bytes += len(chunk)
            last_byte = chunk[-1:]
    if total_bytes == 0:
        return 0
    return newlines + (0 if last_byte == b"\n" else 1)


def discover_markdown_files() -> list[str]:
    """Return every ``.llm/**/*.md`` file in C-locale sort order."""
    if os.path.islink(LLM_DIR):
        # find without -L does not descend a symlinked starting directory.
        return []
    files: list[str] = []
    for root, _directories, names in os.walk(LLM_DIR, followlinks=False):
        for name in names:
            path = os.path.join(root, name)
            if name.endswith(".md") and not os.path.islink(path):
                files.append(Path(path).as_posix())
    return sorted(files, key=os.fsencode)


def repository_root() -> str:
    """Return the Git top-level path, or ``.`` when Git is unavailable."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            check=False,
        )
    except OSError:
        return "."
    path = os.fsdecode(result.stdout).rstrip("\n")
    if result.returncode == 0 and path:
        return path
    return "."


def print_size_diagnostics(records: Sequence[FileSize]) -> None:
    """Print the largest checked files, matching the previous Bash table."""
    if not records:
        return

    print("")
    print("Largest checked .llm files:")
    ordered = sorted(
        records,
        key=lambda record: (record.lines, os.fsencode(record.path)),
        reverse=True,
    )
    for record in ordered[:TOP_DIAGNOSTIC_FILES]:
        headroom = MAX_LINES - record.lines
        if headroom >= 0:
            status = f"{headroom} lines remaining"
        else:
            status = f"exceeds by {-headroom}"
        print(f"  - {record.path}: {record.lines} lines ({status})")


def check_file(
    path: str,
    output: Output,
    records: list[FileSize],
    github_actions: bool,
) -> CheckResult:
    """Check one file and append its size record when it is readable."""
    if not os.path.isfile(path):
        output.warn(f"Skipping non-existent file: {path}")
        return CheckResult(CheckStatus.MISSING)

    if path in INDEX_PATHS:
        return CheckResult(CheckStatus.SKIPPED)

    try:
        lines = line_count(Path(path))
    except OSError as error:
        output.error(f"{path}: cannot read file: {error}")
        return CheckResult(CheckStatus.CHECKED)

    records.append(FileSize(path=path, lines=lines))
    if lines > MAX_LINES:
        output.error(
            f"{path}: {lines} lines (max: {MAX_LINES} — exceeds by {lines - MAX_LINES})"
        )
        if github_actions:
            print(
                f"::error file={path}::LLM file exceeds {MAX_LINES}-line limit ({lines} lines)"
            )
        print(f"       Split into focused sub-files of ≤{MAX_LINES} lines.")
        print("       See .llm/skills/manage-skills/SKILL.md for guidance.")
        return CheckResult(CheckStatus.CHECKED, violation=True)

    headroom = MAX_LINES - lines
    if headroom == 0 and lines > 0:
        output.warn(f"{path}: {lines} lines (at limit — next added line will fail)")
        if github_actions:
            print(f"::warning file={path}::LLM file is at the {MAX_LINES}-line limit")
    elif headroom <= WARN_HEADROOM and lines > 0:
        lines_word = "line" if headroom == 1 else "lines"
        output.warn(
            f"{path}: {lines} lines ({headroom} {lines_word} from limit — consider trimming)"
        )
        if github_actions:
            print(
                f"::warning file={path}::LLM file is close to limit ({lines}/{MAX_LINES} lines)"
            )
    return CheckResult(CheckStatus.CHECKED)


def print_violation_guidance() -> None:
    """Print the remediation steps for an exceeded limit."""
    print("")
    print(f"Each .llm/ file must stay within {MAX_LINES} lines to:")
    print("  - Stay focused on one topic")
    print("  - Fit comfortably within LLM context windows")
    print("  - Remain scannable and maintainable")
    print("")
    print("How to fix:")
    print("  1. Identify logically distinct sections in the oversized file")
    print("  2. Extract each section into a new file with a trigger comment header")
    print("  3. Add cross-references between related files")
    print("  4. Run ./scripts/generate-skills-index.sh to refresh the index")


def parse_files(arguments: Sequence[str], output: Output) -> list[str] | None:
    """Return explicit file paths, or None for the default directory scan.

    Exit with status 2 when ``--files`` has no path arguments.
    """
    if not arguments or arguments[0] != "--files":
        return None
    files = list(arguments[1:])
    if not files:
        print(
            output.tagged(
                "[ERROR]", RED, "--files requires at least one file argument"
            ),
            file=sys.stderr,
        )
        raise SystemExit(2)
    return files


def configure_output() -> None:
    """Write exact UTF-8 bytes on every host, including Windows code pages."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(encoding="utf-8")


def main(arguments: Sequence[str]) -> int:
    """Run the size check and return the process exit code."""
    configure_output()
    output = Output(color=sys.stdout.isatty())
    root = repository_root()
    os.chdir(root)

    output.banner("LLM File Size Checker", BLUE)
    print(f"Repository: {root}")
    print(f"Max lines per file: {MAX_LINES}")
    print("")
    explicit_files = parse_files(arguments, output)
    if explicit_files is not None:
        files_to_check = explicit_files
        output.info(
            f"Scanning {len(files_to_check)} explicitly provided file(s) for size violations..."
        )
    else:
        if not os.path.isdir(LLM_DIR):
            output.warn(f"Directory '{LLM_DIR}' not found — skipping check")
            return 0
        files_to_check = discover_markdown_files()
        output.info(f"Scanning files in {LLM_DIR}/ for size violations...")
    print("")

    checked = 0
    violations = 0
    missing_inputs = 0
    records: list[FileSize] = []
    github_actions = os.environ.get("GITHUB_ACTIONS") == "true"

    for path in files_to_check:
        result = check_file(path, output, records, github_actions)
        if result.status is CheckStatus.MISSING:
            missing_inputs += 1
        elif result.status is CheckStatus.CHECKED:
            checked += 1
            if result.violation:
                violations += 1

    print("")
    if explicit_files is not None:
        output.info(f"Checked {checked} explicitly provided file(s)")
    else:
        output.info(f"Checked {checked} file(s) in {LLM_DIR}/")
    if missing_inputs > 0:
        output.warn(f"Skipped {missing_inputs} missing file argument(s).")
    print("")

    print("==========================================")
    if violations > 0:
        print_size_diagnostics(records)
        output.error(
            f"LLM file size check found {violations} file(s) exceeding the {MAX_LINES}-line limit"
        )
        print_violation_guidance()
        return 1
    if output.errors > 0:
        print_size_diagnostics(records)
        output.error(f"LLM file size check failed for {output.errors} file(s)")
        return 1
    if output.warnings > 0:
        print_size_diagnostics(records)
        print(
            output.tagged(
                "[WARN]",
                YELLOW,
                f"LLM file size check passed with {output.warnings} warning(s)",
            )
        )
        print(
            "Files at or near the limit should be kept trim to prevent future violations."
        )
        return 0
    output.success(f"All {checked} LLM file(s) are within the {MAX_LINES}-line limit.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
