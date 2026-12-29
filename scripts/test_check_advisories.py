"""Behavioral controls for the dependency advisory checker."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHECKER = REPO_ROOT / "scripts" / "check-advisories.sh"
BASH = shutil.which("bash") or "bash"

FAKE_CARGO = """#!/usr/bin/env bash
set -euo pipefail
printf 'cwd=%s\\n' "$PWD" >> "$FAKE_CARGO_LOG"
printf 'args=%s\\n' "$*" >> "$FAKE_CARGO_LOG"
case "$*" in
    "deny --version")
        printf '%s' "${FAKE_VERSION_OUTPUT:-}"
        exit "${FAKE_VERSION_STATUS:-0}"
        ;;
    "deny check advisories")
        printf '%s' "${FAKE_ADVISORY_OUTPUT:-}"
        exit "${FAKE_ADVISORY_STATUS:-0}"
        ;;
    "deny --all-features check")
        printf '%s' "${FAKE_FULL_OUTPUT:-}"
        exit "${FAKE_FULL_STATUS:-0}"
        ;;
    *)
        printf 'unexpected cargo arguments: %s\\n' "$*" >&2
        exit 99
        ;;
esac
"""

FAKE_GIT = """#!/usr/bin/env bash
set -euo pipefail
if [ "$*" != "rev-parse --show-toplevel" ]; then
    printf 'unexpected git arguments: %s\\n' "$*" >&2
    exit 99
fi
if [ "${FAKE_GIT_STATUS:-0}" -eq 0 ]; then
    printf '%s\\n' "${FAKE_GIT_ROOT:-}"
