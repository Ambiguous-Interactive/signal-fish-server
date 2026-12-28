"""Behavioral controls for the Dependabot configuration checker."""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHECKER = REPO_ROOT / "scripts" / "check-dependabot-config.sh"
BASH = shutil.which("bash") or "bash"


def fixture_config(*entries: str) -> str:
    """Return a Dependabot configuration with the given update entries."""
    return "version: 2\nupdates:\n" + "\n".join(entries) + "\n"


class DependabotConfigCheckerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)

    def write_config(self, content: str) -> None:
        path = self.directory / ".github" / "dependabot.yml"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode("utf-8"))

    def run_checker(
        self, *, cwd: Path | None = None
    ) -> subprocess.CompletedProcess[str]:
        environment = dict(os.environ)
        environment["NO_COLOR"] = "1"
        return subprocess.run(
            [BASH, str(CHECKER)],
            cwd=cwd or self.directory,
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )

    def run_fixture(self, content: str) -> subprocess.CompletedProcess[str]:
        self.write_config(content)
        return self.run_checker()

    def assert_fails_with(
        self, result: subprocess.CompletedProcess[str], expected: str
    ) -> None:
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(expected, result.stdout)
        self.assertIn("[FAIL] ", result.stdout)
        self.assertNotIn("\x1b[", result.stdout)

    def test_repository_config_passes(self) -> None:
        result = self.run_checker(cwd=REPO_ROOT)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn(
            "[PASS] .github/dependabot.yml looks good — all checks passed.",
            result.stdout,
        )
        self.assertNotIn("\x1b[", result.stdout)

    def test_valid_fixture_with_quoted_scalars_comments_and_flow_entry_passes(
        self,
    ) -> None:
        config = fixture_config(
            "  # PR limit: 2",
            "  - package-ecosystem: 'cargo'",
            '    directory: "/"',
            "    schedule:",
            "      interval: weekly",
            "    labels:",
            "    - dependencies",
            "    open-pull-requests-limit: 2 # keep this low",
            "  - package-ecosystem: npm",
            "    directory: /clients/browser",
            "    open-pull-requests-limit: 1",
            "  # PR limit(4)",
            "  - {package-ecosystem: pip, directory: /owner's-project/(legacy), open-pull-requests-limit: 4}",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_relative_pr_limit_terminology_reports_each_matching_line(self) -> None:
        config = fixture_config(
            "  # Higher PR limit: old wording",
            "  # moderate PR limit: also old",
            "  # LOWER PR LIMIT: still old",
            "  # Consolidated PR limit: allowed wording",
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(
            "[ERROR] Relative PR-limit terminology found — these comments drift when limits change:",
            result.stdout,
        )
        self.assertIn("  3:  # Higher PR limit: old wording", result.stdout)
        self.assertIn("  4:  # moderate PR limit: also old", result.stdout)
        self.assertIn("  5:  # LOWER PR LIMIT: still old", result.stdout)
        self.assertNotIn("Consolidated PR limit: allowed wording\n", result.stdout)
        self.assertIn("Fix: Replace with neutral language", result.stdout)
        self.assertIn(
            "[FAIL] 1 error(s) found in .github/dependabot.yml.", result.stdout
        )

    def test_missing_limits_report_each_entry(self) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /one",
            "  - package-ecosystem: npm",
            "    directory: /two",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "[ERROR] The following update entries are missing open-pull-requests-limit:",
        )
        self.assertIn("  ecosystem='cargo' directory='/one'", result.stdout)
        self.assertNotIn("ecosystem='npm'", result.stdout)
        self.assertIn(
            "Fix: Add 'open-pull-requests-limit: <N>' to each listed entry.",
            result.stdout,
        )

    def test_inline_limit_comment_mismatch_reports_entry(self) -> None:
        config = fixture_config(
            "  # PR limit: 5",
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "[ERROR] PR limit numbers in comments do not match configured open-pull-requests-limit:",
        )
        self.assertIn(
            "  ecosystem='cargo' directory='/': comment says 5, "
            "configured open-pull-requests-limit=2",
            result.stdout,
        )

    def test_duplicate_ecosystem_and_directory_entries_use_their_own_comments(
        self,
    ) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    open-pull-requests-limit: 1",
            "  # PR limit: 3",
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "ecosystem='cargo' directory='/': comment says 3, "
            "configured open-pull-requests-limit=2",
        )
        self.assertEqual(result.stdout.count("comment says 3"), 1, result.stdout)

    def test_entry_without_directory_still_checks_comment_mismatch(self) -> None:
        config = fixture_config(
            "  # PR limit: 5",
            "  - package-ecosystem: cargo",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "ecosystem='cargo' directory='/': comment says 5, "
            "configured open-pull-requests-limit=2",
        )

    def test_plain_scalar_apostrophe_keeps_comment_out_of_value(self) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /owner's-project # keep this note",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "[ERROR] The following update entries are missing open-pull-requests-limit:",
        )
        self.assertIn("/owner's-project", result.stdout)
        self.assertNotIn("# keep this note", result.stdout)

    def test_missing_config_exits_two(self) -> None:
        result = self.run_checker()

        self.assertEqual(result.returncode, 2, result.stdout)
        self.assertIn(
            "[ERROR] .github/dependabot.yml not found (run from repository root)",
            result.stdout,
        )

    def test_crlf_line_endings_and_inline_comments_still_match(self) -> None:
        config = fixture_config(
            "  # PR limit: 2",
            "  - package-ecosystem: cargo # server dependencies",
            "    directory: / # workspace root",
            "    open-pull-requests-limit: 2 # keep grouped",
        ).replace("\n", "\r\n")

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_flow_style_entry_comment_mismatch_is_reported(self) -> None:
        config = fixture_config(
            "  # PR limit: 5",
            "  - {package-ecosystem: pip, directory: /, open-pull-requests-limit: 2}",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "ecosystem='pip' directory='/': comment says 5, "
            "configured open-pull-requests-limit=2",
        )

    def test_null_or_non_integer_limit_fails_closed(self) -> None:
        for limit_value in ("", " null", ' "2"'):
            with self.subTest(limit_value=limit_value):
                config = fixture_config(
                    "  - package-ecosystem: cargo",
                    "    directory: /",
                    f"    open-pull-requests-limit:{limit_value}",
                )

                result = self.run_fixture(config)

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(
                    "[ERROR] The following update entries have an invalid "
                    "open-pull-requests-limit:",
                    result.stdout,
                )
                self.assertIn("ecosystem='cargo' directory='/'", result.stdout)

    def test_comment_before_entry_is_checked_when_ecosystem_is_not_first_key(
        self,
    ) -> None:
        config = fixture_config(
            "  # PR limit: 5",
            "  - directory: /",
            "    package-ecosystem: cargo",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "ecosystem='cargo' directory='/': comment says 5, "
            "configured open-pull-requests-limit=2",
        )

    def test_non_sequence_updates_fails_closed_with_error(self) -> None:
        result = self.run_fixture('version: 2\nupdates: "not-a-sequence"\n')

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("[ERROR] ", result.stdout)
        self.assertIn("updates", result.stdout)

    def test_malformed_entry_keys_fail_closed(self) -> None:
        for entry_lines in (
            ("  - package-ecosystem cargo", "    open-pull-requests-limit: 2"),
            (
                "  - package-ecosystem: cargo",
                "    open-pull-requests-limit 2",
            ),
            (
                "  - package-ecosystem: cargo",
                "    directory: /",
                "    open-pull-requests-limit: 2",
                "    not a mapping line",
            ),
        ):
            with self.subTest(entry_lines=entry_lines):
                result = self.run_fixture(fixture_config(*entry_lines))

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(
                    "[ERROR] Could not parse .github/dependabot.yml:", result.stdout
                )
                self.assertIn("malformed update entry", result.stdout)

    def test_yaml_double_quoted_escapes_are_accepted(self) -> None:
        for escaped_value in (
            r'    target-branch: "release\x2Fstable"',
            r'    target-branch: "release\U0001F680"',
            r'    target-branch: "line\tbreak\Nnext"',
        ):
            with self.subTest(escaped_value=escaped_value):
                config = fixture_config(
                    "  - package-ecosystem: cargo",
                    "    directory: /",
                    "    open-pull-requests-limit: 2",
                    escaped_value,
                )

                result = self.run_fixture(config)

                self.assertEqual(result.returncode, 0, result.stdout)
                self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_flow_updates_comment_uses_each_entry_location(self) -> None:
        config = (
            "version: 2\n"
            "updates: [\n"
            "  # PR limit: 5\n"
            "  {package-ecosystem: pip, directory: /, "
            "open-pull-requests-limit: 2}\n"
            "]\n"
        )

        result = self.run_fixture(config)

        self.assert_fails_with(
            result,
            "ecosystem='pip' directory='/': comment says 5, "
            "configured open-pull-requests-limit=2",
        )

    def test_yaml_integer_notations_are_accepted(self) -> None:
        cases = (
            ("0x2", 2),
            ("0o2", 2),
            ("0b10", 2),
            ("+2", 2),
            ("2_0", 20),
        )
        for notation, value in cases:
            with self.subTest(notation=notation):
                config = fixture_config(
                    f"  # PR limit: {value}",
                    "  - package-ecosystem: cargo",
                    "    directory: /",
                    f"    open-pull-requests-limit: {notation}",
                )

                result = self.run_fixture(config)

                self.assertEqual(result.returncode, 0, result.stdout)
                self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_oversized_integer_scalar_fails_without_traceback(self) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /",
            f"    open-pull-requests-limit: {'9' * 5000}",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("integer scalar is too large", result.stdout)
        self.assertNotIn("Traceback", result.stdout)

    def test_malformed_nested_values_fail_closed(self) -> None:
        for bad_line in (
            "    schedule: [weekly",
            '    description: "unterminated',
            r'    target-branch: "bad\xZZ"',
        ):
            with self.subTest(bad_line=bad_line):
                config = fixture_config(
                    "  - package-ecosystem: cargo",
                    "    directory: /",
                    "    open-pull-requests-limit: 2",
                    bad_line,
                )

                result = self.run_fixture(config)

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(
                    "[ERROR] Could not parse .github/dependabot.yml:", result.stdout
                )

    def test_multiline_quoted_values_are_accepted(self) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    open-pull-requests-limit: 2",
            '    target-branch: "release',
            '      update"',
            "    commit-message: 'one",
            "      two'",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_multiline_flow_entry_passes(self) -> None:
        config = (
            "version: 2\n"
            "updates:\n"
            "  - {\n"
            "      package-ecosystem: cargo,\n"
            "      directory: /,\n"
            "      open-pull-requests-limit: 2\n"
            "    }\n"
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_multiline_flow_updates_sequence_passes(self) -> None:
        config = (
            "version: 2\n"
            "updates: [\n"
            "  # entry, comment\n"
            "  {\n"
            "    package-ecosystem: cargo,\n"
            "    directory: /,\n"
            "    open-pull-requests-limit: 2\n"
            "  },\n"
            "]\n"
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_duplicate_entry_keys_fail_closed(self) -> None:
        config = fixture_config(
            "  - package-ecosystem: cargo",
            "    directory: /",
            "    directory: /duplicate",
            "    open-pull-requests-limit: 2",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("duplicate update entry key: directory", result.stdout)

    def test_empty_block_updates_value_fails_closed(self) -> None:
        result = self.run_fixture("version: 2\nupdates:\n")

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("[ERROR] Could not parse .github/dependabot.yml:", result.stdout)
        self.assertIn("updates must be a sequence of mappings", result.stdout)

    def test_malformed_line_inside_updates_block_fails_closed(self) -> None:
        for malformed_line in ("  unexpected: true", " unexpected: true"):
            with self.subTest(malformed_line=malformed_line):
                config = fixture_config(
                    "  - package-ecosystem: cargo",
                    "    directory: /",
                    "    open-pull-requests-limit: 2",
                    malformed_line,
                )

                result = self.run_fixture(config)

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(
                    "[ERROR] Could not parse .github/dependabot.yml:", result.stdout
                )
                self.assertIn("updates must be a sequence of mappings", result.stdout)

    def test_flow_plain_scalar_colon_before_apostrophe_passes(self) -> None:
        config = fixture_config(
            "  - {package-ecosystem: pip, directory: /owner:'s-project, "
            "open-pull-requests-limit: 4}",
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_root_key_after_indented_updates_block_ends_the_sequence(self) -> None:
        config = (
            "version: 2\n"
            "updates:\n"
            "  - package-ecosystem: cargo\n"
            "    directory: /\n"
            "    open-pull-requests-limit: 2\n"
            "registries: {}\n"
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_indentless_updates_sequence_ends_at_root_key(self) -> None:
        config = (
            "version: 2\n"
            "updates:\n"
            "- package-ecosystem: cargo\n"
            "  directory: /\n"
            "  open-pull-requests-limit: 2\n"
            "registries: {}\n"
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_duplicate_top_level_updates_key_fails_closed(self) -> None:
        config = (
            "version: 2\n"
            "updates: []\n"
            "updates:\n"
            "  - package-ecosystem: cargo\n"
            "    directory: /\n"
            "    open-pull-requests-limit: 2\n"
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("duplicate top-level updates key", result.stdout)

    def test_adjacent_quoted_flow_keys_and_trailing_comma_are_valid(self) -> None:
        config = (
            "version: 2\n"
            'updates: [{"package-ecosystem":"cargo","directory":"/",'
            '"open-pull-requests-limit":2},]\n'
        )

        result = self.run_fixture(config)

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("[PASS] .github/dependabot.yml looks good", result.stdout)

    def test_empty_flow_item_fails_closed(self) -> None:
        result = self.run_fixture("version: 2\nupdates: [,]\n")

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("empty flow collection item", result.stdout)


if __name__ == "__main__":
    unittest.main()
