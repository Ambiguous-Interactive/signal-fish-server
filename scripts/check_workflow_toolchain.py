#!/usr/bin/env python3
"""Validate explicit toolchain inputs on dtolnay/rust-toolchain usages."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ACTION_PREFIX = "dtolnay/rust-toolchain@v"
BLOCK_SCALAR_HEADER = (
    r"""(?P<header>[|>](?:(?P<indicator>[1-9])[+-]?|[+-](?P<indicator_tail>[1-9])?|[+-]?))"""
    r"""[ \t]*(?:#.*)?$"""
)
BLOCK_SCALAR_PATTERN = re.compile(
    r"""^(?P<indent> *)(?P<dash>- +)?"""
    r"""(?:"[^"]+"|'[^']+'|[A-Za-z0-9_.-]+) *: *"""
    r"""(?:[&!][^ \t#]+[ \t]+)*"""
    + BLOCK_SCALAR_HEADER
)
BLOCK_SCALAR_CONTINUATION_PATTERN = re.compile(
    r"""^(?P<indent> *)(?:[&!][^ \t#]+[ \t]+)*""" + BLOCK_SCALAR_HEADER
)
EMPTY_VALUE_PATTERN = re.compile(
    r"""^(?P<indent> *)(?P<dash>- +)?"""
    r"""(?:"[^"]+"|'[^']+'|[A-Za-z0-9_.-]+) *:"""
    r"""(?:[ \t]+[&!][^ \t#]+)*[ \t]*(?:#.*)?$"""
)
MAPPING_KEY_PATTERN = re.compile(
    r"""^(?P<indent> *)(?:- +)?"""
    r"""(?:"(?P<double>[^"]+)"|'(?P<single>[^']+)'|(?P<bare>[A-Za-z0-9_.-]+)) *:"""
)
STEPS_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?steps["']? *: *(?:[&!][^ \t#]+[ \t]*)*(?:#.*)?$"""
)
STEPS_SEQUENCE_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?steps["']? *: *(?:[&!][^ \t#]+[ \t]*)*(?P<value>\[.*)$"""
)
JOBS_FLOW_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?jobs["']? *: *(?P<value>\{.*)$"""
)
JOBS_BLOCK_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?jobs["']? *: *(?:[&!][^ \t#]+[ \t]*)*(?:#.*)?$"""
)
USES_PATTERN = re.compile(
    r'^(?P<indent> *)(?:- +)?["\']?uses["\']? *: *(?P<value>.*)$'
)
WITH_PATTERN = re.compile(
    r'^(?P<indent> *)(?:- +)?["\']?with["\']? *: *(?P<value>.*)$'
)
TOOLCHAIN_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?toolchain["']? *: *(?P<value>.*)$"""
)
MERGE_PATTERN = re.compile(
    r"""^(?P<indent> *)["']?<<["']? *: *(?P<value>.*)$"""
)
STEP_PATTERN = re.compile(r"^(?P<indent> *)-(?: +|$)")
CHANNEL_PATTERN = re.compile(
    r"""^[ \t]*channel[ \t]*=[ \t]*(?:"(?P<double>[^"]+)"|'(?P<single>[^']+)'|(?P<bare>[^#\s]+))"""
)
YAML_NULL_VALUES = frozenset({"~", "null", "Null", "NULL"})
ANCHOR_PATTERN = re.compile(r"(?:^|[\s:])&(?P<name>[A-Za-z0-9_.-]+)")


def repository_root() -> Path:
    """Return the Git worktree root, or the current directory outside Git."""
    git = shutil.which("git")
    if git is None:
        return Path.cwd()
    try:
        result = subprocess.run(
            [git, "rev-parse", "--show-toplevel"],
            capture_output=True,
            check=False,
            text=True,
        )
    except OSError:
        return Path.cwd()
    if result.returncode == 0 and result.stdout.strip():
        return Path(result.stdout.strip())
    return Path.cwd()


def leading_spaces(text: str) -> int:
    """Count leading ASCII spaces."""
    return len(text) - len(text.lstrip(" "))


def strip_yaml_comment(value: str) -> str:
    """Remove a YAML comment that starts outside a quoted scalar."""
    quote = ""
    quote_allowed = True
    escaped = False
    index = 0
    while index < len(value):
        character = value[index]
        if quote:
            if escaped:
                escaped = False
            elif character == "\\" and quote == '"':
                escaped = True
            elif character == quote:
                if (
                    quote == "'"
                    and index + 1 < len(value)
                    and value[index + 1] == "'"
                ):
                    index += 2
                    continue
                quote = ""
            index += 1
            continue
        if character in "\"'":
            if quote_allowed or value[:index].rstrip() == "-":
                quote = character
            quote_allowed = False
            index += 1
            continue
        if character in "[{,":
            quote_allowed = True
        elif character == ":":
            following = value[index + 1] if index + 1 < len(value) else ""
            quote_allowed = (
                not following
                or following.isspace()
                or following in "\"'[{"
            )
        elif character == "#" and (index == 0 or value[index - 1].isspace()):
            return value[:index]
        elif not character.isspace():
            quote_allowed = False
        index += 1
    return value


def strip_node_properties(value: str) -> str:
    """Remove leading YAML anchors and tags from a scalar or collection."""
    value = value.strip()
    while value.startswith(("&", "!")):
        parts = value.split(None, 1)
        if len(parts) == 1:
            return ""
        value = parts[1].strip()
    return value


def anchored_node_value(definition: str, name: str) -> str | None:
    """Return the scalar or collection text attached to an anchor token."""
    marker = f"&{name}"
    position = definition.find(marker)
    if position < 0:
        return None
    rest = definition[position + len(marker) :].lstrip()
    if not rest:
        return ""
    if rest[0] in "\"'":
        quote = rest[0]
        end = rest.find(quote, 1)
        return rest[1:end] if end >= 0 else rest[1:]
    current: list[str] = []
    depth = 0
    quote = ""
    escaped = False
    for character in rest:
        if quote:
            current.append(character)
            if escaped:
                escaped = False
            elif character == "\\" and quote == '"':
                escaped = True
            elif character == quote:
                quote = ""
            continue
        if character in "\"'":
            quote = character
            current.append(character)
            continue
        if character in "[{":
            depth += 1
            current.append(character)
            continue
        if character in "]}":
            if depth == 0:
                break
            depth -= 1
            current.append(character)
            continue
        if depth == 0 and character in ",#":
            break
        current.append(character)
    return "".join(current).strip()


