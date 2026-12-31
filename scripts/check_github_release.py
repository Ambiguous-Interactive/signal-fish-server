#!/usr/bin/env python3
"""Classify an absent GitHub Release or fail closed on a metadata mismatch.

The shell entrypoint ``scripts/check-github-release.sh`` keeps the public
interface. This module owns input validation, the GitHub API probe, metadata
and provenance checks, release notes hashing, and output-file updates. Python
3.11 or newer is required.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass

TAG_PATTERN = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
SOURCE_REVISION_PATTERN = re.compile(r"[0-9a-f]{40}")
IMAGE_DIGEST_PATTERN = re.compile(r"sha256:[0-9a-f]{64}")
NOTES_SHA256_PATTERN = re.compile(r"[0-9a-f]{64}")
REQUIRE_EXISTING_PATTERN = re.compile(r"(true|false)")
HTTP_STATUS_PATTERN = re.compile(r"^HTTP/[^ ]* ([0-9][0-9][0-9])")
READ_CHUNK_BYTES = 1024 * 1024


class ReleaseCheckError(Exception):
    """A closed failure with its diagnostic and process exit code."""

    def __init__(self, message: str, exit_code: int) -> None:
        super().__init__(message)
        self.message = message
        self.exit_code = exit_code


@dataclass(frozen=True)
class Environment:
    """Validated-request inputs loaded from the release workflow environment."""

    tag: str
    release_name: str
    source_revision: str
    image_digest: str
    notes_file: str
    notes_sha256: str
    require_existing: str
    output_file: str
    repository: str
    gh_cli: str


def load_environment() -> Environment:
    """Read the release check inputs from the process environment."""
    return Environment(
        tag=os.environ.get("TAG", ""),
        release_name=os.environ.get("RELEASE_NAME", ""),
        source_revision=os.environ.get("RELEASE_SOURCE_REVISION", ""),
        image_digest=os.environ.get("RELEASE_IMAGE_DIGEST", ""),
        notes_file=os.environ.get("RELEASE_NOTES_FILE", ""),
        notes_sha256=os.environ.get("RELEASE_NOTES_SHA256", ""),
        require_existing=os.environ.get("RELEASE_REQUIRE_EXISTING") or "false",
        output_file=os.environ.get("RELEASE_OUTPUT_FILE")
        or os.environ.get("GITHUB_OUTPUT", ""),
        repository=os.environ.get("GITHUB_REPOSITORY", ""),
        gh_cli=os.environ.get("GH_CLI") or "gh",
    )


def validate_environment(environment: Environment) -> None:
    """Refuse incomplete or malformed release identity inputs."""
    if (
        TAG_PATTERN.fullmatch(environment.tag) is None
        or not environment.release_name
        or SOURCE_REVISION_PATTERN.fullmatch(environment.source_revision) is None
        or IMAGE_DIGEST_PATTERN.fullmatch(environment.image_digest) is None
        or REQUIRE_EXISTING_PATTERN.fullmatch(environment.require_existing) is None
        or not environment.output_file
        or not environment.repository
    ):
        raise ReleaseCheckError(
            "ERROR: Release tag, name, source revision, image digest, repository, "
            "and output file are required.",
            2,
        )


def hash_notes_file(path: str) -> str:
    """Return the SHA-256 hex digest of a release notes file's raw bytes."""
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            while chunk := handle.read(READ_CHUNK_BYTES):
                digest.update(chunk)
    except OSError as error:
        raise ReleaseCheckError(
            f"ERROR: Could not read Release notes file {path}: {error}", 1
        ) from error
    return digest.hexdigest()


def resolve_expected_notes_sha256(environment: Environment) -> str:
    """Return the one expected release notes digest, or fail closed."""
    has_file = bool(environment.notes_file)
    has_digest = bool(environment.notes_sha256)
    if has_file == has_digest:
        raise ReleaseCheckError(
            "ERROR: Exactly one expected Release notes file or SHA-256 digest "
            "is required.",
            2,
        )
    if has_file:
        if not os.path.isfile(environment.notes_file):
            raise ReleaseCheckError(
                "ERROR: Expected Release notes file does not exist: "
                f"{environment.notes_file}",
                2,
            )
        return hash_notes_file(environment.notes_file)
    if NOTES_SHA256_PATTERN.fullmatch(environment.notes_sha256) is None:
        raise ReleaseCheckError(
            "ERROR: Expected Release notes SHA-256 digest is invalid.", 2
        )
    return environment.notes_sha256


def reject_json_constant(value: str) -> object:
    """Reject non-standard JSON constants that the shell jq parser refused."""
    raise ValueError(f"invalid JSON constant: {value}")


