"""Keep one open issue for each scheduled workflow that fails on main (#2147)."""

import os
import re
import subprocess
import sys
from pathlib import Path

from weekly_release import api, summary

AUTHOR = "github-actions[bot]"
CRON = re.compile(r"^\s*(?:-\s+)?[\"']?cron[\"']?\s*:", re.MULTILINE)
PAGE = 30
WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"


def scheduled_workflows(directory):
    """Every workflow file with a cron line, so a new one needs no list entry."""
    return sorted(
        path.name
        for path in directory.iterdir()
        if path.suffix in (".yml", ".yaml")
        and CRON.search(path.read_text(encoding="utf-8"))
    )


def marker(workflow):
    return f"<!-- scheduled-run: {workflow} -->"


def finished_runs(runs):
    """Newest first. A skipped or neutral run shows neither a pass nor a failure."""
    return [
        run
        for run in runs
        if run["status"] == "completed"
        and run["conclusion"] not in ("skipped", "neutral")
    ]


def failure_body(workflow, runs):
    latest = runs[0]
    streak = next(
        (index for index, run in enumerate(runs) if run["conclusion"] == "success"),
        None,
    )
    failed = runs if streak is None else runs[:streak]
    count = f"at least {len(failed)}" if streak is None else str(len(failed))
    return f"""{marker(workflow)}
The scheduled `{workflow}` workflow fails on `main`. Pull request checks may not show this failure.

- Latest failed run: {latest["html_url"]} ({latest["created_at"][:10]}, `{latest["conclusion"]}`)
- Failed runs in a row: {count}, since {failed[-1]["created_at"][:10]}

`Scheduled Run Report` updates this issue each day. It closes the issue when a scheduled run passes.
"""


def report(repo, workflow, issue):
    """Open, update or close the issue of one workflow. Return what happened."""
    runs = finished_runs(
        api(
            f"repos/{repo}/actions/workflows/{workflow}/runs"
            f"?branch=main&event=schedule&per_page={PAGE}"
        )["workflow_runs"]
    )
    if not runs:
        return "no finished scheduled run"
    if runs[0]["conclusion"] == "success":
        if issue is None:
            return "green"
        path = f"repos/{repo}/issues/{issue['number']}"
        api(f"{path}/comments", payload={"body": f"Green again: {runs[0]['html_url']}"})
        api(
            path,
            payload={"state": "closed", "state_reason": "completed"},
            method="PATCH",
        )
        return f"green again, closed #{issue['number']}"
    body = failure_body(workflow, runs)
    if issue is None:
        created = api(
            f"repos/{repo}/issues",
            payload={
                "title": f"Scheduled workflow fails on main: {workflow}",
                "body": body,
                "labels": ["ci", "automated"],
            },
        )
        return f"failed, opened #{created['number']}"
    if issue["body"].strip() != body.strip():
        api(
            f"repos/{repo}/issues/{issue['number']}",
            payload={"body": body},
            method="PATCH",
        )
        return f"failed, updated #{issue['number']}"
    return f"failed, #{issue['number']} is current"


def main():
    repo = os.environ["GITHUB_REPOSITORY"]
    pages = api(f"repos/{repo}/issues?state=open&per_page=100", paginate=True)
    # Another person's issue can contain the marker, so the author must match.
    issues = [
        issue
        for page in pages
        for issue in page
        if issue["user"]["login"] == AUTHOR and issue["body"]
    ]
    errors = 0
    for workflow in scheduled_workflows(WORKFLOWS):
        issue = next(
            (item for item in issues if item["body"].startswith(marker(workflow))), None
        )
        try:
            result = report(repo, workflow, issue)
        except (subprocess.CalledProcessError, KeyError, ValueError) as error:
            errors += 1
            result = f"not reported: {error!r}"
        summary(f"- `{workflow}`: {result}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
