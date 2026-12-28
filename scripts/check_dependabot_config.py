#!/usr/bin/env python3
"""Validate semantic consistency of ``.github/dependabot.yml``.

The shell entrypoint ``scripts/check-dependabot-config.sh`` keeps the existing
command-line path and exit codes. This module owns the three checks:

1. Comments do not use relative PR-limit terminology (Higher/Moderate/Lower).
2. Every ``updates`` entry declares ``open-pull-requests-limit``.
3. Inline ``PR limit: N`` comment values match the configured limit of the
   entry they document.

The module uses only the Python standard library. It parses the block-style
Dependabot configuration plus simple flow mappings and sequences, so local
callers do not depend on an optional PyYAML installation.

Exit codes:
    0 = all checks passed
    1 = one or more validation errors
    2 = configuration file not found or usage error
"""

from __future__ import annotations

import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

CONFIG_PATH = ".github/dependabot.yml"
DEFAULT_DIRECTORY = "/"
UNKNOWN_ECOSYSTEM = "<unknown>"

RED = "\033[0;31m"
GREEN = "\033[0;32m"
YELLOW = "\033[1;33m"
BLUE = "\033[0;34m"
RESET = "\033[0m"

RELATIVE_PR_LIMIT = re.compile(
    r"^[ \t]*#[ \t]*(?:Higher|Moderate|Lower)[ \t]PR[ \t]limit",
    re.IGNORECASE,
)
INLINE_PR_LIMIT = re.compile(r"PR\s+limit[:\s(]\s*(\d+)", re.IGNORECASE)
HEX_DIGITS = frozenset("0123456789abcdefABCDEF")

Scalar = str | int | float | bool | None


class ConfigError(ValueError):
    """Raised when the Dependabot configuration shape cannot be parsed."""


@dataclass
class Reporter:
    """Print diagnostics with the repository's shell-compatible format."""

    color: bool
    errors: int = 0

    def paint(self, code: str, text: str) -> str:
        if not self.color:
            return text
        return f"{code}{text}{RESET}"

    def error(self, message: str) -> None:
        self.errors += 1
        print(f"{self.paint(RED, '[ERROR]')} {message}")

    def success(self, message: str) -> None:
        print(f"{self.paint(GREEN, '[OK]')} {message}")

    def info(self, message: str) -> None:
        print(f"{self.paint(BLUE, '[INFO]')} {message}")

    def fail(self) -> None:
        print(
            f"{self.paint(RED, '[FAIL]')} {self.errors} error(s) found in "
            f"{CONFIG_PATH}."
        )

    def pass_check(self) -> None:
        print(
            f"{self.paint(GREEN, '[PASS]')} {CONFIG_PATH} looks good — "
            "all checks passed."
        )


@dataclass(frozen=True)
class UpdateEntry:
    """One Dependabot ``updates`` entry and its source locations."""

    entry_line: int | None
    package_ecosystem: str
    directory: str
    has_limit: bool
    limit: Scalar


def color_enabled() -> bool:
    """Match the shell entrypoint's TTY and NO_COLOR behavior."""
    return sys.stdout.isatty() and os.environ.get("NO_COLOR", "") == ""