def effective_key_indent(line: str) -> int:
    """Return the indentation of the key after an optional sequence marker."""
    match = re.match(r"^(?P<prefix> *- +)", line)
    if match is not None:
        return len(match.group("prefix"))
    return leading_spaces(line)


def mapping_key(line: str) -> tuple[str, int] | None:
    """Return a block mapping key and its effective indentation."""
    match = MAPPING_KEY_PATTERN.match(line)
    if match is None:
        return None
    key = (
        match.group("double")
        or match.group("single")
        or match.group("bare")
        or ""
    )
    return key, len(match.group("indent"))


def previous_mapping_key(
    lines: list[str], blocked: set[int], start: int, max_indent: int
) -> tuple[str, int] | None:
    """Return the nearest structural key above a line with lower indentation."""
    for index in range(start - 1, -1, -1):
        if index in blocked:
            continue
        line = lines[index]
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        key = mapping_key(line)
        if key is not None and key[1] < max_indent:
            return key
    return None


def is_job_steps_key(lines: list[str], blocked: set[int], index: int) -> bool:
    """Return whether a steps key belongs to jobs.<job_id>.steps."""
    key = mapping_key(lines[index])
    if key is None or key[0] != "steps":
        return False
    parent = previous_mapping_key(lines, blocked, index, key[1])
    if parent is None:
        return False
    grandparent = previous_mapping_key(lines, blocked, index, parent[1])
    return grandparent == ("jobs", 0)


def joined_source(parts: list[tuple[str, int]]) -> tuple[str, list[int]]:
    """Join cleaned flow fragments and map every character to its source line."""
    chunks: list[str] = []
    origins: list[int] = []
    for text, line_number in parts:
        if not text:
            continue
        if chunks:
            chunks.append(" ")
            origins.append(line_number)
        chunks.append(text)
        origins.extend([line_number] * len(text))
    return "".join(chunks), origins


def flow_balance(text: str) -> int:
    """Return the brace balance of a YAML flow mapping fragment."""
    depth = 0
    quote = ""
    quote_allowed = True
    escaped = False
    value = strip_yaml_comment(text)
    for position, character in enumerate(value):
        if quote:
            if escaped:
                escaped = False
            elif character == "\\" and quote == '"':
                escaped = True
            elif character == quote:
                quote = ""
            continue
        if character in "\"'":
            if quote_allowed:
                quote = character
            quote_allowed = False
            continue
        if character in "{[":
            depth += 1
            quote_allowed = True
        elif character in "}]":
            depth -= 1
            quote_allowed = False
        elif character == ",":
            quote_allowed = True
        elif character == ":":
            following = value[position + 1] if position + 1 < len(value) else ""
            quote_allowed = (
                not following
                or following.isspace()
                or following in "\"'[{"
            )
        elif not character.isspace():
            quote_allowed = False
    return depth


def join_multiline_flow_steps(
    lines: list[str], blocked: set[int]
) -> tuple[list[str], dict[int, int]]:
    """Join multiline flow-style step mappings without changing line count."""
    result = list(lines)
    action_lines: dict[int, int] = {}
    index = 0
    while index < len(result):
        if index in blocked:
            index += 1
            continue
        stripped = result[index].strip()
        if STEP_PATTERN.match(result[index]) and stripped.startswith("- {"):
            depth = flow_balance(result[index])
            end = index
            while depth > 0 and end + 1 < len(result):
                end += 1
                if end in blocked:
                    break
                depth += flow_balance(result[end])
            if depth == 0:
                indent = result[index][
                    : len(result[index]) - len(result[index].lstrip(" "))
                ]
                parts = []
                for part_index in range(index, end + 1):
                    cleaned = strip_yaml_comment(result[part_index]).strip()
                    if cleaned:
                        parts.append((cleaned, part_index + 1))
                text, origins = joined_source(parts)
                brace = text.find("{")
                if brace >= 0:
                    mapping = text[brace:]
                    raw_action = flow_mapping_value(mapping, "uses")
                    action = (
                        unquote_scalar(raw_action)
                        if raw_action is not None
                        else None
                    )
                    if action is not None and action.startswith(ACTION_PREFIX):
                        key_offset = flow_mapping_key_offset(mapping, "uses")
                        if (
                            key_offset is not None
                            and brace + key_offset < len(origins)
                        ):
                            action_lines[index] = origins[brace + key_offset]
                result[index] = indent + text
                for blank_index in range(index + 1, end + 1):
                    result[blank_index] = ""
                index = end
        index += 1
    return result, action_lines


def unquote_scalar(value: str) -> str:
    """Return a YAML scalar without surrounding quotes or an inline comment."""
    value = strip_node_properties(value)
    if not value:
        return ""
    if value[0] in "\"'":
        quote = value[0]
        end = value.find(quote, 1)
        if end >= 0:
            return value[1:end]
        return value[1:]
    return strip_yaml_comment(value).strip()


def block_scalar_lines(lines: list[str]) -> set[int]:
    """Return indexes of lines that belong to a block scalar."""
    blocked: set[int] = set()
    headers: set[int] = set()
    block_threshold: int | None = None
    for index, line in enumerate(lines):
        if block_threshold is not None:
            if index in headers:
                blocked.add(index)
                continue
            if not line.strip():
                blocked.add(index)
                continue
            if line.lstrip().startswith("#"):
                continue
            indent = leading_spaces(line)
            if indent >= block_threshold:
                blocked.add(index)
                continue
            block_threshold = None
        if line.lstrip().startswith("#"):
            continue
        match = BLOCK_SCALAR_PATTERN.match(line)
        if match is not None:
            parent_indent = len(match.group("indent"))
            dash = match.group("dash") or ""
            key_indent = parent_indent + len(dash)
            indicator = match.group("indicator") or match.group("indicator_tail")
            if indicator is not None:
                block_threshold = key_indent + int(indicator)
            else:
                block_threshold = key_indent + 1
            continue
        empty_value = EMPTY_VALUE_PATTERN.match(line)
        if empty_value is None:
            continue
        dash = empty_value.group("dash") or ""
        key_indent = len(empty_value.group("indent")) + len(dash)
        header_index = index + 1
        while header_index < len(lines):
            if header_index in blocked:
                header_index = len(lines)
                break
            candidate = lines[header_index]
            if not candidate.strip() or candidate.lstrip().startswith("#"):
                header_index += 1
                continue
            break
        if header_index >= len(lines):
            continue
        header = BLOCK_SCALAR_CONTINUATION_PATTERN.match(lines[header_index])
        if header is None or len(header.group("indent")) < key_indent:
            continue
        headers.add(header_index)
        blocked.add(header_index)
        indicator = header.group("indicator") or header.group("indicator_tail")
        if indicator is not None:
            block_threshold = key_indent + int(indicator)
        else:
            block_threshold = key_indent + 1
    return blocked


