#!/usr/bin/env python3
"""Signal Fish Server - npm audit gate.

Fails on any npm audit advisory that is not explicitly accepted for the
audited npm graph. This mirrors deny.toml's documented advisory ignore for the
npm graphs in this repository (browser reference client, encoding study).

Each graph has its own allowlist because each graph resolves its own tree. An
accepted entry must still be reported by `npm audit` for its graph; when an
advisory disappears, the stale entry fails the gate until it is removed.

The registry's advisory bulk endpoint can answer 503 under load. Attempts that
do not produce a usable report are treated as transient and retried with
backoff. A usable report has a top-level object with a `vulnerabilities`
object and is authoritative whether npm exits 0 (clean) or 1 (findings);
usable reports are never retried so a real finding cannot be swallowed behind
a retry loop (issue #601). Unusable output fails closed even when npm exits 0
(issue #2192).

The shell entrypoint ``scripts/npm-audit-gate.sh`` keeps the public interface:

    bash scripts/npm-audit-gate.sh browser
    bash scripts/npm-audit-gate.sh encoding

Exit codes:
    0 = every reported advisory is accepted and every entry still applies
    1 = unaccepted advisory, stale allowlist entry, or audit failure
    2 = npm unavailable, invalid usage, or missing package.json
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Sequence

PROGRAM = "scripts/npm-audit-gate.sh"
MAX_ATTEMPTS = 3
RETRY_BASE_SECONDS = 15
GHSA_PATTERN = re.compile(r"GHSA-[A-Za-z0-9-]+")

# Per-graph advisories accepted as unfixable. One GHSA id per entry with a
# justification and a revisit date, in the same spirit as deny.toml's
# [advisories] ignore. Keep entries in a tuple: the gate iterates them in a
# stable order, and a stale entry that npm no longer reports fails the gate.
BROWSER_ALLOWED_ADVISORIES: tuple[str, ...] = ()
ENCODING_ALLOWED_ADVISORIES: tuple[str, ...] = ()


def print_usage() -> None:
    """Print the command-line usage message to stderr."""
    print(f"Usage: {PROGRAM} [browser|encoding]", file=sys.stderr)


def repository_root() -> Path:
    """Return the Git worktree root, or the current directory outside Git."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError:
        return Path.cwd()
    if result.returncode != 0:
        return Path.cwd()
    root = result.stdout.rstrip("\r\n")
    return Path(root) if root else Path.cwd()


def reject_json_constant(value: str) -> None:
    """Reject non-standard JSON constants such as NaN and Infinity."""
    raise ValueError(f"invalid JSON constant: {value}")


def report_has_valid_shape(report: dict[str, object]) -> bool:
    """Require every vulnerability entry and via container to match the audit schema."""
    vulnerabilities = report.get("vulnerabilities")
    if not isinstance(vulnerabilities, dict):
        return False
    for vulnerability in vulnerabilities.values():
        if not isinstance(vulnerability, dict):
            return False
        via_entries = vulnerability.get("via")
        if not isinstance(via_entries, list) or not via_entries:
            return False
        for entry in via_entries:
            if isinstance(entry, str):
                if not entry:
                    return False
                continue
            if not isinstance(entry, dict):
                return False
            url = entry.get("url")
            if not isinstance(url, str) or GHSA_PATTERN.search(url) is None:
                return False
    return True


def parse_audit_report(raw: str) -> dict[str, object] | None:
    """Return a usable npm audit report, or None when the output is not one."""
    try:
        payload: object = json.loads(raw, parse_constant=reject_json_constant)
    except (json.JSONDecodeError, ValueError, RecursionError):
        return None
    if not isinstance(payload, dict):
        return None
    if not report_has_valid_shape(payload):
        return None
    return payload


def run_npm_audit(
    npm_executable: str, graph_dir: Path
) -> tuple[dict[str, object] | None, str]:
    """Run `npm audit --json` with bounded retries and return report and stderr."""
    last_stderr = ""
    for attempt in range(1, MAX_ATTEMPTS + 1):
        try:
            completed = subprocess.run(
                [npm_executable, "audit", "--json"],
                cwd=graph_dir,
                check=False,
                capture_output=True,
                encoding="utf-8",
                errors="replace",
            )
            stdout = completed.stdout
            last_stderr = completed.stderr
        except OSError as error:
            stdout = ""
            last_stderr = str(error)
        report = parse_audit_report(stdout)
        if report is not None:
            return report, last_stderr
        if attempt < MAX_ATTEMPTS:
            print(
                f"audit attempt {attempt} did not produce a report; retrying after backoff",
                file=sys.stderr,
            )
            time.sleep(attempt * RETRY_BASE_SECONDS)
    return None, last_stderr


