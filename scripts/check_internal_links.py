#!/usr/bin/env python3
"""Validate internal Markdown links without network access.

The shell entrypoint ``scripts/check-internal-links.sh`` keeps the public
command-line contract. This module owns scanning, link parsing, path
resolution, tracked-target checks, diagnostics, and exit codes.

The checker complements lychee by producing concise ``file:line`` diagnostics
and by failing links that point at untracked local files. The tracked-file
check catches the class of failures where validation passes locally because an
uncommitted file exists, but CI fails after a clean checkout.

Exit codes:
    0 = all internal links are valid
    1 = one or more broken internal links
    2 = invalid usage or unreadable input
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

from markdown_code_spans import mask_code_spans

EXIT_OK = 0
EXIT_BROKEN = 1
EXIT_USAGE = 2

EXCLUDED_DIRECTORIES = frozenset(
    {"target", "third_party", ".git", "test-fixtures", "node_modules", "lychee"}
)

SKIPPED_TARGET_PREFIXES = ("http://", "https://", "mailto:", "tel:", "#")

LEADING_INDENT = re.compile(r"^[ \t]{0,3}")
FENCE_START = re.compile(r"^(`{3,}|~{3,})")

USAGE = """Usage: scripts/check-internal-links.sh [OPTIONS] [FILE...]

Options:
  --all                   Check all Markdown files (default)
  --docs-only             Check only docs/**/*.md
  --no-git-tracked-check  Only require local filesystem existence
  --quiet                 Suppress progress output
  -h, --help              Show this help