def strip_yaml_comment(text: str) -> str:
    """Remove YAML comments that start outside quoted text."""
    result: list[str] = []
    quote: str | None = None
    at_scalar_start = True
    last_token_quoted = False
    index = 0
    while index < len(text):
        char = text[index]
        if quote == '"':
            result.append(char)
            if char == "\\" and index + 1 < len(text):
                result.append(text[index + 1])
                index += 2
                continue
            if char == '"':
                quote = None
                at_scalar_start = False
                last_token_quoted = True
        elif quote == "'":
            result.append(char)
            if char == "'":
                if index + 1 < len(text) and text[index + 1] == "'":
                    result.append("'")
                    index += 2
                    continue
                quote = None
                at_scalar_start = False
                last_token_quoted = True
        elif char == "#" and (index == 0 or text[index - 1] in " \t\r\n"):
            newline = text.find("\n", index)
            if newline == -1:
                break
            index = newline
            continue
        elif char in ('"', "'"):
            result.append(char)
            if at_scalar_start:
                quote = char
                last_token_quoted = False
            else:
                at_scalar_start = False
                last_token_quoted = False
        elif char in " \t\r\n":
            result.append(char)
        elif char in "[{":
            result.append(char)
            at_scalar_start = True
            last_token_quoted = False
        elif char == ":":
            result.append(char)
            following = text[index + 1] if index + 1 < len(text) else ""
            is_mapping_colon = last_token_quoted or (
                following == "" or following in " \t\r\n,]}"
            )
            at_scalar_start = is_mapping_colon
            last_token_quoted = False
        elif char == ",":
            result.append(char)
            at_scalar_start = True
            last_token_quoted = False
        elif char == "-":
            result.append(char)
            at_scalar_start = index == 0 or text[index - 1] in " \t\r\n"
            last_token_quoted = False
        else:
            result.append(char)
            at_scalar_start = False
            last_token_quoted = False
        index += 1
    return "".join(result)


def leading_indent(line: str) -> int:
    """Return the leading space count and reject tab indentation."""
    indent = 0
    for char in line:
        if char == " ":
            indent += 1
        elif char == "\t":
            raise ConfigError("tab character in indentation")
        else:
            break
    return indent


def _parse_double_quoted(value: str) -> tuple[str, str]:
    result: list[str] = []
    escapes = {
        '"': '"',
        "\\": "\\",
        "/": "/",
        "0": "\x00",
        "a": "\x07",
        "b": "\b",
        "f": "\f",
        "n": "\n",
        "r": "\r",
        "t": "\t",
        "v": "\x0b",
        "e": "\x1b",
        " ": " ",
        "N": "\x85",
        "_": "\xa0",
        "L": "\u2028",
        "P": "\u2029",
    }
    index = 1
    while index < len(value):
        char = value[index]
        if char == '"':
            return "".join(result), value[index + 1 :]
        if char != "\\":
            result.append(char)
            index += 1
            continue
        index += 1
        if index >= len(value):
            raise ConfigError("unterminated escape in quoted scalar")
        escape = value[index]
        if escape in "xuU":
            width = {"x": 2, "u": 4, "U": 8}[escape]
            digits = value[index + 1 : index + 1 + width]
            if len(digits) != width or any(digit not in HEX_DIGITS for digit in digits):
                raise ConfigError(f"invalid \\{escape} escape in quoted scalar")
            codepoint = int(digits, 16)
            try:
                result.append(chr(codepoint))
            except ValueError as error:
                raise ConfigError(f"invalid codepoint in \\{escape} escape") from error
            index += 1 + width
            continue
        if escape not in escapes:
            raise ConfigError(f"unsupported escape \\{escape} in quoted scalar")
        result.append(escapes[escape])
        index += 1
    raise ConfigError("unterminated double-quoted scalar")


def _parse_single_quoted(value: str) -> tuple[str, str]:
    result: list[str] = []
    index = 1
    while index < len(value):
        char = value[index]
        if char != "'":
            result.append(char)
            index += 1
            continue
        if index + 1 < len(value) and value[index + 1] == "'":
            result.append("'")
            index += 2
            continue
        return "".join(result), value[index + 1 :]
    raise ConfigError("unterminated single-quoted scalar")


