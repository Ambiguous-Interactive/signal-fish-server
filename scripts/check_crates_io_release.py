#!/usr/bin/env python3
"""Classify an absent crates.io version or verify an existing crate.

The shell entrypoint ``scripts/check-crates-io-release.sh`` keeps the public
interface. This module owns input validation, the crates.io API probe, download
checksum verification, Cargo VCS metadata validation, and output-file updates.
Python 3.11 or newer is required.

Exit codes:
    0 = the version is absent or the existing crate matches the source
    1 = the probe failed, the response was malformed, or metadata disagreed
    2 = invalid input or Python 3.11 or newer is unavailable
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

VERSION_PATTERN = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
SOURCE_REVISION_PATTERN = re.compile(r"[0-9a-f]{40}")
CHECKSUM_PATTERN = re.compile(r"[0-9a-f]{64}")
DEFAULT_API_BASE = "https://crates.io/api/v1"
DEFAULT_REPOSITORY = "Ambiguous-Interactive/signal-fish-server"
READ_CHUNK_BYTES = 1024 * 1024


class CratesIoCheckError(Exception):
    """A closed failure with its diagnostic and process exit code."""

    def __init__(self, message: str, exit_code: int) -> None:
        super().__init__(message)
        self.message = message
        self.exit_code = exit_code


@dataclass(frozen=True)
class Environment:
    """Validated-request inputs loaded from the release workflow environment."""

    version: str
    source_revision: str
    output_file: str
    api_base: str
    runner_temp: str
    repository: str


def load_environment() -> Environment:
    """Read the crates.io probe inputs from the process environment."""
    return Environment(
        version=os.environ.get("RELEASE_VERSION", ""),
        source_revision=os.environ.get("RELEASE_SOURCE_REVISION", ""),
        output_file=os.environ.get("RELEASE_OUTPUT_FILE")
        or os.environ.get("GITHUB_OUTPUT", ""),
        api_base=os.environ.get("CRATES_IO_API_BASE") or DEFAULT_API_BASE,
        runner_temp=os.environ.get("RUNNER_TEMP", ""),
        repository=os.environ.get("GITHUB_REPOSITORY") or DEFAULT_REPOSITORY,
    )


def validate_environment(environment: Environment) -> None:
    """Refuse incomplete or malformed release identity inputs."""
    if VERSION_PATTERN.fullmatch(environment.version) is None:
        raise CratesIoCheckError(
            "ERROR: RELEASE_VERSION must be strict X.Y.Z semver: "
            f"{environment.version}",
            2,
        )
    if (
        SOURCE_REVISION_PATTERN.fullmatch(environment.source_revision) is None
        or not environment.output_file
    ):
        raise CratesIoCheckError(
            "ERROR: RELEASE_SOURCE_REVISION and release output file are required.",
            2,
        )


def reject_json_constant(value: str) -> object:
    """Reject non-standard JSON constants that the shell jq parser refused."""
    raise ValueError(f"invalid JSON constant: {value}")


def parse_json_object(raw: str) -> dict[str, object] | None:
    """Parse one JSON object, rejecting malformed or non-object values."""
    try:
        parsed: object = json.loads(raw, parse_constant=reject_json_constant)
    except (ValueError, RecursionError):
        return None
    if not isinstance(parsed, dict):
        return None
    result: dict[str, object] = {}
    for key, value in parsed.items():
        if not isinstance(key, str):
            return None
        result[key] = value
    return result


def scalar_text(value: object) -> str:
    """Render a JSON scalar like ``jq -r`` for diagnostic parity."""
    if isinstance(value, str):
        return value
    if value is None or value is False:
        return ""
    if value is True:
        return "true"
    if isinstance(value, (int, float)):
        return json.dumps(value)
    return ""


def response_checksum(response: dict[str, object] | None, version: str) -> str:
    """Return the checksum from the version response, or fail closed."""
    checksum = ""
    if response is not None:
        version_object = response.get("version")
        if isinstance(version_object, dict):
            checksum = scalar_text(version_object.get("checksum"))
    if CHECKSUM_PATTERN.fullmatch(checksum) is None:
        raise CratesIoCheckError(
            "ERROR: crates.io returned no valid checksum for signal-fish-server "
            f"{version}.",
            1,
        )
    return checksum


def user_agent(environment: Environment) -> str:
    """Return the crates.io request user agent."""
    return (
        "signal-fish-server-release-workflow "
        f"(https://github.com/{environment.repository})"
    )


def run_curl(
    arguments: list[str], *, capture_stdout: bool
) -> subprocess.CompletedProcess[str] | int:
    """Run one curl command, returning its completed process or exit status."""
    try:
        return subprocess.run(
            ["curl", *arguments],
            check=False,
            stdout=subprocess.PIPE if capture_stdout else None,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError as error:
        print(f"ERROR: Could not run curl: {error}", file=sys.stderr)
        return 1


def normalized_exit_code(returncode: int) -> int:
    """Preserve a curl exit status as a process exit code."""
    return returncode if 0 < returncode < 256 else 1


def sha256_file(path: Path) -> str:
    """Return the SHA-256 hex digest of a file's raw bytes."""
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            while chunk := handle.read(READ_CHUNK_BYTES):
                digest.update(chunk)
    except OSError as error:
        raise CratesIoCheckError(
            f"ERROR: Could not read downloaded crate {path}: {error}", 1
        ) from error
    return digest.hexdigest()


