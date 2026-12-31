#!/usr/bin/env python3
"""Run one disjoint partition of the compiled Miri library test list."""

import argparse
import json
import re
import subprocess
from pathlib import Path

MIRI_TEST_FLAGS = ("miri", "test", "--locked", "--lib", "--no-fail-fast")


def valid_module_path(module):
    """Accept complete Rust identifier paths without substring syntax."""
    return (
        re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]*(?:::[a-zA-Z_][a-zA-Z0-9_]*)*", module)
        is not None
    )


def matches_filter(name, path):
    """Match a test path or a descendant path at a module segment boundary."""
    return name == path or name.startswith(path + "::")


def listed_tests(output):
    """Read libtest records without treating its summary as a test name."""
    names = [
        line.removesuffix(": test")
        for line in output.splitlines()
        if line.endswith(": test")
    ]
    if not names or len(names) != len(set(names)):
        raise ValueError("Miri test listing is empty or contains duplicate names")
    if any(
        "::" not in name or any(character.isspace() for character in name)
        for name in names
    ):
        raise ValueError("Miri test listing contains an invalid test path")
    return sorted(names)


def select_tests(names, modules, exclude_modules=()):
    """Match qualified module or exact test paths, then subtract exclusions."""
    if not modules or len(modules) != len(set(modules)):
        raise ValueError("Miri modules must be nonempty and unique")
    if len(exclude_modules) != len(set(exclude_modules)):
        raise ValueError("Miri excluded modules must be unique")
    if any(not valid_module_path(module) for module in [*modules, *exclude_modules]):
        raise ValueError("Miri modules must be qualified Rust identifier paths")
    if any(
        not any(excluded.startswith(module + "::") for module in modules)
        for excluded in exclude_modules
    ):
        raise ValueError("Miri exclusions must be descendants of an included module")
    selected = [
        name
        for name in names
        if any(matches_filter(name, module) for module in modules)
        and not any(matches_filter(name, module) for module in exclude_modules)
    ]
    if not selected:
        raise ValueError("Miri lane selects no listed tests")
    return selected


def run_lane(toolchain, modules, manifest, exclude_modules=()):
    """Preserve listing and analyzer failures; record per-test time under the exact-name mode."""
    command = ["cargo", f"+{toolchain}", *MIRI_TEST_FLAGS, "--"]
    timing = ["-Z", "unstable-options", "--report-time"]
    listing = subprocess.run(
        [*command, "--list"], text=True, stdout=subprocess.PIPE, check=False
    )
    if listing.returncode:
        print(listing.stdout, end="", flush=True)
        return listing.returncode
    names = listed_tests(listing.stdout)
    selected = select_tests(names, modules, exclude_modules)
    manifest.write_text(
        json.dumps(
            {
                "toolchain": toolchain,
                "modules": modules,
                "exclude_modules": list(exclude_modules),
                "listed_count": len(names),
                "selected_count": len(selected),
                "tests": selected,
                "module_counts": {
                    module: sum(matches_filter(name, module) for name in selected)
                    for module in modules
                },
            },
            indent=2,
        )
        + "\n"
    )
    print(
        f"Miri selects {len(selected)} of {len(names)} listed tests for {', '.join(modules)}",
        flush=True,
    )
    # Keep the exact selection and preserve each test's elapsed time in the
    # retained lane log so a near-limit lane can be attributed by test.
    return subprocess.run(
        [*command, "--exact", *selected, *timing], check=False
    ).returncode


def main():
    """Select modules from the workflow matrix and retain their exact test paths."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", required=True)
    parser.add_argument("--modules", nargs="+", required=True)
    parser.add_argument("--exclude-modules", nargs="*", default=[])
    parser.add_argument(
        "--manifest", type=Path, default=Path("miri-selected-tests.json")
    )
    args = parser.parse_args()
    return run_lane(args.toolchain, args.modules, args.manifest, args.exclude_modules)


if __name__ == "__main__":
    raise SystemExit(main())
