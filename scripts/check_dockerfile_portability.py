#!/usr/bin/env python3
"""Validate shell portability in Dockerfile RUN commands.

Dockerfiles run shell-form instructions through ``/bin/sh`` unless a ``SHELL``
directive changes the active shell. This module parses each instruction in
order, so a bash directive applies only to the RUN commands that follow it and
a later sh directive restores the portable checks. Heredoc bodies stay attached
to their instruction. A bare RUN heredoc body is shell source and is checked;
a data heredoc body is not. Literal text inside single or double quotes and
shell comments is not checked. Command substitutions that the outer shell
evaluates, including those inside double-quoted ``bash -c`` payloads, stay
visible to the checks.

The shell entrypoint ``scripts/check-dockerfile-portability.sh`` keeps the
public command-line contract. This module owns discovery, parsing, checks,
diagnostics, and exit codes.

Exit codes:
    0 = all Dockerfiles pass, or warnings only
    1 = one or more portability errors
    2 = invalid usage
"""

from __future__ import annotations

import json
import os
import re
import shlex
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable, List, Optional, Sequence, Tuple

EXIT_OK = 0
EXIT_VIOLATION = 1
EXIT_USAGE = 2

DEFAULT_SHELL: Tuple[str, ...] = ("/bin/sh", "-c")
EXCLUDED_ROOT_DIRECTORIES = frozenset({"target", "third_party", ".git"})
# Variables that point Git at a repository other than the one at the working
# directory. Git 2.56 prints this set for `git rev-parse --local-env-vars`.
GIT_REPOSITORY_VARIABLES = frozenset(
    {
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    }
)
POSIX_SHELLS = frozenset({"ash", "bash", "dash", "sh"})
COMMAND_SEPARATORS = frozenset(
    {
        "&&",
        "||",
        ";",
        "|",
        "&",
        "(",
        "{",
        "!",
        "builtin",
        "command",
        "do",
        "elif",
        "else",
        "if",
        "then",
        "time",
        "until",
        "while",
    }
)
COMMAND_BOUNDARY = re.compile(r"&&|\|\||;|(?<![<>])[|&](?![<>])|[({!]")

BRACE_EXPANSION = re.compile(r"\{[^}]*,[^}]*\}")
VARIABLE_EXPANSION = re.compile(r"\$\{[^}]*\}")
DOUBLE_BRACKETS = re.compile(r"\[\[\s")
ARRAY_ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=\(")
PROCESS_SUBSTITUTION = re.compile(r"[<>]\(")
FIND_COMMAND = re.compile(r"find\s+.*-name\s+")
FIND_TYPE_FILE = re.compile(r"find\s+.*-type\s+f(?:\s|$)")
FIND_FILE_EXTENSION = re.compile(r"-name\s+['\"]?\*\.")
SHELL_OPTION = re.compile(r"--?[A-Za-z][A-Za-z0-9-]*")
SHELL_ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=.*")
REDIRECTION_OPERATORS = frozenset(
    {">", ">>", "<", "<<", "<<<", ">&", "<&", "<>", ">|", "&>", "&>>"}
)
WORD_SEPARATOR_CHARACTERS = frozenset(" \t\r\n;|&()<>")
SOURCE_MESSAGE = "'source' command detected (not portable; use '.' instead)"
SOURCE_SUGGESTION = "Replace 'source file' with '. file'"
CHECKER_NAME = os.environ.get(
    "SIGNAL_FISH_CHECKER_NAME", "scripts/check-dockerfile-portability.sh"
)

USAGE = f"""Usage: {CHECKER_NAME} [--quiet] [--files FILE...]

Options:
  --quiet         Suppress success messages
  --files FILE... Check only the specified files (must be last option)
  --help          Show this help

Checks Dockerfiles in the repository for shell portability
issues in RUN commands.
"""


@dataclass
class Options:
    """Parsed command-line options."""

    quiet: bool = False
    files: List[str] = field(default_factory=list)


class UsageError(Exception):
    """Command-line usage is invalid."""


@dataclass(frozen=True)
class HeredocSpec:
    """A heredoc redirection declared on an instruction line."""

    delimiter: str
    strip_tabs: bool


@dataclass(frozen=True)
class Heredoc:
    """A heredoc body attached to an instruction."""

    delimiter: str
    body: str
    terminated: bool


@dataclass(frozen=True)
class Instruction:
    """One logical Dockerfile instruction with continuation lines joined."""

    keyword: str
    value: str
    line: int
    heredocs: Tuple[Heredoc, ...] = ()
    heredoc_free_value: str = ""


@dataclass(frozen=True)
class RunCommand:
    """A RUN command with the shell that was active when it appeared."""

    line: int
    value: str
    shell: Tuple[str, ...]
    shell_line: Optional[int]
    exec_args: Optional[Tuple[str, ...]]
    heredocs: Tuple[Heredoc, ...] = ()
    script_heredocs: bool = False


@dataclass(frozen=True)
class RawWord:
    """A shell word with its source span in the original text."""

    raw: str
    start: int
    end: int


@dataclass(frozen=True)
class Finding:
    """One portability result for a RUN command."""

    line: int
    message: str
    suggestion: str
    detail: Optional[str] = None
    warning: bool = False


def executable_name(argument: str) -> str:
    """Return the final path component of an executable argument."""
    return argument.replace("\\", "/").rsplit("/", 1)[-1]


def parse_json_arguments(value: str) -> Optional[Tuple[str, ...]]:
    """Parse Dockerfile exec-form JSON arguments without guessing."""
    if not value.lstrip().startswith("["):
        return None
    try:
        parsed = json.loads(value)
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, list) or not all(
        isinstance(item, str) for item in parsed
    ):
        return None
    return tuple(parsed)


def parse_shell(value: str) -> Tuple[str, ...]:
    """Parse a SHELL directive into its command array."""
    parsed = parse_json_arguments(value)
    if parsed is not None and parsed:
        return parsed
    return shell_form_arguments(value)


def shell_form_arguments(value: str) -> Tuple[str, ...]:
    """Split shell-form text while preserving quoted arguments."""
    try:
        return tuple(shlex.split(value))
    except ValueError:
        return tuple(value.split())