def flow_mapping_value(value: str, key: str) -> str | None:
    """Return a top-level key value from a YAML flow mapping."""
    for entry in flow_entries(value):
        entry_key, separator, entry_value = entry.partition(":")
        if separator and entry_key.strip().strip("\"'") == key:
            return entry_value.strip()
    return None


def flow_mapping_value_with_offset(
    value: str, key: str
) -> tuple[str, int] | None:
    """Return a direct flow mapping value and its offset."""
    for entry, offset in flow_entries_with_offsets(value):
        entry_key, separator, entry_value = entry.partition(":")
        if separator and entry_key.strip().strip("\"'") == key:
            leading = len(entry_value) - len(entry_value.lstrip())
            return (
                entry_value.strip(),
                offset + len(entry_key) + 1 + leading,
            )
    return None


def resolve_action_alias(
    value: str,
    lines: list[str] | None,
    blocked: set[int] | None,
    anchors: dict[str, list[int]] | None,
    seen: set[str] | None = None,
    before: int | None = None,
) -> str:
    """Resolve YAML aliases used as an action reference."""
    if lines is None or blocked is None or anchors is None:
        return value
    seen = seen or set()
    current_before = before
    while value.startswith("*"):
        name = value[1:]
        if name in seen:
            return ""
        anchor_index = resolve_anchor_index(anchors, name, current_before)
        if anchor_index is None:
            return ""
        seen.add(name)
        current_before = anchor_index
        definition = lines[anchor_index]
        node = anchored_node_value(definition, name)
        if node is not None:
            value = unquote_scalar(node)
            continue
        stripped = definition.strip()
        if stripped.startswith("- "):
            stripped = stripped[2:].strip()
        stripped = strip_node_properties(stripped)
        if stripped.startswith("{"):
            raw = flow_mapping_value(stripped, "uses")
            if raw is not None:
                raw = unquote_scalar(raw)
        else:
            match = USES_PATTERN.match(definition)
            if match is not None:
                raw = unquote_scalar(match.group("value"))
            else:
                _, separator, definition_value = definition.partition(":")
                if separator:
                    raw = unquote_scalar(definition_value)
                else:
                    raw = strip_node_properties(stripped)
        if raw is None:
            return ""
        value = raw
    return value


def action_name(
    line: str,
    lines: list[str] | None = None,
    blocked: set[int] | None = None,
    index: int | None = None,
    anchors: dict[str, list[int]] | None = None,
) -> str | None:
    """Return an active action reference from a uses line, if any."""
    stripped = line.strip()
    if stripped.startswith("- "):
        stripped = stripped[2:].strip()
    stripped = strip_node_properties(stripped)
    if stripped.startswith("{"):
        value = flow_mapping_value(stripped, "uses")
        if value is None:
            return None
        return resolve_action_alias(
            unquote_scalar(value), lines, blocked, anchors, before=index
        )
    match = USES_PATTERN.match(line)
    if match is None:
        return None
    value = unquote_scalar(match.group("value"))
    if value.startswith(("|", ">")):
        if lines is None or blocked is None or index is None:
            return None
        body = []
        for body_index in range(index + 1, len(lines)):
            if body_index not in blocked:
                break
            body.append(lines[body_index].strip())
        action = " ".join(part for part in body if part)
        return resolve_action_alias(
            action, lines, blocked, anchors, before=index
        )
    if not value and lines is not None and blocked is not None and index is not None:
        key_indent = effective_key_indent(line)
        probe = index + 1
        while probe < len(lines):
            if probe in blocked:
                break
            candidate = lines[probe]
            if not candidate.strip() or candidate.lstrip().startswith("#"):
                probe += 1
                continue
            break
        if (
            probe < len(lines)
            and probe in blocked
            and BLOCK_SCALAR_CONTINUATION_PATTERN.match(lines[probe])
            is not None
        ):
            body = []
            for body_index in range(probe + 1, len(lines)):
                if body_index not in blocked:
                    break
                body.append(lines[body_index].strip())
            action = " ".join(part for part in body if part)
            return resolve_action_alias(
                action, lines, blocked, anchors, before=index
            )
        body = []
        for body_index in range(index + 1, len(lines)):
            if body_index in blocked:
                break
            body_line = lines[body_index]
            if not body_line.strip():
                break
            if body_line.lstrip().startswith("#"):
                continue
            if leading_spaces(body_line) <= key_indent:
                break
            body.append(body_line.strip())
        value = unquote_scalar(" ".join(body))
    return resolve_action_alias(value, lines, blocked, anchors, before=index)


def join_multiline_flow_with(
    lines: list[str], blocked: set[int]
) -> list[str]:
    """Join multiline flow-style with mappings without changing line count."""
    result = list(lines)
    index = 0
    while index < len(result):
        if index in blocked:
            index += 1
            continue
        line = result[index]
        match = WITH_PATTERN.match(line)
        if match is None:
            index += 1
            continue
        value = strip_node_properties(
            strip_yaml_comment(match.group("value")).strip()
        )
        start = index
        if value:
            if not value.startswith("{"):
                index += 1
                continue
            depth = flow_balance(line)
        else:
            probe = index + 1
            while probe < len(result):
                if probe in blocked:
                    break
                candidate = result[probe]
                if not candidate.strip() or candidate.lstrip().startswith("#"):
                    probe += 1
                    continue
                break
            if probe >= len(result) or probe in blocked:
                index += 1
                continue
            candidate = strip_node_properties(
                strip_yaml_comment(result[probe]).strip()
            )
            if not candidate.startswith("{"):
                index += 1
                continue
            start = probe
            depth = flow_balance(result[probe])
        end = start
        while depth > 0 and end + 1 < len(result):
            end += 1
            if end in blocked:
                break
            depth += flow_balance(result[end])
        if depth == 0:
            parts = []
            for part in result[start : end + 1]:
                cleaned = strip_yaml_comment(part).strip()
                if cleaned:
                    parts.append(cleaned)
            if start == index:
                indent = result[index][
                    : len(result[index]) - len(result[index].lstrip(" "))
                ]
                result[index] = indent + " ".join(parts)
            else:
                prefix = strip_yaml_comment(result[index]).rstrip()
                result[index] = prefix + " " + " ".join(parts)
            for blank_index in range(index + 1, end + 1):
                result[blank_index] = ""
            index = end
        index += 1
    return result


