#!/usr/bin/env python3
"""Fail closed unless required CI passed on the exact default-branch release commit.

The shell entrypoint ``scripts/check-release-preflight.sh`` keeps the public
interface. This module owns the release preflight policy, GitHub API calls,
diagnostics, and exit codes. Python 3.10 or newer is required.

Each required workflow must pass one of two acceptance legs:

1. Push leg: a completed successful ``push`` run on the default branch at the
   exact release commit.
2. Release pull-request leg: the merged pull request whose squash merge commit
   is the release commit, proven by a completed successful ``pull_request`` run
   at that pull request's head SHA. A squash merge keeps the pull-request run's
   content identical to the release commit's tree, so this leg carries the same
   evidence as the removed post-merge push wave (issue #557) for workflows that
   no longer trigger on push. The leg refuses a multi-parent commit: a merge
   commit's tree can carry manual conflict resolutions that no pull-request run
   ever validated.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from dataclasses import dataclass

REQUIRED_WORKFLOWS = (
    "CI",
    "Documentation Validation",
)
COMMIT_SHA_PATTERN = re.compile(r"^[0-9a-fA-F]{40}$")
TREE_SHA_PATTERN = re.compile(r"^[0-9a-f]{40}$")
WORKFLOW_ID_PATTERN = re.compile(r"^[0-9]+$")
RUN_METADATA_JQ = (
    ".workflow_runs[0] // empty | "
    "[.event, .head_branch, .head_sha, .status, .conclusion] | @tsv"
)


def require_value(name: str, value: str) -> None:
    """Exit closed when a required environment variable is empty."""
    if not value:
        print(f"ERROR: {name} is required for release preflight.", file=sys.stderr)
        raise SystemExit(1)


def run_gh_api(arguments: list[str]) -> tuple[bool, str]:
    """Run ``gh api`` and return its success state and newline-trimmed stdout."""
    try:
        result = subprocess.run(
            ["gh", "api", *arguments],
            check=False,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError as error:
        print(f"gh: {error}", file=sys.stderr)
        return False, ""
    if result.stderr:
        sys.stderr.write(result.stderr)
    if result.returncode != 0:
        return False, ""
    return True, result.stdout.rstrip("\n")


@dataclass
class Preflight:
    """Verify required CI runs for one release commit."""

    repo: str
    commit_sha: str
    default_branch: str
    expected_source: str = ""
    release_pr_number: str = ""
    release_pr_head_sha: str = ""
    release_pr_resolution: str = ""
    failed: bool = False

    def gh_api(self, *arguments: str) -> tuple[bool, str]:
        return run_gh_api(list(arguments))

    def resolve_release_pr(self) -> bool:
        """Map the release commit to the merged pull request that produced it."""
        if self.release_pr_number:
            return True
        if self.release_pr_resolution:
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False

        # The pull-request leg's evidence is content identity: only a squash
        # merge (single parent) guarantees the pull-request run's tree equals
        # the release commit's tree. A merge commit can carry manual conflict
        # resolutions no pull-request run ever validated, so refuse it here
        # instead of accepting a weaker proof.
        ok, parents = self.gh_api(
            "--method",
            "GET",
            f"repos/{self.repo}/commits/{self.commit_sha}",
            "--jq",
            ".parents | length",
        )
        if not ok:
            self.release_pr_resolution = (
                f"Could not retrieve commit {self.commit_sha} from GitHub."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False
        try:
            parent_count = int(parents.strip())
        except ValueError:
            self.release_pr_resolution = (
                f"Commit {self.commit_sha} returned a malformed parent count "
                f"'{parents}'; a release commit must be a single-parent squash merge."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False
        if parent_count != 1:
            self.release_pr_resolution = (
                f"Commit {self.commit_sha} has {parent_count} parents; "
                "a release commit must be a single-parent squash merge."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False

        jq_filter = (
            "[.[] | select(.merged_at != null and "
            f'.merge_commit_sha == "{self.commit_sha}")]'
            "[0:2] | .[] | [.number, .head.sha] | @tsv"
        )
        pulls_endpoint = (
            f"repos/{self.repo}/pulls?state=closed"
            f"&base={self.default_branch}&per_page=100"
        )
        ok, matches_output = self.gh_api(
            "--method",
            "GET",
            "--paginate",
            pulls_endpoint,
            "--jq",
            jq_filter,
        )
        if not ok:
            self.release_pr_resolution = (
                "Could not query merged pull requests from GitHub."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False

        matches = [line for line in matches_output.splitlines() if line]
        if not matches:
            self.release_pr_resolution = (
                f"No merged pull request found for commit {self.commit_sha}."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            print(
                "  The release commit must be the squash merge of its release pull "
                "request.",
                file=sys.stderr,
            )
            return False
        if len(matches) > 1:
            self.release_pr_resolution = (
                f"Multiple merged pull requests found for commit {self.commit_sha}."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False

        fields = matches[0].split("\t")
        if len(fields) != 2 or not fields[0] or not fields[1]:
            self.release_pr_resolution = (
                f"Malformed pull-request metadata for commit {self.commit_sha}."
            )
            print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
            return False
        number, head_sha = fields

        if self.expected_source:
            ok, reviewed_tree = self.gh_api(
                "--method",
                "GET",
                f"repos/{self.repo}/git/commits/{head_sha}",
                "--jq",
                ".tree.sha",
            )
            merged_ok = False
            merged_tree = ""
            if ok:
                merged_ok, merged_tree = self.gh_api(
                    "--method",
                    "GET",
                    f"repos/{self.repo}/git/commits/{self.commit_sha}",
                    "--jq",
                    ".tree.sha",
                )
            if (
                not ok
                or not merged_ok
                or not TREE_SHA_PATTERN.fullmatch(reviewed_tree)
                or not TREE_SHA_PATTERN.fullmatch(merged_tree)
                or reviewed_tree != merged_tree
            ):
                self.release_pr_resolution = (
                    "Automated publication requires the squash tree to match PR "
                    f"#{number}."
                )
                print(f"ERROR: {self.release_pr_resolution}", file=sys.stderr)
                return False

        self.release_pr_number = number
        self.release_pr_head_sha = head_sha
        return True

    @staticmethod
    def check_run_metadata(
        workflow: str,
        expected_event: str,
        expected_sha: str,
        expected_branch: str,
        metadata: str,
    ) -> bool:
        """Validate one completed run against the leg's expected identity."""
        first_line = metadata.split("\n", 1)[0]
        fields = first_line.split("\t", 4)
        fields += [""] * (5 - len(fields))
        run_event, run_branch, run_sha, run_status, conclusion = fields
        malformed = (
            "\n" in metadata
            or run_event != expected_event
            or run_sha != expected_sha
            or (expected_branch != "" and run_branch != expected_branch)
            or run_branch == ""
            or run_status != "completed"
            or conclusion == ""
        )
        if malformed:
            print(
                "ERROR: GitHub returned unrelated or malformed run metadata "
                f"for '{workflow}'.",
                file=sys.stderr,
            )
            print(
                f"  event={run_event} branch={run_branch} sha={run_sha} "
                f"status={run_status}",
                file=sys.stderr,
            )
            return False
        if conclusion != "success":
            print(
                f"ERROR: '{workflow}' conclusion is '{conclusion}' "
                "(expected 'success')",
                file=sys.stderr,
            )
            print("  Fix the failing checks before releasing.", file=sys.stderr)
            return False
        return True

    def workflow_ids(self, inventory: str, workflow_name: str) -> list[str]:
        """Return every workflow ID whose inventory name matches exactly."""
        ids: list[str] = []
        for line in inventory.splitlines():
            parts = line.split("\t", 1)
            found_name = parts[0]
            found_id = parts[1] if len(parts) == 2 else ""
            if found_name != workflow_name:
                continue
            if not WORKFLOW_ID_PATTERN.fullmatch(found_id):
                print(
                    f"ERROR: Workflow '{workflow_name}' returned malformed ID "
                    f"'{found_id}'.",
                    file=sys.stderr,
                )
                self.failed = True
                continue
            ids.append(found_id)
        return ids

    def verify_workflow(self, workflow_name: str, inventory: str) -> None:
        """Verify both accepted proof legs for one required workflow."""
        print("")
        print(f"Checking workflow: {workflow_name}")

        workflow_ids = self.workflow_ids(inventory, workflow_name)
        if not workflow_ids:
            print(
                f"ERROR: Workflow '{workflow_name}' not found in repository",
                file=sys.stderr,
            )
            self.failed = True
            return
        if len(workflow_ids) > 1:
            print(
                f"ERROR: Multiple workflows found with name '{workflow_name}'",
                file=sys.stderr,
            )
            for workflow_id in workflow_ids:
                print(f"  ID: {workflow_id}", file=sys.stderr)
            self.failed = True
            return
        workflow_id = workflow_ids[0]

        # Leg 1: an exact push run on the default branch at the release commit.
        ok, run_metadata = self.gh_api(
            "--method",
            "GET",
            f"repos/{self.repo}/actions/workflows/{workflow_id}/runs",
            "-f",
            f"branch={self.default_branch}",
            "-f",
            "event=push",
            "-f",
            f"head_sha={self.commit_sha}",
            "-f",
            "status=completed",
            "-f",
            "per_page=1",
            "--jq",
            RUN_METADATA_JQ,
        )
        if not ok:
            print(
                f"ERROR: Could not retrieve '{workflow_name}' runs from GitHub.",
                file=sys.stderr,
            )
            self.failed = True
            return
        if run_metadata:
            if self.check_run_metadata(
                workflow_name,
                "push",
                self.commit_sha,
                self.default_branch,
                run_metadata,
            ):
                print(
                    f"OK: '{workflow_name}' passed on commit {self.commit_sha}"
                )
            else:
                self.failed = True
            return

        # Leg 2: no push run exists (issue #557 removed the push triggers), so
        # prove this workflow through the merged release pull request.
        if not self.resolve_release_pr():
            self.failed = True
            return
        print(
            f"  No push run found; checking release pull request "
            f"#{self.release_pr_number} (head {self.release_pr_head_sha})."
        )

        ok, run_metadata = self.gh_api(
            "--method",
            "GET",
            f"repos/{self.repo}/actions/workflows/{workflow_id}/runs",
            "-f",
            "event=pull_request",
            "-f",
            f"head_sha={self.release_pr_head_sha}",
            "-f",
            "status=completed",
            "-f",
            "per_page=1",
            "--jq",
            RUN_METADATA_JQ,
        )
        if not ok:
            print(
                f"ERROR: Could not retrieve '{workflow_name}' pull-request runs "
                "from GitHub.",
                file=sys.stderr,
            )
            self.failed = True
            return
        if not run_metadata:
            print(
                f"ERROR: No completed pull-request run found for "
                f"'{workflow_name}' on release pull request "
                f"#{self.release_pr_number} (head {self.release_pr_head_sha}).",
                file=sys.stderr,
            )
            print(
                "  Re-run this workflow on the pull request head commit, or merge "
                "a successor pull request for the release.",
                file=sys.stderr,
            )
            self.failed = True
            return
        if self.check_run_metadata(
            workflow_name,
            "pull_request",
            self.release_pr_head_sha,
            "",
            run_metadata,
        ):
            print(
                f"OK: '{workflow_name}' passed on release pull request "
                f"#{self.release_pr_number} (head {self.release_pr_head_sha})"
            )
        else:
            self.failed = True

    def run(self) -> int:
        if self.expected_source and not self.resolve_release_pr():
            return 1

        print(f"Verifying CI status for commit: {self.commit_sha}")

        if len(REQUIRED_WORKFLOWS) != len(set(REQUIRED_WORKFLOWS)):
            print(
                "ERROR: Duplicate required workflow names in REQUIRED_WORKFLOWS.",
                file=sys.stderr,
            )
            return 1

        ok, inventory = self.gh_api(
            "--method",
            "GET",
            "--paginate",
            f"repos/{self.repo}/actions/workflows",
            "-f",
            "per_page=100",
            "--jq",
            ".workflows[] | [.name, .id] | @tsv",
        )
        if not ok:
            print(
                "ERROR: Could not retrieve repository workflows from GitHub.",
                file=sys.stderr,
            )
            return 1

        for workflow_name in REQUIRED_WORKFLOWS:
            self.verify_workflow(workflow_name, inventory)

        print("")
        if self.failed:
            print(
                "RELEASE BLOCKED: Required CI checks have not passed.",
                file=sys.stderr,
            )
            return 1
        print("All required CI checks passed. Proceeding with release.")
        return 0


