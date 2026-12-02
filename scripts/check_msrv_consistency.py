#!/usr/bin/env python3
"""Check that every Rust configuration file uses the server MSRV.

Usage:
    python3 scripts/check_msrv_consistency.py

The shell entrypoint ``scripts/check-msrv-consistency.sh`` keeps the public
interface. This checker reads the canonical MSRV from ``Cargo.toml`` with the
shared TOML reader, compares every configuration file, and prints the same
diagnostics and exit codes as the previous Bash implementation.

Exit codes:
    0 = all checks passed
    1 = one or more MSRV inconsistencies
    2 = invalid usage or missing canonical input
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

from read_toml_string import read_scalar

# signal-fish-client-godot 0.9.0 requires Rust 1.94 for this fixture.
FORTRESS_WASM_MSRV_REQUIRED = "1.94.0"
FIX_GUIDANCE = "See .llm/skills/msrv-management/SKILL.md for detailed guidance."


def _repo_root() -> Path:
    """Return the Git top level, or the current directory outside a checkout."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError:
        return Path(".")
    if result.returncode == 0 and result.stdout.strip():
        return Path(result.stdout.strip())
    return Path(".")


class Checker:
    """Compare configuration values with the canonical MSRV."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.color = sys.stdout.isatty()
        self.red = "\033[0;31m" if self.color else ""
        self.green = "\033[0;32m" if self.color else ""
        self.yellow = "\033[1;33m" if self.color else ""
        self.blue = "\033[0;34m" if self.color else ""
        self.nc = "\033[0m" if self.color else ""
        self.checks = 0
        self.failed = 0
        self.msrv = ""
        self.msrv_short = ""

    def paint(self, code: str, text: str) -> str:
        return f"{code}{text}{self.nc}"

    def read(self, file_name: str, key: str, section: str | None) -> str:
        try:
            return read_scalar(self.root / file_name, key, section)
        except KeyError:
            return ""
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
            sys.stdout.flush()
            print(
                f"ERROR: Could not read TOML file {file_name}: {error}",
                file=sys.stderr,
            )
            return ""
        except TypeError as error:
            sys.stdout.flush()
            print(f"ERROR: TOML value is not a scalar: {error}", file=sys.stderr)
            return ""

    def check_file(
        self, file_name: str, field: str, expected: str, actual: str
    ) -> None:
        self.checks += 1
        if actual == expected:
            print(
                f"{self.paint(self.green, '✓ PASS')}: "
                f"{file_name} ({field}={actual})"
            )
            return
        print(
            f"{self.paint(self.red, '✗ FAIL')}: {file_name} "
            f"({field}={self.paint(self.red, actual)}, "
            f"expected {self.paint(self.green, expected)})"
        )
        self.failed += 1

    def check_missing(self, file_name: str) -> None:
        self.checks += 1
        print(f"{self.paint(self.yellow, '⚠ WARNING')}: {file_name} not found")

    def check_toml(
        self,
        file_name: str,
        key: str,
        section: str | None,
        field: str,
        hard_missing: bool,
        expected: str | None = None,
    ) -> None:
        if not (self.root / file_name).is_file():
            self.check_missing(file_name)
            if hard_missing:
                self.failed += 1
            return
        target = self.msrv if expected is None else expected
        self.check_file(file_name, field, target, self.read(file_name, key, section))

    def check_dockerfile(self) -> None:
        if not (self.root / "Dockerfile").is_file():
            self.check_missing("Dockerfile")
            return
        self.check_file(
            "Dockerfile", "rust", self.msrv_short, self.dockerfile_rust()
        )

    def dockerfile_rust(self) -> str:
        # Use the first FROM line with a numeric rust: tag, like the previous
        # checker. Accept build flags before the image, an AS suffix, and both
        # 1.88 and 1.88.0 forms. An unparsable tag returns the line so the
        # comparison fails instead of skipping to a later stage.
        try:
            lines = (self.root / "Dockerfile").read_text(
                encoding="utf-8", errors="replace"
            ).splitlines()
        except OSError:
            return ""
        for line in lines:
            if not re.match(r"^FROM\s", line) or not re.search(r"rust:\d", line):
                continue
            match = re.search(r"\srust:(\d+\.\d+)", line)
            return match.group(1) if match else line
        return ""

    def devcontainer_comment(self) -> str | None:
        path = self.root / ".devcontainer" / "Dockerfile"
        try:
            lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            return None
        for line in lines:
            if "# Project MSRV:" not in line:
                continue
            match = re.search(r"MSRV:\s*(\d+\.\d+(?:\.\d+)?)", line)
            return match.group(1) if match else ""
        return None

    def check_devcontainer(self) -> None:
        if not (self.root / ".devcontainer" / "Dockerfile").is_file():
            return
        comment = self.devcontainer_comment()
        target = ".devcontainer/Dockerfile"
        if comment is None:
            print(
                f"{self.paint(self.yellow, '⚠ INFO')}: "
                f"{target} (no MSRV comment found)"
            )
            print(f"  Consider adding: # Project MSRV: {self.msrv}")
            return
        if comment == self.msrv:
            print(
                f"{self.paint(self.green, '✓ INFO')}: "
                f"{target} (MSRV comment correct: {comment})"
            )
            return
        print(
            f"{self.paint(self.yellow, '⚠ INFO')}: {target} "
            f"(MSRV comment: {self.paint(self.yellow, comment)}, "
            f"current MSRV: {self.paint(self.green, self.msrv)})"
        )
        print("  Note: Devcontainer may use newer Rust; this is informational only.")

    def report_failure(self) -> None:
        print(
            f"{self.paint(self.red, 'FAILED')}: "
            f"{self.failed} of {self.checks} checks failed"
        )
        print()
        print(self.paint(self.yellow, "To fix MSRV inconsistencies:"))
        print()
        steps = [
            ("rust-toolchain.toml", f'channel = "{self.msrv}"'),
            ("clippy.toml", f'msrv = "{self.msrv}"'),
            ("Dockerfile", f"FROM rust:{self.msrv}-bookworm"),
            ("clients/native/Cargo.toml", f'rust-version = "{self.msrv}"'),
            ("fuzz/Cargo.toml", f'rust-version = "{self.msrv}"'),
            ("clients/fortress/Cargo.toml", f'rust-version = "{self.msrv}"'),
            (
                "clients/fortress-wasm/Cargo.toml",
                f'rust-version = "{FORTRESS_WASM_MSRV_REQUIRED}"',
            ),
            (".devcontainer/Dockerfile (optional)", f"# Project MSRV: {self.msrv}"),
        ]
        for index, (file_name, value) in enumerate(steps, start=1):
            print(f"{index}. Update {file_name}:")
            print(f"   {value}")
            print()
        print(FIX_GUIDANCE)
        print()

    def run(self) -> int:
        print(self.paint(self.blue, "MSRV Consistency Checker"))
        print(f"Repository: {self.root}")
        print()

        if not (self.root / "Cargo.toml").is_file():
            print(
                self.paint(
                    self.red, "ERROR: Cargo.toml not found in repository root"
                )
            )
            return 2

        self.msrv = self.read("Cargo.toml", "rust-version", "package")
        if not self.msrv:
            print(
                self.paint(
                    self.red,
                    "ERROR: Could not extract rust-version from Cargo.toml",
                )
            )
            print('Expected a TOML assignment like: rust-version = "1.88.0"')
            return 2
        self.msrv_short = re.sub(r"(\d+\.\d+).*", r"\1", self.msrv, count=1)

        print(
            f"{self.paint(self.blue, 'Canonical MSRV (from Cargo.toml):')} "
            f"{self.paint(self.green, self.msrv)}"
        )
        print()
        print("Verifying consistency across configuration files...")
        print("==========================================")

        self.check_toml(
            "rust-toolchain.toml", "channel", "toolchain", "channel", True
        )
        self.check_toml("clippy.toml", "msrv", None, "msrv", False)
        self.check_dockerfile()
        # Missing standalone manifests are hard failures: a move must update
        # this checker rather than silently drop MSRV coverage. The WASM
        # fixture compares against its own adapter-imposed floor.
        manifest_checks = [
            ("clients/native/Cargo.toml", "rust-version", None),
            ("fuzz/Cargo.toml", "rust-version", None),
            ("clients/fortress/Cargo.toml", "rust-version", None),
            (
                "clients/fortress-wasm/Cargo.toml",
                "rust-version",
                FORTRESS_WASM_MSRV_REQUIRED,
            ),
        ]
        for file_name, key, expected in manifest_checks:
            self.check_toml(file_name, key, "package", key, True, expected)
        self.check_devcontainer()

        print("==========================================")
        print()

        if self.failed:
            self.report_failure()
            return 1

        print(
            f"{self.paint(self.green, 'SUCCESS')}: "
            f"All {self.checks} MSRV consistency checks passed ✓"
        )
        print()
        print(f"All server configuration files are consistent with MSRV: {self.msrv}")
        print(
            "Godot/WASM fixture is consistent with adapter MSRV: "
            f"{FORTRESS_WASM_MSRV_REQUIRED}"
        )
        return 0


def configure_stdio() -> None:
    """Keep UTF-8 diagnostics writable under a narrow console encoding."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        try:
            reconfigure(encoding="utf-8", errors="replace")
        except (LookupError, ValueError):
            pass


def main() -> int:
    configure_stdio()
    root = _repo_root()
    os.chdir(root)
    return Checker(root).run()


if __name__ == "__main__":
    raise SystemExit(main())