def first_nonempty_string(*values: object, default: str = "") -> str:
    """Return the first non-empty string value, matching JavaScript `||`."""
    for value in values:
        if isinstance(value, str) and value:
            return value
    return default


def extract_advisories(report: dict[str, object]) -> dict[str, dict[str, str]]:
    """Extract unique GHSA advisories in report order."""
    advisories: dict[str, dict[str, str]] = {}
    vulnerabilities = report.get("vulnerabilities")
    if not isinstance(vulnerabilities, dict):
        return advisories
    for raw_vulnerability in vulnerabilities.values():
        if not isinstance(raw_vulnerability, dict):
            continue
        via_entries = raw_vulnerability.get("via")
        if not isinstance(via_entries, list):
            continue
        for via in via_entries:
            if not isinstance(via, dict):
                continue
            url = via.get("url")
            if not isinstance(url, str):
                continue
            match = GHSA_PATTERN.search(url)
            if match is None:
                continue
            advisory_id = match.group(0)
            advisories[advisory_id] = {
                "id": advisory_id,
                "package": first_nonempty_string(
                    via.get("name"), raw_vulnerability.get("name")
                ),
                "severity": first_nonempty_string(
                    via.get("severity"),
                    raw_vulnerability.get("severity"),
                    default="unknown",
                ),
                "title": first_nonempty_string(via.get("title")),
                "url": url,
            }
    return advisories


def main(argv: Sequence[str] | None = None) -> int:
    """Run the npm audit gate for one graph and return its exit code."""
    arguments = list(sys.argv[1:] if argv is None else argv)
    if len(arguments) > 1:
        print_usage()
        return 2
    graph = arguments[0] if arguments else ""
    if graph == "browser":
        allowed_advisories = BROWSER_ALLOWED_ADVISORIES
        graph_dir = repository_root() / "clients" / "browser"
    elif graph == "encoding":
        allowed_advisories = ENCODING_ALLOWED_ADVISORIES
        graph_dir = repository_root() / "benches" / "encoding" / "typescript"
    else:
        print_usage()
        return 2

    if not (graph_dir / "package.json").is_file():
        print(f"[FAIL] {graph}: no package.json at {graph_dir}", file=sys.stderr)
        return 2
    npm_executable = shutil.which("npm")
    if npm_executable is None:
        print("[FAIL] npm is not installed or not on PATH", file=sys.stderr)
        return 2

    report, stderr = run_npm_audit(npm_executable, graph_dir)
    if report is None:
        print(
            f"[FAIL] {graph}: npm audit failed after {MAX_ATTEMPTS} attempts "
            "without a usable report",
            file=sys.stderr,
        )
        print("--- npm audit stderr (last 20 lines) ---", file=sys.stderr)
        for line in stderr.splitlines()[-20:]:
            print(line, file=sys.stderr)
        return 1

    advisories = extract_advisories(report)
    reported_ids = set(advisories)
    allowed_set = set(allowed_advisories)
    failed = False
    unaccepted = 0
    for advisory_id, advisory in advisories.items():
        accepted = advisory_id in allowed_set
        package = advisory["package"]
        severity = advisory["severity"]
        title = advisory["title"]
        url = advisory["url"]
        if accepted:
            print(
                f"[OK]   {graph}: {advisory_id} ({package}, {severity}): "
                f"accepted advisory - {title}"
            )
            print(f"       {url}")
        else:
            unaccepted += 1
            print(f"[FAIL] {graph}: {advisory_id} ({package}, {severity}): {title}")
            print(f"       {url}")

    for allowed in allowed_advisories:
        if allowed not in reported_ids:
            print(
                f"[FAIL] {graph}: allowlist entry {allowed} is no longer reported "
                "by npm audit; remove it from scripts/npm_audit_gate.py"
            )
            failed = True

    if unaccepted > 0:
        print("")
        print(f"[FAIL] {graph}: {unaccepted} unaccepted npm audit advisory/advisories.")
        print(
            "Resolve by upgrading to a patched version, or - only when no fix exists -"
        )
        print("add a documented entry to that graph's ALLOWED_ADVISORIES list in")
        print("scripts/npm_audit_gate.py with a justification and a revisit date.")
        failed = True

    if not failed:
        print(f"[OK] {graph}: npm audit clean (unaccepted advisories: none)")
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
