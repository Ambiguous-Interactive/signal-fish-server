#!/usr/bin/env python3
"""Validate shell portability in Dockerfile RUN commands.

Dockerfiles run shell-form instructions through ``/bin/sh`` unless a ``SHELL``
directive changes the active shell. This module parses each instruction in
order, so a bash directive applies only to the RUN commands that follow it and
a later sh directive restores the portable checks.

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
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable, List, Optional, Sequence, Tuple

EXIT_OK = 0
EXIT_VIOLATION = 1
EXIT_USAGE = 2

DEFAULT_SHELL: Tuple[str, ...] = ("/bin/sh", "-c")
EXCLUDED_ROOT_DIRECTORIES = frozenset({"target", "third_party", ".git"})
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

BRACE_EXPANSION = re.compile(r"\{[^}]*,[^}]*\}")
VARIABLE_EXPANSION = re.compile(r"\$\{[^}]*\}")
DOUBLE_BRACKETS = re.compile(r"\[\[\s")
ARRAY_ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=\(")
SOURCE_COMMAND = re.compile(r"(?:^|&&|\|\||;)\s*source\s+")
PROCESS_SUBSTITUTION = re.compile(r"[<>]\(")
FIND_COMMAND = re.compile(r"find\s+.*-name\s+")
FIND_TYPE_FILE = re.compile(r"find\s+.*-type\s+f(?:\s|$)")
FIND_FILE_EXTENSION = re.compile(r"-name\s+['\"]?\*\.")
SHELL_OPTION = re.compile(r"--?[A-Za-z][A-Za-z0-9-]*")
SHELL_ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=.*")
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
class Instruction:
    """One logical Dockerfile instruction with continuation lines joined."""

    keyword: str
    value: str
    line: int


@dataclass(frozen=True)
class RunCommand:
    """A RUN command with the shell that was active when it appeared."""

    line: int
    value: str
    shell: Tuple[str, ...]
    shell_line: Optional[int]
    exec_args: Optional[Tuple[str, ...]]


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


def mask_bash_payloads(value: str) -> str:
    """Blank bash -c scripts so outer-shell checks ignore their syntax."""
    tokens = list(mask_arguments(value))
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

        bash_position = masked.find("bash", cursor)
        if bash_position < 0:
            bash_position = cursor
        payload_position = masked.find(payload, bash_position)
        if payload_position < 0:
            continue
        masked = (
            masked[:payload_position]
            + " " * len(payload)
            + masked[payload_position + len(payload) :]
        )
        cursor = payload_position + len(payload)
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
        if argument in {"-S", "--split-string"}:
            if index + 1 >= len(values):
                return ()
            try:
                split = shlex.split(values[index + 1])
            except ValueError:
                return ()
            return strip_env_wrapper(tuple(split) + tuple(values[index + 2 :]))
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
        instructions.append(Instruction(keyword=keyword, value=value, line=start_line))
    return instructions


def iter_run_commands(text: str) -> Iterable[RunCommand]:
    """Yield RUN commands with the effective SHELL at their position."""
    active_shell = DEFAULT_SHELL
    active_shell_line: Optional[int] = None
    current_stage: Optional[str] = None
    current_stage_index: Optional[int] = None
    next_stage_index = 0
    stage_shells: dict[str, Tuple[str, ...]] = {}

    for instruction in parse_instructions(text):
        if instruction.keyword == "FROM":
            if current_stage is not None:
                stage_shells[current_stage] = active_shell
            if current_stage_index is not None:
                stage_shells[str(current_stage_index)] = active_shell
            image, current_stage = parse_stage(instruction.value)
            active_shell = (
                stage_shells.get(image, DEFAULT_SHELL)
                if image is not None
                else DEFAULT_SHELL
            )
            active_shell_line = None
            current_stage_index = next_stage_index
            next_stage_index += 1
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
        )

    if current_stage is not None:
        stage_shells[current_stage] = active_shell
    if current_stage_index is not None:
        stage_shells[str(current_stage_index)] = active_shell


def bash_checks_apply(command: RunCommand) -> bool:
    """Return true when the outer shell must parse POSIX-only syntax."""
    if command.exec_args is not None:
        return not run_uses_bash(command)
    return not shell_is_bash(command.shell)


def find_run_findings(command: RunCommand) -> List[Finding]:
    """Return every portability finding for one RUN command."""
    findings: List[Finding] = []
    text = shell_command_text(command)
    find_text = text
    if not find_text and command.exec_args is not None:
        find_text = " ".join(command.exec_args)
    checks_apply = bash_checks_apply(command)
    if checks_apply:
        text = mask_bash_payloads(text)

    if checks_apply and text:
        stripped = VARIABLE_EXPANSION.sub("", text)
        match = BRACE_EXPANSION.search(stripped)
        if match:
            findings.append(
                Finding(
                    line=command.line,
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
                    line=command.line,
                    message="Bash-style [[ ]] test detected (not supported by /bin/sh)",
                    suggestion="Use single [ ] brackets or 'test' command instead",
                )
            )
        if ARRAY_ASSIGNMENT.search(text):
            findings.append(
                Finding(
                    line=command.line,
                    message=(
                        "Bash-style array assignment detected (not supported by /bin/sh)"
                    ),
                    suggestion=(
                        "Use space-separated strings with IFS or individual variables"
                    ),
                )
            )
        if SOURCE_COMMAND.search(text):
            findings.append(
                Finding(
                    line=command.line,
                    message="'source' command detected (not portable; use '.' instead)",
                    suggestion="Replace 'source file' with '. file'",
                )
            )
        if PROCESS_SUBSTITUTION.search(text):
            findings.append(
                Finding(
                    line=command.line,
                    message=(
                        "Process substitution <() or >() detected (not supported by /bin/sh)"
                    ),
                    suggestion="Use pipes or temporary files instead of process substitution",
                )
            )

    if (
        FIND_COMMAND.search(find_text)
        and not FIND_TYPE_FILE.search(find_text)
        and FIND_FILE_EXTENSION.search(find_text)
    ):
        findings.append(
            Finding(
                line=command.line,
                message=(
                    "find command with -name '*.ext' pattern but no -type f"
                ),
                suggestion="Add '-type f' to restrict matches to regular files",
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


def discover_dockerfiles(root: Path) -> List[Path]:
    """Find Dockerfiles in the repository, excluding generated trees."""
    dockerfiles: List[Path] = []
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
            if (
                filename == "Dockerfile"
                or filename.startswith("Dockerfile.")
                or filename.endswith(".Dockerfile")
            ):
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