def join_multiline_flow_step_sequences(
    lines: list[str], blocked: set[int]
) -> tuple[list[str], dict[int, list[int]]]:
    """Join flow-style steps sequences and keep each entry's source line."""
    result = list(lines)
    entry_lines: dict[int, list[int]] = {}
    index = 0
    while index < len(result):
        if index in blocked:
            index += 1
            continue
        line = result[index]
        match = STEPS_SEQUENCE_PATTERN.match(line)
        start = index
        if match is not None:
            value = strip_node_properties(
                strip_yaml_comment(match.group("value")).strip()
            )
            if not value.startswith("[") or flow_balance(line) <= 0:
                index += 1
                continue
            depth = flow_balance(line)
        else:
            steps_match = STEPS_PATTERN.match(line)
            if steps_match is None:
                index += 1
                continue
            key_indent = len(steps_match.group("indent"))
            probe = index + 1
            while probe < len(result):
                if probe in blocked:
                    break
                candidate = result[probe]
                if not candidate.strip() or candidate.lstrip().startswith("#"):
                    probe += 1
                    continue
                break
            if probe >= len(result) or probe in blocked:
                index += 1
                continue
            candidate = result[probe]
            if (
                leading_spaces(candidate) <= key_indent
                or not candidate.strip().startswith("[")
            ):
                index += 1
                continue
            start = probe
            depth = flow_balance(candidate)
        end = start
        while depth > 0 and end + 1 < len(result):
            end += 1
            if end in blocked:
                break
            depth += flow_balance(result[end])
        if depth != 0:
            index += 1
            continue
        parts = []
        for part_index in range(start, end + 1):
            cleaned = strip_yaml_comment(result[part_index]).strip()
            if cleaned:
                parts.append((cleaned, part_index + 1))
        text, origins = joined_source(parts)
        bracket = text.find("[")
        if bracket < 0:
            index += 1
            continue
        sequence_origins = origins[bracket:]
        sequence_entries = flow_sequence_entries_with_offsets(text[bracket:])
        lines_for_entries = []
        for entry, offset in sequence_entries:
            uses_offset = flow_mapping_key_offset(entry, "uses")
            absolute = offset if uses_offset is None else offset + uses_offset
            if absolute < len(sequence_origins):
                lines_for_entries.append(sequence_origins[absolute])
            else:
                lines_for_entries.append(start + 1)
        if lines_for_entries:
            entry_lines[index] = lines_for_entries
        if start == index:
            indent = result[index][
                : len(result[index]) - len(result[index].lstrip(" "))
            ]
            result[index] = indent + text
        else:
            prefix = strip_yaml_comment(result[index]).rstrip()
            result[index] = prefix + " " + text
        for blank_index in range(index + 1, end + 1):
            result[blank_index] = ""
        index = end
        index += 1
    return result, entry_lines


def join_multiline_flow_jobs(
    lines: list[str], blocked: set[int]
) -> tuple[list[str], dict[int, list[int]]]:
    """Join flow-style jobs mappings and track action source lines."""
    result = list(lines)
    action_lines: dict[int, list[int]] = {}
    index = 0
    while index < len(result):
        if index in blocked:
            index += 1
            continue
        line = result[index]
        match = JOBS_FLOW_PATTERN.match(line)
        start = index
        if match is not None:
            if match.group("indent"):
                index += 1
                continue
            value = strip_node_properties(
                strip_yaml_comment(match.group("value")).strip()
            )
            if not value.startswith("{") or flow_balance(line) <= 0:
                index += 1
                continue
            depth = flow_balance(line)
        else:
            jobs_match = JOBS_BLOCK_PATTERN.match(line)
            if jobs_match is None or jobs_match.group("indent"):
                index += 1
                continue
            key_indent = len(jobs_match.group("indent"))
            probe = index + 1
            while probe < len(result):
                if probe in blocked:
                    break
                candidate = result[probe]
                if not candidate.strip() or candidate.lstrip().startswith("#"):
                    probe += 1
                    continue
                break
            if probe >= len(result) or probe in blocked:
                index += 1
                continue
            candidate = result[probe]
            if (
                leading_spaces(candidate) <= key_indent
                or not candidate.strip().startswith("{")
            ):
                index += 1
                continue
            start = probe
            depth = flow_balance(candidate)
        end = start
        while depth > 0 and end + 1 < len(result):
            end += 1
            if end in blocked:
                break
            depth += flow_balance(result[end])
        if depth != 0:
            index += 1
            continue
        parts = []
        for part_index in range(start, end + 1):
            cleaned = strip_yaml_comment(result[part_index]).strip()
            if cleaned:
                parts.append((cleaned, part_index + 1))
        text, origins = joined_source(parts)
        brace = text.find("{")
        if brace < 0:
            index += 1
            continue
        jobs_text = text[brace:]
        jobs_origins = origins[brace:]
        found = []
        for job, job_offset in flow_entries_with_offsets(jobs_text):
            _, separator, job_value = job.partition(":")
            if not separator:
                continue
            job_value = job_value.strip()
            job_value_offset = job_offset + job.find(job_value)
            steps_info = flow_mapping_value_with_offset(job_value, "steps")
            if steps_info is None:
                continue
            raw_steps, steps_offset = steps_info
            steps_value = strip_node_properties(
                strip_yaml_comment(raw_steps).strip()
            )
            shift = raw_steps.find(steps_value)
            if shift > 0:
                steps_offset += shift
            for step, step_offset in flow_sequence_entries_with_offsets(
                steps_value
            ):
                raw_action = flow_mapping_value(step, "uses")
                action = (
                    unquote_scalar(raw_action) if raw_action is not None else None
                )
                if action is None or not action.startswith(ACTION_PREFIX):
                    continue
                absolute = job_value_offset + steps_offset + step_offset
                uses_offset = flow_mapping_key_offset(step, "uses")
                if uses_offset is not None:
                    absolute += uses_offset
                if absolute < len(jobs_origins):
                    found.append(jobs_origins[absolute])
                else:
                    found.append(start + 1)
        if found:
            action_lines[index] = found
        if start == index:
            indent = result[index][
                : len(result[index]) - len(result[index].lstrip(" "))
            ]
            result[index] = indent + text
        else:
            prefix = strip_yaml_comment(result[index]).rstrip()
            result[index] = prefix + " " + text
        for blank_index in range(index + 1, end + 1):
            result[blank_index] = ""
        index = end
        index += 1
    return result, action_lines