def _parse_plain_integer(value: str) -> int | None:
    body = value
    sign = 1
    if body.startswith(("+", "-")):
        sign = -1 if body[0] == "-" else 1
        body = body[1:]
    if not body:
        return None
    lowered = body.lower()
    if lowered.startswith("0x"):
        base = 16
        digits = body[2:]
    elif lowered.startswith("0o"):
        base = 8
        digits = body[2:]
    elif lowered.startswith("0b"):
        base = 2
        digits = body[2:]
    else:
        base = 10
        digits = body
    if not digits or digits.startswith("_") or digits.endswith("_"):
        return None
    valid_digits = {
        2: frozenset("01_"),
        8: frozenset("01234567_"),
        10: frozenset("0123456789_"),
        16: frozenset("0123456789abcdefABCDEF_"),
    }[base]
    if any(digit not in valid_digits for digit in digits):
        return None
    try:
        return sign * int(digits.replace("_", ""), base)
    except ValueError as error:
        raise ConfigError("integer scalar is too large") from error


def parse_scalar(raw_value: str) -> Scalar:
    """Parse one scalar value and resolve the YAML plain scalar types we need."""
    value = raw_value.strip()
    if not value:
        return None
    if value.startswith('"'):
        parsed, remainder = _parse_double_quoted(value)
        if strip_yaml_comment(remainder).strip():
            raise ConfigError("unexpected text after quoted scalar")
        return parsed
    if value.startswith("'"):
        parsed, remainder = _parse_single_quoted(value)
        if strip_yaml_comment(remainder).strip():
            raise ConfigError("unexpected text after quoted scalar")
        return parsed
    value = strip_yaml_comment(value).strip()
    if not value:
        return None
    lowered = value.lower()
    if lowered in {"null", "~"}:
        return None
    if lowered in {"true", "false"}:
        return lowered == "true"
    parsed_integer = _parse_plain_integer(value)
    if parsed_integer is not None:
        return parsed_integer
    return value


def _parse_key(raw_key: str) -> str:
    key = raw_key.strip()
    if key.startswith('"'):
        parsed, remainder = _parse_double_quoted(key)
        if remainder.strip():
            raise ConfigError("unexpected text after quoted key")
        return parsed
    if key.startswith("'"):
        parsed, remainder = _parse_single_quoted(key)
        if remainder.strip():
            raise ConfigError("unexpected text after quoted key")
        return parsed
    return key


def _split_mapping_key(content: str, *, flow: bool = False) -> tuple[str, str] | None:
    """Split ``key: value`` outside quoted text; return None without a key."""
    quote: str | None = None
    index = 0
    while index < len(content):
        char = content[index]
        if quote == '"':
            if char == "\\":
                index += 2
                continue
            if char == '"':
                quote = None
        elif quote == "'":
            if char == "'":
                if index + 1 < len(content) and content[index + 1] == "'":
                    index += 2
                    continue
                quote = None
        elif char in ('"', "'"):
            quote = char
        elif char == ":":
            raw_key = content[:index].strip()
            adjacent_value_allowed = index + 1 == len(content) or (
                content[index + 1] in " \t"
            )
            if flow and raw_key.startswith(('"', "'")):
                adjacent_value_allowed = True
            if adjacent_value_allowed:
                if not raw_key:
                    return None
                return _parse_key(raw_key), content[index + 1 :].strip()
        index += 1
    return None


def split_mapping_key(content: str) -> tuple[str, str] | None:
    """Split a block mapping key/value pair."""
    return _split_mapping_key(content)