def main() -> int:
    """Validate the environment, normalize the release SHA, and run preflight."""
    require_value("RELEASE_REPOSITORY", os.environ.get("RELEASE_REPOSITORY", ""))
    require_value("RELEASE_COMMIT_SHA", os.environ.get("RELEASE_COMMIT_SHA", ""))
    require_value(
        "RELEASE_DEFAULT_BRANCH", os.environ.get("RELEASE_DEFAULT_BRANCH", "")
    )

    repository = os.environ["RELEASE_REPOSITORY"]
    raw_commit_sha = os.environ["RELEASE_COMMIT_SHA"]
    default_branch = os.environ["RELEASE_DEFAULT_BRANCH"]

    if not COMMIT_SHA_PATTERN.fullmatch(raw_commit_sha):
        print(
            "ERROR: RELEASE_COMMIT_SHA must be a full 40-character commit SHA, "
            f"got '{raw_commit_sha}'.",
            file=sys.stderr,
        )
        return 1

    preflight = Preflight(
        repo=repository,
        commit_sha=raw_commit_sha.lower(),
        default_branch=default_branch,
        expected_source=os.environ.get("RELEASE_EXPECTED_SOURCE", ""),
    )
    return preflight.run()


if __name__ == "__main__":
    raise SystemExit(main())
