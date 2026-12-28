"""Controls for the scheduled-run issues, without network access."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import report_scheduled_runs as reporter


def run(number, conclusion, status="completed"):
    return {
        "status": status,
        "conclusion": conclusion,
        "created_at": f"2026-12-{number:02}T12:00:00Z",
        "html_url": f"https://example.invalid/runs/{number}",
    }


class FakeGitHub:
    """The issue list and the run history that the reporter reads and writes."""

    def __init__(self, runs):
        self.runs = runs
        self.issues = []
        self.comments = []
        self.writes = 0

    def api(self, path, *, paginate=False, payload=None, method="POST"):
        path = path.removeprefix("repos/owner/repo/")
        if path.startswith("actions/workflows/"):
            runs = self.runs[path.split("/")[2]]
            if isinstance(runs, Exception):
                raise runs
            return {"workflow_runs": runs}
        if payload is None:
            assert paginate and path.startswith("issues?state=open")
            # Two pages: the reporter must read all of them.
            still_open = [issue for issue in self.issues if issue["state"] == "open"]
            return [still_open[:1], still_open[1:]]
        self.writes += 1
        if path == "issues":
            issue = {
                **payload,
                "number": len(self.issues) + 1,
                "state": "open",
                "user": {"login": reporter.AUTHOR},
            }
            self.issues.append(issue)
            return issue
        number, _, comments = path.removeprefix("issues/").partition("/")
        if comments:
            self.comments.append((int(number), payload["body"]))
        else:
            assert method == "PATCH"
            self.issues[int(number) - 1].update(payload)
        return {}

    def report(self):
        with (
            patch.object(reporter, "api", self.api),
            patch.object(reporter, "summary", lambda _: None),
            patch.object(reporter, "scheduled_workflows", lambda _: sorted(self.runs)),
            patch.dict(os.environ, {"GITHUB_REPOSITORY": "owner/repo"}),
        ):
            return reporter.main()

    def states(self):
        return [issue["state"] for issue in self.issues]


class ScheduledRunTests(unittest.TestCase):
    def test_new_failure_repeated_failure_and_recovery_use_one_issue(self):
        github = FakeGitHub(
            {"ci.yml": [run(2, "failure"), run(1, "success")], "a.yml": []}
        )
        self.assertEqual(github.report(), 0)
        self.assertEqual(github.states(), ["open"])
        issue = github.issues[0]
        self.assertIn("ci.yml", issue["title"])
        self.assertIn(
            "https://example.invalid/runs/2 (2026-12-02, `failure`)", issue["body"]
        )
        self.assertIn("in a row: 1, since 2026-12-02", issue["body"])

        writes = github.writes
        github.report()
        self.assertEqual(github.writes, writes, "the same run changes nothing")

        github.runs["ci.yml"].insert(0, run(3, "timed_out"))
        github.report()
        self.assertEqual(github.states(), ["open"])
        self.assertIn("https://example.invalid/runs/3", issue["body"])
        self.assertIn("in a row: 2, since 2026-12-02", issue["body"])
        self.assertEqual(github.comments, [])

        github.runs["ci.yml"].insert(0, run(4, "success"))
        github.report()
        self.assertEqual(github.states(), ["closed"])
        self.assertEqual(
            github.comments, [(1, "Green again: https://example.invalid/runs/4")]
        )

        writes = github.writes
        github.report()
        self.assertEqual(github.writes, writes, "a green workflow changes nothing")

        github.runs["ci.yml"].insert(0, run(5, "failure"))
        github.report()
        self.assertEqual(github.states(), ["closed", "open"])

    def test_only_a_finished_run_with_a_result_counts(self):
        for case, newest, expected in [
            ("running", run(3, None, "in_progress"), ["open"]),
            ("skipped", run(3, "skipped"), ["open"]),
            ("neutral", run(3, "neutral"), ["open"]),
            ("cancelled", run(3, "cancelled"), ["open"]),
            ("invalid workflow", run(3, "startup_failure"), ["open"]),
            ("passed", run(3, "success"), []),
        ]:
            with self.subTest(case):
                github = FakeGitHub({"ci.yml": [newest, run(2, "failure")]})
                github.report()
                self.assertEqual(github.states(), expected)

    def test_a_full_page_of_failures_has_no_exact_count(self):
        body = reporter.failure_body("ci.yml", [run(3, "failure"), run(2, "failure")])
        self.assertIn("in a row: at least 2, since 2026-12-02", body)

    def test_each_workflow_has_its_own_issue(self):
        github = FakeGitHub(
            {"a.yml": [run(1, "failure")], "ci.yml": [run(1, "failure")]}
        )
        github.report()
        github.runs["ci.yml"].insert(0, run(2, "success"))
        github.report()
        self.assertEqual(github.states(), ["open", "closed"])

    def test_an_issue_of_another_author_is_not_changed(self):
        github = FakeGitHub({"ci.yml": [run(1, "success")]})
        github.issues.append(
            {
                "number": 1,
                "state": "open",
                "user": {"login": "someone"},
                "body": reporter.marker("ci.yml"),
            }
        )
        github.report()
        self.assertEqual(github.states(), ["open"])
        self.assertEqual(github.writes, 0)

    def test_one_unreadable_workflow_fails_the_job_after_the_others(self):
        error = subprocess.CalledProcessError(1, "gh")
        github = FakeGitHub({"a.yml": error, "ci.yml": [run(1, "failure")]})
        self.assertEqual(github.report(), 1)
        self.assertEqual(github.states(), ["open"])

    def test_a_cron_line_selects_the_workflow(self):
        with tempfile.TemporaryDirectory() as name:
            directory = Path(name)
            for file, text in [
                ("block.yml", 'on:\n  schedule:\n    - cron: "0 1 * * *"\n'),
                ("split.yaml", "on:\n  schedule:\n    -\n      'cron': '0 1 * * *'\n"),
                ("comment.yml", "on: push\n# - cron: '0 1 * * *'\n"),
                ("notes.md", "- cron: '0 1 * * *'\n"),
            ]:
                (directory / file).write_text(text, encoding="utf-8")
            self.assertEqual(
                reporter.scheduled_workflows(directory), ["block.yml", "split.yaml"]
            )

    def test_the_repository_workflows_are_found(self):
        found = reporter.scheduled_workflows(reporter.WORKFLOWS)
        for workflow in (
            "ci.yml",
            "ci-safety.yml",
            "mutation.yml",
            "scheduled-run-report.yml",
        ):
            self.assertIn(workflow, found)
        self.assertNotIn("actionlint.yml", found)


if __name__ == "__main__":
    unittest.main()
