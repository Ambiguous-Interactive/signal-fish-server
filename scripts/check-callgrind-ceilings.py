#!/usr/bin/env python3
"""Enforce deterministic Callgrind instruction-count ceilings (#2181).

Each workload runs the production parse or relay path over one frozen input in
one thread. Valgrind Callgrind collects instructions only inside the named
measurement function. The same binary and input must report the same count on
repeated runs and stay below the checked-in ceiling for the current
architecture.

Callgrind counts depend on the pinned toolchain, optimization profile, and
architecture. The `[profile.callgrind]` build keeps release codegen and symbols
without DWARF line data. A deterministic `getrandom` shim pins randomized hash
seeds so map probe order cannot move the instruction count. See the Callgrind
section in docs/development.md for the refresh procedure and failure meaning.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Mapping, cast

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_CEILINGS = ROOT / "benches/fixtures/callgrind_ceilings.json"
EXPECTED_SCHEMA = 1
EXPECTED_PROFILE = "callgrind"
BENCH_TARGET = "relay_instruction_counts"
DEFAULT_RUNS = 2

SUMMARY_PATTERN = re.compile(r"^summary:\s*(\d+)\s*$", re.MULTILINE)
FUNCTION_PATTERN = re.compile(r"^fn=\((\d+)\)(?:\s+(.*))?$")
CALLED_FUNCTION_PATTERN = re.compile(r"^cfn=\((\d+)\)(?:\s+(.*))?$")
POSITION_OR_COST = re.compile(r"^(?:[+-]?\d+|\*)$")
MARKER_PREFIX = "CALLGRIND_WORKLOAD "
REFRESH_COMMAND = "python3 scripts/check-callgrind-ceilings.py --refresh"
CARGO_ENV_OVERRIDE_EXACT = {
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_INCREMENTAL",
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
}
CARGO_ENV_PINS = {
    "CARGO_PROFILE_CALLGRIND_OPT_LEVEL": "3",
    "CARGO_PROFILE_CALLGRIND_LTO": "thin",
    "CARGO_PROFILE_CALLGRIND_CODEGEN_UNITS": "1",
    "CARGO_PROFILE_CALLGRIND_STRIP": "false",
    "CARGO_PROFILE_CALLGRIND_DEBUG": "0",
    "CARGO_PROFILE_CALLGRIND_INCREMENTAL": "false",
    "CARGO_PROFILE_CALLGRIND_OVERFLOW_CHECKS": "false",
    "CARGO_PROFILE_CALLGRIND_DEBUG_ASSERTIONS": "false",
    "RUSTFLAGS": "",
    "CARGO_ENCODED_RUSTFLAGS": "",
    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "",
    "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "",
}

RANDOM_SHIM_SOURCE = """\
#include <stddef.h>
#include <string.h>
#include <sys/types.h>

