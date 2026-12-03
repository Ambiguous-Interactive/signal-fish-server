#!/usr/bin/env python3
"""Validate the repository's CI configuration before a push.

The shell entrypoint ``scripts/check-ci-config.sh`` keeps the existing path and
caller contract. This module owns the checks:

* ``Cargo.lock`` format compatibility and the matching ``cargo-deny`` setup.
* The dependency policy file.
* The Dockerfile port, environment, and health-probe contract.
* The CI smoke-test diagnostics.

Only active Dockerfile instructions are inspected. Full-line comments are
ignored, so documentation cannot mask a missing ``EXPOSE`` or invent an
``ENV SIGNAL_FISH__``.

Exit codes:
    0 = all checks passed, or warnings only
    1 = one or more errors
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import List, Optional, Sequence, Tuple

CI_WORKFLOW = Path(".github/workflows/ci.yml")

INFO = "\033[1;34m[INFO]\033[0m"
WARN = "\033[1;33m[WARN]\033[0m"
ERROR = "\033[1;31m[ERROR]\033[0m"
OK = "\033[1;32m[OK]\033[0m"

HEALTHCHECK_PATTERN = re.compile(
    r'curl -fsS --max-time 2 http://localhost:([0-9]+)/v2/health '
    r'[|][|] curl -fkSs --max-time 2 --config '
    r'"[$][{]SF_HEALTHCHECK_CURL_CONFIG:-/dev/null[}]" '
    r'https://localhost:([0-9]+)/v2/health [|][|] exit 1'
)

FROM_PATTERN = re.compile(r"^from(?:\s|$)")
HEREDOC_PATTERN = re.compile(
    r"^(?:run|copy|add)(?:\s|$)|^onbuild\s+(?:run|copy|add)(?:\s|$)"
)
EXPOSE_PATTERN = re.compile(r"^expose(?:\s|$)")


class Reporter:
    """Track errors and warnings while keeping the previous output shape."""

    def __init__(self) -> None:
        self.errors = 0
        self.warnings = 0

    def info(self, message: str) -> None:
        print(f"{INFO}  {message}", flush=True)

    def warn(self, message: str) -> None:
        self.warnings += 1
        print(f"{WARN}  {message}", flush=True)

    def error(self, message: str) -> None:
        self.errors += 1
        print(f"{ERROR} {message}", flush=True)

    def success(self, message: str) -> None:
        print(f"{OK}    {message}", flush=True)


def read_text(path: Path) -> Optional[str]:
    """Read a file without newline translation, or return None when absent."""

    if not path.is_file():
        return None
    with open(path, encoding="utf-8", newline="") as handle:
        return handle.read()


def read_lock_version() -> Optional[str]:
    """Return the top-level format version from Cargo.lock."""

    text = read_text(Path("Cargo.lock"))
    if text is None:
        return None
    for raw_line in text.split("\n"):
        line = raw_line.rstrip("\r")
        if line.startswith("[[package]]"):
            break
        if not line.startswith("version"):
            continue
        match = re.match(r'^version[ \t]*=[ \t]*"?([^"\s]+)"?[ \t]*$', line)
        if match is not None:
            return match.group(1)
    return None


def resolve_executable(name: str) -> Optional[str]:
    """Resolve a command, preferring a Windows launcher extension when present."""

    executable = shutil.which(name)
    if executable is None:
        return None

    if os.name == "nt" and not executable.lower().endswith(
        (".exe", ".cmd", ".bat", ".com")
    ):
        for extension in (".exe", ".cmd", ".bat", ".com"):
            candidate = executable + extension
            if Path(candidate).is_file():
                return candidate
    return executable


def run_batch_command(
    executable: str,
    arguments: Sequence[str],
    *,
    stdout: Optional[int] = None,
    stderr: Optional[int] = None,
) -> subprocess.CompletedProcess:
    """Run a Windows batch launcher through the command interpreter.

    The executable is always quoted because ``cmd.exe`` treats ``&`` outside
    quotes as a command separator. Arguments are fixed cargo subcommands.
    """

    command_line = f'"{executable}"'
    if arguments:
        command_line += " " + subprocess.list2cmdline(list(arguments))
    return subprocess.run(
        command_line,
        shell=True,
        stdout=stdout,
        stderr=stderr,
        check=False,
    )


def run_command(
    command: Sequence[str],
    *,
    stdout: Optional[int] = None,
    stderr: Optional[int] = None,
) -> subprocess.CompletedProcess:
    """Run a command after resolving it on PATH.

    Real ``.exe`` tools run directly. Windows ``.cmd`` and ``.bat`` shims run
    through the command interpreter with explicit quoting.
    """

    executable = resolve_executable(command[0])
    if executable is None:
        raise FileNotFoundError(command[0])

    if os.name == "nt" and executable.lower().endswith((".cmd", ".bat")):
        return run_batch_command(
            executable,
            command[1:],
            stdout=stdout,
            stderr=stderr,
        )

    return subprocess.run(
        [executable, *command[1:]],
        stdout=stdout,
        stderr=stderr,
        check=False,
    )


def cargo_deny_is_available() -> bool:
    """Match the previous ``command -v`` or ``cargo deny --version`` probe."""

    if resolve_executable("cargo-deny") is not None:
        return True
    try:
        result = run_command(
            ["cargo", "deny", "--version"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        return False
    return result.returncode == 0


def dockerfile_instructions(text: str) -> Tuple[List[str], bool]:
    """Join physical Dockerfile lines into logical instructions.

    Full-line comments are skipped, including comments inside a continued
    instruction. A trailing backslash removes one character and keeps the
    instruction open. The boolean is true when the file ends inside a
    continuation.
    """

    instructions: List[str] = []
    logical = ""
    continuing = False
    for raw_line in text.split("\n"):
        line = raw_line.rstrip("\r")
        if re.match(r"^[ \t]*#", line):
            continue
        if continuing and not line.strip():
            continue
        logical += line
        if line.endswith("\\"):
            logical = logical[:-1]
            continuing = True
            continue
        instructions.append(logical)
        logical = ""
        continuing = False

    if continuing:
        return instructions, True
    if logical:
        instructions.append(logical)
    return instructions, False


def has_non_default_escape_directive(text: str) -> bool:
    """Return true when the leading parser directive is not a backslash."""

    for raw_line in text.split("\n"):
        line = raw_line.rstrip("\r").strip()
        if not line or not line.startswith("#"):
            break
        lowered = line.lower()
        if lowered.startswith("# escape="):
            value = line.split("=", 1)[1].strip()
            return value != "\\"
        if lowered.startswith(("# syntax=", "# check=")):
            continue
        break
    return False


def expose_arguments(instruction: str) -> Optional[List[str]]:
    """Return active EXPOSE arguments, or None for a different instruction."""

    stripped = instruction.strip()
    if not EXPOSE_PATTERN.match(stripped.lower()):
        return None
    arguments = re.sub(r"^expose\s*", "", stripped, count=1, flags=re.IGNORECASE)
    return arguments.split()


def exposed_ports(instructions: Sequence[str]) -> List[str]:
    """Return numeric EXPOSE ports from active instructions, in order."""

    ports: List[str] = []
    for instruction in instructions:
        arguments = expose_arguments(instruction)
        if arguments is None:
            continue
        for token in arguments:
            if token.startswith("#"):
                break
            port = token.split("/", 1)[0]
            if port.isdigit():
                ports.append(port)
    return ports


def invalid_expose_arguments(instructions: Sequence[str]) -> List[str]:
    """Return EXPOSE tokens that are not numeric ports."""

    invalid: List[str] = []
    for instruction in instructions:
        arguments = expose_arguments(instruction)
        if arguments is None:
            continue
        for token in arguments:
            port = token.split("/", 1)[0]
            if not port.isdigit():
                invalid.append(token)
    return invalid


def split_env_arguments(arguments: str) -> List[str]:
    """Split ENV arguments like a shell, preserving quoted values as one token."""

    tokens: List[str] = []
    current: List[str] = []
    quote: Optional[str] = None
    escaped = False

    for character in arguments:
        if escaped:
            current.append(character)
            escaped = False
            continue

        if character == "\\" and quote != "'":
            escaped = True
            continue

        if quote is not None:
            if character == quote:
                quote = None
            else:
                current.append(character)
            continue

        if character in ("'", '"'):
            quote = character
            continue

        if character.isspace():
            if current:
                tokens.append("".join(current))
                current = []
            continue

        current.append(character)

    if escaped:
        current.append("\\")
    if current:
        tokens.append("".join(current))
    return tokens


def sets_server_env(instructions: Sequence[str]) -> bool:
    """Return true when an active ENV instruction sets a server-prefixed key."""

    for instruction in instructions:
        stripped = instruction.strip()
        match = re.match(r"(?i)^env(?:\s+(.*))?$", stripped)
        if match is None:
            continue

        arguments = match.group(1) or ""
        tokens = split_env_arguments(arguments)
        if not tokens:
            continue

        if "=" in tokens[0]:
            keys = [token.split("=", 1)[0] for token in tokens if "=" in token]
        else:
            keys = [tokens[0]]

        if any(key.startswith("SIGNAL_FISH__") for key in keys):
            return True
    return False


def inspect_healthcheck(instructions: Sequence[str], unterminated: bool) -> str:
    """Return the final-stage healthcheck classification.

    The strings mirror the previous AWK result values: ``port:<n>``,
    ``none``, ``malformed``, ``unsupported``, ``probe-port-mismatch``,
    ``unsupported-heredoc``, ``unterminated-continuation``, or empty when no
    active healthcheck exists in the final stage.
    """

    if unterminated:
        return "unterminated-continuation"

    healthcheck = ""
    audit_error = ""
    for instruction in instructions:
        stripped = instruction.strip()
        lower = stripped.lower()

        if FROM_PATTERN.match(lower):
            healthcheck = ""
            continue

        if HEREDOC_PATTERN.match(lower) and "<<" in stripped:
            audit_error = "unsupported-heredoc"
            continue

        if not re.match(r"^healthcheck(?:\s|$)", lower):
            continue

        arguments = re.sub(r"^\S+\s*", "", stripped, count=1)
        arguments = re.sub(r"\s+", " ", arguments)
        if arguments.lower() == "none":
            healthcheck = "none"
            continue

        while re.match(r"^--\S+\s+", arguments):
            arguments = re.sub(r"^--\S+\s+", "", arguments, count=1)

        if not re.match(r"^CMD(?:\s|$)", arguments):
            healthcheck = "malformed"
            continue

        arguments = re.sub(r"^CMD\s*", "", arguments, count=1)
        match = HEALTHCHECK_PATTERN.fullmatch(arguments)
        if match is None:
            healthcheck = "unsupported"
            continue

        port = match.group(1)
        tls_port = match.group(2)
        if port == tls_port:
            healthcheck = f"port:{port}"
        else:
            healthcheck = "probe-port-mismatch"

    return audit_error or healthcheck


def check_lockfile(reporter: Reporter) -> None:
    reporter.info("Checking Cargo.lock version...")
    if not Path("Cargo.lock").is_file():
        reporter.error("Cargo.lock not found — run 'cargo generate-lockfile' first.")
        return

    version = read_lock_version()
    reporter.info(f"Cargo.lock version: {version or 'unknown'}")
    if version != "4":
        reporter.success(f"Cargo.lock version {version or 'unknown'} is compatible.")
        return

    workflow = read_text(CI_WORKFLOW)
    if workflow is not None and re.search(
        r"(?m)^[ \t]*tool:[ \t]+cargo-deny@[0-9]+\.[0-9]+\.[0-9]+", workflow
    ):
        reporter.info(
            "Cargo.lock is version 4 (requires Rust 1.78+). "
            "CI installs pinned cargo-deny natively."
        )
    elif workflow is not None and re.search(r"cargo-deny-action@v[2-9]", workflow):
        reporter.info(
            "Cargo.lock is version 4 (requires Rust 1.78+). "
            "CI already uses a compatible cargo-deny-action."
        )
    else:
        reporter.warn("Cargo.lock is version 4 (requires Rust 1.78+).")
        reporter.warn(
            "Ensure CI actions (e.g. cargo-deny-action) ship a compatible Cargo."
        )
        reporter.warn(
            "Use Rust 1.78+ with native cargo-deny, or a compatible Docker action."
        )


def check_dependency_policy(reporter: Reporter) -> None:
    reporter.info("Checking deny.toml...")
    if Path("deny.toml").is_file():
        reporter.success("deny.toml found.")
    else:
        reporter.error("deny.toml not found — cargo-deny will fail in CI.")


def check_cargo_deny_action(reporter: Reporter) -> None:
    reporter.info(f"Checking {CI_WORKFLOW} for outdated cargo-deny-action...")
    workflow = read_text(CI_WORKFLOW)
    if workflow is None:
        reporter.warn(
            f"{CI_WORKFLOW} not found — skipping cargo-deny-action version check."
        )
        return

    if "cargo-deny-action@v1" in workflow:
        reporter.warn(
            f"{CI_WORKFLOW} uses cargo-deny-action@v1, "
            "which does not support Cargo.lock v4."
        )
        reporter.warn("Upgrade to EmbarkStudios/cargo-deny-action@v2 or later.")
    else:
        reporter.success(
            f"No outdated cargo-deny-action@v1 references found in {CI_WORKFLOW}."
        )


def check_cargo_deny(reporter: Reporter) -> None:
    reporter.info("Running 'cargo deny --all-features check'...")
    if not cargo_deny_is_available():
        reporter.warn("cargo-deny is not installed locally — skipping local check.")
        reporter.warn("Install with: cargo install cargo-deny")
        return

    try:
        result = run_command(["cargo", "deny", "--all-features", "check"])
    except OSError:
        reporter.error(
            "cargo deny --all-features check failed — fix issues before pushing."
        )
        return

    if result.returncode == 0:
        reporter.success("cargo deny --all-features check passed.")
    else:
        reporter.error(
            "cargo deny --all-features check failed — fix issues before pushing."
        )


def check_dockerfile(reporter: Reporter) -> None:
    reporter.info("Checking Docker configuration...")
    text = read_text(Path("Dockerfile"))
    if text is None:
        reporter.error("Dockerfile not found.")
        return

    reporter.success("Dockerfile found.")
    if has_non_default_escape_directive(text):
        reporter.error(
            "Dockerfile uses a non-default escape directive; "
            "the healthcheck audit requires '# escape=\\'."
        )
        return

    instructions, unterminated = dockerfile_instructions(text)
    ports = exposed_ports(instructions)
    invalid_expose = invalid_expose_arguments(instructions)
    if invalid_expose:
        reporter.error(
            "Dockerfile EXPOSE has invalid argument(s): " + ", ".join(invalid_expose)
        )

    if "3536" in ports:
        reporter.success("Dockerfile exposes port 3536.")
    else:
        reporter.error("Dockerfile does not contain 'EXPOSE 3536'.")

    if sets_server_env(instructions):
        reporter.error(
            "Dockerfile sets server configuration via ENV (issue #515): image-level "
            "SIGNAL_FISH__* variables have final precedence over every config source and "
            "silently invert compiled fail-closed defaults. The secure compiled defaults "
            "stand on their own; operators who need different values set them at runtime "
            "(env or mounted config)."
        )
    else:
        reporter.success("Dockerfile ships no SIGNAL_FISH__ ENV configuration.")

    healthcheck = inspect_healthcheck(instructions, unterminated)
    first_port = ports[0] if ports else ""
    if healthcheck.startswith("port:"):
        health_port = healthcheck[len("port:") :]
        if health_port == first_port:
            reporter.success(
                f"HEALTHCHECK port ({health_port}) matches EXPOSE port ({first_port})."
            )
        else:
            reporter.error(
                f"HEALTHCHECK port ({health_port}) does not match "
                f"EXPOSE port ({first_port})."
            )
    elif healthcheck == "none":
        reporter.error("Dockerfile disables its health probe with 'HEALTHCHECK NONE'.")
    elif healthcheck == "malformed":
        reporter.error("Dockerfile HEALTHCHECK must use 'CMD ...' or 'NONE' grammar.")
    elif healthcheck == "unsupported":
        reporter.error(
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes."
        )
    elif healthcheck == "probe-port-mismatch":
        reporter.error(
            "Dockerfile HEALTHCHECK HTTP and HTTPS probes must use the same port."
        )
    elif healthcheck == "unsupported-heredoc":
        reporter.error(
            "Dockerfile healthcheck audit cannot safely inspect heredoc instructions."
        )
    elif healthcheck == "unterminated-continuation":
        reporter.error(
            "Dockerfile HEALTHCHECK has an unterminated backslash continuation."
        )
    else:
        reporter.error("No active HEALTHCHECK directive found in Dockerfile.")


def check_smoke_test(reporter: Reporter) -> None:
    reporter.info("Checking CI smoke test configuration...")
    workflow = read_text(CI_WORKFLOW)
    if workflow is None:
        reporter.warn(
            f"{CI_WORKFLOW} not found — skipping smoke test check."
        )
        return

    if "Smoke test" not in workflow:
        reporter.warn(f"No smoke test step found in {CI_WORKFLOW}.")
        return

    reporter.success(f"Smoke test step found in {CI_WORKFLOW}.")
    if re.search(r"for i in.*seq", workflow) or "retry" in workflow:
        reporter.success("Smoke test uses a retry loop.")
    else:
        reporter.warn("Smoke test may use a bare 'sleep' instead of a retry loop.")

    if "docker logs" in workflow:
        reporter.success("Smoke test prints docker logs on failure.")
    else:
        reporter.warn(
            "Smoke test does not print docker logs on failure — add diagnostics."
        )


def main(argv: Sequence[str]) -> int:
    del argv  # The previous script ignored arguments; keep the caller contract.

    reporter = Reporter()
    check_lockfile(reporter)
    check_dependency_policy(reporter)
    check_cargo_deny_action(reporter)
    check_cargo_deny(reporter)
    check_dockerfile(reporter)
    check_smoke_test(reporter)

    print("", flush=True)
    if reporter.errors > 0:
        reporter.error(
            f"CI config check finished with {reporter.errors} error(s) and "
            f"{reporter.warnings} warning(s)."
        )
        return 1
    if reporter.warnings > 0:
        reporter.warn(f"CI config check finished with {reporter.warnings} warning(s).")
        return 0
    reporter.success("All CI config checks passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