fi
exit "${FAKE_GIT_STATUS:-0}"
"""


class AdvisoryCheckerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "cargo.log"
        self.write_executable(self.bin / "cargo", FAKE_CARGO)
        self.write_executable(self.bin / "cargo-deny", "#!/usr/bin/env bash\nexit 0\n")
        self.write_executable(self.bin / "git", FAKE_GIT)
        (self.root / "deny.toml").write_text("[advisories]\n", encoding="utf-8")

    @staticmethod
    def write_executable(path: Path, content: str) -> None:
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)

    def environment(self, **overrides: str | None) -> dict[str, str]:
        environment = dict(os.environ)
        environment["PATH"] = str(self.bin) + os.pathsep + environment.get("PATH", "")
        environment["FAKE_CARGO_LOG"] = str(self.log)
        environment["FAKE_GIT_ROOT"] = str(self.root)
        environment["FAKE_GIT_STATUS"] = "0"
        environment["FAKE_VERSION_OUTPUT"] = "cargo-deny 0.19.4\n"
        environment["FAKE_VERSION_STATUS"] = "0"
        environment["FAKE_ADVISORY_OUTPUT"] = ""
        environment["FAKE_ADVISORY_STATUS"] = "0"
        environment["FAKE_FULL_OUTPUT"] = ""
        environment["FAKE_FULL_STATUS"] = "0"
        for key, value in overrides.items():
            if value is None:
                environment.pop(key, None)
            else:
                environment[key] = value
        return environment

    def run_checker(
        self,
        *arguments: str,
        cwd: Path | None = None,
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [BASH, str(CHECKER), *arguments],
            cwd=cwd or self.root,
            env=env if env is not None else self.environment(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def cargo_log_lines(self) -> list[str]:
        if not self.log.exists():
            return []
        return self.log.read_text(encoding="utf-8").splitlines()

    def cargo_arguments(self) -> list[str]:
        return [
            line.removeprefix("args=")
            for line in self.cargo_log_lines()
            if line.startswith("args=")
        ]

    def cargo_working_directories(self) -> list[str]:
        return [
            line.removeprefix("cwd=")
            for line in self.cargo_log_lines()
            if line.startswith("cwd=")
        ]

    def assert_no_ansi(self, output: str) -> None:
        self.assertNotIn("\x1b[", output)

    def test_help_prints_usage_and_exits_zero(self) -> None:
        for option in ("--help", "-h"):
            with self.subTest(option=option):
                result = self.run_checker(option)

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(
                    result.stdout,
                    f"Usage: {CHECKER} [--full]\n"
                    "\n"
                    "Options:\n"
                    "  --full    Run all cargo-deny checks "
                    "(advisories, licenses, bans, sources)\n"
                    "  --help    Show this help message\n",
                )
                self.assertEqual(result.stderr, "")

    def test_help_after_full_flag_prints_usage_without_running_checks(self) -> None:
        result = self.run_checker("--full", "--help")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"Usage: {CHECKER} [--full]", result.stdout)
        self.assertEqual(self.cargo_arguments(), [])

    def test_unknown_option_prints_diagnostic_and_exits_two(self) -> None:
        result = self.run_checker("--bogus")

        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "Unknown option: --bogus\nUse --help for usage information\n",
        )
        self.assertEqual(self.cargo_arguments(), [])

    def test_missing_cargo_deny_prints_install_instructions_and_exits_two(self) -> None:
        tool_bin = self.root / "no-tool-bin"
        tool_bin.mkdir()
        python = shutil.which("python3") or sys.executable
        dirname = shutil.which("dirname")
        if dirname is None:
            self.fail("dirname is required for the shell entrypoint")
        os.symlink(python, tool_bin / "python3")
        os.symlink(dirname, tool_bin / "dirname")
        environment = self.environment()
        environment["PATH"] = str(tool_bin)

        result = self.run_checker(env=environment)

        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "[FAIL] cargo-deny is not installed.\n"
            "\n"
            "Install it with one of:\n"
            "  cargo install cargo-deny\n"
            "  cargo binstall cargo-deny\n"
            "\n"
            "Or run the full CI check with:\n"
            "  docker run --rm -v $(pwd):/src -w /src "
            "embarkstudios/cargo-deny check advisories\n",
        )
        self.assert_no_ansi(result.stdout)

    def test_missing_deny_config_fails_before_running_checks(self) -> None:
        (self.root / "deny.toml").unlink()

        result = self.run_checker()

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "[INFO] cargo-deny version: cargo-deny 0.19.4\n"
            "[FAIL] deny.toml not found at repository root.\n"
            "Create it with: cargo deny init\n",
        )
        self.assertEqual(self.cargo_arguments(), ["deny --version"])

    def test_passing_advisories_print_ok_and_exit_zero(self) -> None:
        result = self.run_checker()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "[INFO] cargo-deny version: cargo-deny 0.19.4\n"
            "[INFO] Checking for RUSTSEC advisories...\n"
            "[OK] No RUSTSEC advisories found.\n",
        )
        self.assertEqual(
            self.cargo_arguments(),
            ["deny --version", "deny check advisories"],
        )
        self.assertEqual(
            self.cargo_working_directories(),
            [str(self.root), str(self.root)],
        )
        self.assert_no_ansi(result.stdout)

    def test_failing_advisories_print_guidance_and_exit_one(self) -> None:
        result = self.run_checker(
            env=self.environment(
                FAKE_ADVISORY_STATUS="1",
                FAKE_ADVISORY_OUTPUT="advisory output\n",
            )
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "[INFO] cargo-deny version: cargo-deny 0.19.4\n"
            "[INFO] Checking for RUSTSEC advisories...\n"
            "advisory output\n"
            "\n"
            "[FAIL] RUSTSEC advisories detected in dependency tree.\n"
            "\n"
            "To resolve:\n"
            "  1. Update the affected dependency to a patched version\n"
            "  2. Replace with a maintained alternative "
            "(e.g., rustls-pemfile -> rustls-pki-types)\n"
            "  3. If non-exploitable, add a documented ignore in deny.toml "
            "with expiry date:\n"
            "\n"
            "     [advisories]\n"
            "     ignore = [\n"
            "         # RUSTSEC-YYYY-NNNN: <justification>. Revisit by YYYY-MM-DD.\n"
            '         "RUSTSEC-YYYY-NNNN",\n'
            "     ]\n",
        )
        self.assertEqual(
            self.cargo_arguments(),
            ["deny --version", "deny check advisories"],
        )
        self.assert_no_ansi(result.stdout)

    def test_full_mode_runs_all_features_check_after_passing_advisories(self) -> None:
        result = self.run_checker("--full")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            result.stdout,
            "[INFO] cargo-deny version: cargo-deny 0.19.4\n"
            "[INFO] Checking for RUSTSEC advisories...\n"
            "[OK] No RUSTSEC advisories found.\n"
            "\n"
            "[INFO] Running full cargo-deny checks "
            "(licenses, bans, sources)...\n"
            "[OK] All cargo-deny checks passed.\n",
        )
        self.assertEqual(
            self.cargo_arguments(),
            [
                "deny --version",
                "deny check advisories",
                "deny --all-features check",
            ],
        )

    def test_full_mode_failure_sets_exit_one_after_passing_advisories(self) -> None:
        result = self.run_checker(
            "--full",
            env=self.environment(
                FAKE_FULL_STATUS="1",
                FAKE_FULL_OUTPUT="full check failed\n",
            ),
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("[OK] No RUSTSEC advisories found.", result.stdout)
        self.assertIn("full check failed\n", result.stdout)
        self.assertTrue(
            result.stdout.endswith(
                "\n[INFO] Running full cargo-deny checks "
                "(licenses, bans, sources)...\n"
                "full check failed\n"
                "[FAIL] cargo-deny checks failed.\n"
            ),
            result.stdout,
        )

    def test_failed_advisory_check_still_runs_full_mode_and_exits_one(self) -> None:
        result = self.run_checker(
            "--full", "--full", env=self.environment(FAKE_ADVISORY_STATUS="1")
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "[FAIL] RUSTSEC advisories detected in dependency tree.",
            result.stdout,
        )
        self.assertTrue(
            result.stdout.endswith(
                "\n[INFO] Running full cargo-deny checks "
                "(licenses, bans, sources)...\n"
                "[OK] All cargo-deny checks passed.\n"
            ),
            result.stdout,
        )
        self.assertEqual(
            self.cargo_arguments(),
            [
                "deny --version",
                "deny check advisories",
                "deny --all-features check",
            ],
        )

    def test_failing_version_command_reports_unknown_then_continues(self) -> None:
        result = self.run_checker(
            env=self.environment(FAKE_VERSION_STATUS="1", FAKE_VERSION_OUTPUT="")
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[INFO] cargo-deny version: unknown\n", result.stdout)
        self.assertIn("[OK] No RUSTSEC advisories found.\n", result.stdout)

    def test_failing_version_command_keeps_prior_output_before_unknown(self) -> None:
        result = self.run_checker(
            env=self.environment(
                FAKE_VERSION_STATUS="1", FAKE_VERSION_OUTPUT="version warning\n"
            )
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            "[INFO] cargo-deny version: version warning\nunknown\n",
            result.stdout,
        )

    def test_entrypoint_resolves_repository_root_from_subdirectory(self) -> None:
        subdirectory = self.root / "nested" / "directory"
        subdirectory.mkdir(parents=True)

        result = self.run_checker(cwd=subdirectory)

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[OK] No RUSTSEC advisories found.\n", result.stdout)
        self.assertEqual(
            self.cargo_working_directories(),
            [str(self.root), str(self.root)],
        )

    def test_entrypoint_falls_back_to_current_directory_when_git_fails(self) -> None:
        result = self.run_checker(
            env=self.environment(FAKE_GIT_STATUS="1"),
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            self.cargo_working_directories(),
            [str(self.root), str(self.root)],
        )

    def test_help_works_without_python(self) -> None:
        tool_bin = self.root / "help-bin"
        tool_bin.mkdir()
        dirname = shutil.which("dirname")
        if dirname is None:
            self.fail("dirname is required for the shell entrypoint")
        os.symlink(dirname, tool_bin / "dirname")
        environment = {"PATH": str(tool_bin), "HOME": str(self.root)}

        for arguments in (("--help",), ("-h",), ("--full", "--help")):
            with self.subTest(arguments=arguments):
                result = subprocess.run(
                    [BASH, str(CHECKER), *arguments],
                    cwd=self.root,
                    env=environment,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    check=False,
                )

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"Usage: {CHECKER} [--full]", result.stdout)
                self.assertIn("--full    Run all cargo-deny checks", result.stdout)

        unknown = subprocess.run(
            [BASH, str(CHECKER), "--bogus"],
            cwd=self.root,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        self.assertEqual(unknown.returncode, 2, unknown.stdout + unknown.stderr)
        self.assertEqual(
            unknown.stdout,
            "Unknown option: --bogus\nUse --help for usage information\n",
        )

    @unittest.skipIf(os.name == "nt", "PTY behavior requires a POSIX terminal")
    def test_ansi_color_is_emitted_only_for_a_tty(self) -> None:
        import pty

        master, slave = pty.openpty()
        process: subprocess.Popen[bytes] | None = None
        try:
            process = subprocess.Popen(
                [BASH, str(CHECKER)],
                cwd=self.root,
                env=self.environment(),
                stdout=slave,
                stderr=subprocess.PIPE,
            )
            os.close(slave)
            slave = -1
            chunks: list[bytes] = []
            while True:
                try:
                    chunk = os.read(master, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                chunks.append(chunk)
            process.wait(timeout=10)
        finally:
            if slave != -1:
                os.close(slave)
            os.close(master)
            if process is not None and process.poll() is None:
                process.kill()
                process.wait(timeout=10)

        assert process is not None
        assert process.stderr is not None
        stderr = process.stderr.read().decode("utf-8", "replace")
        process.stderr.close()
        output = b"".join(chunks).decode("utf-8", "replace")
        self.assertEqual(process.returncode, 0, output + stderr)
        self.assertIn("\x1b[0;34m[INFO]\x1b[0m", output)
        self.assertIn("\x1b[0;32m[OK]\x1b[0m", output)

        plain = self.run_checker()
        self.assertEqual(plain.returncode, 0, plain.stdout + plain.stderr)
        self.assert_no_ansi(plain.stdout)


if __name__ == "__main__":
    unittest.main()