ssize_t getrandom(void *buffer, size_t length, unsigned int flags) {
    (void)flags;
    if (length != 0) {
        memset(buffer, 0x5a, length);
    }
    return (ssize_t)length;
}
"""


class CeilingError(Exception):
    """A gate failure with an operator-facing explanation."""


def normalize_architecture(machine: str) -> str:
    normalized = machine.strip().lower()
    if normalized in {"aarch64", "arm64"}:
        return "aarch64"
    if normalized in {"x86_64", "amd64"}:
        return "x86_64"
    raise CeilingError(
        f"unsupported architecture {machine!r}; ceilings exist for aarch64 and x86_64. "
        f"Measure a new baseline on that host, then add it to {DEFAULT_CEILINGS.relative_to(ROOT)}."
    )


def current_libc() -> str:
    libc, version = platform.libc_ver()
    if not libc or not version:
        raise CeilingError(
            "could not determine the current libc name and version for Callgrind ceilings"
        )
    return f"{libc} {version}"


def current_valgrind_version() -> str:
    valgrind = shutil.which("valgrind")
    if valgrind is None:
        raise CeilingError(
            "valgrind is not on PATH. Install it (Debian/Ubuntu: `sudo apt-get install valgrind`)."
        )
    result = subprocess.run(
        [valgrind, "--version"],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        raise CeilingError(f"valgrind --version failed: {result.stderr.strip()}")
    version = result.stdout.strip()
    if version.startswith("valgrind-"):
        version = version.removeprefix("valgrind-")
    if not version:
        raise CeilingError("valgrind --version returned no version")
    return version


def current_environment() -> dict[str, str]:
    return {
        "libc": current_libc(),
        "valgrind": current_valgrind_version(),
    }


def parse_callgrind_summary(text: str, workload: str) -> int:
    matches = SUMMARY_PATTERN.findall(text)
    if len(matches) != 1:
        raise CeilingError(
            f"{workload}: Callgrind output must have exactly one summary line, found {len(matches)}"
        )
    instructions = int(matches[0])
    if instructions <= 0:
        raise CeilingError(
            f"{workload}: Callgrind collected no instructions; the toggle function did not run "
            "the production workload"
        )
    return instructions


def _cost_value(line: str) -> int | None:
    parts = line.split()
    if (
        len(parts) >= 2
        and parts[-1].isdigit()
        and all(POSITION_OR_COST.match(part) for part in parts[:-1])
    ):
        return int(parts[-1])
    return None


def function_call_cost(text: str, symbol: str) -> tuple[int, int]:
    """Return (call count, inclusive instructions) for exact function calls."""
    names: dict[str, str] = {}
    called = ""
    pending_calls = 0
    pending_symbol = ""
    skip_call_cost = False
    total_calls = 0
    total_cost = 0
    for raw in text.splitlines():
        line = raw.strip()
        match = FUNCTION_PATTERN.match(line)
        if match:
            identifier, name = match.group(1), match.group(2)
            if name:
                names[identifier] = name
            called = ""
            skip_call_cost = False
            continue
        call_match = CALLED_FUNCTION_PATTERN.match(line)
        if call_match:
            identifier, name = call_match.group(1), call_match.group(2)
            if name:
                names[identifier] = name
            called = names.get(identifier, "")
            skip_call_cost = False
            continue
        if line.startswith("calls="):
            if called == symbol:
                fields = line.split()
                count_text = fields[0].split("=", 1)[1] if fields else ""
                pending_calls = int(count_text) if count_text.isdigit() else 0
                pending_symbol = called
                skip_call_cost = True
            else:
                pending_calls = 0
                pending_symbol = ""
                skip_call_cost = bool(called)
            called = ""
            continue
        if skip_call_cost:
            skip_call_cost = False
            value = _cost_value(line)
            if value is not None and pending_symbol == symbol:
                total_calls += pending_calls
                total_cost += value
            pending_calls = 0
            pending_symbol = ""
            continue
    return total_calls, total_cost


def load_ceilings(path: Path) -> dict[str, Any]:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise CeilingError(f"missing Callgrind ceiling file: {path}") from error
    except json.JSONDecodeError as error:
        raise CeilingError(f"invalid JSON in {path}: {error}") from error
    if not isinstance(data, dict):
        raise CeilingError(f"{path}: top level must be an object")
    if data.get("schema") != EXPECTED_SCHEMA:
        raise CeilingError(
            f"{path}: schema must be {EXPECTED_SCHEMA}, found {data.get('schema')!r}"
        )
    if data.get("profile") != EXPECTED_PROFILE:
        raise CeilingError(
            f"{path}: profile must be {EXPECTED_PROFILE!r}, found {data.get('profile')!r}"
        )
    toolchain = data.get("toolchain")
    if not isinstance(toolchain, str) or not toolchain:
        raise CeilingError(f"{path}: toolchain must be a non-empty string")
    margin = data.get("margin_percent")
    if not isinstance(margin, int) or isinstance(margin, bool) or margin < 0:
        raise CeilingError(f"{path}: margin_percent must be a non-negative integer")
    workloads = data.get("workloads")
    if not isinstance(workloads, dict) or not workloads:
        raise CeilingError(f"{path}: workloads must be a non-empty object")
    for name, entry in workloads.items():
        if not isinstance(name, str) or not name:
            raise CeilingError(f"{path}: workload names must be non-empty strings")
        if not isinstance(entry, dict):
            raise CeilingError(f"{path}: workload {name} must be an object")
        function = entry.get("function")
        if not isinstance(function, str) or not function:
            raise CeilingError(
                f"{path}: workload {name} needs a non-empty function string"
            )
        marker = entry.get("marker")
        if not isinstance(marker, str) or not marker.startswith(MARKER_PREFIX):
            raise CeilingError(
                f"{path}: workload {name} needs a marker starting with {MARKER_PREFIX!r}"
            )
        baselines = entry.get("baselines")
        if not isinstance(baselines, dict):
            raise CeilingError(f"{path}: workload {name} needs a baselines object")
        for arch, entries in baselines.items():
            if arch not in {"aarch64", "x86_64"}:
                raise CeilingError(f"{path}: unknown baseline architecture {arch!r}")
            if not isinstance(entries, list) or not entries:
                raise CeilingError(
                    f"{path}: {name}.{arch} must be a non-empty baseline list"
                )
            environments: set[tuple[str, str]] = set()
            for values in entries:
                if not isinstance(values, dict):
                    raise CeilingError(f"{path}: {name}.{arch} entries must be objects")
                environment = values.get("environment")
                if (
                    not isinstance(environment, dict)
                    or set(environment) != {"libc", "valgrind"}
                    or not all(
                        isinstance(value, str) and value
                        for value in environment.values()
                    )
                ):
                    raise CeilingError(
                        f"{path}: {name}.{arch} needs an environment with libc and valgrind"
                    )
                environment_key = (environment["libc"], environment["valgrind"])
                if environment_key in environments:
                    raise CeilingError(
                        f"{path}: {name}.{arch} has duplicate environment {environment_key}"
                    )
                environments.add(environment_key)
                baseline = values.get("baseline_ir")
                ceiling = values.get("ceiling_ir")
                baseline_toolchain = values.get("toolchain")
                if (
                    not isinstance(baseline, int)
                    or isinstance(baseline, bool)
                    or baseline <= 0
                    or not isinstance(ceiling, int)
                    or isinstance(ceiling, bool)
                    or not isinstance(baseline_toolchain, str)
                    or not baseline_toolchain
                ):
                    raise CeilingError(
                        f"{path}: {name}.{arch} needs positive integer baseline_ir, integer "
                        "ceiling_ir, and a non-empty toolchain"
                    )
                expected_ceiling = ceiling_for(baseline, margin)
                if ceiling != expected_ceiling:
                    raise CeilingError(
                        f"{path}: {name}.{arch} ceiling_ir must be {expected_ceiling} "
                        f"(baseline_ir {baseline} with margin_percent {margin}), found {ceiling}"
                    )
    return data


def select_baseline(
    name: str,
    entry: dict[str, Any],
    architecture: str,
    environment: dict[str, str],
    ceilings_path: Path,
) -> dict[str, Any]:
    entries = entry["baselines"].get(architecture, [])
    matches = [values for values in entries if values["environment"] == environment]
    if len(matches) == 1:
        return cast(dict[str, Any], matches[0])
    available = ", ".join(
        f"{values['environment']['libc']} / valgrind {values['environment']['valgrind']}"
        for values in entries
    )
    raise CeilingError(
        f"{name}: no {architecture} baseline for current environment "
        f"{environment['libc']} / valgrind {environment['valgrind']}. "
        f"Available: {available or 'none'}. Add or refresh a matching entry in "
        f"{ceilings_path} on this environment."
    )


def check_toolchain(expected: str) -> None:
    rustc = shutil.which("rustc")
    if rustc is None:
        raise CeilingError("rustc is not on PATH; install the pinned Rust toolchain")
    result = subprocess.run(
        [rustc, "--version"],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        raise CeilingError(f"rustc --version failed: {result.stderr.strip()}")
    parts = result.stdout.split()
    actual = parts[1] if len(parts) >= 2 else result.stdout.strip()
    if actual != expected:
        raise CeilingError(
            f"rustc {actual} does not match ceiling toolchain {expected}. Use the pinned "
            "toolchain, or update the ceiling toolchain field and test pin before refreshing."
        )


def render_cargo_diagnostics(stdout: str) -> str:
    rendered: list[str] = []
    for line in stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("reason") != "compiler-message":
            continue
        diagnostic = message.get("message", {})
        if diagnostic.get("level") not in {"error", "warning"}:
            continue
        text = diagnostic.get("rendered") or diagnostic.get("message")
        if isinstance(text, str) and text:
            rendered.append(text)
    return "".join(rendered)


def cargo_build_environment(base: Mapping[str, str]) -> dict[str, str]:
    cleaned: dict[str, str] = {}
    for key, value in base.items():
        if key in CARGO_ENV_OVERRIDE_EXACT:
            continue
        if key.startswith(("CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_UNSTABLE_")):
            continue
        if key.startswith("CARGO_TARGET_") and key.endswith(
            ("_RUSTFLAGS", "_LINKER", "_RUSTC", "_RUNNER", "_WRAPPER")
        ):
            continue
        cleaned[key] = value
    cleaned.update(CARGO_ENV_PINS)
    return cleaned


def build_bench() -> Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        raise CeilingError("cargo is not on PATH; install the pinned Rust toolchain")
    command = [
        cargo,
        "bench",
        "--locked",
        "--profile",
        EXPECTED_PROFILE,
        "--bench",
        BENCH_TARGET,
        "--features",
        "allocation-tracking",
        "--no-run",
        "--message-format=json",
    ]
    result = subprocess.run(
        command,
        cwd=ROOT,
        env=cargo_build_environment(os.environ),
        text=True,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        diagnostics = render_cargo_diagnostics(result.stdout)
        detail = "\n".join(
            part for part in (diagnostics.strip(), result.stderr.strip()) if part
        )
        raise CeilingError(
            f"failed to build the Callgrind benchmark:\n{detail[-8000:]}"
        )
    for line in result.stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (
            message.get("reason") == "compiler-artifact"
            and message.get("target", {}).get("name") == BENCH_TARGET
            and message.get("executable")
        ):
            return Path(message["executable"])
    raise CeilingError(
        f"cargo did not report an executable for bench target {BENCH_TARGET}"
    )


def build_random_shim(directory: Path) -> Path:
    source = directory / "callgrind_deterministic_getrandom.c"
    output = directory / "callgrind_deterministic_getrandom.so"
    source.write_text(RANDOM_SHIM_SOURCE, encoding="utf-8")
    compiler = shlex.split(os.environ.get("CC", "cc"))
    if not compiler or shutil.which(compiler[0]) is None:
        raise CeilingError(
            f"C compiler {compiler[0] if compiler else 'cc'!r} is not on PATH; set CC to a C compiler"
        )
    result = subprocess.run(
        [*compiler, "-shared", "-fPIC", "-O2", str(source), "-o", str(output)],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        raise CeilingError(
            f"failed to build the getrandom shim:\n{result.stderr.strip()}"
        )
    return output


def validate_marker(stdout: str, workload: str) -> str:
    markers = [
        line.strip()
        for line in stdout.splitlines()
        if line.strip().startswith(MARKER_PREFIX)
    ]
    if len(markers) != 1:
        raise CeilingError(
            f"{workload}: expected exactly one {MARKER_PREFIX.strip()} line, found {len(markers)}"
        )
    marker = markers[0]
    fields = marker[len(MARKER_PREFIX) :].split()
    if f"name={workload}" not in fields:
        raise CeilingError(
            f"{workload}: workload marker does not name this workload: {marker}"
        )
    if len(fields) < 2 or any("=" not in field for field in fields):
        raise CeilingError(
            f"{workload}: workload marker has no ledger fields: {marker}"
        )
    return marker


def valgrind_command(
    valgrind: str,
    binary: Path,
    workload: str,
    output: Path,
) -> list[str]:
    return [
        valgrind,
        "--command-line-only=yes",
        "--tool=callgrind",
        f"--callgrind-out-file={output}",
        str(binary),
        workload,
    ]


def run_valgrind_once(
    binary: Path,
    workload: str,
    function: str,
    shim: Path,
    keep_directory: Path | None,
    run_index: int,
) -> tuple[int, str]:
    valgrind = shutil.which("valgrind")
    if valgrind is None:
        raise CeilingError(
            "valgrind is not on PATH. Install it (Debian/Ubuntu: `sudo apt-get install valgrind`)."
        )
    with tempfile.TemporaryDirectory(prefix="callgrind-") as temporary:
        if keep_directory is not None:
            keep_directory.mkdir(parents=True, exist_ok=True)
            output = keep_directory / f"{workload}.run{run_index}.callgrind"
        else:
            output = Path(temporary) / "callgrind.out"
        env = os.environ.copy()
        existing_preload = env.get("LD_PRELOAD")
        env["LD_PRELOAD"] = (
            str(shim) if not existing_preload else f"{shim}:{existing_preload}"
        )
        command = valgrind_command(valgrind, binary, workload, output)
        result = subprocess.run(
            command,
            cwd=ROOT,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        if result.returncode != 0:
            raise CeilingError(
                f"{workload}: Callgrind run exited {result.returncode}:\n{result.stderr.strip()[-4000:]}"
            )
        marker = validate_marker(result.stdout, workload)
        try:
            callgrind_output = output.read_text(encoding="utf-8", errors="replace")
        except FileNotFoundError as error:
            raise CeilingError(
                f"{workload}: Callgrind did not write its output file; check the Valgrind command"
            ) from error
        parse_callgrind_summary(callgrind_output, workload)
        calls, instructions = function_call_cost(callgrind_output, function)
        if calls != 1 or instructions <= 0:
            raise CeilingError(
                f"{workload}: expected exactly one complete Callgrind call to {function}, "
                f"found calls={calls}, inclusive_ir={instructions}"
            )
        return instructions, marker


def measure_workload(
    binary: Path,
    shim: Path,
    workload: str,
    function: str,
    runs: int,
    keep_directory: Path | None,
) -> tuple[int, str]:
    measurements: list[int] = []
    markers: list[str] = []
    for run_index in range(1, runs + 1):
        instructions, marker = run_valgrind_once(
            binary, workload, function, shim, keep_directory, run_index
        )
        measurements.append(instructions)
        markers.append(marker)
    if len(set(markers)) != 1:
        raise CeilingError(
            f"{workload}: workload ledger changed between repeated runs: {markers}"
        )
    if len(set(measurements)) != 1:
        raise CeilingError(
            f"{workload}: repeated Callgrind instruction counts differ: {measurements}; "
            "the fixture is not deterministic on this binary and input"
        )
    return measurements[0], markers[0]


def ceiling_for(baseline: int, margin_percent: int) -> int:
    return math.ceil(baseline * (100 + margin_percent) / 100)


def assert_within_ceiling(
    workload: str,
    arch: str,
    instructions: int,
    baseline: int,
    ceiling: int,
) -> None:
    if instructions <= ceiling:
        return
    over_baseline = (instructions - baseline) * 100 / baseline
    over_ceiling = (instructions - ceiling) * 100 / ceiling
    raise CeilingError(
        f"{workload} ({arch}) used {instructions:,} instructions; ceiling is {ceiling:,} "
        f"({over_ceiling:.1f}% over ceiling, {over_baseline:.1f}% over baseline {baseline:,}). "
        "A measured production path regressed. Confirm the source change, then refresh the "
        f"baseline only for intended movement with `{REFRESH_COMMAND}`."
    )


def parse_arguments(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        help="prebuilt relay_instruction_counts executable; skips the Cargo build",
    )
    parser.add_argument(
        "--ceilings",
        type=Path,
        default=DEFAULT_CEILINGS,
        help=f"ceiling JSON file (default: {DEFAULT_CEILINGS.relative_to(ROOT)})",
    )
    parser.add_argument(
        "--runs",
        type=int,
        default=DEFAULT_RUNS,
        help=f"repeated Callgrind runs per workload (default: {DEFAULT_RUNS}, minimum 2)",
    )
    parser.add_argument(
        "--refresh",
        action="store_true",
        help="replace the current architecture baseline and ceiling with measured counts",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        help="measure only this workload (repeatable)",
    )
    parser.add_argument(
        "--keep-callgrind",
        type=Path,
        help="directory for retained Callgrind output files",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    arguments = parse_arguments(argv)
    if arguments.runs < 2:
        print(
            "error: --runs must be at least 2 so determinism is checked",
            file=sys.stderr,
        )
        return 2
    try:
        if arguments.refresh and arguments.binary is not None:
            raise CeilingError(
                "--refresh builds from the current checkout and cannot be combined with --binary"
            )
        ceilings = load_ceilings(arguments.ceilings)
        check_toolchain(ceilings["toolchain"])
        architecture = normalize_architecture(platform.machine())
        environment = current_environment()
        workloads: dict[str, Any] = ceilings["workloads"]
        if arguments.only:
            unknown = [name for name in arguments.only if name not in workloads]
            if unknown:
                raise CeilingError(f"unknown workload(s): {', '.join(unknown)}")
            selected = [(name, workloads[name]) for name in arguments.only]
        else:
            selected = list(workloads.items())
        binary = (
            arguments.binary.resolve()
            if arguments.binary is not None
            else build_bench()
        )
        if not binary.is_file():
            raise CeilingError(f"benchmark binary does not exist: {binary}")
        keep_directory = (
            arguments.keep_callgrind.resolve()
            if arguments.keep_callgrind is not None
            else None
        )
        if keep_directory is not None:
            keep_directory.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="callgrind-shim-") as shim_directory:
            shim = build_random_shim(Path(shim_directory))
            for name, entry in selected:
                selected_baseline = (
                    None
                    if arguments.refresh
                    else select_baseline(
                        name, entry, architecture, environment, arguments.ceilings
                    )
                )
                instructions, marker = measure_workload(
                    binary,
                    shim,
                    name,
                    entry["function"],
                    arguments.runs,
                    keep_directory,
                )
                marker_changed = entry["marker"] != marker
                if marker_changed:
                    if arguments.refresh:
                        entry["marker"] = marker
                    else:
                        raise CeilingError(
                            f"{name}: workload ledger changed:\n"
                            f"  expected: {entry['marker']}\n"
                            f"  observed: {marker}"
                        )
                if arguments.refresh:
                    ceiling = ceiling_for(instructions, ceilings["margin_percent"])
                    refreshed_entry = {
                        "environment": environment,
                        "toolchain": ceilings["toolchain"],
                        "baseline_ir": instructions,
                        "ceiling_ir": ceiling,
                    }
                    if marker_changed:
                        entry["baselines"] = {architecture: [refreshed_entry]}
                    else:
                        updated_baselines: dict[str, Any] = {}
                        for arch, entries in entry["baselines"].items():
                            kept = [
                                values
                                for values in entries
                                if values["toolchain"] == ceilings["toolchain"]
                            ]
                            if arch == architecture:
                                kept = [
                                    values
                                    for values in kept
                                    if values["environment"] != environment
                                ]
                                kept.append(refreshed_entry)
                            if kept:
                                updated_baselines[arch] = kept
                        if architecture not in updated_baselines:
                            updated_baselines[architecture] = [refreshed_entry]
                        entry["baselines"] = updated_baselines
                    print(
                        f"{name} ({architecture}): baseline {instructions:,} Ir, "
                        f"ceiling {ceiling:,} Ir"
                    )
                    continue
                values = selected_baseline
                assert values is not None
                if values["toolchain"] != ceilings["toolchain"]:
                    raise CeilingError(
                        f"{name}: {architecture} baseline toolchain {values['toolchain']!r} "
                        f"does not match declared toolchain {ceilings['toolchain']!r}; refresh "
                        "this architecture before checking"
                    )
                assert_within_ceiling(
                    name,
                    architecture,
                    instructions,
                    values["baseline_ir"],
                    values["ceiling_ir"],
                )
                print(
                    f"{name} ({architecture}): {instructions:,} / {values['ceiling_ir']:,} Ir "
                    f"(baseline {values['baseline_ir']:,})"
                )
        if arguments.refresh:
            arguments.ceilings.write_text(
                json.dumps(ceilings, indent=2) + "\n", encoding="utf-8"
            )
            print(f"Updated {arguments.ceilings}")
        else:
            print(
                f"All {len(selected)} Callgrind instruction ceilings pass on {architecture} "
                f"from {binary}."
            )
    except CeilingError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