def step_key_indent(line: str, step_indent: int) -> int:
    """Return the indentation of the first key in a step."""
    match = re.match(
        r"""^(?P<prefix> *(?:- +)?)(?:"[^"]+"|'[^']+'|[A-Za-z0-9_.-]+) *:""",
        line,
    )
    if match is None:
        return step_indent + 2
    return len(match.group("prefix"))


def step_first_key_indent(
    lines: list[str], blocked: set[int], step_start: int, step_indent: int
) -> int:
    """Return the key indentation for a step, including a bare marker."""
    if lines[step_start].strip() == "-":
        for index in range(step_start + 1, len(lines)):
            if index in blocked:
                continue
            line = lines[index]
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            return leading_spaces(line)
        return step_indent + 2
    return step_key_indent(lines[step_start], step_indent)


def flow_entries_with_offsets(value: str) -> list[tuple[str, int]]:
    """Return top-level flow mapping entries with their start offsets."""
    value = strip_node_properties(strip_yaml_comment(value))
    if not value.startswith("{"):
        return []
    entries: list[tuple[str, int]] = []
    current: list[str] = []
    entry_start = 0
    depth = 0
    quote = ""
    quote_allowed = True
    escaped = False
    closed = False
    for position, character in enumerate(value):
        if quote:
            current.append(character)
            if escaped:
                escaped = False
            elif character == "\\" and quote == '"':
                escaped = True
            elif character == quote:
                quote = ""
            continue
        if character in "\"'":
            current.append(character)
            if quote_allowed:
                quote = character
            quote_allowed = False
            continue
        if character == "{":
            depth += 1
            if depth == 1:
                entry_start = position + 1
                quote_allowed = True
                continue
            current.append(character)
            quote_allowed = True
            continue
        if character == "}":
            depth -= 1
            if depth == 0:
                closed = True
                if current:
                    entries.append(("".join(current), entry_start))
                break
            current.append(character)
            quote_allowed = False
            continue
        if character == "," and depth == 1:
            entries.append(("".join(current), entry_start))
            current = []
            entry_start = position + 1
            quote_allowed = True
            continue
        if character == ":":
            current.append(character)
            following = value[position + 1] if position + 1 < len(value) else ""
            quote_allowed = (
                not following
                or following.isspace()
                or following in "\"'[{"
            )
            continue
        if not character.isspace():
            quote_allowed = False
        current.append(character)
    if not closed:
        return []
    return entries


def flow_entries(value: str) -> list[str]:
    """Return the top-level entries of a YAML flow mapping."""
    return [entry for entry, _ in flow_entries_with_offsets(value)]


def flow_mapping_key_offset(value: str, key: str) -> int | None:
    """Return the offset of a direct flow mapping key, if present."""
    for entry, offset in flow_entries_with_offsets(value):
        entry_key, separator, _ = entry.partition(":")
        if separator and entry_key.strip().strip("\"'") == key:
            leading = len(entry) - len(entry.lstrip())
            return offset + leading
    return None


def resolve_node_alias(
    value: str,
    lines: list[str] | None,
    blocked: set[int] | None,
    anchors: dict[str, list[int]] | None,
    seen: set[str] | None = None,
    before: int | None = None,
) -> str:
    """Resolve a scalar alias to its anchored YAML node value."""
    if lines is None or blocked is None or anchors is None:
        return value
    seen = seen or set()
    current_before = before
    while value.startswith("*"):
        name = value[1:]
        if name in seen:
            return ""
        anchor_index = resolve_anchor_index(anchors, name, current_before)
        if anchor_index is None:
            return ""
        seen.add(name)
        current_before = anchor_index
        definition = lines[anchor_index]
        node = anchored_node_value(definition, name)
        if node is not None:
            value = unquote_scalar(node)
            continue
        stripped = definition.strip()
        if stripped.startswith("- "):
            stripped = stripped[2:].strip()
        _, separator, definition_value = definition.partition(":")
        if separator:
            value = unquote_scalar(definition_value)
        else:
            value = unquote_scalar(stripped)
    return value


def merged_toolchain(
    value: str,
    lines: list[str] | None,
    blocked: set[int] | None,
    anchors: dict[str, list[int]] | None,
    before: int | None,
) -> bool:
    """Return whether an alias used by a YAML merge key supplies toolchain."""
    if lines is None or blocked is None or anchors is None:
        return False
    scalar = unquote_scalar(value)
    if scalar.startswith("*"):
        return alias_toolchain(
            lines, blocked, scalar[1:], anchors, set(), before
        )
    if scalar.startswith("["):
        for entry in flow_sequence_entries(scalar):
            entry = unquote_scalar(entry)
            if entry.startswith("*") and alias_toolchain(
                lines, blocked, entry[1:], anchors, set(), before
            ):
                return True
    return False


def inline_toolchain(
    value: str,
    lines: list[str] | None = None,
    blocked: set[int] | None = None,
    anchors: dict[str, list[int]] | None = None,
    before: int | None = None,
) -> bool:
    """Return whether an inline with mapping has a nonempty toolchain key."""
    for entry in flow_entries(value):
        entry_key, separator, entry_value = entry.partition(":")
        if not separator:
            continue
        key = entry_key.strip().strip("\"'")
        if key == "<<":
            if merged_toolchain(entry_value, lines, blocked, anchors, before):
                return True
            continue
        if key == "toolchain":
            scalar = unquote_scalar(entry_value)
            if scalar.startswith("*"):
                scalar = resolve_node_alias(
                    scalar, lines, blocked, anchors, before=before
                )
            return bool(scalar) and scalar not in YAML_NULL_VALUES
    return False


