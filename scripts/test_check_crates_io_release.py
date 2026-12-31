"""Behavioral controls for the crates.io release version checker."""

from __future__ import annotations

import hashlib
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from collections.abc import Mapping
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHECKER = REPO_ROOT / "scripts" / "check-crates-io-release.sh"
MODULE = REPO_ROOT / "scripts" / "check_crates_io_release.py"
BASH = shutil.which("bash") or "bash"
VERSION = "1.2.3"
SOURCE_REVISION = "0123456789abcdef0123456789abcdef01234567"
DEFAULT_VCS = object()

FAKE_CURL = """#!/usr/bin/env bash
set -euo pipefail
if [ -n "${MOCK_CURL_LOG:-}" ]; then
  printf '%s\\n' "$@" >> "$MOCK_CURL_LOG"
fi
output=""
url=""
while (($#)); do
  case "$1" in
    --output)
      output=$2
      shift 2
      ;;
    http*)
      url=$1
      shift
      ;;
    *)
      shift
      ;;
  esac
done
if [[ "$url" == */download ]]; then
  if [ -n "${MOCK_DOWNLOAD_STDERR:-}" ]; then
    printf '%s\\n' "$MOCK_DOWNLOAD_STDERR" >&2
  fi
  if [ -n "${MOCK_DOWNLOAD_SOURCE:-}" ]; then
    cp "$MOCK_DOWNLOAD_SOURCE" "$output"
  fi
  exit "${MOCK_DOWNLOAD_STATUS:-0}"
fi
if [ -n "${MOCK_LOOKUP_STDERR:-}" ]; then
  printf '%s\\n' "$MOCK_LOOKUP_STDERR" >&2
fi
if [ -n "${MOCK_RESPONSE_SOURCE:-}" ] && [ -f "$MOCK_RESPONSE_SOURCE" ]; then
  cp "$MOCK_RESPONSE_SOURCE" "$output"
fi
printf '%s' "${MOCK_STATUS:-404}"
exit "${MOCK_LOOKUP_STATUS:-0}"
"""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


class CratesIoReleaseCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.checkout = self.root / "checkout"
        self.checkout.mkdir()
        self.runner_temp = self.root / "runner-temp"
        self.runner_temp.mkdir()
        self.output = self.root / "output"
        self.github_output = self.root / "github-output"
        self.response = self.root / "response.json"
        self.log = self.root / "curl.log"
        curl = self.bin / "curl"
        curl.write_text(FAKE_CURL, encoding="utf-8")
        curl.chmod(0o755)

    def tearDown(self) -> None:
        self.assertEqual(
            list(self.runner_temp.iterdir()), [], "probe left scratch files behind"
        )
        self.assertEqual(
            list(self.checkout.iterdir()), [], "probe dirtied the checkout"
        )

    def base_environment(self) -> dict[str, str]:
        environment = dict(os.environ)
        for key in [
            "GITHUB_OUTPUT",
            "GITHUB_REPOSITORY",
            "CRATES_IO_API_BASE",
            "RELEASE_OUTPUT_FILE",
            "RELEASE_SOURCE_REVISION",
            "RELEASE_VERSION",
            "RUNNER_TEMP",
            "MOCK_CURL_LOG",
            "MOCK_DOWNLOAD_SOURCE",
            "MOCK_DOWNLOAD_STATUS",
            "MOCK_DOWNLOAD_STDERR",
            "MOCK_LOOKUP_STATUS",
            "MOCK_LOOKUP_STDERR",
            "MOCK_RESPONSE_SOURCE",
            "MOCK_STATUS",
        ]:
            environment.pop(key, None)
        environment["PATH"] = str(self.bin) + os.pathsep + environment.get("PATH", "")
        environment["RELEASE_VERSION"] = VERSION
        environment["RELEASE_SOURCE_REVISION"] = SOURCE_REVISION
        environment["RELEASE_OUTPUT_FILE"] = str(self.output)
        environment["RUNNER_TEMP"] = str(self.runner_temp)
        environment["MOCK_CURL_LOG"] = str(self.log)
        environment["MOCK_RESPONSE_SOURCE"] = str(self.response)
        environment["MOCK_STATUS"] = "404"
        environment["MOCK_DOWNLOAD_STATUS"] = "0"
        environment["MOCK_LOOKUP_STATUS"] = "0"
        return environment

    def run_checker(
        self, *, overrides: Mapping[str, str | None] | None = None
    ) -> subprocess.CompletedProcess[str]:
        environment = self.base_environment()
        for key, value in (overrides or {}).items():
            if value is None:
                environment.pop(key, None)
            else:
                environment[key] = value
        return subprocess.run(
            [BASH, str(CHECKER)],
            cwd=self.checkout,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def write_response(self, checksum: str) -> None:
        self.response.write_text(
            json.dumps({"version": {"checksum": checksum}}), encoding="utf-8"
        )

    def write_crate(
        self,
        vcs: object = DEFAULT_VCS,
        *,
        raw_vcs: str | None = None,
        include_vcs: bool = True,
    ) -> Path:
        if vcs is DEFAULT_VCS:
            payload: object = {
                "git": {"sha1": SOURCE_REVISION, "dirty": False},
            }
        else:
            payload = vcs
        content = raw_vcs if raw_vcs is not None else json.dumps(payload)
        crate = self.root / "source.crate"
        with tarfile.open(crate, "w:gz") as archive:
            name = (
                f"signal-fish-server-{VERSION}/.cargo_vcs_info.json"
                if include_vcs
                else f"signal-fish-server-{VERSION}/Cargo.toml"
            )
            data = content.encode("utf-8")
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o644
            archive.addfile(info, io.BytesIO(data))
        return crate

    def existing_crate_environment(
        self, vcs: object = DEFAULT_VCS, *, raw_vcs: str | None = None
    ) -> tuple[Path, dict[str, str]]:
        crate = self.write_crate(vcs, raw_vcs=raw_vcs)
        self.write_response(sha256_file(crate))
        return crate, {
            "MOCK_STATUS": "200",
            "MOCK_DOWNLOAD_SOURCE": str(crate),
        }

    def assert_failure(
        self,
        result: subprocess.CompletedProcess[str],
        *,
        exit_code: int,
        diagnostic: str,
    ) -> None:
        self.assertEqual(result.returncode, exit_code, result.stdout + result.stderr)
        self.assertIn(diagnostic, result.stderr)
        self.assertFalse(self.output.exists())

    def test_absent_version_reports_false(self) -> None:
        result = self.run_checker()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "")
        self.assertEqual(
            self.output.read_text(encoding="utf-8"),
            "exists=false\n",
        )

    def test_matching_existing_version_accepts_clean_metadata(self) -> None:
        cases: list[tuple[str, object]] = [
            (
                "dirty-false",
                {"git": {"sha1": SOURCE_REVISION, "dirty": False}},
            ),
            ("dirty-omitted", {"git": {"sha1": SOURCE_REVISION}}),
        ]
        for name, vcs in cases:
            with self.subTest(case=name):
                if self.output.exists():
                    self.output.unlink()
                _crate, overrides = self.existing_crate_environment(vcs)
                result = self.run_checker(overrides=overrides)

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(
                    result.stdout,
                    f"Crate {VERSION} already exists from {SOURCE_REVISION}; "
                    "retry is safe.\n",
                )
                self.assertEqual(result.stderr, "")
                self.assertEqual(
                    self.output.read_text(encoding="utf-8"),
                    "exists=true\n",
                )

    def test_checksum_mismatch_fails_closed(self) -> None:
        crate = self.write_crate()
        self.write_response("0" * 64)
        result = self.run_checker(
            overrides={
                "MOCK_STATUS": "200",
                "MOCK_DOWNLOAD_SOURCE": str(crate),
            }
        )

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic="Downloaded crate checksum",
        )
        self.assertIn("does not match crates.io", result.stderr)

    def test_invalid_lookup_response_fails_closed(self) -> None:
        cases = {
            "empty": "",
            "malformed": "not json",
            "array": "[]",
            "null": "null",
            "version-null": '{"version":null}',
            "version-empty": '{"version":{}}',
            "checksum-null": '{"version":{"checksum":null}}',
            "checksum-false": '{"version":{"checksum":false}}',
            "checksum-short": '{"version":{"checksum":"abc"}}',
            "checksum-uppercase": '{"version":{"checksum":"' + "A" * 64 + '"}}',
            "checksum-number": '{"version":{"checksum":123}}',
            "checksum-extra": '{"version":{"checksum":"' + "a" * 64 + 'x"}}',
            "nested-garbage": '{"version":{"checksum":NaN}}',
            "trailing-data": '{"version":{"checksum":"' + "a" * 64 + '"}} trailing',
        }
        for name, raw in cases.items():
            with self.subTest(case=name):
                self.response.write_text(raw, encoding="utf-8")
                result = self.run_checker(overrides={"MOCK_STATUS": "200"})

                self.assert_failure(
                    result,
                    exit_code=1,
                    diagnostic=(
                        "ERROR: crates.io returned no valid checksum for "
                        f"signal-fish-server {VERSION}."
                    ),
                )
                self.assertNotIn("Traceback", result.stderr)

    def test_source_revision_mismatch_fails_closed(self) -> None:
        other_revision = "89abcdef0123456789abcdef0123456789abcdef"
        _crate, overrides = self.existing_crate_environment(
            {"git": {"sha1": other_revision, "dirty": False}}
        )
        result = self.run_checker(overrides=overrides)

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=(
                f"ERROR: signal-fish-server {VERSION} already exists on crates.io "
                f"from revision '{other_revision}', expected '{SOURCE_REVISION}'."
            ),
        )

    def test_missing_or_malformed_vcs_metadata_fails_closed(self) -> None:
        cases: list[tuple[str, object, str | None, bool]] = [
            ("missing-file", DEFAULT_VCS, None, False),
            ("malformed", DEFAULT_VCS, "not json", True),
            ("missing-git", {}, None, True),
        ]
        for name, vcs, raw_vcs, include_vcs in cases:
            with self.subTest(case=name):
                if self.output.exists():
                    self.output.unlink()
                crate = self.write_crate(
                    vcs,
                    raw_vcs=raw_vcs,
                    include_vcs=include_vcs,
                )
                self.write_response(sha256_file(crate))
                result = self.run_checker(
                    overrides={
                        "MOCK_STATUS": "200",
                        "MOCK_DOWNLOAD_SOURCE": str(crate),
                    }
                )

                self.assert_failure(
                    result,
                    exit_code=1,
                    diagnostic=(
                        f"ERROR: signal-fish-server {VERSION} already exists on "
                        "crates.io from revision '', expected "
                        f"'{SOURCE_REVISION}'."
                    ),
                )

    def test_dirty_metadata_states_fail_closed(self) -> None:
        cases: list[tuple[str, object, str]] = [
            ("dirty-true", True, "true"),
            ("dirty-string", "false", "invalid-type"),
            ("dirty-null", None, "invalid-type"),
            ("dirty-number", 0, "invalid-type"),
            ("dirty-list", [], "invalid-type"),
        ]
        for name, dirty, label in cases:
            with self.subTest(case=name):
                if self.output.exists():
                    self.output.unlink()
                _crate, overrides = self.existing_crate_environment(
                    {"git": {"sha1": SOURCE_REVISION, "dirty": dirty}}
                )
                result = self.run_checker(overrides=overrides)

                self.assert_failure(
                    result,
                    exit_code=1,
                    diagnostic=(
                        f"ERROR: signal-fish-server {VERSION} has invalid cargo VCS "
                        f"cleanliness metadata '{label}'; expected clean Cargo "
                        "metadata (dirty absent or false)."
                    ),
                )

    def test_lookup_http_failure_fails_closed(self) -> None:
        result = self.run_checker(overrides={"MOCK_STATUS": "503"})

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic=("ERROR: crates.io version lookup failed closed with HTTP 503."),
        )

    def test_lookup_curl_failure_propagates_exit_status(self) -> None:
        result = self.run_checker(
            overrides={
                "MOCK_LOOKUP_STATUS": "7",
                "MOCK_LOOKUP_STDERR": "mock lookup failure",
            }
        )

        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
        self.assertIn("mock lookup failure", result.stderr)
        self.assertFalse(self.output.exists())

    def test_download_curl_failure_propagates_exit_status(self) -> None:
        _crate, overrides = self.existing_crate_environment()
        overrides.update(
            {
                "MOCK_DOWNLOAD_STATUS": "22",
                "MOCK_DOWNLOAD_STDERR": "mock download failure",
            }
        )
        result = self.run_checker(overrides=overrides)

        self.assertEqual(result.returncode, 22, result.stdout + result.stderr)
        self.assertIn("mock download failure", result.stderr)
        self.assertFalse(self.output.exists())

    def test_missing_downloaded_crate_fails_closed(self) -> None:
        crate = self.write_crate()
        self.write_response(sha256_file(crate))
        result = self.run_checker(overrides={"MOCK_STATUS": "200"})

        self.assert_failure(
            result,
            exit_code=1,
            diagnostic="Could not read downloaded crate",
        )

    def test_request_arguments_and_scratch_paths_stay_under_runner_temp(
        self,
    ) -> None:
        result = self.run_checker(
            overrides={
                "CRATES_IO_API_BASE": "https://registry.example/api/v1",
                "GITHUB_REPOSITORY": "Example/Repo",
            }
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        arguments = self.log.read_text(encoding="utf-8").splitlines()
        self.assertIn(
            "signal-fish-server-release-workflow (https://github.com/Example/Repo)",
            arguments,
        )
        self.assertIn(
            f"https://registry.example/api/v1/crates/signal-fish-server/{VERSION}",
            arguments,
        )
        self.assertIn("--retry", arguments)
        self.assertIn("--retry-all-errors", arguments)
        output_paths = [
            arguments[index + 1]
            for index, argument in enumerate(arguments)
            if argument == "--output" and index + 1 < len(arguments)
        ]
        self.assertEqual(len(output_paths), 1)
        self.assertTrue(
            output_paths[0].startswith(str(self.runner_temp) + "/crates-io-retry."),
            output_paths[0],
        )
        self.assertTrue(output_paths[0].endswith("/crate-version.json"))

        self.log.unlink()
        if self.output.exists():
            self.output.unlink()
        _crate, overrides = self.existing_crate_environment()
        overrides["CRATES_IO_API_BASE"] = "https://registry.example/api/v1"
        result = self.run_checker(overrides=overrides)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        arguments = self.log.read_text(encoding="utf-8").splitlines()
        download_outputs = [
            arguments[index + 1]
            for index, argument in enumerate(arguments)
            if argument == "--output" and index + 1 < len(arguments)
        ]
        self.assertTrue(
            any(
                path.startswith(str(self.runner_temp) + "/crates-io-retry.")
                and path.endswith(f"/signal-fish-server-{VERSION}.crate")
                for path in download_outputs
            ),
            download_outputs,
        )
        self.assertIn(
            f"https://registry.example/api/v1/crates/signal-fish-server/{VERSION}/download",
            arguments,
        )

    def test_validation_rejects_invalid_inputs(self) -> None:
        invalid_version = "ERROR: RELEASE_VERSION must be strict X.Y.Z semver: "
        required = (
            "ERROR: RELEASE_SOURCE_REVISION and release output file are required."
        )
        cases: list[tuple[str, dict[str, str | None], int, str]] = [
            ("missing-version", {"RELEASE_VERSION": None}, 2, invalid_version),
            ("short-version", {"RELEASE_VERSION": "1.2"}, 2, invalid_version),
            ("leading-zero", {"RELEASE_VERSION": "01.2.3"}, 2, invalid_version),
            ("prerelease", {"RELEASE_VERSION": "1.2.3-rc1"}, 2, invalid_version),
            ("newline", {"RELEASE_VERSION": "1.2.3\n"}, 2, invalid_version),
            ("missing-revision", {"RELEASE_SOURCE_REVISION": None}, 2, required),
            (
                "uppercase-revision",
                {"RELEASE_SOURCE_REVISION": SOURCE_REVISION.upper()},
                2,
                required,
            ),
            (
                "short-revision",
                {"RELEASE_SOURCE_REVISION": SOURCE_REVISION[:-1]},
                2,
                required,
            ),
            (
                "missing-output",
                {"RELEASE_OUTPUT_FILE": None, "GITHUB_OUTPUT": None},
                2,
                required,
            ),
            (
                "missing-runner-temp",
                {"RUNNER_TEMP": None},
                1,
                "ERROR: RUNNER_TEMP is required.",
            ),
            (
                "missing-runner-temp-dir",
                {"RUNNER_TEMP": str(self.root / "missing-dir")},
                1,
                "ERROR: Could not create crates.io probe scratch directory in",
            ),
        ]
        for name, overrides, exit_code, diagnostic in cases:
            with self.subTest(case=name):
                result = self.run_checker(overrides=overrides)

                self.assert_failure(
                    result,
                    exit_code=exit_code,
                    diagnostic=diagnostic,
                )
                self.assertNotIn("Traceback", result.stderr)

    def test_output_file_uses_github_output_fallback(self) -> None:
        result = self.run_checker(
            overrides={
                "RELEASE_OUTPUT_FILE": None,
                "GITHUB_OUTPUT": str(self.github_output),
            }
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            self.github_output.read_text(encoding="utf-8"),
            "exists=false\n",
        )
        self.assertFalse(self.output.exists())

    def test_output_write_failure_fails_closed(self) -> None:
        result = self.run_checker(
            overrides={
                "RELEASE_OUTPUT_FILE": str(self.root / "missing-dir" / "output"),
            }
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Could not write crates.io probe output", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_script_delegates_to_typed_module(self) -> None:
        wrapper = CHECKER.read_text(encoding="utf-8")

        self.assertIn("check_crates_io_release.py", wrapper)
        self.assertTrue(MODULE.is_file())
        self.assertIn("set -euo pipefail", wrapper)
        self.assertNotIn("jq ", wrapper)


if __name__ == "__main__":
    unittest.main()
