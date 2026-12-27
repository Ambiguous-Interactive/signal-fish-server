"""Controls for the Python format, lint, and type check entrypoint."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import subprocess
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).with_name("check-python.py")
spec = importlib.util.spec_from_file_location("check_python", SCRIPT)
assert spec is not None
check_python = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(check_python)


def fake_tool_path(tool: str) -> str:
    return f"/tools/{tool}"


class PythonToolingChecks(unittest.TestCase):
    def test_runs_format_lint_and_types_in_order(self) -> None:
        calls: list[list[str]] = []

        def fake_run(
            command: list[str], *, cwd: Path, check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            self.assertEqual(cwd, check_python.ROOT)
            self.assertFalse(check)
            calls.append(command)
            return subprocess.CompletedProcess(command, 0)

        with (
            mock.patch.object(check_python.shutil, "which", side_effect=fake_tool_path),
            mock.patch.object(check_python.subprocess, "run", side_effect=fake_run),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            status = check_python.main([])
        self.assertEqual(status, 0)
        self.assertEqual(
            calls,
            [
                ["/tools/ruff", "format", "--check", "."],
                ["/tools/ruff", "check", "."],
                ["/tools/mypy"],
            ],
        )

    def test_fix_applies_ruff_formatting_and_safe_lint_fixes(self) -> None:
        calls: list[list[str]] = []

        def fake_run(
            command: list[str], *, cwd: Path, check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            calls.append(command)
            return subprocess.CompletedProcess(command, 0)

        with (
            mock.patch.object(check_python.shutil, "which", side_effect=fake_tool_path),
            mock.patch.object(check_python.subprocess, "run", side_effect=fake_run),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            status = check_python.main(["--fix"])
        self.assertEqual(status, 0)
        self.assertEqual(
            calls,
            [
                ["/tools/ruff", "format", "."],
                ["/tools/ruff", "check", "--fix", "."],
                ["/tools/mypy"],
            ],
        )

    def test_missing_tool_fails_closed_and_runs_all_checks(self) -> None:
        calls: list[list[str]] = []

        def fake_run(
            command: list[str], *, cwd: Path, check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            calls.append(command)
            return subprocess.CompletedProcess(command, 0)

        stderr = io.StringIO()
        with (
            mock.patch.object(
                check_python.shutil,
                "which",
                side_effect=[None, "/tools/ruff", "/tools/mypy"],
            ),
            mock.patch.object(check_python.subprocess, "run", side_effect=fake_run),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(stderr),
        ):
            status = check_python.main([])
        self.assertEqual(status, 1)
        self.assertIn("ruff: not found", stderr.getvalue())
        self.assertIn("uv sync --frozen", stderr.getvalue())
        self.assertEqual(
            calls,
            [
                ["/tools/ruff", "check", "."],
                ["/tools/mypy"],
            ],
        )

    def test_any_tool_failure_fails_the_check(self) -> None:
        return_codes = {"/tools/ruff": [0, 0], "/tools/mypy": [1]}
        calls: list[list[str]] = []

        def fake_run(
            command: list[str], *, cwd: Path, check: bool
        ) -> subprocess.CompletedProcess[bytes]:
            calls.append(command)
            return subprocess.CompletedProcess(command, return_codes[command[0]][0])

        stderr = io.StringIO()
        with (
            mock.patch.object(check_python.shutil, "which", side_effect=fake_tool_path),
            mock.patch.object(check_python.subprocess, "run", side_effect=fake_run),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(stderr),
        ):
            status = check_python.main([])
        self.assertEqual(status, 1)
        self.assertIn("mypy: failed with exit code 1", stderr.getvalue())
        self.assertEqual(len(calls), 3)


if __name__ == "__main__":
    unittest.main()