def parse_release(raw: str) -> dict[str, object] | None:
    """Parse one GitHub Release response, accepting a top-level JSON null."""
    try:
        parsed: object = json.loads(raw, parse_constant=reject_json_constant)
    except (ValueError, RecursionError):
        return None
    if parsed is None:
        return {}
    if not isinstance(parsed, dict):
        return None
    result: dict[str, object] = {}
    for key, value in parsed.items():
        if not isinstance(key, str):
            return None
        result[key] = value
    return result


def release_mismatches(
    release: dict[str, object], environment: Environment
) -> list[str]:
    """Return public identity and provenance fields that disagree."""
    mismatches: list[str] = []
    if release.get("tag_name") != environment.tag:
        mismatches.append("tag_name")
    if release.get("name") != environment.release_name:
        mismatches.append("name")
    if release.get("draft") is not False:
        mismatches.append("draft")
    if release.get("prerelease") is not False:
        mismatches.append("prerelease")

    body = release.get("body")
    if not isinstance(body, str):
        mismatches.append("source revision note")
        mismatches.append("image digest note")
        return mismatches

    source_line = f"Source revision: `{environment.source_revision}`"
    digest_line = f"Multi-architecture manifest digest: `{environment.image_digest}`"
    if source_line not in body:
        mismatches.append("source revision note")
    if digest_line not in body:
        mismatches.append("image digest note")
    return mismatches


def run_gh_api(
    gh_cli: str, arguments: list[str], *, include: bool
) -> subprocess.CompletedProcess[str] | None:
    """Run one gh api command, merging stderr when headers are requested."""
    command = gh_cli.split()
    if not command:
        return None
    try:
        if include:
            return subprocess.run(
                [*command, "api", *arguments],
                check=False,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
        return subprocess.run(
            [*command, "api", *arguments],
            check=False,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError:
        return None


def extract_http_status(output: str) -> str:
    """Return the first HTTP status code in gh --include output, or empty."""
    for line in output.splitlines():
        match = HTTP_STATUS_PATTERN.match(line)
        if match is not None:
            return match.group(1)
    return ""


def write_output(path: str, value: str) -> None:
    """Append one output key-value line to the GitHub output file."""
    try:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(f"{value}\n")
    except OSError as error:
        raise ReleaseCheckError(
            f"ERROR: Could not write GitHub output to {path}: {error}", 1
        ) from error


def probe_release(environment: Environment, expected_notes_sha256: str) -> int:
    """Probe the GitHub Release and fail closed on missing or stale identity."""
    api_path = f"repos/{environment.repository}/releases/tags/{environment.tag}"
    response = run_gh_api(environment.gh_cli, [api_path], include=False)
    if response is None or response.returncode != 0:
        status_response = run_gh_api(
            environment.gh_cli, ["--include", api_path], include=True
        )
        status = (
            extract_http_status(status_response.stdout)
            if status_response is not None
            else ""
        )
        if status != "404":
            print(
                "ERROR: Could not verify whether GitHub Release "
                f"{environment.tag} exists (HTTP {status or 'unknown'}).",
                file=sys.stderr,
            )
            return 1
        if environment.require_existing == "true":
            print(
                f"ERROR: GitHub Release {environment.tag} does not exist "
                "before asset upload.",
                file=sys.stderr,
            )
            return 1
        write_output(environment.output_file, "exists=false")
        return 0

    release = parse_release(response.stdout)
    if release is None:
        print(
            f"ERROR: GitHub Release {environment.tag} returned malformed metadata.",
            file=sys.stderr,
        )
        return 1

    mismatches = release_mismatches(release, environment)
    if mismatches:
        print(
            f"ERROR: Existing GitHub Release {environment.tag} disagrees on: "
            f"{', '.join(mismatches)}.",
            file=sys.stderr,
        )
        return 1

    body = release.get("body")
    if not isinstance(body, str):
        print(
            f"ERROR: GitHub Release {environment.tag} returned malformed metadata.",
            file=sys.stderr,
        )
        return 1
    try:
        actual_notes_sha256 = hashlib.sha256(body.encode("utf-8")).hexdigest()
    except UnicodeEncodeError:
        print(
            f"ERROR: GitHub Release {environment.tag} returned malformed metadata.",
            file=sys.stderr,
        )
        return 1
    if actual_notes_sha256 != expected_notes_sha256:
        print(
            f"ERROR: Existing GitHub Release {environment.tag} disagrees on: "
            "release notes body.",
            file=sys.stderr,
        )
        return 1

    print(
        f"Existing GitHub Release for {environment.tag} has verified public "
        "identity and provenance."
    )
    write_output(environment.output_file, "exists=true")
    return 0


def main() -> int:
    """Run the GitHub Release check and return its process exit code."""
    environment = load_environment()
    try:
        validate_environment(environment)
        expected_notes_sha256 = resolve_expected_notes_sha256(environment)
        return probe_release(environment, expected_notes_sha256)
    except ReleaseCheckError as error:
        print(error.message, file=sys.stderr)
        return error.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
