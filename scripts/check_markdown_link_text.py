#!/usr/bin/env python3
"""Check internal Markdown links for human-readable link text.

The shell entrypoint ``scripts/check-markdown-link-text.sh`` keeps the public
command-line contract. This module owns scanning, diagnostics, optional
rewrites, and exit codes.

Policy: a link whose visible text is only a file name, such as
``[testing](./testing.md)``, should use a descriptive label instead, such as
``[Testing](./testing.md)``. Link examples inside fenced blocks and inline code
spans are documentation, not links, so they are ignored.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Sequence

EXIT_OK = 0
EXIT_VIOLATION = 1
EXIT_USAGE = 2

REPORT_PREVIEW_LIMIT = 200

ACRONYMS = {
    "api": "API",
    "ci": "CI",
    "cd": "CD",
    "msrv": "MSRV",
    "llm": "LLM",
    "aws": "AWS",
    "cpu": "CPU",
    "gpu": "GPU",
    "http": "HTTP",
    "https": "HTTPS",
    "json": "JSON",
    "yaml": "YAML",
    "toml": "TOML",
    "rust": "Rust",
    "github": "GitHub",
    "websocket": "WebSocket",
    "ddos": "DDoS",
    "adr": "ADR",
}

# An internal markdown link target. This deliberately mirrors the historical
# scanner: relative targets only, no whitespace or closing parenthesis inside
# the path (or anchor), and a ``.md`` suffix before the optional anchor.
LINK_PATTERN = re.compile(r"\[([^\]]+)\]\((\.?\.?/[^)\s]+?\.md(?:#[^)\s]+)?)\)")

# CommonMark permits up to three leading spaces before a fence marker.
FENCE_PATTERN = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")

# Inline code spans cannot cross these block boundaries.
ATX_HEADING = re.compile(r"^ {0,3}#{1,6}(?:[ \t]|$)")
THEMATIC_BREAK = re.compile(
    r"^ {0,3}(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$"
)
SETEXT_UNDERLINE = re.compile(r"^ {0,3}(?:=+|-+)[ \t]*$")
LIST_ITEM = re.compile(r"^ {0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]+|$)")
BLOCKQUOTE_PREFIX = re.compile(r"^ {0,3}> ?")
HTML_BLOCK_START = re.compile(
    r"^ {0,3}<(?:!--|\?|![A-Za-z\[]|/?[A-Za-z][A-Za-z0-9-]*(?:\s|/?>|$))",
    re.IGNORECASE,
)

USAGE = """Usage:
  ./scripts/check-markdown-link-text.sh
  ./scripts/check-markdown-link-text.sh --files path/a.md path/b.md
  ./scripts/check-markdown-link-text.sh --fix
  ./scripts/check-markdown-link-text.sh --fix --files path/a.md
"""


@dataclass(frozen=True)
class Palette:
    """ANSI colors, disabled when stdout is not a terminal."""

    red: str = ""
    green: str = ""
    yellow: str = ""
    blue: str = ""
    reset: str = ""

    @classmethod
    def for_stdout(cls) -> "Palette":
        if not sys.stdout.isatty():
            return cls()
        return cls(
            red="\033[0;31m",
            green="\033[0;32m",
            yellow="\033[1;33m",
            blue="\033[0;34m",
            reset="\033[0m",
        )


@dataclass
class Options:
    """Parsed command-line options."""

    fix: bool = False
    files: list[str] | None = None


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


def print_usage(stream: object = sys.stdout) -> None:
    """Print the shared usage text."""
    print(USAGE, end="", file=stream)


def parse_arguments(argv: Sequence[str]) -> Options:
    """Parse arguments while preserving the historical option semantics."""
    options = Options()
    index = 0
    while index < len(argv):
        argument = argv[index]
        if argument == "--fix":
            options.fix = True
            index += 1
        elif argument == "--files":
            index += 1
            if index >= len(argv) or argv[index] in {"--fix", "--files"}:
                print(
                    "[ERROR] --files requires at least one file argument",
                    file=sys.stderr,
                )
                raise SystemExit(EXIT_USAGE)
            if options.files is None:
                options.files = []
            while index < len(argv) and argv[index] not in {"--fix", "--files"}:
                options.files.append(argv[index])
                index += 1
        elif argument in {"-h", "--help"}:
            print_usage()
            raise SystemExit(EXIT_OK)
        else:
            print(f"[ERROR] Unknown argument: {argument}", file=sys.stderr)
            print_usage(sys.stderr)
            raise SystemExit(EXIT_USAGE)
    return options


def repository_root() -> Path:
    """Return the git top-level directory, or the current directory."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return Path.cwd()
    root = result.stdout.strip()
    if result.returncode == 0 and root:
        return Path(root)
    return Path.cwd()