def _split_flow_items_with_offsets(text: str) -> list[tuple[str, int]]:
    text = strip_yaml_comment(text)
    parts: list[tuple[str, int]] = []
    stack: list[str] = []
    closing = {"]": "[", "}": "{"}
    quote: str | None = None
    at_scalar_start = True
    last_token_quoted = False
    start = 0
    index = 0
    while index < len(text):
        char = text[index]
        if quote == '"':
            if char == "\\":
                index += 2
                continue
            if char == '"':
                quote = None
                at_scalar_start = False
                last_token_quoted = True
            index += 1
            continue
        if quote == "'":
            if char == "'":
                if index + 1 < len(text) and text[index + 1] == "'":
                    index += 2
                    continue
                quote = None
                at_scalar_start = False
                last_token_quoted = True
            index += 1
            continue
        if char in " \t\r\n":
            index += 1
            continue
        if char in ('"', "'"):
            if at_scalar_start:
                quote = char
                last_token_quoted = False
            else:
                at_scalar_start = False
                last_token_quoted = False
        elif char in "[{":
            stack.append(char)
            at_scalar_start = True
            last_token_quoted = False
        elif char in "]}":
            if not stack or stack.pop() != closing[char]:
                raise ConfigError("unbalanced flow collection")
            at_scalar_start = False
            last_token_quoted = False
        elif char == ",":
            if not stack:
                raw_part = text[start:index]
                part = raw_part.strip()
                if not part:
                    raise ConfigError("empty flow collection item")
                parts.append((part, start + raw_part.find(part)))
                start = index + 1
            at_scalar_start = True
            last_token_quoted = False
        elif char == ":":
            following = text[index + 1] if index + 1 < len(text) else ""
            is_mapping_colon = last_token_quoted or (
                following == "" or following in " \t\r\n,]}"
            )
            at_scalar_start = is_mapping_colon
            last_token_quoted = False
        else:
            at_scalar_start = False
            last_token_quoted = False
        index += 1
    if quote is not None:
        raise ConfigError("unterminated quoted flow scalar")
    if stack:
        raise ConfigError("unterminated flow collection")
    raw_tail = text[start:]
    tail = raw_tail.strip()
    if tail:
        parts.append((tail, start + raw_tail.find(tail)))
    return parts


def _split_flow_items(text: str) -> list[str]:
    return [part for part, _ in _split_flow_items_with_offsets(text)]


def _flow_collection_complete(text: str) -> bool:
    stack: list[str] = []
    closing = {"]": "[", "}": "{"}
    quote: str | None = None
    at_scalar_start = True
    last_token_quoted = False
    index = 0
    while index < len(text):
        char = text[index]
        if quote == '"':
            if char == "\\":
                index += 2
                continue
            if char == '"':
                quote = None
                at_scalar_start = False
                last_token_quoted = True
            index += 1
            continue
        if quote == "'":
            if char == "'":
                if index + 1 < len(text) and text[index + 1] == "'":
                    index += 2
                    continue
                quote = None
                at_scalar_start = False
                last_token_quoted = True
            index += 1
            continue
        if char == "#" and (index == 0 or text[index - 1] in " \t\r\n"):
            newline = text.find("\n", index)
            if newline == -1:
                break
            index = newline
            continue
        if char in " \t\r\n":
            index += 1
            continue
        if char in ('"', "'"):
            if at_scalar_start:
                quote = char
                last_token_quoted = False
            else:
                at_scalar_start = False
                last_token_quoted = False
        elif char in "[{":
            stack.append(char)
            at_scalar_start = True
            last_token_quoted = False
        elif char in "]}":
            if not stack or stack.pop() != closing[char]:
                return True
            if not stack:
                return True
            at_scalar_start = False
            last_token_quoted = False
        elif char == ",":
            at_scalar_start = True
            last_token_quoted = False
        elif char == ":":
            following = text[index + 1] if index + 1 < len(text) else ""
            is_mapping_colon = last_token_quoted or (
                following == "" or following in " \t\r\n,]}"
            )
            at_scalar_start = is_mapping_colon
            last_token_quoted = False
        else:
            at_scalar_start = False
            last_token_quoted = False
        index += 1
    return False


def _parse_flow_mapping(text: str) -> dict[str, str]:
    value = strip_yaml_comment(text).strip()
    if not (value.startswith("{") and value.endswith("}")):
        raise ConfigError("update entry must be a mapping")
    inner = value[1:-1].strip()
    if not inner:
        return {}
    mapping: dict[str, str] = {}
    for part in _split_flow_items(inner):
        pair = _split_mapping_key(part, flow=True)
        if pair is None:
            raise ConfigError(f"malformed flow mapping entry: {part}")
        key, raw_value = pair
        if key in mapping:
            raise ConfigError(f"duplicate flow mapping key: {key}")
        mapping[key] = raw_value
    return mapping