def flow_sequence_entries_with_offsets(value: str) -> list[tuple[str, int]]:
    """Return top-level flow sequence entries with their start offsets."""
    value = strip_node_properties(strip_yaml_comment(value)).strip()
    if not value.startswith("["):
        return []
    entries: list[tuple[str, int]] = []
    current: list[str] = []
    entry_start = 0
    depth = 0
    quote = ""
    quote_allowed = True
    escaped = False
    closed = False
    for position, character in enumerate(value):
        if quote:
            current.append(character)
            if escaped:
                escaped = False
            elif character == "\\" and quote == '"':
                escaped = True
            elif character == quote:
                quote = ""
            continue
        if character in "\"'":
            current.append(character)
            if quote_allowed:
                quote = character
            quote_allowed = False
            continue
        if character in "[{":
            depth += 1
            if depth == 1:
                entry_start = position + 1
                quote_allowed = True
                continue
            current.append(character)
            quote_allowed = True
            continue
        if character in "]}":
            depth -= 1
            if depth == 0:
                closed = character == "]"
                if closed and current:
                    entries.append(("".join(current), entry_start))
                break
            current.append(character)
            quote_allowed = False
            continue
        if character == "," and depth == 1:
            entries.append(("".join(current), entry_start))
            current = []
            entry_start = position + 1
            quote_allowed = True
            continue
        if character == ":":
            current.append(character)
            following = value[position + 1] if position + 1 < len(value) else ""
            quote_allowed = (
                not following
                or following.isspace()
                or following in "\"'[{"
            )
            continue
        if not character.isspace():
            quote_allowed = False
        current.append(character)
    if not closed:
        return []
    return entries


def flow_sequence_entries(value: str) -> list[str]:
    """Return the top-level entries of a YAML flow sequence."""
    return [entry for entry, _ in flow_sequence_entries_with_offsets(value)]


def toolchain_value(
    lines: list[str],
    blocked: set[int],
    index: int,
    key_indent: int,
    value: str,
    anchors: dict[str, list[int]] | None = None,
) -> str:
    """Return a toolchain scalar, including block and next-line continuations."""
    if value.startswith(("|", ">")):
        body = []
        for body_index in range(index + 1, len(lines)):
            if body_index not in blocked:
                break
            body.append(lines[body_index].strip())
        return " ".join(part for part in body if part)
    if value:
        if value.startswith("*"):
            value = resolve_node_alias(
                value, lines, blocked, anchors, before=index
            )
        return "" if value in YAML_NULL_VALUES else value
    probe = index + 1
    while probe < len(lines):
        if probe in blocked:
            break
        candidate = lines[probe]
        if not candidate.strip() or candidate.lstrip().startswith("#"):
            probe += 1
            continue
        break
    if probe < len(lines) and probe in blocked:
        if not lines[probe].lstrip().startswith(("|", ">")):
            return ""
        body = []
        for body_index in range(probe + 1, len(lines)):
            if body_index not in blocked:
                break
            body.append(lines[body_index].strip())
        return " ".join(part for part in body if part)
    body = []
    for body_index in range(index + 1, len(lines)):
        if body_index in blocked:
            break
        body_line = lines[body_index]
        if not body_line.strip():
            break
        if body_line.lstrip().startswith("#"):
            continue
        if leading_spaces(body_line) <= key_indent:
            break
        body.append(body_line.strip())
    scalar = " ".join(body)
    if scalar.startswith("*"):
        scalar = resolve_node_alias(
            scalar, lines, blocked, anchors, before=index
        )
    return "" if scalar in YAML_NULL_VALUES else scalar


def collect_anchors(
    lines: list[str], blocked: set[int]
) -> dict[str, list[int]]:
    """Return every definition line for each YAML anchor name."""
    anchors: dict[str, list[int]] = {}
    for index, line in enumerate(lines):
        if index in blocked:
            continue
        match = ANCHOR_PATTERN.search(strip_yaml_comment(line))
        if match is not None:
            anchors.setdefault(match.group("name"), []).append(index)
    return anchors


def resolve_anchor_index(
    anchors: dict[str, list[int]],
    name: str,
    before: int | None,
) -> int | None:
    """Return the latest anchor definition at or before a use site."""
    candidates = anchors.get(name)
    if not candidates:
        return None
    if before is None:
        return candidates[-1]
    earlier = [index for index in candidates if index <= before]
    return earlier[-1] if earlier else None


def alias_toolchain(
    lines: list[str],
    blocked: set[int],
    name: str,
    anchors: dict[str, list[int]],
    seen: set[str],
    before: int | None = None,
) -> bool:
    """Resolve a YAML alias to a with mapping and check its toolchain input."""
    if name in seen:
        return False
    anchor_index = resolve_anchor_index(anchors, name, before)
    if anchor_index is None:
        return False
    seen.add(name)
    line = lines[anchor_index]
    node = anchored_node_value(line, name)
    if node is None:
        return False
    node = strip_node_properties(node)
    if node.startswith("{"):
        return inline_toolchain(
            node, lines, blocked, anchors, before=anchor_index
        )
    if node.startswith("*"):
        return alias_toolchain(
            lines, blocked, node[1:], anchors, seen, anchor_index
        )
    if node:
        return False
    parent_indent = effective_key_indent(line)
    return mapping_has_toolchain(
        lines, blocked, anchor_index, parent_indent, anchors, seen
    )


def mapping_has_toolchain(
    lines: list[str],
    blocked: set[int],
    start_index: int,
    parent_indent: int,
    anchors: dict[str, list[int]],
    seen: set[str],
) -> bool:
    """Return whether a block mapping has a direct nonempty toolchain key."""
    with_key_indent: int | None = None
    index = start_index + 1
    while index < len(lines):
        if index in blocked:
            index += 1
            continue
        line = lines[index]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            index += 1
            continue
        key_line_indent = effective_key_indent(line)
        if key_line_indent <= parent_indent:
            return False
        if with_key_indent is None:
            with_key_indent = key_line_indent
        if key_line_indent == with_key_indent:
            merge_match = MERGE_PATTERN.match(line)
            if merge_match is not None and merged_toolchain(
                merge_match.group("value"), lines, blocked, anchors, index
            ):
                return True
            match = TOOLCHAIN_PATTERN.match(line)
            if match is not None:
                value = unquote_scalar(match.group("value"))
                if value.startswith("*"):
                    return alias_toolchain(
                        lines, blocked, value[1:], anchors, seen, index
                    )
                value = toolchain_value(
                    lines, blocked, index, key_line_indent, value, anchors
                )
                return bool(value)
        index += 1
    return False