def tracked_markdown_files(root: Path) -> list[str]:
    """List tracked Markdown files with ``git ls-files``."""
    try:
        result = subprocess.run(
            ["git", "ls-files", "*.md"],
            cwd=root,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return []
    if result.returncode != 0:
        return []
    return [line for line in result.stdout.splitlines() if line]


def normalize(value: str) -> str:
    """Fold a label to its comparable letters and digits."""
    lowered = value.lower()
    if lowered.endswith(".md"):
        lowered = lowered[:-3]
    return re.sub(r"[^a-z0-9]+", "", lowered)


def humanize(stem: str) -> str:
    """Turn a file or directory stem into a title."""
    parts = [part for part in re.split(r"[-_]+", stem.lower()) if part]
    words = [ACRONYMS.get(part, part[:1].upper() + part[1:]) for part in parts]
    return " ".join(words)


def split_blockquote(line: str) -> tuple[int, str]:
    """Return the block-quote depth and the content after its markers."""
    depth = 0
    content = line
    while True:
        match = BLOCKQUOTE_PREFIX.match(content)
        if match is None:
            return depth, content
        depth += 1
        content = content[match.end() :]


def strip_quote_markers(line: str, count: int) -> tuple[int, str]:
    """Strip at most ``count`` block-quote markers from ``line``."""
    content = line
    stripped = 0
    while stripped < count:
        match = BLOCKQUOTE_PREFIX.match(content)
        if match is None:
            break
        stripped += 1
        content = content[match.end() :]
    return stripped, content


def starts_new_block(content: str, fence: tuple[str, int] | None) -> bool:
    """Return whether ``content`` starts a Markdown block."""
    return (
        fence is not None
        or SETEXT_UNDERLINE.match(content) is not None
        or ATX_HEADING.match(content) is not None
        or THEMATIC_BREAK.match(content) is not None
        or HTML_BLOCK_START.match(content) is not None
        or LIST_ITEM.match(content) is not None
    )


def update_fence(line: str, fence: tuple[str, int] | None) -> tuple[str, int] | None:
    """Update the open code fence for ``line``, if any."""
    match = FENCE_PATTERN.match(line)
    if match is None:
        return fence
    marker = match.group(1)
    marker_character = marker[0]
    marker_length = len(marker)
    remainder = match.group(2)

    if fence is None:
        # A backtick info string may not contain another backtick; such a line
        # is ordinary paragraph text, not a fence opener.
        if marker_character == "`" and "`" in remainder:
            return None
        return (marker_character, marker_length)
    if (
        marker_character == fence[0]
        and marker_length >= fence[1]
        and remainder.strip() == ""
    ):
        return None
    return fence


def backslash_escaped(text: str, index: int) -> bool:
    """Return whether the character at ``index`` follows an odd backslash run."""
    backslashes = 0
    position = index - 1
    while position >= 0 and text[position] == "\\":
        backslashes += 1
        position -= 1
    return backslashes % 2 == 1


def mask_code_spans(text: str) -> str:
    """Mask matched inline code spans across a paragraph block.

    CommonMark code spans may contain line endings, but an unmatched or
    backslash-escaped backtick run is literal text. Only an unescaped run with
    a later unescaped run of the same length is masked, so a literal backtick
    cannot hide a real link.
    """
    characters = list(text)
    index = 0
    length = len(text)
    while index < length:
        if text[index] != "`" or backslash_escaped(text, index):
            index += 1
            continue

        run_end = index
        while run_end < length and text[run_end] == "`":
            run_end += 1
        run_length = run_end - index

        closing_start = run_end
        matched = False
        while closing_start < length:
            # Backslashes are literal inside a code span, so any run of the
            # same length closes it, even when preceded by a backslash.
            if text[closing_start] != "`":
                closing_start += 1
                continue
            closing_end = closing_start
            while closing_end < length and text[closing_end] == "`":
                closing_end += 1
            if closing_end - closing_start == run_length:
                for position in range(index, closing_end):
                    characters[position] = " "
                index = closing_end
                matched = True
                break
            closing_start = closing_end
        if not matched:
            index = run_end
    return "".join(characters)


def link_stem(target_without_anchor: str) -> str:
    """Return the label source for a link target."""
    base = target_without_anchor.rsplit("/", 1)[-1]
    stem = base[:-3] if base.lower().endswith(".md") else base
    if base.lower() == "skill.md":
        prefix = target_without_anchor
        if prefix.lower().endswith("/skill.md"):
            prefix = prefix[: -len("/SKILL.md")]
        stem = prefix.rsplit("/", 1)[-1]
    return stem


def rewrite_line(
    line: str, masked: str, path: str, line_number: int, fix: bool
) -> tuple[str, list[str]]:
    """Rewrite one line and return its report entries."""
    violations: list[str] = []
    output: list[str] = []
    cursor = 0

    for match in LINK_PATTERN.finditer(masked):
        # Locate the link in the masked text, but classify and rewrite the
        # original bytes. A label may contain a code span, which the mask
        # replaces with spaces.
        text = line[match.start(1) : match.end(1)]
        target = line[match.start(2) : match.end(2)]
        target_without_anchor = target.split("#", 1)[0]
        base = target_without_anchor.rsplit("/", 1)[-1]
        stem = link_stem(target_without_anchor)
        looks_filename_style = (
            text.lower().endswith(".md") or text == stem or text == base
        )
        if not looks_filename_style:
            continue
        if normalize(text) != normalize(stem):
            continue

        replacement = humanize(stem)
        violations.append(
            f"{path}:{line_number}: [{text}]({target}) -> [{replacement}]({target})"
        )
        # The mask has the same length as the source, so match offsets apply to
        # the untouched line. Keep code spans and every other byte intact.
        output.append(line[cursor : match.start()])
        if fix:
            output.append(f"[{replacement}]({target})")
        else:
            output.append(f"[{text}]({target})")
        cursor = match.end()
    output.append(line[cursor:])
    return "".join(output), violations


def read_lines(path: Path) -> list[str]:
    """Read a file without translating line endings."""
    with open(path, "r", encoding="utf-8", errors="surrogateescape", newline="") as handle:
        return handle.readlines()


def write_lines(path: Path, lines: Iterable[str]) -> None:
    """Write a file without translating line endings."""
    with open(path, "w", encoding="utf-8", errors="surrogateescape", newline="") as handle:
        handle.write("".join(lines))


def scan_block(
    lines: list[str], start: int, end: int, path_text: str, fix: bool
) -> tuple[list[str], bool]:
    """Scan one paragraph block. Return its report entries and change flag."""
    text = "".join(lines[start:end])
    masked = mask_code_spans(text)
    report: list[str] = []
    changed = False
    position = 0
    for index in range(start, end):
        line = lines[index]
        masked_line = masked[position : position + len(line)]
        position += len(line)
        rewritten, violations = rewrite_line(line, masked_line, path_text, index + 1, fix)
        if violations:
            report.extend(violations)
            if fix:
                lines[index] = rewritten
                changed = True
    return report, changed


def scan_file(path_text: str, root: Path, fix: bool) -> tuple[list[str], int]:
    """Scan one file. Return its report entries and missing-file count."""
    path = Path(path_text)
    if not path.is_absolute():
        path = root / path
    if not path.is_file():
        print(f"[WARN] Skipping non-existent file: {path_text}")
        return [], 1
    if path.suffix.lower() != ".md":
        return [], 0

    lines = read_lines(path)
    fence: tuple[str, int, int] | None = None
    quote_depth = 0
    report: list[str] = []
    changed = False
    block_start: int | None = None

    def flush_block(end: int) -> None:
        nonlocal report, changed, block_start
        if block_start is None:
            return
        block_report, block_changed = scan_block(
            lines, block_start, end, path_text, fix
        )
        report.extend(block_report)
        changed = changed or block_changed
        block_start = None

    for index, line in enumerate(lines):
        if fence is not None:
            fence_character, fence_length, fence_depth = fence
            stripped, content = strip_quote_markers(line, fence_depth)
            if stripped == fence_depth:
                if update_fence(content, (fence_character, fence_length)) is None:
                    fence = None
                    quote_depth = fence_depth
                flush_block(index)
                continue
            # The block quote ended, so its fenced block ended too. Process
            # this line in the outer context.
            fence = None

        depth, content = split_blockquote(line)
        if line.strip() == "":
            # Blank lines end the current paragraph block and any quote.
            flush_block(index)
            quote_depth = 0
            continue
        new_fence = update_fence(content, None)
        if depth != quote_depth:
            lazy_continuation = (
                depth == 0
                and quote_depth > 0
                and block_start is not None
                and not starts_new_block(content, new_fence)
            )
            if not lazy_continuation:
                # Entering or leaving a block quote starts a new block unless
                # this is a lazy paragraph continuation.
                flush_block(index)
                quote_depth = depth
        if new_fence is not None:
            fence = (new_fence[0], new_fence[1], depth)
            flush_block(index)
            continue
        if HTML_BLOCK_START.match(content):
            # An HTML block starts a new block; an unmatched inline backtick
            # cannot pair across it.
            flush_block(index)
            single_report, single_changed = scan_block(
                lines, index, index + 1, path_text, fix
            )
            report.extend(single_report)
            changed = changed or single_changed
            continue
        if SETEXT_UNDERLINE.match(content):
            # A Setext underline closes the heading block above it. The
            # underline has no link content, and the next line starts a new
            # block.
            flush_block(index)
            continue
        if ATX_HEADING.match(content) or THEMATIC_BREAK.match(content):
            # A heading or thematic break is its own block. An unmatched
            # backtick inside it must not pair with a later paragraph.
            flush_block(index)
            single_report, single_changed = scan_block(
                lines, index, index + 1, path_text, fix
            )
            report.extend(single_report)
            changed = changed or single_changed
            continue
        if LIST_ITEM.match(content):
            # Each list item starts a new block.
            flush_block(index)
        if block_start is None:
            block_start = index
    flush_block(len(lines))

    if fix and changed:
        write_lines(path, lines)
    return report, 0


def main(argv: Sequence[str] | None = None) -> int:
    """Run the checker."""
    configure_stdio()
    arguments = list(sys.argv[1:] if argv is None else argv)
    options = parse_arguments(arguments)
    palette = Palette.for_stdout()
    root = repository_root()
    os.chdir(root)

    files_mode = options.files is not None
    files = options.files if options.files is not None else tracked_markdown_files(root)

    print(f"{palette.blue}Markdown Link Text Checker{palette.reset}")
    print(f"Repository: {root}")
    print("Mode: fix" if options.fix else "Mode: check")
    print()
    if files_mode:
        print(
            f"{palette.blue}[INFO]{palette.reset} Scanning {len(files)} explicitly "
            "provided file(s)..."
        )
    else:
        print(f"{palette.blue}[INFO]{palette.reset} Scanning tracked markdown files...")
    print()

    missing = 0
    report: list[str] = []
    for file in files:
        file_report, file_missing = scan_file(file, root, options.fix)
        missing += file_missing
        report.extend(file_report)

    if report:
        print(
            f"{palette.red}[ERROR]{palette.reset} Found {len(report)} filename-style "
            "internal markdown link(s)."
        )
        print()
        for entry in report[:REPORT_PREVIEW_LIMIT]:
            print(entry)
        print()
        if options.fix:
            print(
                f"{palette.green}[OK]{palette.reset} Applied auto-fixes for all "
                "reported links."
            )
            return EXIT_OK
        print("Run './scripts/check-markdown-link-text.sh --fix' to auto-fix.")
        return EXIT_VIOLATION

    print(f"{palette.green}[OK]{palette.reset} No filename-style internal markdown links found.")
    if missing > 0:
        print(
            f"{palette.yellow}[WARN]{palette.reset} Skipped {missing} missing file "
            "argument(s)."
        )
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