"""


@dataclass
class Options:
    """Parsed command-line options."""

    mode: str = "all"
    quiet: bool = False
    check_tracked: bool = True
    files: list[str] = field(default_factory=list)


@dataclass(frozen=True)
class TrackedPaths:
    """Paths tracked by Git, loaded once per run."""

    files: tuple[str, ...]
    file_set: frozenset[str]
    directories: frozenset[str]
    markdown_files: tuple[str, ...]

    @classmethod
    def load(cls, root: Path) -> "TrackedPaths":
        """Read the tracked file list and derive its parent directories."""
        result = subprocess.run(
            ["git", "ls-files", "-z", "--"],
            cwd=root,
            check=False,
            capture_output=True,
        )
        if result.returncode != 0:
            message = result.stderr.decode("utf-8", "replace").strip()
            raise RuntimeError(f"git ls-files failed: {message}")
        markdown = subprocess.run(
            ["git", "ls-files", "-z", "--", "*.md"],
            cwd=root,
            check=False,
            capture_output=True,
        )
        if markdown.returncode != 0:
            message = markdown.stderr.decode("utf-8", "replace").strip()
            raise RuntimeError(f"git ls-files for Markdown failed: {message}")

        files = tuple(
            os.fsdecode(chunk) for chunk in result.stdout.split(b"\0") if chunk
        )
        markdown_files = tuple(
            os.fsdecode(chunk) for chunk in markdown.stdout.split(b"\0") if chunk
        )
        directories: set[str] = set()
        for tracked_file in files:
            parent = tracked_file
            while True:
                separator = parent.rfind("/")
                if separator < 0:
                    break
                parent = parent[:separator]
                if parent in {"", "."}:
                    break
                directories.add(parent)
        return cls(files, frozenset(files), frozenset(directories), markdown_files)


class MarkdownScanner:
    """Return inline link targets with their one-based line numbers."""

    def scan(self, path: Path) -> list[tuple[int, str]]:
        """Return every inline link target in ``path``."""
        with open(path, "r", encoding="utf-8", errors="surrogateescape") as handle:
            lines = handle.read().splitlines()

        occurrences: list[tuple[int, str]] = []
        block: list[tuple[int, str]] = []
        in_fence = False
        fence_character = ""
        fence_width = 0

        for line_number, line in enumerate(lines, start=1):
            trimmed = LEADING_INDENT.sub("", line)
            if in_fence:
                closing = (
                    re.escape(fence_character)
                    + "{"
                    + str(fence_width)
                    + r",}[ \t]*$"
                )
                if re.match("^" + closing, trimmed):
                    in_fence = False
                continue

            opener = FENCE_START.match(trimmed)
            if opener is not None:
                occurrences.extend(self._scan_block(block))
                block = []
                marker = opener.group(1)
                in_fence = True
                fence_character = marker[0]
                fence_width = len(marker)
                continue

            if line.strip() == "":
                occurrences.extend(self._scan_block(block))
                block = []
                continue

            block.append((line_number, line))

        occurrences.extend(self._scan_block(block))
        return occurrences

    @staticmethod
    def _scan_block(block: list[tuple[int, str]]) -> list[tuple[int, str]]:
        if not block:
            return []

        text = "\n".join(line for _, line in block)
        masked = mask_code_spans(text)
        occurrences: list[tuple[int, str]] = []
        offset = 0
        for line_number, line in block:
            masked_line = masked[offset : offset + len(line)]
            offset += len(line) + 1
            occurrences.extend(
                (line_number, target)
                for target in extract_link_targets(masked_line)
            )
        return occurrences


def is_escaped(text: str, index: int) -> bool:
    """Return whether ``text[index]`` follows an odd backslash run."""
    backslashes = 0
    position = index - 1
    while position >= 0 and text[position] == "\\":
        backslashes += 1
        position -= 1
    return backslashes % 2 == 1


def find_closing_bracket(text: str, start: int) -> int:
    """Return the matching ``]`` index for the ``[`` before ``start``."""
    depth = 1
    for index in range(start, len(text)):
        if is_escaped(text, index):
            continue
        character = text[index]
        if character == "[":
            depth += 1
        elif character == "]":
            depth -= 1
            if depth == 0:
                return index
    return -1


def parse_parenthesized_link(text: str, start: int) -> tuple[str, int] | None:
    """Return the raw destination and closing ``)`` index, or ``None``."""
    depth = 0
    quote = ""
    angle_destination = False
    quote_allowed = False

    for index in range(start, len(text)):
        if is_escaped(text, index):
            continue
        character = text[index]

        if quote:
            if character == quote:
                quote = ""
            continue

        if angle_destination:
            if character == ">":
                angle_destination = False
            continue

        if character == "<" and depth == 0:
            angle_destination = True
            quote_allowed = False
        elif quote_allowed and character in "\"'":
            quote = character
            quote_allowed = False
        elif character.isspace() and depth == 0:
            quote_allowed = True
        elif character == "(":
            depth += 1
            quote_allowed = False
        elif character == ")":
            if depth == 0:
                return text[start:index], index
            depth -= 1
            quote_allowed = False
        elif not character.isspace():
            quote_allowed = False

    return None


def normalize_link_target(raw: str) -> str:
    """Drop an optional title and unescape a Markdown destination."""
    raw = raw.strip()
    if raw == "":
        return ""

    if raw.startswith("<"):
        target = ""
        for index in range(1, len(raw)):
            if is_escaped(raw, index):
                continue
            if raw[index] == ">":
                target = raw[1:index]
                break
    else:
        characters: list[str] = []
        depth = 0
        for index, character in enumerate(raw):
            if not is_escaped(raw, index):
                if character.isspace() and depth == 0:
                    break
                if character == "(":
                    depth += 1
                elif character == ")" and depth > 0:
                    depth -= 1
            characters.append(character)
        target = "".join(characters)

    target = target.strip()
    return re.sub(r"\\([\\`*_{}\[\]()#+\-.!<> ])", r"\1", target)


def extract_link_targets(line: str) -> list[str]:
    """Return every inline Markdown link target on one line."""
    targets: list[str] = []
    position = 0
    length = len(line)

    while True:
        position = line.find("[", position)
        if position < 0:
            break
        if is_escaped(line, position):
            position += 1
            continue

        close_bracket = find_closing_bracket(line, position + 1)
        if close_bracket < 0:
            break

        open_paren = close_bracket + 1
        if open_paren >= length or line[open_paren] != "(":
            position = close_bracket + 1
            continue

        parsed = parse_parenthesized_link(line, open_paren + 1)
        if parsed is None:
            position = close_bracket + 1
            continue

        raw_target, close_paren = parsed
        target = normalize_link_target(raw_target)
        if target != "":
            targets.append(target)
        position = close_paren + 1

    return targets


def normalize_path(path: str) -> str:
    """Return an absolute physical path without requiring the target to exist."""
    try:
        return os.path.realpath(path)
    except (OSError, ValueError):
        directory = os.path.dirname(path)
        base = os.path.basename(path)
        if os.path.isdir(directory):
            return os.path.join(os.path.realpath(directory), base)
        return path


def repository_relative_path(root: str, target: str) -> str | None:
    """Return ``target`` relative to ``root``, or ``None`` when it escapes."""
    normalized_root = os.path.normcase(root)
    normalized_target = os.path.normcase(target)
    if normalized_target == normalized_root:
        return "."
    prefix = normalized_root + os.sep
    if normalized_target.startswith(prefix):
        return target[len(root) + 1 :]
    return None


class Checker:
    """Validate every internal link in the selected Markdown files."""

    def __init__(self, root: Path, options: Options) -> None:
        self.root = root
        self.options = options
        self.check_tracked = options.check_tracked
        self.files_checked = 0
        self.links_checked = 0
        self.broken_links = 0
        self._tracked: TrackedPaths | None = None
        self._scanner = MarkdownScanner()

    def run(self) -> int:
        """Run the check and return the process exit code."""
        if self.check_tracked and not self._inside_git_worktree():
            self.check_tracked = False
            if not self.options.quiet:
                print("WARN: not in a Git worktree; skipping tracked-target checks")

        for markdown_file in self._list_markdown_files():
            path = Path(markdown_file)
            if not path.is_file():
                if self.options.files:
                    print(
                        f"WARN: skipping missing file argument: {markdown_file}",
                        file=sys.stderr,
                    )
                continue

            self.files_checked += 1
            if not self.options.quiet:
                print(f"Checking links in: {markdown_file}")

            try:
                occurrences = self._scanner.scan(path)
            except OSError as error:
                print(
                    f"ERROR: failed to read {markdown_file}: {error}",
                    file=sys.stderr,
                )
                return EXIT_USAGE

            base_directory = os.path.dirname(markdown_file)
            for line_number, target in occurrences:
                self._check_target(markdown_file, line_number, base_directory, target)

        if self.broken_links > 0:
            print("")
            print(
                f"Found {self.broken_links} broken internal link(s) across "
                f"{self.files_checked} Markdown file(s)."
            )
            return EXIT_BROKEN

        if not self.options.quiet:
            print(
                f"All {self.links_checked} internal link(s) in "
                f"{self.files_checked} Markdown file(s) are valid."
            )
        return EXIT_OK

    def _check_target(
        self, markdown_file: str, line_number: int, base_directory: str, target: str
    ) -> None:
        if target.startswith(SKIPPED_TARGET_PREFIXES):
            return

        file_part = target.split("#", 1)[0]
        if file_part == "":
            return

        self.links_checked += 1

        if file_part.startswith("/"):
            print(
                f"{markdown_file}:{line_number}: absolute link '{target}' is not "
                "portable; use a repository-relative Markdown link"
            )
            self.broken_links += 1
            return

        full_path = normalize_path(os.path.join(base_directory, file_part))
        if not os.path.exists(full_path):
            print(
                f"{markdown_file}:{line_number}: link '{target}' -> file not found "
                f"(resolved to {full_path})"
            )
            self.broken_links += 1
            return

        if not self.check_tracked:
            return

        relative_target = repository_relative_path(str(self.root), full_path)
        if relative_target is None:
            print(
                f"{markdown_file}:{line_number}: link '{target}' -> "
                f"target resolves outside the repository (resolved to {full_path})"
            )
            print(
                "  Internal documentation links must stay within the repository so "
                "they work in CI and code review."
            )
            self.broken_links += 1
            return

        # Git always reports repository paths with forward slashes.
        tracked_relative = relative_target.replace(os.sep, "/")
        if not self._target_is_tracked(Path(full_path), tracked_relative):
            print(
                f"{markdown_file}:{line_number}: link '{target}' -> target exists "
                f"locally but is not tracked by git (resolved to {full_path})"
            )
            print(
                "  CI checks out tracked files only; commit the target or link to a "
                "tracked file."
            )
            self.broken_links += 1

    def _list_markdown_files(self) -> list[str]:
        if self.options.files:
            return list(self.options.files)

        if self.check_tracked:
            tracked = self._load_tracked()
            selected: list[str] = []
            for tracked_file in tracked.markdown_files:
                if any(
                    part in EXCLUDED_DIRECTORIES
                    for part in tracked_file.split("/")
                ):
                    continue
                if self.options.mode == "docs" and not tracked_file.startswith(
                    "docs/"
                ):
                    continue
                selected.append(tracked_file)
            return selected

        root = "." if self.options.mode == "all" else "docs"
        if not os.path.isdir(root):
            return []

        discovered: list[str] = []
        for directory, directories, filenames in os.walk(root):
            directories[:] = sorted(
                name for name in directories if name not in EXCLUDED_DIRECTORIES
            )
            for filename in sorted(filenames):
                if filename.endswith(".md"):
                    discovered.append(os.path.join(directory, filename))
        return discovered

    def _load_tracked(self) -> TrackedPaths:
        if self._tracked is None:
            self._tracked = TrackedPaths.load(self.root)
        return self._tracked

    def _target_is_tracked(self, target: Path, relative: str) -> bool:
        tracked = self._load_tracked()
        if target.is_file():
            return relative in tracked.file_set
        if target.is_dir():
            if relative == ".":
                return bool(tracked.files)
            return relative in tracked.directories
        return False

    def _inside_git_worktree(self) -> bool:
        try:
            result = subprocess.run(
                ["git", "rev-parse", "--is-inside-work-tree"],
                cwd=self.root,
                check=False,
                capture_output=True,
            )
        except OSError:
            return False
        return result.returncode == 0


def parse_options(argv: list[str]) -> Options | int:
    """Parse command-line arguments, or return an exit code on help or error."""
    options = Options()
    index = 0
    while index < len(argv):
        argument = argv[index]
        if argument == "--all":
            options.mode = "all"
        elif argument == "--docs-only":
            options.mode = "docs"
        elif argument == "--no-git-tracked-check":
            options.check_tracked = False
        elif argument == "--quiet":
            options.quiet = True
        elif argument in {"-h", "--help"}:
            print(USAGE, end="")
            return EXIT_OK
        elif argument == "--":
            options.files.extend(argv[index + 1 :])
            break
        elif argument.startswith("-"):
            print(f"ERROR: unknown option: {argument}", file=sys.stderr)
            print(USAGE, end="", file=sys.stderr)
            return EXIT_USAGE
        else:
            options.files.append(argument)
        index += 1
    return options


def main(argv: list[str]) -> int:
    """Run the checker from the command line."""
    parsed = parse_options(argv)
    if isinstance(parsed, int):
        return parsed

    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        try:
            reconfigure(encoding="utf-8", errors="replace")
        except (LookupError, ValueError):
            pass

    root = Path(__file__).resolve().parent.parent
    try:
        os.chdir(root)
    except OSError as error:
        print(f"ERROR: cannot enter repository root {root}: {error}", file=sys.stderr)
        return EXIT_USAGE

    try:
        return Checker(root, parsed).run()
    except RuntimeError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return EXIT_USAGE


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