def _sequence_item_content(line: str) -> str | None:
    stripped = line.lstrip(" ")
    if stripped == "-":
        return ""
    if stripped.startswith("-") and len(stripped) > 1 and stripped[1] in " \t":
        return stripped[1:].lstrip(" ")
    return None


def _is_integer_limit(limit: Scalar) -> bool:
    return isinstance(limit, int) and not isinstance(limit, bool)


def _entry_from_values(
    values: dict[str, tuple[str, int]],
    item_line: int | None = None,
) -> UpdateEntry:
    ecosystem_pair = values.get("package-ecosystem")
    if ecosystem_pair is None:
        ecosystem = UNKNOWN_ECOSYSTEM
        entry_line: int | None = None
    else:
        ecosystem_scalar = parse_scalar(ecosystem_pair[0])
        ecosystem = (
            ecosystem_scalar if isinstance(ecosystem_scalar, str) else UNKNOWN_ECOSYSTEM
        )
        entry_line = item_line if item_line is not None else ecosystem_pair[1]
    directory_pair = values.get("directory")
    if directory_pair is None:
        directory = DEFAULT_DIRECTORY
    else:
        directory_scalar = parse_scalar(directory_pair[0])
        directory = (
            directory_scalar if isinstance(directory_scalar, str) else DEFAULT_DIRECTORY
        )
    limit_pair = values.get("open-pull-requests-limit")
    if limit_pair is None:
        limit: Scalar = None
        has_limit = False
    else:
        limit = parse_scalar(limit_pair[0])
        has_limit = True
    return UpdateEntry(
        entry_line=entry_line,
        package_ecosystem=ecosystem,
        directory=directory,
        has_limit=has_limit,
        limit=limit,
    )


def _collect_quoted_scalar(
    text: str,
    item_lines: list[tuple[int, str]],
    next_index: int,
    min_indent: int | None = None,
) -> tuple[str, int]:
    while True:
        try:
            parse_scalar(text)
            return text, next_index
        except ConfigError as error:
            if "unterminated" not in str(error):
                raise
            if next_index >= len(item_lines):
                raise
            if (
                min_indent is not None
                and leading_indent(item_lines[next_index][1]) <= min_indent
            ):
                raise ConfigError("malformed update entry indentation") from error
            text += "\n" + item_lines[next_index][1].strip()
            next_index += 1


def _validate_item_structure(item_lines: list[tuple[int, str]]) -> None:
    index = 0
    total = len(item_lines)
    while index < total:
        _, raw_line = item_lines[index]
        indent = leading_indent(raw_line)
        content = strip_yaml_comment(raw_line).strip()
        if content.startswith("-") and (len(content) == 1 or content[1] in " \t"):
            content = content[1:].lstrip()
        if not content:
            index += 1
            continue
        if content.startswith(("[", "{")):
            token = content
        else:
            pair = split_mapping_key(content)
            token = pair[1].strip() if pair is not None else content
        token = strip_yaml_comment(token).strip()
        if token.startswith(("[", "{")):
            flow_text = token
            end_index = index
            while not _flow_collection_complete(flow_text):
                end_index += 1
                if end_index >= total:
                    raise ConfigError("unterminated flow collection in update entry")
                flow_text += "\n" + item_lines[end_index][1]
            stripped_flow = strip_yaml_comment(flow_text).strip()
            if stripped_flow.startswith("{"):
                _parse_flow_mapping(stripped_flow)
            elif not stripped_flow.endswith("]"):
                raise ConfigError("unterminated flow sequence in update entry")
            else:
                _split_flow_items(stripped_flow[1:-1])
            index = end_index + 1
            continue
        if token.startswith(('"', "'")):
            _, index = _collect_quoted_scalar(token, item_lines, index + 1)
            continue
        if token.startswith(("|", ">")):
            index += 1
            while index < total and leading_indent(item_lines[index][1]) > indent:
                index += 1
            continue
        index += 1