def read_vcs_info(crate_file: Path) -> dict[str, object] | None:
    """Extract and parse the Cargo VCS metadata from a downloaded crate."""
    try:
        process = subprocess.run(
            [
                "tar",
                "-xOf",
                str(crate_file),
                "--wildcards",
                "*/.cargo_vcs_info.json",
            ],
            check=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        return None
    if process.returncode != 0:
        return None
    try:
        raw = process.stdout.decode("utf-8")
    except UnicodeDecodeError:
        return None
    return parse_json_object(raw)


def published_revision(vcs_info: dict[str, object] | None) -> str:
    """Return the embedded Cargo source revision, or empty when missing."""
    if vcs_info is None:
        return ""
    git = vcs_info.get("git")
    if not isinstance(git, dict):
        return ""
    return scalar_text(git.get("sha1"))


def published_dirty_state(vcs_info: dict[str, object] | None) -> str:
    """Classify Cargo VCS cleanliness metadata with jq-compatible labels."""
    if vcs_info is None:
        return "unreadable"
    git = vcs_info.get("git")
    if not isinstance(git, dict):
        return "missing-git"
    if "dirty" not in git:
        return "clean-omitted"
    dirty = git.get("dirty")
    if not isinstance(dirty, bool):
        return "invalid-type"
    return "true" if dirty else "false"


def write_output(path: str, value: str) -> None:
    """Append one output key-value line to the GitHub output file."""
    try:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(f"{value}\n")
    except OSError as error:
        raise CratesIoCheckError(
            f"ERROR: Could not write crates.io probe output to {path}: {error}", 1
        ) from error


def verify_existing_version(
    environment: Environment, scratch_dir: Path, checksum: str
) -> int:
    """Download the existing crate and verify its checksum and provenance."""
    crate_file = scratch_dir / f"signal-fish-server-{environment.version}.crate"
    download = run_curl(
        [
            "--user-agent",
            user_agent(environment),
            "--retry",
            "3",
            "--retry-all-errors",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--output",
            str(crate_file),
            f"{environment.api_base}/crates/signal-fish-server/"
            f"{environment.version}/download",
        ],
        capture_stdout=False,
    )
    if isinstance(download, int):
        return download
    if download.returncode != 0:
        return normalized_exit_code(download.returncode)

    actual_checksum = sha256_file(crate_file)
    if actual_checksum != checksum:
        print(
            f"ERROR: Downloaded crate checksum {actual_checksum} does not match "
            f"crates.io {checksum}.",
            file=sys.stderr,
        )
        return 1

    vcs_info = read_vcs_info(crate_file)
    revision = published_revision(vcs_info)
    if revision != environment.source_revision:
        print(
            f"ERROR: signal-fish-server {environment.version} already exists on "
            f"crates.io from revision '{revision}', expected "
            f"'{environment.source_revision}'.",
            file=sys.stderr,
        )
        return 1

    dirty_state = published_dirty_state(vcs_info)
    if dirty_state not in {"clean-omitted", "false"}:
        print(
            f"ERROR: signal-fish-server {environment.version} has invalid cargo "
            f"VCS cleanliness metadata '{dirty_state or 'unreadable'}'; expected "
            "clean Cargo metadata (dirty absent or false).",
            file=sys.stderr,
        )
        return 1

    print(
        f"Crate {environment.version} already exists from "
        f"{environment.source_revision}; retry is safe."
    )
    write_output(environment.output_file, "exists=true")
    return 0


def probe_version(environment: Environment, scratch_dir: Path) -> int:
    """Probe crates.io and record whether the version already exists."""
    response_file = scratch_dir / "crate-version.json"
    lookup = run_curl(
        [
            "--user-agent",
            user_agent(environment),
            "--retry",
            "3",
            "--retry-all-errors",
            "--silent",
            "--show-error",
            "--output",
            str(response_file),
            "--write-out",
            "%{http_code}",
            f"{environment.api_base}/crates/signal-fish-server/{environment.version}",
        ],
        capture_stdout=True,
    )
    if isinstance(lookup, int):
        return lookup
    if lookup.returncode != 0:
        return normalized_exit_code(lookup.returncode)
    status = lookup.stdout.strip()
    if status == "404":
        write_output(environment.output_file, "exists=false")
        return 0
    if status != "200":
        print(
            f"ERROR: crates.io version lookup failed closed with HTTP {status}.",
            file=sys.stderr,
        )
        return 1
    try:
        raw_response = response_file.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        raw_response = ""
    checksum = response_checksum(parse_json_object(raw_response), environment.version)
    return verify_existing_version(environment, scratch_dir, checksum)


def main() -> int:
    """Run the crates.io release check and return its process exit code."""
    environment = load_environment()
    try:
        validate_environment(environment)
        if not environment.runner_temp:
            raise CratesIoCheckError("ERROR: RUNNER_TEMP is required.", 1)
        try:
            scratch_dir = Path(
                tempfile.mkdtemp(prefix="crates-io-retry.", dir=environment.runner_temp)
            )
        except OSError as error:
            raise CratesIoCheckError(
                "ERROR: Could not create crates.io probe scratch directory in "
                f"{environment.runner_temp}: {error}",
                1,
            ) from error
        try:
            return probe_version(environment, scratch_dir)
        finally:
            shutil.rmtree(scratch_dir, ignore_errors=True)
    except CratesIoCheckError as error:
        print(error.message, file=sys.stderr)
        return error.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