def step_has_toolchain(
    lines: list[str],
    blocked: set[int],
    step_start: int,
    step_indent: int,
    anchors: dict[str, list[int]] | None = None,
) -> bool:
    """Return whether the step owns a toolchain input under its with block."""
    anchors = anchors or {}
    start_line = lines[step_start].strip()
    if start_line.startswith("- "):
        start_line = start_line[2:].strip()
    start_line = strip_node_properties(start_line)
    if start_line.startswith("{"):
        with_value = flow_mapping_value(start_line, "with")
        if with_value is None:
            return False
        with_value = unquote_scalar(with_value)
        if with_value.startswith("*"):
            return alias_toolchain(
                lines, blocked, with_value[1:], anchors, set(), step_start
            )
        return inline_toolchain(
            with_value, lines, blocked, anchors, before=step_start
        )

    key_indent = step_first_key_indent(lines, blocked, step_start, step_indent)
    with_indent: int | None = None
    index = step_start
    while index < len(lines):
        if index in blocked:
            index += 1
            continue
        line = lines[index]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            index += 1
            continue

        indent = leading_spaces(line)
        key_line_indent = effective_key_indent(line)
        if index > step_start:
            if indent < step_indent:
                return False
            if indent == step_indent:
                return False

        if with_indent is None:
            match = WITH_PATTERN.match(line)
            if match is not None and key_line_indent == key_indent:
                value = unquote_scalar(match.group("value"))
                if value.startswith("*"):
                    return alias_toolchain(
                        lines, blocked, value[1:], anchors, set(), index
                    )
                if value:
                    return inline_toolchain(
                        value, lines, blocked, anchors, before=index
                    )
                with_indent = key_indent
                return mapping_has_toolchain(
                    lines, blocked, index, key_indent, anchors, set()
                )
        index += 1
    return False


def pinned_toolchain(root: Path) -> str:
    """Return the rust-toolchain.toml channel, or the historical fallback."""
    path = root / "rust-toolchain.toml"
    try:
        content = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return "1.88.0"
    for line in content.splitlines():
        match = CHANNEL_PATTERN.match(line)
        if match is None:
            continue
        return match.group("double") or match.group("single") or match.group("bare")
    return "1.88.0"


class Output:
    """Small color-aware reporter that matches the shell entrypoint output."""

    def __init__(self) -> None:
        enabled = sys.stdout.isatty()
        self.red = "\033[0;31m" if enabled else ""
        self.green = "\033[0;32m" if enabled else ""
        self.yellow = "\033[1;33m" if enabled else ""
        self.blue = "\033[0;34m" if enabled else ""
        self.reset = "\033[0m" if enabled else ""

    def error(self, message: str) -> None:
        print(f"{self.red}[ERROR]{self.reset} {message}")

    def info(self, message: str) -> None:
        print(f"{self.blue}[INFO]{self.reset} {message}")

    def success(self, message: str) -> None:
        print(f"{self.green}[OK]{self.reset} {message}")

    def warn(self, message: str) -> None:
        print(f"{self.yellow}[WARN]{self.reset} {message}")


def workflow_files(root: Path) -> list[Path]:
    """Return workflow files in stable name order."""
    directory = root / ".github" / "workflows"
    if not directory.is_dir():
        return []
    return sorted(
        path
        for path in directory.iterdir()
        if path.is_file() and path.suffix in {".yml", ".yaml"}
    )