def _parse_block_item(
    item_indent: int,
    item_lines: list[tuple[int, str]],
) -> UpdateEntry:
    _validate_item_structure(item_lines)
    first_index, first_raw = item_lines[0]
    first_content = _sequence_item_content(first_raw)
    if first_content is None:
        raise ConfigError("expected a sequence item")
    if first_content.lstrip().startswith("#"):
        first_content = ""
    values: dict[str, tuple[str, int]] = {}
    if first_content.startswith("{"):
        flow_text = first_content
        next_index = 1
        while not _flow_collection_complete(flow_text):
            if next_index >= len(item_lines):
                raise ConfigError("update entry must be a mapping")
            flow_text += "\n" + item_lines[next_index][1]
            next_index += 1
        if next_index < len(item_lines):
            raise ConfigError("malformed update entry after flow mapping")
        flow = _parse_flow_mapping(flow_text)
        return _entry_from_values(
            {key: (value, first_index) for key, value in flow.items()},
            first_index,
        )

    key_indent: int | None = None
    pending_child = False
    if first_content.strip():
        position = leading_indent(first_raw) + 1
        while position < len(first_raw) and first_raw[position] in " \t":
            position += 1
        key_indent = position
        pair = split_mapping_key(first_raw[position:])
        if pair is None:
            raise ConfigError(f"malformed update entry: {first_content.strip()}")
        raw_value = pair[1]
        if strip_yaml_comment(raw_value).strip().startswith(('"', "'")):
            raw_value, _ = _collect_quoted_scalar(raw_value, item_lines, 1, key_indent)
        values[pair[0]] = (raw_value, first_index)
        pending_child = strip_yaml_comment(raw_value).strip() == ""

    item_index = 1
    while item_index < len(item_lines):
        line_index, raw_line = item_lines[item_index]
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            item_index += 1
            continue
        indent = leading_indent(raw_line)
        if key_indent is None:
            if indent <= item_indent:
                raise ConfigError("malformed update entry indentation")
            key_indent = indent
        if indent < key_indent:
            raise ConfigError("malformed update entry indentation")
        if indent > key_indent:
            pending_child = False
            item_index += 1
            continue
        if _sequence_item_content(raw_line) is not None:
            if pending_child:
                item_index += 1
                continue
            raise ConfigError(f"malformed update entry: {stripped}")
        pair = split_mapping_key(raw_line[indent:])
        if pair is None:
            raise ConfigError(f"malformed update entry: {stripped}")
        if pair[0] in values:
            raise ConfigError(f"duplicate update entry key: {pair[0]}")
        raw_value = pair[1]
        next_index = item_index + 1
        if strip_yaml_comment(raw_value).strip().startswith(('"', "'")):
            raw_value, next_index = _collect_quoted_scalar(
                raw_value, item_lines, next_index, key_indent
            )
        values[pair[0]] = (raw_value, line_index)
        pending_child = strip_yaml_comment(raw_value).strip() == ""
        item_index = next_index
    return _entry_from_values(values, first_index)


def _parse_flow_updates(raw_value: str, line_index: int) -> list[UpdateEntry]:
    value = strip_yaml_comment(raw_value).strip()
    if not (value.startswith("[") and value.endswith("]")):
        raise ConfigError("updates must be a sequence")
    inner = value[1:-1]
    if not inner.strip():
        return []
    entries: list[UpdateEntry] = []
    for part, offset in _split_flow_items_with_offsets(inner):
        flow = _parse_flow_mapping(part)
        entry_line = line_index + inner[:offset].count("\n")
        entries.append(
            _entry_from_values(
                {key: (item, entry_line) for key, item in flow.items()},
                entry_line,
            )
        )
    return entries


