#!/usr/bin/env python3
"""Check .llm skill files for inline example headings.

Usage:
    python3 scripts/check_llm_example_files.py
    python3 scripts/check_llm_example_files.py --files <path> [<path> ...]

Policy: detailed examples belong in a skill's ``references/`` directory. A
skill may link to them, but it must not embed an example section.

Headings inside Markdown fenced or indented code blocks are documentation
samples, not inline example sections. The shell entrypoint
``check-llm-example-files.sh`` keeps the public interface and exit codes.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Iterator, Sequence

LLM_SKILLS_DIR = ".llm/skills"
EXAMPLE_HEADING = re.compile(
    r"^\s*#{2,6}\s+((Real-World\s+)?Examples?|Example([\s:-]|$))"
)
FENCE_OPEN = re.compile(r"^( {0,3})(`{3,}|~{3,})(.*)$")
LIST_ITEM_PREFIX = re.compile(r"^ {0,3}(?:[-+*]|\d{1,9}[.)])[ \t]+")
INDENTED_CODE_COLUMNS = 4

RED = "\033[0;31m"
GREEN = "\033[0;32m"
YELLOW = "\033[1;33m"
BLUE = "\033[0;34m"
RESET = "\033[0m"


class Output:
    """Print policy results and count errors and warnings."""

    def __init__(self, color: bool) -> None:
        self.color = color
        self.errors = 0
        self.warnings = 0

    def _tag(self, tag: str, color: str, message: str) -> str:
        if self.color:
            return f"{color}{tag}{RESET} {message}"
        return f"{tag} {message}"

    def error(self, message: str) -> None:
        self.errors += 1
        print(self._tag("[ERROR]", RED, message))

    def error_to_stderr(self, message: str) -> None:
        self.errors += 1
        print(self._tag("[ERROR]", RED, message), file=sys.stderr)

    def warn(self, message: str) -> None:
        self.warnings += 1
        print(self._tag("[WARN]", YELLOW, message))

    def info(self, message: str) -> None:
        print(self._tag("[INFO]", BLUE, message))

    def ok(self, message: str) -> None:
        print(self._tag("[OK]", GREEN, message))


def _repo_root() -> Path:
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            check=False,
            capture_output=True,
            text=True,
        )
    except OSError:
        return Path(".")
    if result.returncode != 0:
        return Path(".")
    root = result.stdout.strip()
    return Path(root) if root else Path(".")


def _skill_files(repo_root: Path) -> list[str]:
    skills = repo_root / LLM_SKILLS_DIR
    if not skills.is_dir():
        return []
    return [
        str(path.relative_to(repo_root))
        for path in sorted(skills.glob("*/SKILL.md"))
        if path.is_file()
    ]


def _fence_opener(line: str) -> tuple[str, int, int] | None:
    """Return (delimiter, length, content indent) for an opening fence."""
    content_indent = 0
    candidate = line
    list_item = LIST_ITEM_PREFIX.match(candidate)
    if list_item is not None:
        content_indent = list_item.end()
        candidate = candidate[content_indent:]
    match = FENCE_OPEN.match(candidate)
    if match is None:
        return None
    delimiter = match.group(2)
    info = match.group(3)
    if delimiter[0] == "`" and "`" in info:
        return None
    return delimiter[0], len(delimiter), content_indent


def _is_fence_closer(
    line: str, delimiter: str, length: int, content_indent: int
) -> bool:
    max_indent = content_indent + 3
    pattern = rf"^ {{0,{max_indent}}}{re.escape(delimiter)}{{{length},}}[ \t]*$"
    return re.match(pattern, line) is not None


def _leading_columns(line: str) -> int:
    expanded = line.expandtabs(INDENTED_CODE_COLUMNS)
    return len(expanded) - len(expanded.lstrip(" "))


def _is_indented_code(line: str) -> bool:
    return _leading_columns(line) >= INDENTED_CODE_COLUMNS


def _example_headings(text: str) -> Iterator[tuple[int, str]]:
    """Yield example headings that are not inside a Markdown code block.

    A line indented four or more spaces is an indented code block or a
    paragraph continuation. It cannot be a top-level ATX heading.
    """
    fence: tuple[str, int, int] | None = None

    for line_number, line in enumerate(text.splitlines(), start=1):
        if fence is not None:
            if _is_fence_closer(line, *fence):
                fence = None
                continue
            if line.strip() and fence[2] > 0 and _leading_columns(line) < fence[2]:
                # The list item that owns this fence ended without a closer.
                fence = None
            else:
                continue

        opener = _fence_opener(line)
        if opener is not None:
            fence = opener
            continue

        if _is_indented_code(line):
            continue

        if EXAMPLE_HEADING.search(line):
            yield line_number, line


def _check_file(path_name: str, output: Output) -> None:
    path = Path(path_name)
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        output.error(f"{path_name}: could not read file -> {error}")
        return

    matches = list(_example_headings(text))
    for line_number, line in matches:
        output.error(
            f"{path_name}:{line_number}: inline example heading is disallowed -> {line}"
        )
    if matches:
        print(
            "        Move each example into the skill's references/ directory "
            "and link it from SKILL.md."
        )
        print()


def _parse_files(argv: Sequence[str]) -> tuple[bool, list[str], bool]:
    """Return (file_mode, files, usage_error)."""
    if argv and argv[0] == "--files":
        files = list(argv[1:])
        return True, files, not files
    return False, [], False


def main(argv: Sequence[str]) -> int:
    output = Output(sys.stdout.isatty())
    file_mode, files, usage_error = _parse_files(argv[1:])
    if usage_error:
        output.error_to_stderr("--files requires at least one file argument")
        return 2

    repo_root = _repo_root()
    os.chdir(repo_root)

    if not file_mode:
        if not (repo_root / LLM_SKILLS_DIR).is_dir():
            output.warn(f"Directory '{LLM_SKILLS_DIR}' not found - skipping check")
            return 0
        files = _skill_files(repo_root)

    header = (
        f"{BLUE}LLM Example Extraction Checker{RESET}"
        if output.color
        else "LLM Example Extraction Checker"
    )
    print(header)
    print(f"Repository: {repo_root}")
    print()
    if file_mode:
        output.info(f"Scanning {len(files)} explicitly provided file(s)...")
    else:
        output.info(f"Scanning skill files in {LLM_SKILLS_DIR}/...")
    print()

    checked = 0
    missing = 0
    for path_name in files:
        if not Path(path_name).is_file():
            output.warn(f"Skipping non-existent file: {path_name}")
            missing += 1
            continue
        if path_name.endswith("/index.md"):
            continue
        checked += 1
        _check_file(path_name, output)

    print()
    if file_mode:
        output.info(f"Checked {checked} explicitly provided file(s)")
    else:
        output.info(f"Checked {checked} skill file(s)")
    if missing:
        output.warn(f"Skipped {missing} missing file argument(s).")
    print()

    print("==========================================")
    if output.errors:
        count = output.errors
        output.error(f"Found {count} inline-example policy violation(s)")
        print()
        print("Policy:")
        print("  - Parent skills may summarize examples and link out")
        print(
            "  - Each concrete example must live in the skill's references/ "
            "directory"
        )
        print()
        print("How to fix:")
        print("  1. Create one focused references/example-*.md file per example")
        print("  2. Replace inline example sections with links")
        print("  3. Re-run ./scripts/check-llm-example-files.sh")
        return 1

    output.ok("No inline example sections found in checked skill files.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
