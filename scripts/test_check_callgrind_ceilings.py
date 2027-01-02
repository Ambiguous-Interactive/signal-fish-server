"""Controls for the deterministic Callgrind instruction-count gate (#2181)."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

spec = importlib.util.spec_from_file_location(
    "check_callgrind_ceilings",
    Path(__file__).with_name("check-callgrind-ceilings.py"),
)
assert spec is not None
assert spec.loader is not None
ceilings = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = ceilings
spec.loader.exec_module(ceilings)

ENVIRONMENT = {"libc": "glibc 2.39", "valgrind": "3.22.0"}
OTHER_ENVIRONMENT = {"libc": "glibc 2.36", "valgrind": "3.19.0"}


def baseline_entry(
    toolchain: str = "1.94.0",
    baseline_ir: int = 1000,
    ceiling_ir: int = 1200,
    environment: dict[str, str] | None = None,
) -> dict[str, Any]:
    return {
        "environment": environment or dict(ENVIRONMENT),
        "toolchain": toolchain,
        "baseline_ir": baseline_ir,
        "ceiling_ir": ceiling_ir,
    }


def minimal_ceilings() -> dict[str, Any]:
    return {
        "schema": 1,
        "toolchain": "1.94.0",
        "profile": "callgrind",
        "margin_percent": 20,
        "workloads": {
            "parse_typed": {
                "function": "relay_instruction_counts::measure_parse_typed",
                "marker": "CALLGRIND_WORKLOAD name=parse_typed parses=224 payload_bytes=200944 tag_checksum=1",
                "baselines": {
                    "x86_64": [baseline_entry()],
                },
            }
        },
    }


class RepositoryCeilingTests(unittest.TestCase):
    def test_repository_ceilings_cover_both_supported_architectures(self) -> None:
        data = ceilings.load_ceilings(ceilings.DEFAULT_CEILINGS)
        self.assertEqual(data["toolchain"], "1.94.0")
        self.assertEqual(
            set(data["workloads"]),
            {
                "parse_typed",
                "parse_raw",
                "relay_v2_json_binary",
                "relay_v3_json_text",
                "relay_mixed_message_pack_source",
            },
        )
        for name, entry in data["workloads"].items():
            with self.subTest(workload=name):
                self.assertEqual(set(entry["baselines"]), {"aarch64", "x86_64"})
                for arch, entries in entry["baselines"].items():
                    self.assertTrue(entries)
                    self.assertTrue(
                        any(values["environment"] == ENVIRONMENT for values in entries),
                        f"{name}.{arch} needs the Ubuntu 24.04 CI environment",
                    )
                    for values in entries:
                        self.assertEqual(values["toolchain"], data["toolchain"], arch)
                self.assertIn(f"name={name}", entry["marker"].split())

    def test_loader_rejects_ceiling_above_declared_margin(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["x86_64"][0]["ceiling_ir"] = (
                1201
            )
            path = Path(directory) / "ceilings.json"
            path.write_text(json.dumps(data), encoding="utf-8")
            with self.assertRaises(ceilings.CeilingError) as raised:
                ceilings.load_ceilings(path)
            self.assertIn("ceiling_ir must be 1200", str(raised.exception))


class FunctionCostTests(unittest.TestCase):
    def test_sums_only_exact_named_call_edges(self) -> None:
        text = "\n".join(
            [
                "fn=(1) relay_instruction_counts::main",
                "0 12",
                "cfn=(2) relay_instruction_counts::measure_parse_typed",
                "calls=1 0",
                "0 100",
                "cfn=(3) relay_instruction_counts::measure_parse_typed'2",
                "calls=1 0",
                "0 999",
                "cfn=(4) other_function",
                "calls=1 0",
                "0 50",
            ]
        )
        self.assertEqual(
            ceilings.function_call_cost(
                text, "relay_instruction_counts::measure_parse_typed"
            ),
            (1, 100),
        )

    def test_called_function_id_reuses_previous_name(self) -> None:
        text = "\n".join(
            [
                "fn=(2) relay_instruction_counts::measure_parse_typed",
                "0 4",
                "fn=(1) relay_instruction_counts::main",
                "0 2",
                "cfn=(2)",
                "calls=1 0",
                "0 100",
            ]
        )
        self.assertEqual(
            ceilings.function_call_cost(
                text, "relay_instruction_counts::measure_parse_typed"
            ),
            (1, 100),
        )

    def test_missing_call_reports_zero(self) -> None:
        text = "fn=(1) other_function\n0 20\n"
        self.assertEqual(
            ceilings.function_call_cost(
                text, "relay_instruction_counts::measure_parse_typed"
            ),
            (0, 0),
        )


class SummaryTests(unittest.TestCase):
    def test_parses_exact_summary(self) -> None:
        self.assertEqual(
            ceilings.parse_callgrind_summary(
                "# callgrind\nsummary: 12345\n", "parse_typed"
            ),
            12345,
        )

    def test_rejects_missing_zero_and_duplicate_summaries(self) -> None:
        for text in ["", "summary: 0\n", "summary: 10\nsummary: 10\n"]:
            with self.subTest(text=text), self.assertRaises(ceilings.CeilingError):
                ceilings.parse_callgrind_summary(text, "parse_typed")


class ArchitectureTests(unittest.TestCase):
    def test_normalizes_supported_machine_names(self) -> None:
        for machine, expected in [
            ("aarch64", "aarch64"),
            ("arm64", "aarch64"),
            ("x86_64", "x86_64"),
            ("AMD64", "x86_64"),
        ]:
            with self.subTest(machine=machine):
                self.assertEqual(ceilings.normalize_architecture(machine), expected)

    def test_rejects_unsupported_machine(self) -> None:
        with self.assertRaises(ceilings.CeilingError):
            ceilings.normalize_architecture("riscv64")


class MarkerTests(unittest.TestCase):
    def test_accepts_exactly_one_named_marker(self) -> None:
        marker = "CALLGRIND_WORKLOAD name=parse_typed parses=224"
        self.assertEqual(
            ceilings.validate_marker(f"info line\n{marker}\n", "parse_typed"),
            marker,
        )

    def test_rejects_missing_duplicate_renamed_or_empty_markers(self) -> None:
        for stdout in [
            "",
            "CALLGRIND_WORKLOAD name=parse_raw parses=1\n",
            "CALLGRIND_WORKLOAD name=parse_typed\n",
            "CALLGRIND_WORKLOAD name=parse_typed parses=1\nCALLGRIND_WORKLOAD name=parse_typed parses=1\n",
        ]:
            with self.subTest(stdout=stdout), self.assertRaises(ceilings.CeilingError):
                ceilings.validate_marker(stdout, "parse_typed")


class ValgrindCommandTests(unittest.TestCase):
    def test_valgrind_command_collects_full_process_without_toggles(self) -> None:
        command = ceilings.valgrind_command(
            "valgrind",
            Path("/tmp/bench"),
            "parse_typed",
            Path("/tmp/profile.callgrind"),
        )
        self.assertIn("--command-line-only=yes", command)
        self.assertFalse(any("toggle-collect" in part for part in command))
        self.assertFalse(any("collect-atstart" in part for part in command))
        self.assertEqual(command[-2:], ["/tmp/bench", "parse_typed"])


class ValgrindVersionTests(unittest.TestCase):
    def test_version_check_runs_plain_valgrind_version(self) -> None:
        with (
            mock.patch.object(
                ceilings.shutil,
                "which",
                return_value="/usr/bin/valgrind",
            ),
            mock.patch.object(
                ceilings.subprocess,
                "run",
                return_value=mock.Mock(
                    returncode=0, stdout="valgrind-3.22.0\n", stderr=""
                ),
            ) as run,
        ):
            version = ceilings.current_valgrind_version()
        self.assertEqual(version, "3.22.0")
        self.assertEqual(run.call_args.args[0], ["/usr/bin/valgrind", "--version"])


class CargoEnvironmentTests(unittest.TestCase):
    def test_strips_profile_and_compiler_overrides(self) -> None:
        cleaned = ceilings.cargo_build_environment(
            {
                "PATH": "/bin",
                "CARGO_TARGET_DIR": "/tmp/target",
                "CARGO_PROFILE_CALLGRIND_OPT_LEVEL": "0",
                "RUSTFLAGS": "-C opt-level=0",
                "CARGO_ENCODED_RUSTFLAGS": "-Copt-level=0",
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-C opt-level=0",
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER": "clang",
                "RUSTC_WRAPPER": "wrapper",
            }
        )
        self.assertEqual(cleaned["PATH"], "/bin")
        self.assertEqual(cleaned["CARGO_TARGET_DIR"], "/tmp/target")
        self.assertNotIn("RUSTC_WRAPPER", cleaned)
        for key, value in ceilings.CARGO_ENV_PINS.items():
            self.assertEqual(cleaned[key], value)


class CeilingTests(unittest.TestCase):
    def test_ceiling_is_rounded_up_from_margin(self) -> None:
        self.assertEqual(ceilings.ceiling_for(1000, 20), 1200)
        self.assertEqual(ceilings.ceiling_for(101, 20), 122)

    def test_ceiling_accepts_equal_and_rejects_over_with_actionable_detail(
        self,
    ) -> None:
        ceilings.assert_within_ceiling("parse_typed", "aarch64", 1200, 1000, 1200)
        with self.assertRaises(ceilings.CeilingError) as raised:
            ceilings.assert_within_ceiling("parse_typed", "aarch64", 1201, 1000, 1200)
        message = str(raised.exception)
        self.assertIn("parse_typed", message)
        self.assertIn("1,201", message)
        self.assertIn("refresh", message.lower())


class DiagnosticsTests(unittest.TestCase):
    def test_renders_cargo_compiler_messages_from_json_stdout(self) -> None:
        stdout = "\n".join(
            [
                json.dumps({"reason": "compiler-artifact", "target": {}}),
                json.dumps(
                    {
                        "reason": "compiler-message",
                        "message": {
                            "level": "error",
                            "message": "mismatched types",
                            "rendered": "error[E0308]: mismatched types\n --> src/lib.rs:1:1\n",
                        },
                    }
                ),
            ]
        )
        rendered = ceilings.render_cargo_diagnostics(stdout)
        self.assertIn("error[E0308]: mismatched types", rendered)
        self.assertIn("src/lib.rs:1:1", rendered)


class MeasureTests(unittest.TestCase):
    def test_repeated_counts_must_match_exactly(self) -> None:
        marker = "CALLGRIND_WORKLOAD name=parse_typed parses=1"
        with mock.patch.object(
            ceilings,
            "run_valgrind_once",
            side_effect=[(100, marker), (100, marker)],
        ):
            count, observed = ceilings.measure_workload(
                Path("/bin/true"),
                Path("/tmp/shim.so"),
                "parse_typed",
                "relay_instruction_counts::measure_parse_typed",
                2,
                None,
            )
        self.assertEqual(count, 100)
        self.assertEqual(observed, marker)

    def test_drifting_counts_fail(self) -> None:
        marker = "CALLGRIND_WORKLOAD name=parse_typed parses=1"
        with mock.patch.object(
            ceilings,
            "run_valgrind_once",
            side_effect=[(100, marker), (101, marker)],
        ):
            with self.assertRaises(ceilings.CeilingError) as raised:
                ceilings.measure_workload(
                    Path("/bin/true"),
                    Path("/tmp/shim.so"),
                    "parse_typed",
                    "relay_instruction_counts::measure_parse_typed",
                    2,
                    None,
                )
        self.assertIn(
            "repeated Callgrind instruction counts differ", str(raised.exception)
        )

    def test_drifting_markers_fail(self) -> None:
        with mock.patch.object(
            ceilings,
            "run_valgrind_once",
            side_effect=[
                (100, "CALLGRIND_WORKLOAD name=parse_typed parses=1"),
                (100, "CALLGRIND_WORKLOAD name=parse_typed parses=2"),
            ],
        ):
            with self.assertRaises(ceilings.CeilingError):
                ceilings.measure_workload(
                    Path("/bin/true"),
                    Path("/tmp/shim.so"),
                    "parse_typed",
                    "relay_instruction_counts::measure_parse_typed",
                    2,
                    None,
                )


class MainTests(unittest.TestCase):
    def write_ceilings(self, directory: str, data: dict[str, Any]) -> Path:
        path = Path(directory) / "ceilings.json"
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def test_refresh_updates_only_the_current_environment(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["x86_64"].append(
                baseline_entry(
                    baseline_ir=500,
                    ceiling_ir=600,
                    environment=OTHER_ENVIRONMENT,
                )
            )
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry(baseline_ir=700, ceiling_ir=840)
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            output = io.StringIO()
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="x86_64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_bench", return_value=binary),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(
                        2000,
                        data["workloads"]["parse_typed"]["marker"],
                    ),
                ),
                contextlib.redirect_stdout(output),
            ):
                status = ceilings.main(["--ceilings", str(path), "--refresh"])
            self.assertEqual(status, 0)
            refreshed = json.loads(path.read_text(encoding="utf-8"))
            baselines = refreshed["workloads"]["parse_typed"]["baselines"]
            self.assertEqual(
                baselines["x86_64"],
                [
                    baseline_entry(
                        baseline_ir=500,
                        ceiling_ir=600,
                        environment=OTHER_ENVIRONMENT,
                    ),
                    baseline_entry(baseline_ir=2000, ceiling_ir=2400),
                ],
            )
            self.assertEqual(
                baselines["aarch64"],
                [baseline_entry(baseline_ir=700, ceiling_ir=840)],
            )

    def test_refresh_clears_stale_other_architecture_when_marker_changes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["x86_64"].append(
                baseline_entry(
                    baseline_ir=500,
                    ceiling_ir=600,
                    environment=OTHER_ENVIRONMENT,
                )
            )
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry(baseline_ir=700, ceiling_ir=840)
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="x86_64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_bench", return_value=binary),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(
                        2000,
                        "CALLGRIND_WORKLOAD name=parse_typed parses=224",
                    ),
                ),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                status = ceilings.main(["--ceilings", str(path), "--refresh"])
            self.assertEqual(status, 0)
            refreshed = json.loads(path.read_text(encoding="utf-8"))
            workload = refreshed["workloads"]["parse_typed"]
            self.assertEqual(
                workload["marker"], "CALLGRIND_WORKLOAD name=parse_typed parses=224"
            )
            self.assertEqual(
                workload["baselines"],
                {"x86_64": [baseline_entry(baseline_ir=2000, ceiling_ir=2400)]},
            )

    def test_refresh_restores_missing_architecture_after_marker_change(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["marker"] = (
                "CALLGRIND_WORKLOAD name=parse_typed parses=224"
            )
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="aarch64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_bench", return_value=binary),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(
                        2000,
                        "CALLGRIND_WORKLOAD name=parse_typed parses=224",
                    ),
                ),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                status = ceilings.main(["--ceilings", str(path), "--refresh"])
            self.assertEqual(status, 0)
            refreshed = json.loads(path.read_text(encoding="utf-8"))
            baselines = refreshed["workloads"]["parse_typed"]["baselines"]
            self.assertEqual(baselines["x86_64"], [baseline_entry()])
            self.assertEqual(
                baselines["aarch64"],
                [baseline_entry(baseline_ir=2000, ceiling_ir=2400)],
            )

    def test_refresh_rejects_prebuilt_binary(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            status = ceilings.main(["--binary", "/tmp/bench", "--refresh"])
        self.assertEqual(status, 1)

    def test_check_fails_when_measured_count_exceeds_ceiling(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry()
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            errors = io.StringIO()
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="aarch64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(1300, data["workloads"]["parse_typed"]["marker"]),
                ),
                contextlib.redirect_stderr(errors),
            ):
                status = ceilings.main(
                    ["--binary", str(binary), "--ceilings", str(path)]
                )
            self.assertEqual(status, 1)
            self.assertIn(
                "parse_typed (aarch64) used 1,300 instructions", errors.getvalue()
            )

    def test_check_fails_when_baseline_toolchain_is_stale(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry(toolchain="1.93.0")
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            errors = io.StringIO()
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="aarch64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(1000, data["workloads"]["parse_typed"]["marker"]),
                ),
                contextlib.redirect_stderr(errors),
            ):
                status = ceilings.main(
                    ["--binary", str(binary), "--ceilings", str(path)]
                )
            self.assertEqual(status, 1)
            self.assertIn("baseline toolchain", errors.getvalue())

    def test_check_fails_when_environment_has_no_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry(environment=OTHER_ENVIRONMENT)
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            errors = io.StringIO()
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="aarch64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                contextlib.redirect_stderr(errors),
            ):
                status = ceilings.main(
                    ["--binary", str(binary), "--ceilings", str(path)]
                )
            self.assertEqual(status, 1)
            self.assertIn(
                "no aarch64 baseline for current environment", errors.getvalue()
            )

    def test_check_fails_when_ledger_marker_changes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            data = minimal_ceilings()
            data["workloads"]["parse_typed"]["baselines"]["aarch64"] = [
                baseline_entry()
            ]
            path = self.write_ceilings(directory, data)
            binary = Path(directory) / "bench"
            binary.write_text("", encoding="utf-8")
            shim = Path(directory) / "shim.so"
            shim.write_text("", encoding="utf-8")
            errors = io.StringIO()
            with (
                mock.patch.object(ceilings, "check_toolchain"),
                mock.patch.object(
                    ceilings, "normalize_architecture", return_value="aarch64"
                ),
                mock.patch.object(
                    ceilings, "current_environment", return_value=ENVIRONMENT
                ),
                mock.patch.object(ceilings, "build_random_shim", return_value=shim),
                mock.patch.object(
                    ceilings,
                    "measure_workload",
                    return_value=(1000, "CALLGRIND_WORKLOAD name=parse_typed parses=1"),
                ),
                contextlib.redirect_stderr(errors),
            ):
                status = ceilings.main(
                    ["--binary", str(binary), "--ceilings", str(path)]
                )
            self.assertEqual(status, 1)
            self.assertIn("workload ledger changed", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