def parse_update_entries(text: str) -> list[UpdateEntry]:
    """Parse the top-level ``updates`` sequence from the configuration."""
    if text.startswith("\ufeff"):
        text = text[1:]
    lines = [line.rstrip("\r") for line in text.split("\n")]
    root_indent: int | None = None
    updates_index: int | None = None
    updates_indent = 0
    updates_value = ""

    for index, raw_line in enumerate(lines):
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#") or stripped in {"---", "..."}:
            continue
        indent = leading_indent(raw_line)
        if root_indent is None:
            root_indent = indent
        if indent != root_indent:
            continue
        pair = split_mapping_key(strip_yaml_comment(raw_line).strip())
        if pair is not None and pair[0] == "updates":
            if updates_index is not None:
                raise ConfigError("duplicate top-level updates key")
            updates_index = index
            updates_indent = indent
            updates_value = pair[1]

    if updates_index is None:
        return []
    if updates_value.strip():
        if not updates_value.lstrip().startswith("["):
            raise ConfigError("updates must be a sequence")
        flow_value = updates_value
        next_line_index = updates_index + 1
        while not _flow_collection_complete(flow_value):
            if next_line_index >= len(lines):
                raise ConfigError("updates must be a sequence")
            flow_value += "\n" + lines[next_line_index]
            next_line_index += 1
        return _parse_flow_updates(flow_value, updates_index)

    entries: list[UpdateEntry] = []
    item_indent: int | None = None
    current_lines: list[tuple[int, str]] = []
    for line_index in range(updates_index + 1, len(lines)):
        raw_line = lines[line_index]
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped in {"---", "..."}:
            break
        indent = leading_indent(raw_line)
        if item_indent is None:
            if indent < updates_indent:
                raise ConfigError("updates must be a sequence of mappings")
            if indent == updates_indent and _sequence_item_content(raw_line) is None:
                break
            if _sequence_item_content(raw_line) is None:
                raise ConfigError("updates must be a sequence of mappings")
            item_indent = indent
        if indent < item_indent:
            if indent == updates_indent:
                break
            raise ConfigError("updates must be a sequence of mappings")
        if indent == item_indent:
            if _sequence_item_content(raw_line) is None:
                if item_indent > updates_indent:
                    raise ConfigError("updates must be a sequence of mappings")
                break
            if current_lines:
                entries.append(_parse_block_item(item_indent, current_lines))
            current_lines = [(line_index, raw_line)]
            continue
        current_lines.append((line_index, raw_line))
    if current_lines:
        if item_indent is None:
            raise ConfigError("updates must be a sequence of mappings")
        entries.append(_parse_block_item(item_indent, current_lines))
    if not entries:
        raise ConfigError("updates must be a sequence of mappings")
    return entries


def _preceding_comment_lines(lines: list[str], line_index: int) -> list[str]:
    comments: list[str] = []
    index = line_index - 1
    while index >= 0:
        stripped = lines[index].strip()
        if stripped.startswith("#") or stripped == "":
            comments.append(stripped)
            index -= 1
            continue
        break
    return comments


