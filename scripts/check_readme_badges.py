#!/usr/bin/env python3
"""Check that Shields.io badge URLs use the for-the-badge style.

Usage:
    python3 scripts/check_readme_badges.py [--require-at-least-one] [README.md]

The shell entrypoint ``scripts/check-readme-badges.sh`` keeps the public
interface. This module owns Markdown-aware discovery, badge extraction, style
decisions, diagnostics, and exit codes.

Matches inside fenced code blocks, inline code spans, and HTML comments are
examples, not rendered badges, so they do not count toward the policy.

Exit codes:
    0 = every badge URL uses ``style=for-the-badge``
    1 = one or more policy violations
    2 = invalid usage or missing input
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Iterator, Sequence

from markdown_code_spans import backslash_escaped, iter_code_spans

USAGE = """Usage:
  ./scripts/check-readme-badges.sh [--require-at-least-one] [README.md]

Options:
  --require-at-least-one  Fail if no Shields badge URLs are found.
  -h, --help              Show this help text.
"""

SHIELDS_URL = re.compile(r"https://img\.shields\.io/[^\"'\s)>]+")
FOR_THE_BADGE = re.compile(r"[?&]style=for-the-badge(?:[&#]|$)")

_BLOCKQUOTE_PREFIX = re.compile(r"^ {0,3}> ?")
_LIST_PREFIX = re.compile(r"^ {0,3}(?:[-+*]|\d{1,9}[.)]) +")
_ATX_HEADING = re.compile(r"^ {0,3}#{1,6}(?:[ \t]|$)")
_THEMATIC_BREAK = re.compile(
    r"^ {0,3}(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$"
)


@dataclass(frozen=True)
class BadgeMatch:
    """One Shields.io URL and its one-based source line."""

    line: int
    url: str


@dataclass(frozen=True)
class Arguments:
    """Parsed command-line arguments."""

    target: str
    require_at_least_one: bool


class UsageError(Exception):
    """A command-line error that prints the usage text."""

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


def _mask_range(characters: list[str], start: int, end: int) -> None:
    """Replace a range with spaces while preserving line endings."""
    for index in range(start, end):
        if characters[index] not in "\r\n":
            characters[index] = " "


def _fence_body(line: str, strip_containers: bool = True) -> str:
    """Return the fence candidate after allowed container prefixes."""
    text = line
    if strip_containers:
        while True:
            match = _BLOCKQUOTE_PREFIX.match(text)
            if match is not None:
                text = text[match.end() :]
                continue
            match = _LIST_PREFIX.match(text)
            if match is not None:
                text = text[match.end() :]
                continue
            break

    stripped = text.lstrip(" ")
    if len(text) - len(stripped) > 3:
        return ""
    return stripped


def _opening_fence(line: str) -> tuple[str, int, bool] | None:
    """Return the fence character, length, and container handling for a line."""
    strip_containers = bool(
        _BLOCKQUOTE_PREFIX.match(line) or _LIST_PREFIX.match(line)
    )
    body = _fence_body(line, strip_containers)
    if not body or body[0] not in "`~":
        return None

    fence = body[0]
    length = 0
    while length < len(body) and body[length] == fence:
        length += 1
    if length < 3:
        return None
    if fence == "`" and "`" in body[length:]:
        return None
    return fence, length, strip_containers


def _closing_fence(
    line: str, fence: str, length: int, strip_containers: bool
) -> bool:
    """Return whether the line closes a fence of the given character and length."""
    body = _fence_body(line, strip_containers)
    if not body:
        return False

    run = 0
    while run < len(body) and body[run] == fence:
        run += 1
    if run < length:
        return False
    return body[run:].strip(" \t") == ""


def _strip_blockquote_prefix(line: str) -> str:
    """Remove every leading blockquote marker from a line."""
    text = line
    while True:
        match = _BLOCKQUOTE_PREFIX.match(text)
        if match is None:
            return text
        text = text[match.end() :]


def mask_fenced_code(text: str) -> str:
    """Mask fenced code blocks, including their opening and closing lines."""
    characters = list(text)
    fence = ""
    fence_length = 0
    fence_strip_containers = False
    offset = 0
    for line in text.splitlines(keepends=True):
        body = line.rstrip("\r\n")
        if fence:
            _mask_range(characters, offset, offset + len(line))
            if _closing_fence(body, fence, fence_length, fence_strip_containers):
                fence = ""
                fence_length = 0
                fence_strip_containers = False
        else:
            opening = _opening_fence(body)
            if opening is not None:
                fence, fence_length, fence_strip_containers = opening
                _mask_range(characters, offset, offset + len(line))
        offset += len(line)
    return "".join(characters)


def iter_inline_blocks(text: str) -> Iterator[tuple[int, str]]:
    """Yield paragraph-sized inline blocks with their starting offsets.

    CommonMark inline code spans cannot cross a blank line or an ATX heading.
    Isolating those boundaries keeps an unmatched backtick in one block from
    pairing with a backtick in a later block and hiding a rendered badge.
    """
    block_start = 0
    block_end = 0
    offset = 0
    in_blockquote = False
    for line in text.splitlines(keepends=True):
        line_start = offset
        offset += len(line)
        body = line.rstrip("\r\n")
        if line.strip() == "":
            if block_start < block_end:
                yield block_start, text[block_start:block_end]
            block_start = offset
            block_end = offset
            in_blockquote = False
            continue
        if _BLOCKQUOTE_PREFIX.match(line):
            if _ATX_HEADING.match(_strip_blockquote_prefix(line)):
                if block_start < block_end:
                    yield block_start, text[block_start:block_end]
                yield line_start, line
                block_start = offset
                block_end = offset
                in_blockquote = False
                continue
            if not in_blockquote:
                if block_start < block_end:
                    yield block_start, text[block_start:block_end]
                block_start = line_start
            block_end = offset
            in_blockquote = True
            continue
        if in_blockquote:
            if block_start < block_end:
                yield block_start, text[block_start:block_end]
            block_start = line_start
            block_end = offset
            in_blockquote = False
        if _ATX_HEADING.match(line) or _THEMATIC_BREAK.match(body):
            if block_start < block_end:
                yield block_start, text[block_start:block_end]
            yield line_start, line
            block_start = offset
            block_end = offset
            continue
        if _LIST_PREFIX.match(line):
            if block_start < block_end:
                yield block_start, text[block_start:block_end]
            block_start = line_start
            block_end = offset
            continue
        block_end = offset
    if block_start < block_end:
        yield block_start, text[block_start:block_end]


def mask_inline_examples(text: str) -> str:
    """Mask inline code spans and HTML comments by their starting position.

    A comment marker inside a code span is code. A backtick inside an HTML
    comment is comment text. The earlier opening construct wins, so neither
    form can hide a later rendered badge.
    """
    code_spans: list[tuple[int, int]] = []
    for offset, block in iter_inline_blocks(text):
        code_spans.extend(
            (offset + start, offset + end) for start, end in iter_code_spans(block)
        )
    comments: list[tuple[int, int]] = []
    index = 0
    while True:
        start = text.find("<!--", index)
        if start < 0:
            break
        if backslash_escaped(text, start):
            index = start + 1
            continue
        end = text.find("-->", start + 4)
        stop = len(text) if end < 0 else end + 3
        comments.append((start, stop))
        index = stop

    characters = list(text)
    cursor = 0
    for start, end in sorted(code_spans + comments):
        if start < cursor:
            continue
        _mask_range(characters, start, end)
        cursor = end
    return "".join(characters)


def mask_examples(text: str) -> str:
    """Mask Markdown code and comment regions that are not rendered badges."""
    # Fences run first so an HTML comment opener inside a fenced block stays
    # literal code instead of hiding every later real badge.
    without_fences = mask_fenced_code(text)
    return mask_inline_examples(without_fences)


def find_badges(text: str) -> list[BadgeMatch]:
    """Return every rendered Shields.io URL and its one-based line."""
    masked = mask_examples(text)
    return [
        BadgeMatch(
            line=masked.count("\n", 0, match.start()) + 1,
            url=match.group(0),
        )
        for match in SHIELDS_URL.finditer(masked)
    ]


def parse_arguments(argv: Sequence[str]) -> Arguments | None:
    """Parse arguments. Return ``None`` when help was requested."""
    target = "README.md"
    target_set = False
    require_at_least_one = False
    index = 0

    while index < len(argv):
        argument = argv[index]
        if argument == "--require-at-least-one":
            require_at_least_one = True
        elif argument in ("-h", "--help"):
            return None
        elif argument == "--":
            for value in argv[index + 1 :]:
                if target_set:
                    raise UsageError("ERROR: Too many positional arguments.")
                target = value
                target_set = True
            break
        elif argument.startswith("-"):
            raise UsageError(f"ERROR: Unknown option: {argument}")
        else:
            if target_set:
                raise UsageError("ERROR: Too many positional arguments.")
            target = argument
            target_set = True
        index += 1

    return Arguments(target=target, require_at_least_one=require_at_least_one)


def repo_root() -> Path:
    """Return the repository root that owns this module."""
    return Path(__file__).resolve().parent.parent


def main(argv: Sequence[str]) -> int:
    """Run the badge policy and return its process exit code."""
    try:
        arguments = parse_arguments(argv)
    except UsageError as error:
        print(error.message)
        sys.stdout.write(USAGE)
        return 2

    if arguments is None:
        sys.stdout.write(USAGE)
        return 0

    target = Path(arguments.target)
    target_path = target if target.is_absolute() else repo_root() / target
    try:
        target_is_file = target_path.is_file()
    except OSError:
        target_is_file = False
    if not target_is_file:
        print(f"ERROR: File not found: {arguments.target}")
        return 2
    try:
        text = target_path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        print(f"ERROR: Could not read file: {arguments.target}: {error}")
        return 2

    badges = find_badges(text)
    violations = [badge for badge in badges if not FOR_THE_BADGE.search(badge.url)]
    if violations:
        for badge in violations:
            print(f"Missing style=for-the-badge: {arguments.target}:{badge.line}")
            print(f"  URL: {badge.url}")
        print()
        print(
            f"FAILED: {len(violations)} Shields badge URL(s) missing "
            f"style=for-the-badge in {arguments.target}."
        )
        return 1

    if not badges:
        if arguments.require_at_least_one:
            print(
                f"FAILED: {arguments.target} requires at least one Shields badge "
                "URL, but none were found."
            )
            return 1
        print(f"PASS: No Shields badge URLs found in {arguments.target}.")
        return 0

    print(
        f"PASS: All {len(badges)} Shields badge URL(s) use "
        f"style=for-the-badge in {arguments.target}."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
