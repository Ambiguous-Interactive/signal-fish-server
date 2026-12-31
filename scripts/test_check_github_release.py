"""Behavioral controls for the GitHub Release identity checker."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHECKER = REPO_ROOT / "scripts" / "check-github-release.sh"
BASH = shutil.which("bash") or "bash"
SOURCE_REVISION = "0123456789abcdef0123456789abcdef01234567"
IMAGE_DIGEST = "sha256:" + "a" * 64
TAG = "v1.2.3"

FAKE_GH = """#!/usr/bin/env bash
set -euo pipefail
if [[ "$*" == *"--include"* ]]; then
  if [ -n "${MOCK_INCLUDE_OUTPUT:-}" ]; then
    cat "$MOCK_INCLUDE_OUTPUT"
  else
    printf 'HTTP/2 %s\\n' "$MOCK_STATUS"
  fi
  exit 1
fi
if [ "$MOCK_STATUS" = 200 ]; then
  cat "$MOCK_RESPONSE"
  exit 0
fi
exit 1
"""


class GitHubReleaseCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.gh = self.bin / "gh"
        self.gh.write_text(FAKE_GH, encoding="utf-8")
        self.gh.chmod(0o755)
        self.notes = self.root / "release-notes.md"
        self.response = self.root / "response.json"
        self.output = self.root / "outputs"
        self.body = (
            "Release notes\n\n"
            f"Multi-architecture manifest digest: `{IMAGE_DIGEST}`\n\n"
            f"Source revision: `{SOURCE_REVISION}`\n"
        )
        self.notes.write_text(self.body, encoding="utf-8")
        self.write_response()

    def write_response(self, content: object | None = None) -> None:
        if content is None:
            content = {
                "tag_name": TAG,
                "name": TAG,
                "draft": False,
                "prerelease": False,
                "body": self.body,
            }
        if isinstance(content, str):
            text = content
        else:
            text = json.dumps(content, ensure_ascii=False)
        self.response.write_text(text, encoding="utf-8")

    def base_environment(self) -> dict[str, str]:
        environment = dict(os.environ)
        environment.pop("GITHUB_OUTPUT", None)
        environment["GH_CLI"] = str(self.gh)
        environment["MOCK_STATUS"] = "200"
        environment["MOCK_RESPONSE"] = str(self.response)
        environment["GITHUB_REPOSITORY"] = "Ambiguous-Interactive/signal-fish-server"
        environment["TAG"] = TAG
        environment["RELEASE_NAME"] = TAG
        environment["RELEASE_SOURCE_REVISION"] = SOURCE_REVISION
        environment["RELEASE_IMAGE_DIGEST"] = IMAGE_DIGEST
        environment["RELEASE_NOTES_FILE"] = str(self.notes)
        environment["RELEASE_OUTPUT_FILE"] = str(self.output)
        environment.pop("RELEASE_NOTES_SHA256", None)
        environment.pop("RELEASE_REQUIRE_EXISTING", None)
        return environment

    def run_checker(
        self, *, overrides: dict[str, str | None] | None = None
    ) -> subprocess.CompletedProcess[str]:
        environment = self.base_environment()
        for key, value in (overrides or {}).items():
            if value is None:
                environment.pop(key, None)
            else:
                environment[key] = value
        return subprocess.run(
            [BASH, str(CHECKER)],
            cwd=self.root,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def assert_failure(
        self,
        result: subprocess.CompletedProcess[str],
        *,
        exit_code: int,
        diagnostic: str,
    ) -> None:
        self.assertEqual(result.returncode, exit_code, result.stdout + result.stderr)
        self.assertIn(diagnostic, result.stderr)
        if self.output.exists():
            self.fail(f"failed check must not write output: {self.output.read_text()}")

    def test_matching_release_with_notes_file_records_exists_true(self) -> None:
        result = self.run_checker()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertEqual(
            result.stdout,
            f"Existing GitHub Release for {TAG} has verified public identity "
            "and provenance.\n",
        )
        self.assertEqual(self.output.read_text(encoding="utf-8"), "exists=true\n")

    def test_matching_release_with_notes_digest_records_exists_true(self) -> None:
        notes_sha256 = hashlib.sha256(self.notes.read_bytes()).hexdigest()

        result = self.run_checker(
            overrides={
                "RELEASE_NOTES_FILE": None,
                "RELEASE_NOTES_SHA256": notes_sha256,
            }
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.output.read_text(encoding="utf-8"), "exists=true\n")

    def test_unicode_notes_file_hash_matches_raw_bytes(self) -> None:
        self.body = (
            "Release notes — café\n\n"
            f"Multi-architecture manifest digest: `{IMAGE_DIGEST}`\n\n"
            f"Source revision: `{SOURCE_REVISION}`\n"
        )
        self.notes.write_text(self.body, encoding="utf-8")
        self.write_response()

        result = self.run_checker()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.output.read_text(encoding="utf-8"), "exists=true\n")

    def test_absent_release_records_exists_false(self) -> None:
        result = self.run_checker(overrides={"MOCK_STATUS": "404"})

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "")
        self.assertEqual(self.output.read_text(encoding="utf-8"), "exists=false\n")

    def test_missing_required_release_fails_closed(self) -> None:
        result = self.run_checker(
            overrides={
                "MOCK_STATUS": "404",
                "RELEASE_REQUIRE_EXISTING": "true",
            }
        )

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=f"ERROR: GitHub Release {TAG} does not exist before asset upload.",
        )

    def test_release_mismatch_matrix_fails_closed(self) -> None:
        cases: list[tuple[str, dict[str, object], str]] = [
            ("tag_name", {"tag_name": "v1.2.2"}, "tag_name"),
            ("name", {"name": "wrong release"}, "name"),
            ("draft", {"draft": True}, "draft"),
            ("prerelease", {"prerelease": True}, "prerelease"),
            (
                "source",
                {
                    "body": self.body.replace(
                        f"Source revision: `{SOURCE_REVISION}`\n", ""
                    )
                },
                "source revision note",
            ),
            (
                "digest",
                {
                    "body": self.body.replace(
                        f"Multi-architecture manifest digest: `{IMAGE_DIGEST}`\n\n",
                        "",
                    )
                },
                "image digest note",
            ),
            ("body", {"body": f"Stale notes\n\n{self.body}"}, "release notes body"),
            ("trailing-newline", {"body": f"{self.body}\n"}, "release notes body"),
            (
                "non-string-body",
                {"body": None},
                "source revision note, image digest note",
            ),
        ]

        for name, changes, diagnostic in cases:
            with self.subTest(case=name):
                if self.output.exists():
                    self.output.unlink()
                response: dict[str, object] = {
                    "tag_name": TAG,
                    "name": TAG,
                    "draft": False,
                    "prerelease": False,
                    "body": self.body,
                }
                response.update(changes)
                self.write_response(response)

                result = self.run_checker()

                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse(self.output.exists())

    def test_malformed_release_payloads_fail_closed(self) -> None:
        for name, payload in [
            ("invalid-json", "not-json"),
            ("array", "[]"),
            ("string", '"text"'),
            ("number", "42"),
            ("nan-constant", "NaN"),
        ]:
            with self.subTest(case=name):
                self.write_response(payload)
                result = self.run_checker()

                self.assert_failure(
                    result,
                    exit_code=1,
                    diagnostic=f"ERROR: GitHub Release {TAG} returned malformed metadata.",
                )

    def test_null_release_payload_reports_every_missing_field(self) -> None:
        self.write_response("null")

        result = self.run_checker()

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=(
                f"ERROR: Existing GitHub Release {TAG} disagrees on: tag_name, name, "
                "draft, prerelease, source revision note, image digest note."
            ),
        )

    def test_api_outage_reports_http_status(self) -> None:
        result = self.run_checker(overrides={"MOCK_STATUS": "503"})

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic="HTTP 503",
        )
        self.assertIn(
            f"ERROR: Could not verify whether GitHub Release {TAG} exists (HTTP 503).",
            result.stderr,
        )

    def test_include_output_uses_first_http_status_line(self) -> None:
        include_output = self.root / "include.txt"
        include_output.write_text(
            "proxy notice\nHTTP/1.1 500 Server Error\r\nHTTP/2 404\r\n",
            encoding="utf-8",
        )
        result = self.run_checker(
            overrides={"MOCK_STATUS": "404", "MOCK_INCLUDE_OUTPUT": str(include_output)}
        )

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic="HTTP 500",
        )

    def test_include_output_without_http_status_reports_unknown(self) -> None:
        include_output = self.root / "include.txt"
        include_output.write_text("no headers here\n", encoding="utf-8")
        result = self.run_checker(
            overrides={"MOCK_STATUS": "404", "MOCK_INCLUDE_OUTPUT": str(include_output)}
        )

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=(
                f"ERROR: Could not verify whether GitHub Release {TAG} exists "
                "(HTTP unknown)."
            ),
        )

    def test_unmatched_quote_in_gh_cli_fails_closed_with_diagnostic(self) -> None:
        result = self.run_checker(overrides={"GH_CLI": "'unterminated"})

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=(
                f"ERROR: Could not verify whether GitHub Release {TAG} exists "
                "(HTTP unknown)."
            ),
        )
        self.assertNotIn("Traceback", result.stderr)

    def test_whitespace_only_gh_cli_fails_closed_with_diagnostic(self) -> None:
        result = self.run_checker(overrides={"GH_CLI": "   "})

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=(
                f"ERROR: Could not verify whether GitHub Release {TAG} exists "
                "(HTTP unknown)."
            ),
        )
        self.assertNotIn("Traceback", result.stderr)

    def test_validation_rejects_invalid_inputs(self) -> None:
        required_message = (
            "ERROR: Release tag, name, source revision, image digest, repository, "
            "and output file are required."
        )
        cases: list[tuple[str, dict[str, str | None], str]] = [
            ("tag-prefix", {"TAG": "1.2.3"}, required_message),
            ("tag-short", {"TAG": "v1.2"}, required_message),
            ("tag-leading-zero", {"TAG": "v01.2.3"}, required_message),
            ("tag-suffix", {"TAG": "v1.2.3-rc1"}, required_message),
            ("tag-newline", {"TAG": f"{TAG}\n"}, required_message),
            ("missing-name", {"RELEASE_NAME": None}, required_message),
            (
                "uppercase-sha",
                {"RELEASE_SOURCE_REVISION": SOURCE_REVISION.upper()},
                required_message,
            ),
            (
                "short-sha",
                {"RELEASE_SOURCE_REVISION": SOURCE_REVISION[:-1]},
                required_message,
            ),
            ("bad-digest", {"RELEASE_IMAGE_DIGEST": "sha256:abc"}, required_message),
            ("bad-flag", {"RELEASE_REQUIRE_EXISTING": "TRUE"}, required_message),
            ("missing-output", {"RELEASE_OUTPUT_FILE": None}, required_message),
            ("missing-repo", {"GITHUB_REPOSITORY": None}, required_message),
            (
                "both-notes",
                {"RELEASE_NOTES_SHA256": "a" * 64},
                "ERROR: Exactly one expected Release notes file or SHA-256 digest is required.",
            ),
            (
                "no-notes",
                {"RELEASE_NOTES_FILE": None},
                "ERROR: Exactly one expected Release notes file or SHA-256 digest is required.",
            ),
            (
                "missing-notes-file",
                {"RELEASE_NOTES_FILE": str(self.root / "missing.md")},
                "ERROR: Expected Release notes file does not exist: ",
            ),
            (
                "bad-notes-sha",
                {"RELEASE_NOTES_FILE": None, "RELEASE_NOTES_SHA256": "xyz"},
                "ERROR: Expected Release notes SHA-256 digest is invalid.",
            ),
        ]

        for name, overrides, diagnostic in cases:
            with self.subTest(case=name):
                result = self.run_checker(overrides=overrides)

                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse(self.output.exists())

    def test_script_delegates_to_typed_module(self) -> None:
        wrapper = CHECKER.read_text(encoding="utf-8")
        module = REPO_ROOT / "scripts" / "check_github_release.py"

        self.assertIn("check_github_release.py", wrapper)
        self.assertTrue(module.is_file())
        self.assertNotIn("jq ", wrapper)


if __name__ == "__main__":
    unittest.main()