def validate_workflow(
    root: Path, path: Path, lines: list[str], output: Output
) -> tuple[int, int, int]:
    """Validate one workflow and return usage, valid, and violation counts."""
    blocked = block_scalar_lines(lines)
    lines, jobs_action_lines = join_multiline_flow_jobs(lines, blocked)
    lines, mapping_action_lines = join_multiline_flow_steps(lines, blocked)
    lines = join_multiline_flow_with(lines, blocked)
    lines, sequence_entry_lines = join_multiline_flow_step_sequences(
        lines, blocked
    )
    anchors = collect_anchors(lines, blocked)
    total_usages = 0
    valid_usages = 0
    violations = 0
    steps_indent: int | None = None
    step_dash_indent: int | None = None
    step_start: int | None = None
    step_indent: int | None = None
    workflow_name = path.name
    try:
        annotation_path = path.relative_to(root).as_posix()
    except ValueError:
        annotation_path = path.as_posix()

    for index, line in enumerate(lines):
        if (
            index in blocked
            or not line.strip()
            or line.lstrip().startswith("#")
        ):
            continue

        jobs_flow = JOBS_FLOW_PATTERN.match(line)
        if jobs_flow is not None and not jobs_flow.group("indent"):
            jobs_value = strip_node_properties(
                strip_yaml_comment(jobs_flow.group("value")).strip()
            )
            if jobs_value.startswith("{"):
                job_action_lines = jobs_action_lines.get(index, [])
                job_action_index = 0
                for job, _ in flow_entries_with_offsets(jobs_value):
                    _, separator, job_value = job.partition(":")
                    if not separator:
                        continue
                    steps_value = flow_mapping_value(
                        job_value.strip(), "steps"
                    )
                    if steps_value is None:
                        continue
                    steps_value = strip_node_properties(
                        strip_yaml_comment(steps_value).strip()
                    )
                    for step in flow_sequence_entries(steps_value):
                        raw_action = flow_mapping_value(step, "uses")
                        action = (
                            unquote_scalar(raw_action)
                            if raw_action is not None
                            else None
                        )
                        if action is not None:
                            action = resolve_action_alias(
                                action, lines, blocked, anchors, before=index
                            )
                        if action is None or not action.startswith(ACTION_PREFIX):
                            continue
                        total_usages += 1
                        line_number = index + 1
                        if job_action_index < len(job_action_lines):
                            line_number = job_action_lines[job_action_index]
                        job_action_index += 1
                        with_value = flow_mapping_value(step, "with")
                        valid = False
                        if with_value is not None:
                            with_scalar = unquote_scalar(with_value)
                            if with_scalar.startswith("*"):
                                valid = alias_toolchain(
                                    lines,
                                    blocked,
                                    with_scalar[1:],
                                    anchors,
                                    set(),
                                    index,
                                )
                            else:
                                valid = inline_toolchain(
                                    with_scalar,
                                    lines,
                                    blocked,
                                    anchors,
                                    before=index,
                                )
                        if valid:
                            valid_usages += 1
                            continue
                        output.error(
                            f"{workflow_name}:{line_number}: dtolnay/rust-toolchain "
                            "used without explicit 'toolchain:' input"
                        )
                        output.error(f"  Line: {line.strip()}")
                        output.error(
                            "  Add a 'with: toolchain: <version>' block to pin the Rust version."
                        )
                        violations += 3
                        if os.environ.get("GITHUB_ACTIONS") == "true":
                            print(
                                f"::error file={annotation_path},line={line_number}::"
                                "dtolnay/rust-toolchain used without explicit toolchain input"
                            )
                continue

        steps_sequence = STEPS_SEQUENCE_PATTERN.match(line)
        if steps_sequence is not None and is_job_steps_key(lines, blocked, index):
            entries = flow_sequence_entries(steps_sequence.group("value"))
            entry_lines = sequence_entry_lines.get(index, [])
            for entry_index, entry in enumerate(entries):
                raw_action = flow_mapping_value(entry, "uses")
                action = (
                    unquote_scalar(raw_action) if raw_action is not None else None
                )
                if action is not None:
                    action = resolve_action_alias(
                        action, lines, blocked, anchors, before=index
                    )
                if action is None or not action.startswith(ACTION_PREFIX):
                    continue
                total_usages += 1
                line_number = index + 1
                if entry_index < len(entry_lines):
                    line_number = entry_lines[entry_index]
                with_value = flow_mapping_value(entry, "with")
                valid = False
                if with_value is not None:
                    with_scalar = unquote_scalar(with_value)
                    if with_scalar.startswith("*"):
                        valid = alias_toolchain(
                            lines,
                            blocked,
                            with_scalar[1:],
                            anchors,
                            set(),
                            index,
                        )
                    else:
                        valid = inline_toolchain(
                            with_scalar,
                            lines,
                            blocked,
                            anchors,
                            before=index,
                        )
                if valid:
                    valid_usages += 1
                    continue
                output.error(
                    f"{workflow_name}:{line_number}: dtolnay/rust-toolchain used "
                    "without explicit 'toolchain:' input"
                )
                output.error(f"  Line: {line.strip()}")
                output.error(
                    "  Add a 'with: toolchain: <version>' block to pin the Rust version."
                )
                violations += 3
                if os.environ.get("GITHUB_ACTIONS") == "true":
                    print(
                        f"::error file={annotation_path},line={line_number}::"
                        "dtolnay/rust-toolchain used without explicit toolchain input"
                    )
            continue

        line_indent = leading_spaces(line)
        steps_match = STEPS_PATTERN.match(line)
        if (
            steps_match is not None
            and is_job_steps_key(lines, blocked, index)
        ):
            steps_indent = len(steps_match.group("indent"))
            step_dash_indent = None
            step_start = None
            step_indent = None
        else:
            step_match = STEP_PATTERN.match(line)
            if step_match is not None:
                dash_indent = len(step_match.group("indent"))
                if steps_indent is not None and dash_indent >= steps_indent:
                    if step_dash_indent is None or dash_indent == step_dash_indent:
                        step_dash_indent = dash_indent
                        step_indent = dash_indent
                        step_start = index
                elif steps_indent is not None:
                    steps_indent = None
                    step_dash_indent = None
                    step_start = None
                    step_indent = None
            elif steps_indent is not None and line_indent <= steps_indent:
                steps_indent = None
                step_dash_indent = None
                step_start = None
                step_indent = None

        if step_start is None or step_indent is None:
            continue
        if step_start == index:
            is_step_action = True
        else:
            is_step_action = line_indent == step_first_key_indent(
                lines, blocked, step_start, step_indent
            )
        if not is_step_action:
            continue

        action = action_name(line, lines, blocked, index, anchors)
        if action is None or not action.startswith(ACTION_PREFIX):
            continue

        total_usages += 1
        usage_indent = line_indent
        if step_start is None or step_indent is None or usage_indent < step_indent:
            owner_start = index
            owner_indent = usage_indent
        else:
            owner_start = step_start
            owner_indent = min(step_indent, usage_indent)

        if step_has_toolchain(
            lines, blocked, owner_start, owner_indent, anchors
        ):
            valid_usages += 1
            continue

        line_number = mapping_action_lines.get(index, index + 1)
        output.error(
            f"{workflow_name}:{line_number}: dtolnay/rust-toolchain used "
            "without explicit 'toolchain:' input"
        )
        output.error(f"  Line: {line.strip()}")
        output.error(
            "  Add a 'with: toolchain: <version>' block to pin the Rust version."
        )
        violations += 3
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(
                f"::error file={annotation_path},line={line_number}::"
                "dtolnay/rust-toolchain used without explicit toolchain input"
            )

    return total_usages, valid_usages, violations


def main() -> int:
    """Run the workflow toolchain validator."""
    root = repository_root()
    output = Output()

    print(f"{output.blue}Workflow Toolchain Input Validator{output.reset}")
    print(f"Repository: {root}")
    print()

    workflow_directory = root / ".github" / "workflows"
    if not workflow_directory.is_dir():
        output.warn("No .github/workflows directory found — nothing to check")
        return 0

    files = workflow_files(root)
    if not files:
        output.warn("No workflow files found in .github/workflows — nothing to check")
        return 0

    output.info(
        f"Scanning {len(files)} workflow file(s) for dtolnay/rust-toolchain usages..."
    )
    print()

    total_usages = 0
    valid_usages = 0
    violations = 0
    scan_errors = 0
    for path in files:
        try:
            content = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            output.error(f"{path.name}: cannot read workflow file: {error}")
            scan_errors += 1
            continue
        usages, valid, workflow_violations = validate_workflow(
            root, path, content.splitlines(), output
        )
        total_usages += usages
        valid_usages += valid
        violations += workflow_violations

    print()
    print("==========================================")
    output.info(
        f"Found {total_usages} dtolnay/rust-toolchain usage(s) across "
        f"{len(files)} workflow file(s)"
    )

    if scan_errors > 0:
        print()
        output.error(f"Workflow scan could not read {scan_errors} file(s)")

    if violations > 0:
        pinned = pinned_toolchain(root)
        print()
        output.error(
            f"Toolchain input check found {violations} violation(s) "
            f"({valid_usages}/{total_usages} valid)"
        )
        print()
        print(
            "Every dtolnay/rust-toolchain step must include an explicit "
            "'toolchain:' input."
        )
        print(
            "Without it, the action falls back to rust-toolchain.toml or the "
            "default stable"
        )
        print("channel, which may silently differ from the intended toolchain.")
        print()
        print("Fix by adding a 'with:' block:")
        print("  - uses: dtolnay/rust-toolchain@v1")
        print("    with:")
        print(f"      toolchain: {pinned}  # use an exact pinned version")

    if scan_errors > 0 or violations > 0:
        return 1

    if total_usages == 0:
        output.success(
            "No dtolnay/rust-toolchain usages found — nothing to validate"
        )
        return 0

    output.success(
        f"All {total_usages} dtolnay/rust-toolchain usage(s) have an explicit "
        "'toolchain:' input"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