def mask_arguments(value: str) -> Tuple[str, ...]:
    """Split shell text while keeping control operators as tokens."""
    try:
        lexer = shlex.shlex(value, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        return tuple(lexer)
    except ValueError:
        return shell_form_arguments(value)


def at_command_position(tokens: Sequence[str], index: int) -> bool:
    """Return true when a token starts a shell command."""
    position = index - 1
    while position >= 0 and SHELL_ASSIGNMENT.fullmatch(tokens[position]):
        position -= 1
    return position < 0 or tokens[position] in COMMAND_SEPARATORS


def is_shell_option(token: str) -> bool:
    """Return true when a token is a valid shell option or option terminator."""
    return token == "--" or SHELL_OPTION.fullmatch(token) is not None


def strip_run_flags(value: str) -> str:
    """Remove leading Docker RUN flags before inspecting the command."""
    text = value.lstrip()
    while text.startswith("--"):
        match = re.match(r"--\S+\s*", text)
        if match is None:
            break
        text = text[match.end() :]
    return text


def parse_stage(value: str) -> Tuple[Optional[str], Optional[str]]:
    """Return the base image and optional stage alias from FROM."""
    tokens = value.split()
    index = 0
    while index < len(tokens) and tokens[index].startswith("--"):
        index += 1
    if index >= len(tokens):
        return None, None
    image = tokens[index].lower()
    alias = None
    if index + 2 < len(tokens) and tokens[index + 1].lower() == "as":
        alias = tokens[index + 2].lower()
    return image, alias


def dequote_shell_word(raw: str) -> str:
    """Remove shell quotes and escapes from one word."""
    result: List[str] = []
    quote: Optional[str] = None
    index = 0
    while index < len(raw):
        character = raw[index]
        if quote == "'":
            if character == "'":
                quote = None
            else:
                result.append(character)
            index += 1
            continue
        if quote == '"':
            if character == '"':
                quote = None
                index += 1
                continue
            if character == "\\" and index + 1 < len(raw):
                escaped = raw[index + 1]
                if escaped in '$`"\\':
                    result.append(escaped)
                else:
                    result.append(character)
                    result.append(escaped)
                index += 2
                continue
            result.append(character)
            index += 1
            continue
        if character in ("'", '"'):
            quote = character
            index += 1
            continue
        if character == "\\" and index + 1 < len(raw):
            result.append(raw[index + 1])
            index += 2
            continue
        result.append(character)
        index += 1
    return "".join(result)


def parse_heredoc_operator(
    value: str, index: int
) -> Tuple[Optional[HeredocSpec], int]:
    """Parse one heredoc redirection that starts at ``index``."""
    cursor = index + 2
    strip_tabs = False
    if cursor < len(value) and value[cursor] == "-":
        strip_tabs = True
        cursor += 1
    while cursor < len(value) and value[cursor] in " \t":
        cursor += 1
    if cursor >= len(value):
        return None, index + 1

    raw_delimiter: List[str] = []
    while cursor < len(value):
        current = value[cursor]
        if current in " \t;|&<>()":
            break
        if current in ("'", '"'):
            quote = current
            raw_delimiter.append(current)
            cursor += 1
            while cursor < len(value):
                quoted_character = value[cursor]
                raw_delimiter.append(quoted_character)
                if (
                    quoted_character == "\\"
                    and quote == '"'
                    and cursor + 1 < len(value)
                ):
                    raw_delimiter.append(value[cursor + 1])
                    cursor += 2
                    continue
                cursor += 1
                if quoted_character == quote:
                    break
            continue
        if current == "\\" and cursor + 1 < len(value):
            raw_delimiter.append(value[cursor : cursor + 2])
            cursor += 2
            continue
        raw_delimiter.append(current)
        cursor += 1
    if not raw_delimiter:
        return None, index + 1

    raw = "".join(raw_delimiter)
    delimiter = dequote_shell_word(raw) or raw
    return HeredocSpec(delimiter=delimiter, strip_tabs=strip_tabs), cursor


def parse_heredoc_specs(value: str) -> Tuple[List[HeredocSpec], str]:
    """Return heredoc redirections and the text that remains without them."""
    specs: List[HeredocSpec] = []
    remaining: List[str] = []
    index = 0
    while index < len(value):
        character = value[index]
        if character in ("'", '"'):
            quote = character
            remaining.append(character)
            index += 1
            while index < len(value):
                current = value[index]
                remaining.append(current)
                if current == "\\" and quote == '"' and index + 1 < len(value):
                    remaining.append(value[index + 1])
                    index += 2
                    continue
                index += 1
                if current == quote:
                    break
            continue
        if character == "\\" and index + 1 < len(value):
            remaining.append(value[index : index + 2])
            index += 2
            continue
        if value.startswith("$(", index):
            end = matching_parenthesis(value, index + 1)
            if end is None:
                remaining.append(value[index:])
                break
            remaining.append(value[index : end + 1])
            index = end + 1
            continue
        if character == "`":
            end = index + 1
            while end < len(value):
                if value[end] == "\\" and end + 1 < len(value):
                    end += 2
                    continue
                if value[end] == "`":
                    break
                end += 1
            if end >= len(value):
                remaining.append(value[index:])
                break
            remaining.append(value[index : end + 1])
            index = end + 1
            continue
        if value.startswith("<<<", index):
            remaining.append("<<<")
            index += 3
            continue
        if value.startswith("<<", index):
            spec, next_index = parse_heredoc_operator(value, index)
            if spec is not None:
                specs.append(spec)
                index = next_index
                continue
        remaining.append(character)
        index += 1
    return specs, "".join(remaining)


def consume_heredocs(
    specs: Sequence[HeredocSpec], lines: Sequence[str], index: int
) -> Tuple[Tuple[Heredoc, ...], int]:
    """Consume heredoc bodies that follow an instruction line."""
    heredocs: List[Heredoc] = []
    for spec in specs:
        body_lines: List[str] = []
        terminated = False
        while index < len(lines):
            candidate = lines[index]
            compared = candidate.lstrip("\t") if spec.strip_tabs else candidate
            if compared == spec.delimiter:
                index += 1
                terminated = True
                break
            body_lines.append(compared)
            index += 1
        heredocs.append(
            Heredoc(
                delimiter=spec.delimiter,
                body="\n".join(body_lines),
                terminated=terminated,
            )
        )
    return tuple(heredocs), index


def shell_code_before_comment(line: str) -> str:
    """Return the part of a shell line before an unquoted comment."""
    quote: Optional[str] = None
    index = 0
    while index < len(line):
        character = line[index]
        if quote == "'":
            if character == "'":
                quote = None
            index += 1
            continue
        if quote == '"':
            if character == "\\" and index + 1 < len(line):
                index += 2
                continue
            if character == '"':
                quote = None
            index += 1
            continue
        if character == "\\" and index + 1 < len(line):
            index += 2
            continue
        if character in ("'", '"'):
            quote = character
            index += 1
            continue
        if character == "#" and (index == 0 or line[index - 1] in " \t;|&("):
            return line[:index]
        index += 1
    return line


def command_reads_posix_stdin(command_text: str) -> bool:
    """Return true when a command runs POSIX shell source from stdin."""
    normalized = strip_env_wrapper(tuple(mask_arguments(command_text)))
    if not normalized:
        return False
    program = executable_name(normalized[0])
    if program == "busybox":
        if len(normalized) < 2:
            return False
        program = executable_name(normalized[1])
        arguments = list(normalized[2:])
    else:
        arguments = list(normalized[1:])
    if program not in {"ash", "dash", "sh"}:
        return False

    index = 0
    while index < len(arguments):
        argument = arguments[index]
        if argument in {"-o", "+o", "-O", "+O"}:
            if index + 1 >= len(arguments):
                return False
            index += 2
            continue
        if (
            argument.isdigit()
            and index + 1 < len(arguments)
            and arguments[index + 1] in REDIRECTION_OPERATORS
        ):
            index += 1
            argument = arguments[index]
        if argument in REDIRECTION_OPERATORS:
            index += 1
            if index >= len(arguments):
                return False
            index += 1
            continue
        if is_shell_option(argument):
            index += 1
            continue
        return False
    return True


def mask_shell_data_heredocs(text: str) -> str:
    """Blank data heredoc bodies inside a shell script."""
    masked_text = text
    for start, end in outer_substitution_spans(text):
        inner_start = start + 2 if text.startswith("$(", start) else start + 1
        inner_end = end - 1
        if inner_end <= inner_start:
            continue
        inner = text[inner_start:inner_end]
        masked_inner = mask_shell_data_heredocs(inner)
        masked_text = (
            masked_text[:inner_start] + masked_inner + masked_text[inner_end:]
        )

    lines = masked_text.split("\n")
    output: List[str] = []
    index = 0
    while index < len(lines):
        line = lines[index]
        output.append(line)
        index += 1
        specs, remaining = parse_heredoc_specs(shell_code_before_comment(line))
        if not specs:
            continue
        script_body = command_reads_posix_stdin(remaining)
        for spec in specs:
            body: List[str] = []
            terminator: Optional[str] = None
            while index < len(lines):
                candidate = lines[index]
                compared = candidate.lstrip("\t") if spec.strip_tabs else candidate
                if compared == spec.delimiter:
                    terminator = candidate
                    index += 1
                    break
                body.append(candidate)
                index += 1
            if body:
                body_text = "\n".join(body)
                if script_body:
                    output.append(mask_shell_data_heredocs(body_text))
                else:
                    output.append("\n".join(" " * len(item) for item in body))
            if terminator is not None:
                output.append(" " * len(terminator))
    return "\n".join(output)


def shebang_program(body: str) -> Optional[str]:
    """Return the interpreter named by a script shebang, if present."""
    lines = body.splitlines()
    if not lines or not lines[0].startswith("#!"):
        return None
    command = lines[0][2:].strip()
    if not command:
        return None
    try:
        arguments = shlex.split(command, posix=True)
    except ValueError:
        return None
    normalized = strip_env_wrapper(tuple(arguments))
    if not normalized:
        return None
    if executable_name(normalized[0]) == "busybox" and len(normalized) > 1:
        return executable_name(normalized[1])
    return executable_name(normalized[0])


def script_body_shell_policy(body: str, command: RunCommand) -> Optional[bool]:
    """Return whether POSIX checks apply, or None for non-shell bodies."""
    program = shebang_program(body)
    if program is None:
        return bash_checks_apply(command)
    if program not in POSIX_SHELLS:
        return None
    return program != "bash"


def shell_words(value: str) -> List[RawWord]:
    """Split shell text into words and keep each word's source span."""
    words: List[RawWord] = []
    index = 0
    length = len(value)
    while index < length:
        while index < length and value[index] in " \t\r\n":
            index += 1
        if index >= length:
            break
        if value[index] in ";|&<>()":
            index += 1
            continue

        start = index
        contexts: List[Tuple[str, int]] = []
        while index < length:
            character = value[index]
            if not contexts:
                if character in " \t\r\n;|&<>()":
                    break
                if character == "\\" and index + 1 < length:
                    index += 2
                    continue
                if character in ("'", '"'):
                    contexts.append((character, 0))
                    index += 1
                    continue
                if character == "`":
                    contexts.append(("`", 0))
                    index += 1
                    continue
                if value.startswith("$(", index):
                    contexts.append(("$(", 1))
                    index += 2
                    continue
                index += 1
                continue

            kind, depth = contexts[-1]
            if kind == "'":
                if character == "'":
                    contexts.pop()
                index += 1
                continue
            if kind == "`":
                if character == "\\" and index + 1 < length:
                    index += 2
                    continue
                if character == "`":
                    contexts.pop()
                index += 1
                continue
            if kind == '"':
                if character == "\\" and index + 1 < length:
                    index += 2
                    continue
                if character == '"':
                    contexts.pop()
                    index += 1
                    continue
                if value.startswith("$(", index):
                    contexts.append(("$(", 1))
                    index += 2
                    continue
                if character == "`":
                    contexts.append(("`", 0))
                    index += 1
                    continue
                index += 1
                continue

            if character == "\\" and index + 1 < length:
                index += 2
                continue
            if character in ("'", '"'):
                contexts.append((character, 0))
                index += 1
                continue
            if character == "`":
                contexts.append(("`", 0))
                index += 1
                continue
            if value.startswith("$(", index):
                contexts[-1] = ("$(", depth + 1)
                index += 2
                continue
            if character == "(":
                contexts[-1] = ("$(", depth + 1)
                index += 1
                continue
            if character == ")":
                if depth == 1:
                    contexts.pop()
                else:
                    contexts[-1] = ("$(", depth - 1)
                index += 1
                continue
            index += 1

        words.append(RawWord(raw=value[start:index], start=start, end=index))
    return words


def raw_word_value(word: RawWord) -> Optional[str]:
    """Return the dequoted shell value of one raw word."""
    try:
        parts = shlex.split(word.raw, posix=True)
    except ValueError:
        return None
    if len(parts) == 1:
        return parts[0]
    return None


def matching_parenthesis(text: str, open_index: int) -> Optional[int]:
    """Return the index of the parenthesis that closes ``open_index``."""
    depth = 1
    index = open_index + 1
    word_start = True
    while index < len(text):
        character = text[index]
        if character == "\\" and index + 1 < len(text):
            fragment, next_index = escaped_fragment(text, index)
            if fragment:
                word_start = False
            index = next_index
            continue
        if text.startswith("$'", index):
            index = ansi_c_quote_end(text, index)
            word_start = False
            continue
        if character == "'":
            index += 1
            while index < len(text) and text[index] != "'":
                index += 1
            index += 1
            word_start = False
            continue
        if character == '"':
            index += 1
            while index < len(text):
                if text[index] == "\\" and index + 1 < len(text):
                    index += 2
                    continue
                if text[index] == '"':
                    index += 1
                    break
                index += 1
            word_start = False
            continue
        if character == "`":
            index += 1
            while index < len(text):
                if text[index] == "\\" and index + 1 < len(text):
                    index += 2
                    continue
                if text[index] == "`":
                    index += 1
                    break
                index += 1
            word_start = False
            continue
        if character == "#" and word_start:
            end = text.find("\n", index)
            index = len(text) if end < 0 else end
            continue
        if character == "(":
            depth += 1
            word_start = True
        elif character == ")":
            depth -= 1
            if depth == 0:
                return index
            word_start = False
        else:
            word_start = (
                character.isspace() or character in WORD_SEPARATOR_CHARACTERS
            )
        index += 1
    return None


def substitution_end(text: str, index: int) -> int:
    """Return the exclusive end of the substitution that starts at index."""
    if text.startswith("$(", index):
        end = matching_parenthesis(text, index + 1)
        return len(text) if end is None else end + 1
    if text[index] == "`":
        end = index + 1
        while end < len(text):
            if text[end] == "\\" and end + 1 < len(text):
                end += 2
                continue
            if text[end] == "`":
                return end + 1
            end += 1
        return len(text)
    return index


def arithmetic_substitution_spans(
    source: str, start: int, end: int
) -> List[Tuple[int, int]]:
    """Return command substitutions nested inside an arithmetic expansion."""
    inner_start = start + 3
    inner_end = end - 2
    if inner_end <= inner_start:
        return []
    return [
        (inner_start + nested_start, inner_start + nested_end)
        for nested_start, nested_end in outer_substitution_spans(
            source[inner_start:inner_end]
        )
    ]


def outer_substitution_spans(source: str) -> List[Tuple[int, int]]:
    """Return command substitutions that the outer shell executes."""
    spans: List[Tuple[int, int]] = []
    index = 0
    quote: Optional[str] = None
    while index < len(source):
        character = source[index]
        if quote == "'":
            if character == "'":
                quote = None
            index += 1
            continue
        if character == "\\" and index + 1 < len(source):
            index += 2
            continue
        if quote == '"':
            if character == '"':
                quote = None
                index += 1
                continue
            if source.startswith("$((", index):
                end = substitution_end(source, index)
                spans.extend(arithmetic_substitution_spans(source, index, end))
                index = end
                continue
            if character == "`" or source.startswith("$(", index):
                end = substitution_end(source, index)
                spans.append((index, end))
                index = end
                continue
            index += 1
            continue

        if source.startswith("$'", index):
            index = ansi_c_quote_end(source, index)
            continue
        if character in ("'", '"'):
            quote = character
            index += 1
            continue
        if source.startswith("$((", index):
            end = substitution_end(source, index)
            spans.extend(arithmetic_substitution_spans(source, index, end))
            index = end
            continue
        if character == "`" or source.startswith("$(", index):
            end = substitution_end(source, index)
            spans.append((index, end))
            index = end
            continue
        index += 1
    return spans


def mask_bash_payload_source(source: str) -> str:
    """Blank literal source but keep outer-shell substitutions visible."""
    masked = [" "] * len(source)
    for start, end in outer_substitution_spans(source):
        masked[start:end] = source[start:end]
    return "".join(masked)


def mask_nested_bash_payloads(source: str) -> str:
    """Mask bash payloads inside the substitutions of a masked word."""
    masked = source
    for start, end in outer_substitution_spans(source):
        inner_start = start + 2 if source.startswith("$(", start) else start + 1
        inner_end = end - 1
        if inner_end <= inner_start:
            continue
        inner = source[inner_start:inner_end]
        masked_inner = mask_bash_payloads(inner)
        masked = masked[:inner_start] + masked_inner + masked[inner_end:]
    return masked


def escaped_fragment(text: str, index: int) -> Tuple[str, int]:
    """Return the masked source fragment and next index for one escape."""
    if text.startswith("\\\r\n", index):
        return "", index + 3
    if text.startswith("\\\n", index):
        return "", index + 2
    return "  ", index + 2


def ansi_c_quote_end(text: str, index: int) -> int:
    """Return the exclusive end of a $'...' quote that starts at index."""
    end = index + 2
    while end < len(text):
        if text[end] == "\\" and end + 1 < len(text):
            end += 2
            continue
        if text[end] == "'":
            return end + 1
        end += 1
    return len(text)


def continuation_free_index(text: str, index: int) -> int:
    """Return the next index after active backslash-newline continuations."""
    while index < len(text):
        if text.startswith("\\\r\n", index):
            index += 3
            continue
        if text.startswith("\\\n", index):
            index += 2
            continue
        break
    return index


def mask_joined_substitution(text: str, index: int) -> Optional[Tuple[str, int]]:
    """Mask a substitution whose dollar and parenthesis have a continuation."""
    if text[index] != "$":
        return None
    open_index = continuation_free_index(text, index + 1)
    if open_index >= len(text) or text[open_index] != "(":
        return None
    closing = matching_parenthesis(text, open_index)
    end = len(text) if closing is None else closing + 1
    if text.startswith("((", open_index):
        return mask_arithmetic_substitution("$" + text[open_index:end]), end
    inner_end = end - 1 if closing is not None else end
    inner = text[open_index + 1 : inner_end]
    return "$(" + mask_quoted_shell_source(inner) + ")", end


def substitution_parts(span: str) -> Tuple[str, str, str]:
    """Split one command substitution into prefix, inner text, and suffix."""
    if span.startswith("$("):
        prefix = "$("
        suffix = ")" if span.endswith(")") else ""
    else:
        prefix = "`"
        suffix = "`" if len(span) > 1 and span.endswith("`") else ""
    inner_start = len(prefix)
    inner_end = len(span) - len(suffix)
    if inner_end <= inner_start:
        return prefix, "", suffix
    return prefix, span[inner_start:inner_end], suffix


def mask_substitution(span: str) -> str:
    """Mask quoted literal text inside one command substitution."""
    prefix, inner, suffix = substitution_parts(span)
    if not inner:
        return prefix + suffix
    return prefix + mask_quoted_shell_source(inner) + suffix


def mask_arithmetic_substitution(span: str) -> str:
    """Blank arithmetic text but keep nested command substitutions visible."""
    masked = [" "] * len(span)
    for start, end in arithmetic_substitution_spans(span, 0, len(span)):
        replacement = mask_substitution(span[start:end])
        width = end - start
        masked[start:end] = (replacement + " " * width)[:width]
    return "".join(masked)


def normalize_substitution(span: str) -> str:
    """Remove comments and continuations inside one command substitution."""
    prefix, inner, suffix = substitution_parts(span)
    if not inner:
        return prefix + suffix
    return prefix + normalize_shell_source(inner) + suffix


def mask_quoted_shell_source(text: str) -> str:
    """Blank quoted literal text while keeping command substitutions visible."""
    masked: List[str] = []
    word_start = True
    index = 0
    while index < len(text):
        character = text[index]
        if text.startswith("$'", index):
            end = ansi_c_quote_end(text, index)
            masked.append(" " * (end - index))
            index = end
            word_start = False
            continue
        if character == "'":
            end = text.find("'", index + 1)
            if end < 0:
                end = len(text) - 1
            masked.append(" " * (end + 1 - index))
            index = end + 1
            word_start = False
            continue
        if character == '"':
            masked.append(" ")
            index += 1
            while index < len(text):
                character = text[index]
                if character == "\\" and index + 1 < len(text):
                    fragment, index = escaped_fragment(text, index)
                    masked.append(fragment)
                    continue
                if character == '"':
                    masked.append(" ")
                    index += 1
                    break
                if character == "$":
                    joined = mask_joined_substitution(text, index)
                    if joined is not None:
                        fragment, index = joined
                        masked.append(fragment)
                        continue
                if text.startswith("$((", index):
                    end = substitution_end(text, index)
                    masked.append(mask_arithmetic_substitution(text[index:end]))
                    index = end
                    continue
                if character == "`" or text.startswith("$(", index):
                    end = substitution_end(text, index)
                    masked.append(mask_substitution(text[index:end]))
                    index = end
                    continue
                masked.append(" ")
                index += 1
            word_start = False
            continue
        if character == "\\" and index + 1 < len(text):
            fragment, index = escaped_fragment(text, index)
            masked.append(fragment)
            if fragment:
                word_start = False
            continue
        if character == "#" and word_start:
            end = text.find("\n", index)
            if end < 0:
                end = len(text)
            masked.append(" " * (end - index))
            index = end
            continue
        if character == "$":
            joined = mask_joined_substitution(text, index)
            if joined is not None:
                fragment, index = joined
                masked.append(fragment)
                word_start = False
                continue
        if text.startswith("$((", index):
            end = substitution_end(text, index)
            masked.append(mask_arithmetic_substitution(text[index:end]))
            index = end
            word_start = False
            continue
        if character == "`" or text.startswith("$(", index):
            end = substitution_end(text, index)
            masked.append(mask_substitution(text[index:end]))
            index = end
            word_start = False
            continue
        masked.append(character)
        word_start = (
            character.isspace() or character in WORD_SEPARATOR_CHARACTERS
        )
        index += 1
    return "".join(masked)


def normalize_shell_source(text: str) -> str:
    """Remove shell comments and continuations while keeping code text."""
    normalized: List[str] = []
    word_start = True
    index = 0
    while index < len(text):
        character = text[index]
        if text.startswith("$'", index):
            end = ansi_c_quote_end(text, index)
            normalized.append(text[index:end])
            index = end
            word_start = False
            continue
        if character == "'":
            end = text.find("'", index + 1)
            if end < 0:
                end = len(text) - 1
            normalized.append(text[index : end + 1])
            index = end + 1
            word_start = False
            continue
        if character == '"':
            normalized.append('"')
            index += 1
            while index < len(text):
                character = text[index]
                if character == "\\" and index + 1 < len(text):
                    fragment, next_index = escaped_fragment(text, index)
                    if fragment:
                        normalized.append(text[index:next_index])
                    index = next_index
                    continue
                if character == '"':
                    normalized.append('"')
                    index += 1
                    break
                if character == "`" or text.startswith("$(", index):
                    end = substitution_end(text, index)
                    normalized.append(normalize_substitution(text[index:end]))
                    index = end
                    continue
                normalized.append(character)
                index += 1
            word_start = False
            continue
        if character == "\\" and index + 1 < len(text):
            fragment, next_index = escaped_fragment(text, index)
            if fragment:
                normalized.append(text[index:next_index])
                word_start = False
            index = next_index
            continue
        if character == "#" and word_start:
            end = text.find("\n", index)
            if end < 0:
                end = len(text)
            index = end
            continue
        if character == "`" or text.startswith("$(", index):
            end = substitution_end(text, index)
            normalized.append(normalize_substitution(text[index:end]))
            index = end
            word_start = False
            continue
        normalized.append(character)
        word_start = (
            character.isspace() or character in WORD_SEPARATOR_CHARACTERS
        )
        index += 1
    return "".join(normalized)


def contains_source_command(text: str) -> bool:
    """Return true when active shell code invokes the source builtin."""
    normalized = normalize_shell_source(text)
    words = shell_words(normalized)
    for word_index, word in enumerate(words):
        if raw_word_value(word) != "source":
            continue
        if follows_redirection(normalized, word) or is_fd_redirection(
            normalized, word
        ):
            continue
        if raw_word_command_position(normalized, words, word_index):
            return True
    for start, end in outer_substitution_spans(normalized):
        inner_start = start + 2 if normalized.startswith("$(", start) else start + 1
        inner_end = end - 1
        if inner_end <= inner_start:
            continue
        if contains_source_command(normalized[inner_start:inner_end]):
            return True
    return False


def follows_redirection(text: str, word: RawWord) -> bool:
    """Return true when the word supplies a redirection target."""
    before = text[: word.start].rstrip()
    return before.endswith((">", "<", ">&", "<&", "&>", ">|"))


def is_fd_redirection(text: str, word: RawWord) -> bool:
    """Return true when the word is a file descriptor before a redirection."""
    value = raw_word_value(word) or ""
    return value.isdigit() and text[word.end :].startswith((">", "<"))


def raw_word_command_position(
    text: str, words: Sequence[RawWord], word_index: int
) -> bool:
    """Return true when a raw word starts a shell command."""
    position = word_index - 1
    while position >= 0:
        previous_value = raw_word_value(words[position]) or ""
        if SHELL_ASSIGNMENT.fullmatch(previous_value):
            position -= 1
            continue
        if follows_redirection(text, words[position]) or is_fd_redirection(
            text, words[position]
        ):
            position -= 1
            continue
        break
    if position < 0:
        return True

    previous = words[position]
    separator = text[previous.end : words[word_index].start]
    if "\n" in separator:
        return True
    if COMMAND_BOUNDARY.search(separator):
        return True
    previous_value = raw_word_value(previous) or ""
    if previous_value in COMMAND_SEPARATORS:
        return raw_word_command_position(text, words, position)
    if previous_value in {"-p", "--"} and position > 0:
        prefix_value = raw_word_value(words[position - 1]) or ""
        if prefix_value in {"builtin", "command", "time"}:
            return raw_word_command_position(text, words, position - 1)
    return False


def find_bash_word(
    text: str, words: Sequence[RawWord], start: int, payload: str
) -> Optional[RawWord]:
    """Return the bash command word that owns the payload token."""
    fallback: Optional[RawWord] = None
    for word_index, word in enumerate(words):
        if word.start < start:
            continue
        word_value = raw_word_value(word)
        if word_value is None or executable_name(word_value) != "bash":
            continue
        if not raw_word_command_position(text, words, word_index):
            continue
        if fallback is None:
            fallback = word
        candidate = find_payload_word_after_bash(words, word)
        if candidate is not None and raw_word_value(candidate) == payload:
            return word
    return fallback


def find_payload_word_by_value(
    words: Sequence[RawWord], payload: str, start: int
) -> Optional[RawWord]:
    """Return the raw word whose shell value equals the payload token."""
    for word in words:
        if word.start < start:
            continue
        if raw_word_value(word) == payload:
            return word
    return None


def find_payload_word_after_bash(
    words: Sequence[RawWord], bash_word: RawWord
) -> Optional[RawWord]:
    """Return the raw word that supplies the bash -c script."""
    start_index = 0
    for word_index, word in enumerate(words):
        if word.start == bash_word.start:
            start_index = word_index + 1
            break

    option_index: Optional[int] = None
    for word_index in range(start_index, len(words)):
        value = raw_word_value(words[word_index])
        if value is None:
            return None
        if (
            value.startswith("-")
            and not value.startswith("--")
            and "c" in value[1:]
        ):
            option_index = word_index
            break
    if option_index is None:
        return None

    payload_index = option_index + 1
    while payload_index < len(words):
        value = raw_word_value(words[payload_index])
        if value is None or not is_shell_option(value):
            break
        payload_index += 1
    if payload_index < len(words):
        return words[payload_index]
    return None


def mask_bash_payloads(value: str) -> str:
    """Blank bash -c scripts so outer-shell checks ignore their syntax."""
    tokens = list(mask_arguments(value))
    words = shell_words(value)
    masked = value
    cursor = 0
    for index, token in enumerate(tokens):
        if not at_command_position(tokens, index):
            continue
        name = executable_name(token)
        normalized: Optional[List[str]] = None
        if name == "bash":
            normalized = tokens[index:]
        elif name == "env":
            candidate = list(strip_env_wrapper(tokens[index:]))
            if candidate and executable_name(candidate[0]) == "bash":
                normalized = candidate
        if normalized is None:
            continue

        payload: Optional[str] = None
        for normalized_index in range(1, len(normalized)):
            option = normalized[normalized_index]
            if (
                option.startswith("-")
                and not option.startswith("--")
                and "c" in option[1:]
            ):
                payload_index = normalized_index + 1
                while (
                    payload_index < len(normalized)
                    and is_shell_option(normalized[payload_index])
                ):
                    payload_index += 1
                if payload_index < len(normalized):
                    payload = normalized[payload_index]
                break
        if payload is None:
            continue

        bash_word = find_bash_word(value, words, cursor, payload)
        bash_position = (
            bash_word.start if bash_word is not None else masked.find("bash", cursor)
        )
        if bash_position < 0:
            continue
        payload_word = (
            find_payload_word_after_bash(words, bash_word)
            if bash_word is not None
            else None
        )
        if payload_word is None:
            payload_word = find_payload_word_by_value(words, payload, bash_position)
        if payload_word is None:
            payload_position = masked.find(payload, bash_position)
            if payload_position < 0:
                continue
            masked = (
                masked[:payload_position]
                + " " * len(payload)
                + masked[payload_position + len(payload) :]
            )
            cursor = payload_position + len(payload)
            continue

        replacement = mask_nested_bash_payloads(
            mask_bash_payload_source(payload_word.raw)
        )
        masked = (
            masked[: payload_word.start]
            + replacement
            + masked[payload_word.end :]
        )
        cursor = payload_word.end
    return masked


def strip_env_wrapper(arguments: Sequence[str]) -> Tuple[str, ...]:
    """Return the argv after removing an env wrapper and its own arguments."""
    values = list(arguments)
    if not values or executable_name(values[0]) != "env":
        return tuple(values)
    index = 1
    while index < len(values):
        argument = values[index]
        if argument in {"-u", "--unset", "-C", "--chdir"}:
            index += 2
            continue
        split_value: Optional[str] = None
        remaining: Tuple[str, ...] = ()
        if argument in {"-S", "--split-string"}:
            if index + 1 >= len(values):
                return ()
            split_value = values[index + 1]
            remaining = tuple(values[index + 2 :])
        elif argument.startswith("--split-string="):
            split_value = argument.split("=", 1)[1]
            remaining = tuple(values[index + 1 :])
        elif argument.startswith("-S"):
            split_value = argument[2:]
            remaining = tuple(values[index + 1 :])
        if split_value is not None:
            try:
                split = shlex.split(split_value)
            except ValueError:
                return ()
            return strip_env_wrapper(tuple(split) + remaining)
        if argument.startswith("-") or "=" in argument:
            index += 1
            continue
        return tuple(values[index:])
    return ()


def command_program(arguments: Sequence[str]) -> Optional[str]:
    """Return the executable name after removing an env wrapper."""
    normalized = strip_env_wrapper(arguments)
    return executable_name(normalized[0]) if normalized else None


def shell_is_bash(shell: Sequence[str]) -> bool:
    """Return true when the active shell executable is bash."""
    return command_program(shell) == "bash"


def run_uses_bash(command: RunCommand) -> bool:
    """Return true when a RUN command itself invokes bash."""
    arguments = command.exec_args
    if arguments is None:
        arguments = shell_form_arguments(command.value)
    return command_program(arguments) == "bash"


def shell_command_text(command: RunCommand) -> str:
    """Return the text a shell interprets, or an empty string for exec form."""
    if command.exec_args is None:
        return command.value
    normalized = strip_env_wrapper(command.exec_args)
    if not normalized:
        return ""
    program = executable_name(normalized[0])
    arguments = list(normalized[1:])
    if program == "busybox":
        if not arguments or executable_name(arguments[0]) != "sh":
            return ""
        arguments = arguments[1:]
    elif program not in POSIX_SHELLS:
        return ""
    for argument_index, argument in enumerate(arguments):
        if not (
            argument.startswith("-")
            and not argument.startswith("--")
            and "c" in argument[1:]
        ):
            continue
        script_index = argument_index + 1
        while (
            script_index < len(arguments)
            and is_shell_option(arguments[script_index])
        ):
            script_index += 1
        if script_index < len(arguments):
            return arguments[script_index]
        return ""
    return ""


def parse_instructions(text: str) -> List[Instruction]:
    """Join Dockerfile continuation lines and return logical instructions."""
    lines = text.splitlines()
    instructions: List[Instruction] = []
    index = 0
    while index < len(lines):
        raw_line = lines[index]
        stripped = raw_line.lstrip()
        if not stripped or stripped.startswith("#"):
            index += 1
            continue

        start_line = index + 1
        parts: List[str] = []
        current = raw_line
        while True:
            content = current.rstrip()
            if content.endswith("\\"):
                parts.append(content[:-1].rstrip())
                index += 1
                while index < len(lines):
                    candidate = lines[index]
                    candidate_stripped = candidate.lstrip()
                    if not candidate_stripped or candidate_stripped.startswith("#"):
                        index += 1
                        continue
                    break
                if index >= len(lines):
                    break
                current = lines[index]
                continue
            parts.append(content)
            index += 1
            break

        joined = " ".join(part.strip() for part in parts if part.strip())
        if not joined:
            continue
        fields = joined.split(None, 1)
        keyword = fields[0].upper()
        value = fields[1] if len(fields) > 1 else ""
        if not value:
            continue

        heredocs: Tuple[Heredoc, ...] = ()
        heredoc_free_value = value
        heredoc_owner = keyword
        if keyword == "ONBUILD":
            inner_fields = value.split(None, 1)
            inner_keyword = inner_fields[0].upper() if inner_fields else ""
            heredoc_owner = (
                inner_keyword if inner_keyword in {"RUN", "COPY", "ADD"} else ""
            )
        if heredoc_owner in {"RUN", "COPY", "ADD"}:
            heredoc_value = strip_run_flags(value) if heredoc_owner == "RUN" else value
            heredoc_specs, heredoc_free_value = parse_heredoc_specs(
                shell_code_before_comment(heredoc_value)
            )
            heredocs, index = consume_heredocs(heredoc_specs, lines, index)
            if keyword != "RUN":
                heredocs = ()
        instructions.append(
            Instruction(
                keyword=keyword,
                value=value,
                line=start_line,
                heredocs=heredocs,
                heredoc_free_value=heredoc_free_value,
            )
        )
    return instructions


def iter_run_commands(text: str) -> Iterable[RunCommand]:
    """Yield RUN commands with the effective SHELL at their position."""
    active_shell = DEFAULT_SHELL
    active_shell_line: Optional[int] = None
    current_stage: Optional[str] = None
    stage_shells: dict[str, Tuple[str, ...]] = {}

    for instruction in parse_instructions(text):
        if instruction.keyword == "FROM":
            if current_stage is not None:
                stage_shells[current_stage] = active_shell
            image, current_stage = parse_stage(instruction.value)
            active_shell = (
                stage_shells.get(image, DEFAULT_SHELL)
                if image is not None
                else DEFAULT_SHELL
            )
            active_shell_line = None
            continue
        if instruction.keyword == "SHELL":
            active_shell = parse_shell(instruction.value)
            active_shell_line = instruction.line
            continue
        if instruction.keyword != "RUN":
            continue
        value = strip_run_flags(instruction.value)
        if not value:
            continue
        yield RunCommand(
            line=instruction.line,
            value=value,
            shell=active_shell,
            shell_line=active_shell_line,
            exec_args=parse_json_arguments(value),
            heredocs=instruction.heredocs,
            script_heredocs=(
                bool(instruction.heredocs)
                and not instruction.heredoc_free_value.strip()
            ),
        )

    if current_stage is not None:
        stage_shells[current_stage] = active_shell


def bash_checks_apply(command: RunCommand) -> bool:
    """Return true when the outer shell must parse POSIX-only syntax."""
    if command.exec_args is not None:
        return not run_uses_bash(command)
    return not shell_is_bash(command.shell)


def bash_findings_for_text(text: str, line: int) -> List[Finding]:
    """Return bash-only findings for one shell source text."""
    findings: List[Finding] = []
    if not text:
        return findings

    stripped = VARIABLE_EXPANSION.sub("", text)
    match = BRACE_EXPANSION.search(stripped)
    if match:
        findings.append(
            Finding(
                line=line,
                message="Brace expansion detected (not supported by /bin/sh)",
                detail=match.group(0),
                suggestion=(
                    "Expand braces manually, e.g., change {a,b} to explicit arguments"
                ),
            )
        )
    if DOUBLE_BRACKETS.search(text):
        findings.append(
            Finding(
                line=line,
                message="Bash-style [[ ]] test detected (not supported by /bin/sh)",
                suggestion="Use single [ ] brackets or 'test' command instead",
            )
        )
    if ARRAY_ASSIGNMENT.search(text):
        findings.append(
            Finding(
                line=line,
                message=(
                    "Bash-style array assignment detected (not supported by /bin/sh)"
                ),
                suggestion=(
                    "Use space-separated strings with IFS or individual variables"
                ),
            )
        )
    if PROCESS_SUBSTITUTION.search(text):
        findings.append(
            Finding(
                line=line,
                message=(
                    "Process substitution <() or >() detected (not supported by /bin/sh)"
                ),
                suggestion="Use pipes or temporary files instead of process substitution",
            )
        )
    return findings


def find_findings_for_text(text: str, line: int) -> List[Finding]:
    """Return the find-warning finding for one command text."""
    if (
        FIND_COMMAND.search(text)
        and not FIND_TYPE_FILE.search(text)
        and FIND_FILE_EXTENSION.search(text)
    ):
        return [
            Finding(
                line=line,
                message="find command with -name '*.ext' pattern but no -type f",
                suggestion="Add '-type f' to restrict matches to regular files",
                warning=True,
            )
        ]
    return []


def find_run_findings(command: RunCommand) -> List[Finding]:
    """Return every portability finding for one RUN command."""
    findings: List[Finding] = []
    check_texts: List[Tuple[str, bool]] = []
    find_texts: List[Tuple[str, Optional[bool]]] = []
    command_checks = bash_checks_apply(command)
    command_text = shell_command_text(command)
    if command_text:
        check_texts.append((command_text, command_checks))
        find_texts.append((command_text, command_checks))
    elif command.exec_args is not None:
        find_texts.append((" ".join(command.exec_args), True))

    if command.script_heredocs:
        for heredoc in command.heredocs:
            if not heredoc.body:
                continue
            policy = script_body_shell_policy(heredoc.body, command)
            if policy is None:
                continue
            body = mask_shell_data_heredocs(heredoc.body)
            check_texts.append((body, policy))
            find_texts.append((body, policy))

    for text, checks_apply in check_texts:
        if checks_apply:
            masked_text = mask_quoted_shell_source(mask_bash_payloads(text))
            text_findings = bash_findings_for_text(masked_text, command.line)
            if contains_source_command(text):
                text_findings.append(
                    Finding(
                        line=command.line,
                        message=SOURCE_MESSAGE,
                        suggestion=SOURCE_SUGGESTION,
                    )
                )
            findings.extend(text_findings)
    for text, policy in find_texts:
        if policy is not None:
            findings.extend(find_findings_for_text(text, command.line))

    for heredoc in command.heredocs:
        if not heredoc.terminated:
            findings.append(
                Finding(
                    line=command.line,
                    message=f"Unterminated RUN heredoc '{heredoc.delimiter}'",
                    suggestion=f"Add the delimiter line '{heredoc.delimiter}'",
                    warning=True,
                )
            )
    return findings


class Reporter:
    """Track counts and print the historical checker output."""

    def __init__(self, quiet: bool) -> None:
        self.quiet = quiet
        self.errors = 0
        self.warnings = 0
        self.checks_passed = 0
        self.files_checked = 0
        self.color = sys.stdout.isatty() and not os.environ.get("NO_COLOR")

    def paint(self, code: str, text: str) -> str:
        """Wrap text in an ANSI color when output is a terminal."""
        if not self.color:
            return text
        return f"\033[{code}m{text}\033[0m"

    def info(self, message: str) -> None:
        """Print an informational line unless quiet."""
        if not self.quiet:
            print(f"{self.paint('1;34', '[INFO]')}  {message}")

    def success(self, message: str) -> None:
        """Count and print a passing check unless quiet."""
        self.checks_passed += 1
        if not self.quiet:
            print(f"{self.paint('1;32', '[PASS]')}  {message}")

    def warn(self, message: str) -> None:
        """Count and print a warning."""
        self.warnings += 1
        print(f"{self.paint('1;33', '[WARN]')}  {message}")

    def fail(self, message: str) -> None:
        """Count and print an error."""
        self.errors += 1
        print(f"{self.paint('1;31', '[FAIL]')}  {message}")

    def suggest(self, message: str) -> None:
        """Print a suggested repair."""
        print(f"         {self.paint('1;33', 'Fix')}: {message}")


def display_path(path: Path, root: Path) -> str:
    """Return a stable display path for a discovered Dockerfile."""
    try:
        relative = path.resolve().relative_to(root.resolve())
    except ValueError:
        return str(path)
    return f"./{relative.as_posix()}"


def parse_args(arguments: Sequence[str]) -> Options:
    """Parse the historical command-line flags."""
    options = Options()
    index = 0
    while index < len(arguments):
        argument = arguments[index]
        if argument in ("--quiet", "-q"):
            options.quiet = True
            index += 1
        elif argument == "--files":
            remaining = list(arguments[index + 1 :])
            if not remaining:
                raise UsageError("Error: --files requires at least one file argument")
            options.files.extend(remaining)
            return options
        elif argument in ("--help", "-h"):
            print(USAGE, end="")
            raise SystemExit(EXIT_OK)
        else:
            raise UsageError(f"Unknown option: {argument}\nUse --help for usage information")
    return options


def check_dockerfile(path: Path, name: str, reporter: Reporter) -> None:
    """Check one Dockerfile and update the reporter."""
    reporter.info(f"Checking {name}...")
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        reporter.fail(f"{name}: Could not read file: {error}")
        return

    run_count = 0
    file_errors = 0
    bash_features_without_shell = False
    bash_shell_line: Optional[int] = None

    for command in iter_run_commands(text):
        run_count += 1
        if shell_is_bash(command.shell):
            bash_shell_line = command.shell_line
        findings = find_run_findings(command)
        for finding in findings:
            if finding.warning:
                reporter.warn(f"{name}:{finding.line}: {finding.message}")
                reporter.suggest(finding.suggestion)
                continue
            reporter.fail(f"{name}:{finding.line}: {finding.message}")
            if finding.detail is not None:
                print(f"         Found: {finding.detail}")
            reporter.suggest(finding.suggestion)
            file_errors += 1
            if command.exec_args is None and bash_checks_apply(command):
                bash_features_without_shell = True

    if bash_features_without_shell:
        reporter.fail(
            f'{name}: Bash features used without SHELL ["/bin/bash", "-c"] directive'
        )
        reporter.suggest(
            'Add \'SHELL ["/bin/bash", "-c"]\' before RUN commands that use bash features'
        )
        reporter.suggest("Or rewrite RUN commands to use POSIX-compatible /bin/sh syntax")

    if bash_shell_line is not None:
        reporter.info(
            f"{name}: SHELL directive sets bash (line {bash_shell_line}) -- "
            "bash features are valid"
        )

    if file_errors == 0 and run_count > 0:
        reporter.success(f"{name}: {run_count} RUN command(s) pass portability checks")


def is_dockerfile_name(filename: str) -> bool:
    """Return whether a file name follows a Dockerfile naming convention."""
    return (
        filename == "Dockerfile"
        or filename.startswith("Dockerfile.")
        or filename.endswith(".Dockerfile")
    )


def git_candidate_paths(root: Path) -> Optional[List[str]]:
    """List tracked and unignored untracked files below root, or None.

    Git skips ignored trees such as ``progress/`` and nested Cargo ``target/``
    directories. A filesystem walk would read all of them, which took minutes on
    a slow mount. None means root is not in a Git work tree, or Git is missing.
    """
    environment = {
        name: value
        for name, value in os.environ.items()
        if name not in GIT_REPOSITORY_VARIABLES
    }
    try:
        result = subprocess.run(
            ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
            cwd=root,
            env=environment,
            check=False,
            capture_output=True,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    # An unmerged path has one index entry per conflict stage.
    paths = (os.fsdecode(chunk) for chunk in result.stdout.split(b"\0") if chunk)
    return list(dict.fromkeys(paths))


def discover_dockerfiles(root: Path) -> List[Path]:
    """Find Dockerfiles in the repository, excluding generated trees.

    Inside a Git work tree, the candidates are the files Git would commit, so
    a local run checks what CI checks. Outside Git, the root is walked.
    """
    dockerfiles: List[Path] = []
    candidates = git_candidate_paths(root)
    if candidates is not None:
        for candidate in candidates:
            parts = candidate.split("/")
            if parts[0] in EXCLUDED_ROOT_DIRECTORIES:
                continue
            if not is_dockerfile_name(parts[-1]):
                continue
            path = root.joinpath(*parts)
            if path.is_file():
                dockerfiles.append(path)
        return sorted(dockerfiles, key=lambda path: path.as_posix())

    for directory, subdirectories, filenames in os.walk(root):
        current = Path(directory)
        if current == root:
            subdirectories[:] = [
                name
                for name in subdirectories
                if name not in EXCLUDED_ROOT_DIRECTORIES
            ]
        subdirectories.sort()
        for filename in filenames:
            if is_dockerfile_name(filename):
                path = current / filename
                if path.is_file():
                    dockerfiles.append(path)
    return sorted(dockerfiles, key=lambda path: path.as_posix())


def print_start(reporter: Reporter, root: Path) -> None:
    """Print the banner when output is not quiet."""
    if reporter.quiet:
        return
    print(f"{reporter.paint('1;34', 'Dockerfile Shell Portability Checker')}")
    print(f"Repository: {root}")
    print("")


def print_summary(reporter: Reporter) -> None:
    """Print the historical final summary."""
    if reporter.errors > 0:
        print("==========================================")
        print(
            f"{reporter.paint('1;31', 'FAILED')}: "
            f"{reporter.errors} error(s), {reporter.warnings} warning(s), "
            f"{reporter.checks_passed} passed ({reporter.files_checked} file(s) checked)"
        )
        print("")
        print("Dockerfile RUN commands default to /bin/sh (dash), not bash.")
        print("Either rewrite commands using POSIX-compatible syntax or add:")
        print('  SHELL ["/bin/bash", "-c"]')
        print("before the RUN commands that require bash.")
        return
    if reporter.quiet:
        return
    print("==========================================")
    if reporter.warnings > 0:
        print(
            f"{reporter.paint('1;33', 'PASSED with warnings')}: "
            f"{reporter.warnings} warning(s), {reporter.checks_passed} passed "
            f"({reporter.files_checked} file(s) checked)"
        )
    else:
        print(
            f"{reporter.paint('1;32', 'ALL PASSED')}: "
            f"{reporter.checks_passed} check(s) passed "
            f"({reporter.files_checked} file(s) checked)"
        )


def main(arguments: Sequence[str]) -> int:
    """Run the checker and return its process exit code."""
    root = Path.cwd()
    try:
        options = parse_args(arguments)
    except UsageError as error:
        print(str(error))
        return EXIT_USAGE

    reporter = Reporter(options.quiet)
    print_start(reporter, root)

    dockerfiles: List[Path] = []
    if options.files:
        for value in options.files:
            path = Path(value)
            if path.is_file():
                dockerfiles.append(path)
            else:
                reporter.warn(f"File not found (skipped): {value}")
    else:
        dockerfiles = discover_dockerfiles(root)

    if not dockerfiles:
        reporter.info("No Dockerfiles found in the repository")
        if not reporter.quiet:
            print("")
            print("==========================================")
            print(
                f"{reporter.paint('1;32', 'ALL PASSED')}: "
                "No Dockerfiles to check"
            )
        return EXIT_OK

    reporter.info(f"Found {len(dockerfiles)} Dockerfile(s)")
    if not reporter.quiet:
        print("")

    for path in dockerfiles:
        reporter.files_checked += 1
        name = str(path) if options.files else display_path(path, root)
        check_dockerfile(path, name, reporter)
        if not reporter.quiet:
            print("")

    print_summary(reporter)
    return EXIT_VIOLATION if reporter.errors > 0 else EXIT_OK


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
