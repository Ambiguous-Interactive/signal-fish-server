#!/usr/bin/env python3
"""Shared CommonMark code-span helpers for repository Markdown scanners.

Repository Markdown scanners must ignore examples inside inline code spans. A
code span opens with a backtick run and closes with a run of the same length.
It may contain line endings, so callers mask a whole paragraph block and then
map the masked text back onto each line.
"""

from __future__ import annotations

from typing import Iterator


def backslash_escaped(text: str, index: int) -> bool:
    """Return whether the character at ``index`` follows an odd backslash run."""
    backslashes = 0
    position = index - 1
    while position >= 0 and text[position] == "\\":
        backslashes += 1
        position -= 1
    return backslashes % 2 == 1


def iter_code_spans(text: str) -> Iterator[tuple[int, int]]:
    """Yield every matched inline code span as a half-open range.

    CommonMark code spans may contain line endings, but an unmatched or
    backslash-escaped backtick run is literal text. Only an unescaped run with
    a later unescaped run of the same length is a span, so a literal backtick
    cannot hide a real link.
    """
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
                yield index, closing_end
                index = closing_end
                break
            closing_start = closing_end
        else:
            index = run_end


def mask_code_spans(text: str) -> str:
    """Mask matched inline code spans across a paragraph block."""
    characters = list(text)
    for start, end in iter_code_spans(text):
        for position in range(start, end):
            characters[position] = " "
    return "".join(characters)