def check_config(path: Path, reporter: Reporter) -> bool:
    """Run all three checks on one configuration file; return success."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        reporter.error(f"Could not read {CONFIG_PATH}: {error}")
        return False
    except UnicodeDecodeError as error:
        reporter.error(f"Could not decode {CONFIG_PATH} as UTF-8: {error}")
        return False

    lines = [line.rstrip("\r") for line in text.split("\n")]

    reporter.info("Check 1: No relative PR-limit terminology in comments...")
    relative_hits = [
        (line_index, line)
        for line_index, line in enumerate(lines, start=1)
        if RELATIVE_PR_LIMIT.search(line)
    ]
    if relative_hits:
        reporter.error(
            "Relative PR-limit terminology found — these comments drift when "
            "limits change:"
        )
        for line_index, line in relative_hits:
            print(f"  {line_index}:{line}")
        fix = "  Fix:" if not reporter.color else f"{YELLOW}  Fix:{RESET}"
        print(
            f"{fix} Replace with neutral language "
            "(e.g., 'Consolidated PR limit: ...') or"
        )
        print("       exact-value language (e.g., 'PR limit: 2 — reason').")
        print()
    else:
        reporter.success("No relative PR-limit terminology found")

    reporter.info(
        "Check 2: All update entries have open-pull-requests-limit defined..."
    )
    try:
        entries = parse_update_entries(text)
    except ConfigError as error:
        reporter.error(f"Could not parse {CONFIG_PATH}: {error}")
        return False

    missing = [entry for entry in entries if not entry.has_limit]
    if missing:
        reporter.error(
            "The following update entries are missing open-pull-requests-limit:"
        )
        for entry in missing:
            print(
                f"  ecosystem={entry.package_ecosystem!r} directory={entry.directory!r}"
            )
        fix = "  Fix:" if not reporter.color else f"{YELLOW}  Fix:{RESET}"
        print(f"{fix} Add 'open-pull-requests-limit: <N>' to each listed entry.")
        print()
    else:
        reporter.success("All update entries have open-pull-requests-limit defined")

    invalid_limits = [
        entry
        for entry in entries
        if entry.has_limit and not _is_integer_limit(entry.limit)
    ]
    if invalid_limits:
        reporter.error(
            "The following update entries have an invalid open-pull-requests-limit:"
        )
        for entry in invalid_limits:
            print(
                f"  ecosystem={entry.package_ecosystem!r} "
                f"directory={entry.directory!r}: value={entry.limit!r}"
            )
        fix = "  Fix:" if not reporter.color else f"{YELLOW}  Fix:{RESET}"
        print(f"{fix} Use an integer value such as 'open-pull-requests-limit: 2'.")
        print()

    reporter.info(
        "Check 3: Inline PR limit numbers in comments match configured values..."
    )
    mismatches: list[str] = []
    for entry in entries:
        if (
            not entry.has_limit
            or not _is_integer_limit(entry.limit)
            or entry.entry_line is None
        ):
            continue
        for comment_line in _preceding_comment_lines(lines, entry.entry_line):
            match = INLINE_PR_LIMIT.search(comment_line)
            if match is None:
                continue
            commented_digits = match.group(1)
            try:
                commented_limit = int(commented_digits)
            except ValueError:
                mismatches.append(
                    f"  ecosystem={entry.package_ecosystem!r} "
                    f"directory={entry.directory!r}: comment limit "
                    f"{commented_digits!r} is too large"
                )
                continue
            if commented_limit != entry.limit:
                mismatches.append(
                    f"  ecosystem={entry.package_ecosystem!r} "
                    f"directory={entry.directory!r}: comment says "
                    f"{commented_limit}, configured "
                    f"open-pull-requests-limit={entry.limit}"
                )
    if mismatches:
        reporter.error(
            "PR limit numbers in comments do not match configured "
            "open-pull-requests-limit:"
        )
        for mismatch in mismatches:
            print(mismatch)
        fix = "  Fix:" if not reporter.color else f"{YELLOW}  Fix:{RESET}"
        print(f"{fix} Update the comment to match the configured value, or update")
        print("       the configured value to match the intended policy.")
        print()
    else:
        reporter.success("All inline PR limit numbers match configured values")
    return True


def main() -> int:
    """Run the Dependabot configuration checks."""
    reporter = Reporter(color=color_enabled())
    path = Path(CONFIG_PATH)
    if not path.is_file():
        print(
            f"{reporter.paint(RED, '[ERROR]')} {CONFIG_PATH} not found "
            "(run from repository root)"
        )
        return 2
    print(f"{reporter.paint(BLUE, 'Validating')} {CONFIG_PATH}...", flush=True)
    print()

    parsed = check_config(path, reporter)
    print()
    if reporter.errors > 0 or not parsed:
        reporter.fail()
        print()
        print(
            f"{reporter.paint(YELLOW, 'Tip:')} Run "
            "'./scripts/check-dependabot-config.sh' locally to diagnose."
        )
        return 1
    reporter.pass_check()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
