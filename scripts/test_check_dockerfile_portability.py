"""Behavioral controls for the Dockerfile portability checker."""

import os
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
CHECKER = REPO_ROOT / "scripts" / "check-dockerfile-portability.sh"
BASH = shutil.which("bash") or "bash"
GIT_REQUIRED = unittest.skipIf(
    shutil.which("git") is None, "git is required for this control"
)


def git_free_environment():
    """Return the current environment without inherited Git variables."""
    return {
        key: value for key, value in os.environ.items() if not key.startswith("GIT_")
    }


class DockerfilePortabilityTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)

    def write_dockerfile(self, content, name="Dockerfile"):
        path = self.directory / name
        path.write_text(textwrap.dedent(content).lstrip(), encoding="utf-8")
        return path

    def run_checker(self, *arguments, cwd=None, env=None):
        return subprocess.run(
            [BASH, str(CHECKER), *arguments],
            cwd=cwd or self.directory,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def git(self, *arguments, cwd=None, stdin=None):
        return subprocess.run(
            ["git", *arguments],
            cwd=cwd or self.directory,
            env=git_free_environment(),
            input=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        )

    def assert_fails(self, content, expected):
        path = self.write_dockerfile(content)
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(expected, result.stdout)

    def assert_passes(self, content):
        path = self.write_dockerfile(content)
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_later_shell_reset_rechecks_portability(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            SHELL ["/bin/bash", "-c"]
            RUN echo {a,b}
            SHELL ["/bin/sh", "-c"]
            RUN echo {c,d}
            """,
            "Dockerfile:5: Brace expansion detected",
        )

    def test_new_build_stage_resets_the_shell(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            SHELL ["/bin/bash", "-c"]
            RUN echo {a,b}
            FROM alpine:3.22
            RUN echo {c,d}
            """,
            "Dockerfile:5: Brace expansion detected",
        )

    def test_earlier_run_uses_default_shell(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo {a,b}
            SHELL ["/bin/bash", "-c"]
            RUN echo {c,d}
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_exec_form_bash_allows_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["bash", "-c", "echo {a,b}"]
            """
        )

    def test_shell_form_bash_path_allows_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN /bin/bash -c "echo {a,b}"
            """
        )

    def test_env_wrapped_bash_shell_allows_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            SHELL ["/usr/bin/env", "bash", "-c"]
            RUN echo {a,b}
            """
        )

    def test_env_wrapped_bash_exec_form_allows_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["/usr/bin/env", "bash", "-c", "echo {a,b}"]
            """
        )

    def test_env_split_string_bash_shell_allows_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            SHELL ["/usr/bin/env", "-S", "bash -c"]
            RUN echo {a,b}
            """
        )

    def test_env_unset_option_is_not_the_program(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            SHELL ["/usr/bin/env", "-u", "REMOVE_ME", "bash", "-c"]
            RUN echo {a,b}
            """
        )

    def test_exec_form_sh_still_rejects_brace_expansion(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN ["sh", "-c", "echo {a,b}"]
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_exec_form_ignores_the_stage_shell(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            SHELL ["/bin/bash", "-c"]
            RUN ["sh", "-c", "echo {a,b}"]
            """,
            "Dockerfile:3: Brace expansion detected",
        )

    def test_shell_form_bash_payload_does_not_excuse_outer_syntax(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c 'echo ok' && source /etc/profile
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_shell_form_bash_payload_alone_is_still_valid(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c 'echo {a,b}'
            """
        )

    def test_bash_payload_is_not_scanned_as_outer_syntax(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c 'echo {a,b}' && echo done
            """
        )

    def test_bash_options_before_the_c_payload(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -e -c 'echo {a,b}'
            """
        )

    def test_combined_bash_options_that_include_c(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -ec 'echo {a,b}'
            """
        )

    def test_bash_option_value_before_the_c_payload(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -o pipefail -c 'echo {a,b}'
            """
        )

    def test_outer_syntax_after_bash_payload_still_fails(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c 'echo ok' && values=(one two)
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_bash_payload_does_not_hide_outer_process_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c 'cat' <(echo hi)
            """,
            "Dockerfile:2: Process substitution",
        )

    def test_run_flags_do_not_hide_the_bash_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN --mount=type=cache,target=/tmp bash -c 'echo {a,b}'
            """
        )

    def test_env_split_string_preserves_quoted_arguments(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN env -S 'bash -c' 'echo {a,b}'
            """
        )

    def test_named_parent_stage_keeps_its_shell(self):
        self.assert_passes(
            """
            FROM debian:bookworm AS base
            SHELL ["/bin/bash", "-c"]
            FROM base AS child
            RUN echo {a,b}
            """
        )

    def test_numeric_image_name_does_not_inherit_a_stage_shell(self):
        self.assert_fails(
            """
            FROM debian:bookworm AS base
            SHELL ["/bin/bash", "-c"]
            FROM 0 AS child
            RUN echo {a,b}
            """,
            "Dockerfile:4: Brace expansion detected",
        )

    def test_exec_form_ash_is_checked(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN ["ash", "-c", "echo {a,b}"]
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_exec_form_busybox_sh_is_checked(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN ["busybox", "sh", "-c", "echo {a,b}"]
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_exec_form_shell_options_before_the_command_string(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN ["sh", "-c", "-e", "source /etc/profile"]
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_exec_form_command_string_can_look_like_an_option(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["sh", "-c", "-e; true", "source /etc/profile"]
            """
        )

    def test_exec_form_combined_shell_options_are_recognized(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN ["sh", "-ec", "source /etc/profile"]
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_exec_form_script_filename_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["ash", "/tmp/{a,b}.sh"]
            """
        )

    def test_bash_payload_is_masked_at_its_source_position(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo {a,b} && bash -c 'echo {a,b}'
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_double_quoted_bash_payload_keeps_outer_array_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN /bin/bash -c "echo $(values=(one two); echo ok)"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_double_quoted_bash_payload_keeps_outer_brace_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(echo {a,b})"
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_double_quoted_bash_payload_keeps_multiple_substitutions(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(echo one) $(values=(one two))"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_double_quoted_bash_payload_keeps_escaped_nested_quotes(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo \\"$(values=(one two); echo ok)\\""
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_double_quoted_bash_payload_keeps_nested_quotes_in_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(echo "a b"; values=(one two))"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_double_quoted_bash_payload_does_not_hide_outer_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(echo "a b")" && source /etc/profile
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_double_quoted_bash_payload_keeps_backtick_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo `values=(one two)`"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_double_quoted_bash_payload_checks_source_in_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(source /etc/profile)"
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_backtick_substitution_checks_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo `source /etc/profile`"
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_env_split_string_payload_keeps_outer_substitutions(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN env -S 'bash -c' "echo $(values=(one two); echo ok)"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_mixed_quoted_bash_payload_keeps_double_quoted_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c 'echo '"$(source /etc/profile)"
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_nested_bash_payload_in_substitution_is_masked(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(bash -c 'echo {a,b}')"
            """
        )

    def test_outer_array_after_nested_bash_payload_still_fails(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(bash -c 'echo {a,b}'; values=(one two))"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_argument_named_bash_does_not_hide_the_real_payload(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo bash -c hello && bash -c 'echo {a,b}'
            """
        )

    def test_two_bash_commands_with_same_payload_are_masked(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c 'echo {a,b}' && bash -c 'echo {a,b}'
            """
        )

    def test_argument_named_bash_does_not_hide_outer_syntax(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo bash -c {a,b} && bash -c 'echo ok'
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_arithmetic_expansion_in_payload_is_not_an_array(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c "echo $((x=(1+2)))"
            """
        )

    def test_arithmetic_expansion_keeps_nested_substitution_visible(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN bash -c "echo $(( $(values=(one two)) + 1 ))"
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_unquoted_arithmetic_keeps_nested_substitution_visible(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo $(( $(source /etc/profile) + 1 ))
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_arithmetic_variable_named_source_is_not_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN source=1; echo "$((source + 1))"
            """
        )

    def test_arithmetic_keeps_multiple_nested_substitutions_visible(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo $(( $(echo ok) + $(values=(one two)) ))
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_single_quoted_bash_payload_hides_outer_substitution_syntax(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c 'echo $(values=(one two); echo ok)'
            """
        )

    def test_double_quoted_bash_payload_without_substitution_is_masked(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c "echo {a,b}"
            """
        )

    def test_single_quoted_bash_features_are_literal(self):
        cases = {
            "brace expansion": "RUN echo '{a,b}'",
            "double brackets": "RUN echo '[[ -f /etc/os-release ]]'",
            "array assignment": "RUN echo 'values=(one two)'",
            "source command": "RUN echo 'x; source /etc/profile'",
            "process substitution": "RUN echo '<(cat /etc/passwd)'",
        }
        for label, command in cases.items():
            with self.subTest(label=label):
                self.assert_passes(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """
                )

    def test_double_quoted_bash_features_are_literal(self):
        cases = {
            "brace expansion": 'RUN echo "{a,b}"',
            "double brackets": 'RUN echo "[[ -f /etc/os-release ]]"',
            "array assignment": 'RUN echo "values=(one two)"',
            "source command": 'RUN echo "x; source /etc/profile"',
            "process substitution": 'RUN echo "<(cat /etc/passwd)"',
        }
        for label, command in cases.items():
            with self.subTest(label=label):
                self.assert_passes(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """
                )

    def test_single_quoted_substitutions_are_literal(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo '$(source /etc/profile)' '`values=(one two)`'
            """
        )

    def test_double_quoted_substitutions_remain_visible(self):
        cases = {
            "source": (
                'RUN echo "$(source /etc/profile)"',
                "'source' command detected",
            ),
            "brace expansion": (
                'RUN echo "$(echo {a,b})"',
                "Brace expansion detected",
            ),
            "backtick array": (
                'RUN echo "`values=(one two)`"',
                "Bash-style array assignment detected",
            ),
        }
        for label, (command, expected) in cases.items():
            with self.subTest(label=label):
                self.assert_fails(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """,
                    expected,
                )

    def test_nested_quoted_text_inside_substitution_is_literal(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo "$(echo '[[ -f /etc/os-release ]]' 'values=(one two)')"
            """
        )

    def test_mixed_quotes_hide_literal_text_but_keep_substitutions(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN echo '{a,b}'"$(source /etc/profile)" && echo "[[ -f /etc/os-release ]]"
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("'source' command detected", result.stdout)
        self.assertNotIn("Brace expansion", result.stdout)
        self.assertNotIn("Bash-style [[ ]]", result.stdout)

    def test_quoted_literal_text_does_not_hide_unquoted_syntax(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN echo "{a,b}" && values=(one two) && source /etc/profile
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Bash-style array assignment detected", result.stdout)
        self.assertIn("'source' command detected", result.stdout)
        self.assertNotIn("Brace expansion", result.stdout)

    def test_quoted_command_name_still_runs_source(self):
        cases = {
            "single": "RUN 'source' /etc/profile",
            "double": 'RUN "source" /etc/profile',
            "assignment prefix": "RUN FOO=bar 'source' /etc/profile",
        }
        for label, command in cases.items():
            with self.subTest(label=label):
                self.assert_fails(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """,
                    "'source' command detected",
                )

    def test_quoted_command_name_after_newline_still_runs_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            echo start
            'source' /etc/profile
            EOF
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_reserved_word_argument_is_not_a_command_boundary(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo if source /etc/profile
            RUN echo then source /etc/profile
            RUN echo ! source /etc/profile
            """
        )

    def test_source_after_if_is_detected(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN if source /etc/profile; then echo ok; fi
            """,
            "'source' command detected",
        )

    def test_quoted_leading_word_does_not_make_source_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN 'echo' source /etc/profile
            RUN "echo" source /etc/profile
            """
        )

    def test_source_after_command_prefix_is_detected(self):
        cases = {
            "command": "RUN command source /etc/profile",
            "command -p": "RUN command -p source /etc/profile",
            "builtin": "RUN builtin source /etc/profile",
            "input redirection": "RUN </dev/null source /etc/profile",
            "fd redirection": "RUN 2>/dev/null source /etc/profile",
        }
        for label, command in cases.items():
            with self.subTest(label=label):
                self.assert_fails(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """,
                    "'source' command detected",
                )

    def test_redirection_argument_does_not_make_source_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo hi >/tmp/out source /etc/profile
            RUN echo hi >&2 source /etc/profile
            RUN echo command source /etc/profile
            """
        )

    def test_source_redirection_target_is_not_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN >source
            RUN 2>source
            RUN cat >source
            """
        )

    def test_continued_line_can_join_a_literal_hash(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<EOF\n"
            "echo foo\\\n"
            "# {a,b}\n"
            "EOF\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Dockerfile:2: Brace expansion detected", result.stdout)

    def test_ansi_c_quote_escaped_apostrophe_is_literal(self):
        self.assert_passes(
            r"""
            FROM debian:bookworm
            RUN echo $'it\'s {a,b}'
            """
        )

    def test_ansi_c_quote_does_not_hide_following_syntax(self):
        self.assert_fails(
            r"""
            FROM debian:bookworm
            RUN echo $'it\'s' {c,d}
            """,
            "Brace expansion detected",
        )

    def test_ansi_c_quote_hides_literal_substitution(self):
        self.assert_passes(
            r"""
            FROM debian:bookworm
            RUN echo $'it\'s $(source /etc/profile)'
            """
        )

    def test_escaped_bash_syntax_is_literal(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo \\{a,b\\} \\[\\[x\\]\\] \\(one two\\)
            """
        )

    def test_quoted_literal_text_in_heredoc_is_ignored(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            echo '{a,b}'
            echo "[[ -f /etc/os-release ]]"
            EOF
            """
        )

    def test_bash_features_in_a_comment_are_ignored(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo ok # {a,b} [[ x ]] values=(one two) source /etc/profile
            """
        )

    def test_comment_apostrophe_does_not_hide_later_syntax(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            # don't skip this line
            echo {a,b}
            EOF
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_comment_parenthesis_does_not_end_substitution(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            echo "$(echo ok # )
            values=(one two)
            )"
            EOF
            """,
            "Bash-style array assignment detected",
        )

    def test_continued_substitution_keeps_brace_check(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<EOF\n"
            'echo "$\\\n(echo {a,b})"\n'
            "EOF\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Dockerfile:2: Brace expansion detected", result.stdout)

    def test_escaped_dollar_before_continuation_is_literal(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<EOF\n"
            'echo "\\$\\\n(echo {a,b})"\n'
            "EOF\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_backslash_newline_continuation_joins_words(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<EOF\n"
            "echo '{a,b}' && sou\\\n"
            "rce /etc/profile\n"
            "EOF\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("'source' command detected", result.stdout)
        self.assertNotIn("Brace expansion", result.stdout)

    def test_bare_heredoc_body_is_shell_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            values=(one two)
            EOF
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_arithmetic_shift_is_not_a_heredoc(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo $((1<<2))
            RUN echo {a,b}
            """,
            "Dockerfile:3: Brace expansion detected",
        )

    def test_non_heredoc_instruction_does_not_consume_lines(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            ENV MARKER=<<EOF
            RUN echo {a,b}
            """,
            "Dockerfile:3: Brace expansion detected",
        )

    def test_partially_quoted_heredoc_delimiter(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EO"F"
            echo ok
            EOF
            RUN source /etc/profile
            """,
            "Dockerfile:5: 'source' command detected",
        )

    def test_bare_heredoc_python_shebang_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            #!/usr/bin/env python3
            print({1, 2})
            EOF
            """
        )

    def test_bare_heredoc_bash_shebang_allows_bash_features(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            #!/bin/bash
            echo {a,b}
            EOF
            """
        )

    def test_bare_heredoc_sh_shebang_rejects_bash_features(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            #!/bin/sh
            echo {a,b}
            EOF
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_env_split_string_equals_form_hides_python_syntax(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            #!/usr/bin/env --split-string=python3
            print({1, 2})
            EOF
            """
        )

    def test_env_split_string_attached_form_hides_python_syntax(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            #!/usr/bin/env -Spython3
            print({1, 2})
            EOF
            """
        )

    def test_onbuild_heredoc_body_is_not_an_instruction(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            ONBUILD RUN <<EOF
            SHELL ["/bin/bash", "-c"]
            source /etc/profile
            EOF
            RUN echo {a,b}
            """,
            "Dockerfile:6: Brace expansion detected",
        )

    def test_onbuild_non_heredoc_instruction_does_not_consume_lines(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            ONBUILD ENV MARKER=<<EOF
            RUN echo {a,b}
            """,
            "Dockerfile:3: Brace expansion detected",
        )

    def test_escaped_non_special_character_in_heredoc_delimiter(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            'RUN <<"E\\OF"\n'
            "echo hi\n"
            "E\\OF\n"
            "RUN source /etc/profile\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Dockerfile:5: 'source' command detected", result.stdout)

    def test_escaped_dollar_in_heredoc_delimiter(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            'RUN <<"E\\$OF"\n'
            "echo hi\n"
            "E$OF\n"
            "RUN source /etc/profile\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Dockerfile:5: 'source' command detected", result.stdout)

    def test_shell_stdin_heredoc_is_script_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<OUTER
            sh <<INNER
            source /etc/profile
            INNER
            OUTER
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_shell_stdin_heredoc_with_options_and_redirection(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<OUTER
            sh -o errexit 2>&1 <<INNER
            source /etc/profile
            INNER
            OUTER
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_nested_bare_heredoc_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<OUTER
            <<INNER
            values=(one two)
            INNER
            OUTER
            """
        )

    def test_data_heredoc_inside_command_substitution_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<OUTER
            echo "$(cat <<INNER
            values=(one two)
            INNER
            )"
            OUTER
            """
        )

    def test_data_heredoc_does_not_shift_later_substitution_offsets(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<OUTER
            echo "$(cat <<INNER
            values=(one two)
            INNER
            )" "$(source /etc/profile)"
            OUTER
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_hash_after_parameter_expansion_is_not_a_comment(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            echo ${PATH}#note; cat <<INNER
            values=(one two)
            INNER
            EOF
            """
        )

    def test_nested_data_heredoc_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN <<EOF
            cat <<INNER
            values=(one two)
            INNER
            EOF
            """
        )

    def test_comment_inside_heredoc_does_not_start_a_data_heredoc(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            # cat <<INNER
            echo {a,b}
            EOF
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_comment_before_heredoc_operator_is_ignored(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN echo ok # <<EOF
            RUN echo {a,b}
            """,
            "Dockerfile:3: Brace expansion detected",
        )

    def test_trailing_comment_after_bare_heredoc_is_ignored(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF # script
            values=(one two)
            EOF
            """,
            "Dockerfile:2: Bash-style array assignment detected",
        )

    def test_bare_heredoc_body_checks_source_on_its_own_line(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<EOF
            echo before
            source /etc/profile
            EOF
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_data_heredoc_body_is_not_shell_source(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN cat <<EOF
            values=(one two)
            EOF
            """
        )

    def test_quoted_heredoc_delimiter_body_is_shell_source(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN <<'EOF'
            echo {a,b}
            EOF
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_tab_stripped_heredoc_body_is_shell_source(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<-EOF\n"
            "\techo {a,b}\n"
            "\tEOF\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Dockerfile:2: Brace expansion detected", result.stdout)

    def test_unterminated_heredoc_is_reported(self):
        path = self.write_dockerfile(
            "FROM debian:bookworm\n"
            "RUN <<EOF\n"
            "echo hello\n"
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Unterminated RUN heredoc 'EOF'", result.stdout)

    def test_instruction_after_a_heredoc_is_still_parsed(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN cat <<EOF
            data
            EOF
            RUN echo {a,b}
            """,
            "Dockerfile:5: Brace expansion detected",
        )

    def test_non_run_heredoc_body_is_not_an_instruction(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            COPY <<EOF /tmp/data
            RUN echo {a,b}
            EOF
            """
        )

    def test_bare_heredoc_uses_the_active_bash_shell(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            SHELL ["/bin/bash", "-c"]
            RUN <<EOF
            echo {a,b}
            EOF
            """
        )

    def test_multiple_bash_payloads_are_masked(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN bash -c 'echo {a,b}' && bash -c 'echo {c,d}'
            """
        )

    def test_bash_after_if_is_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN if bash -c 'echo {a,b}'; then echo done; fi
            """
        )

    def test_bash_after_an_environment_assignment_is_a_command(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN FOO=bar bash -c 'echo {a,b}'
            """
        )

    def test_bash_after_an_argument_is_not_a_command(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN printf '%s\\n' bash -ec && source /etc/profile
            """,
            "Dockerfile:2: 'source' command detected",
        )

    def test_exec_form_sh_masks_a_nested_bash_payload(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["sh", "-c", "bash -c 'echo {a,b}'"]
            """
        )

    def test_exec_form_without_a_shell_has_no_shell_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN ["echo", "{a,b}"]
            """
        )

    def test_existing_detections_still_fail(self):
        cases = {
            "double brackets": "RUN [[ -f /etc/os-release ]] && echo found",
            "array": "RUN myarray=(one two three)",
            "source": "RUN source /etc/profile",
            "process substitution": "RUN diff <(cat /etc/passwd) /dev/null",
        }
        for label, command in cases.items():
            with self.subTest(label=label):
                self.assert_fails(
                    f"""
                    FROM debian:bookworm
                    {command}
                    """,
                    "Dockerfile:2:",
                )

    def test_multiline_run_reports_the_start_line(self):
        self.assert_fails(
            """
            FROM debian:bookworm
            RUN apt-get update \\
                && rm -rf /path/{cache,src}
            """,
            "Dockerfile:2: Brace expansion detected",
        )

    def test_variable_expansion_is_not_brace_expansion(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            RUN echo "${HOME}" && ls "${PATH}"
            """
        )

    def test_find_warning_does_not_fail(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN find /usr -name '*.so' -exec ls {} +
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("find command with -name", result.stdout)

    def test_exec_form_find_still_warns(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN ["find", "/usr", "-name", "*.so"]
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("find command with -name", result.stdout)

    def test_exec_form_find_with_type_file_does_not_warn(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN ["find", "/usr", "-type", "f", "-name", "*.so"]
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("find command with -name", result.stdout)

    def test_find_with_type_file_does_not_warn(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN find /usr -type f -name '*.so' -exec ls {} +
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("find command with -name", result.stdout)

    def test_no_run_commands_passes(self):
        self.assert_passes(
            """
            FROM debian:bookworm
            CMD ["echo", "hello"]
            """
        )

    def test_discovery_finds_dockerfile_variants(self):
        self.write_dockerfile("FROM debian:bookworm\nRUN echo {a,b}\n", "Dockerfile.one")
        self.write_dockerfile("FROM debian:bookworm\nRUN echo {c,d}\n", "app.Dockerfile")
        result = self.run_checker("--quiet")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("./Dockerfile.one:2:", result.stdout)
        self.assertIn("./app.Dockerfile:2:", result.stdout)

    @GIT_REQUIRED
    def test_discovery_in_git_skips_ignored_trees(self):
        self.git("init", "--quiet")
        (self.directory / ".gitignore").write_text("ignored/\n", encoding="utf-8")
        (self.directory / "ignored").mkdir()
        self.write_dockerfile(
            "FROM debian:bookworm\nRUN echo {a,b}\n", "ignored/Dockerfile"
        )
        (self.directory / "nested").mkdir()
        self.write_dockerfile(
            "FROM debian:bookworm\nRUN echo {c,d}\n", "nested/app.Dockerfile"
        )
        self.write_dockerfile("FROM debian:bookworm\nRUN echo hello\n")
        result = self.run_checker(env=git_free_environment())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Found 2 Dockerfile(s)", result.stdout)
        self.assertIn("./nested/app.Dockerfile:2:", result.stdout)
        self.assertNotIn("ignored/Dockerfile", result.stdout)

    @GIT_REQUIRED
    def test_discovery_lists_a_conflicted_dockerfile_once(self):
        self.git("init", "--quiet")
        self.write_dockerfile("FROM debian:bookworm\nRUN echo {a,b}\n")
        blob = self.git("hash-object", "-w", "Dockerfile").stdout.strip()
        stages = "".join(f"100644 {blob} {stage}\tDockerfile\n" for stage in (1, 2, 3))
        self.git("update-index", "--index-info", stdin=stages)
        result = self.run_checker(env=git_free_environment())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Found 1 Dockerfile(s)", result.stdout)
        self.assertEqual(result.stdout.count("./Dockerfile:2:"), 1, result.stdout)

    @GIT_REQUIRED
    def test_discovery_ignores_an_inherited_git_dir(self):
        other = self.directory / "other"
        work = self.directory / "work"
        other.mkdir()
        work.mkdir()
        self.git("init", "--quiet", cwd=other)
        exclude = other / ".git" / "info" / "exclude"
        exclude.parent.mkdir(parents=True, exist_ok=True)
        exclude.write_text("Dockerfile\n", encoding="utf-8")
        self.git("init", "--quiet", cwd=work)
        self.write_dockerfile(
            "FROM debian:bookworm\nRUN echo {a,b}\n", "work/Dockerfile"
        )
        environment = git_free_environment()
        environment["GIT_DIR"] = str(other / ".git")
        result = self.run_checker(cwd=work, env=environment)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("./Dockerfile:2:", result.stdout)

    @unittest.skipIf(os.name == "nt", "symlink creation needs extra privileges")
    def test_discovery_skips_a_dangling_symlink(self):
        self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN echo hello
            """
        )
        os.symlink(self.directory / "missing", self.directory / "Dockerfile.link")
        result = self.run_checker("--quiet")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_help_exits_zero(self):
        result = self.run_checker("--help")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Usage:", result.stdout)

    def test_files_requires_an_argument(self):
        result = self.run_checker("--files")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn(
            "Error: --files requires at least one file argument", result.stdout
        )

    def test_unknown_option_exits_two(self):
        result = self.run_checker("--unknown")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Unknown option: --unknown", result.stdout)

    def test_missing_file_warns_and_passes(self):
        result = self.run_checker("--quiet", "--files", str(self.directory / "missing"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("File not found (skipped)", result.stdout)

    def test_quiet_clean_file_has_no_output(self):
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN apt-get update && apt-get install -y curl
            """
        )
        result = self.run_checker("--quiet", "--files", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    @unittest.skipIf(os.name == "nt", "symlink creation needs extra privileges")
    def test_symlinked_entrypoint_finds_the_python_module(self):
        link = self.directory / "check-portability"
        os.symlink(CHECKER, link)
        path = self.write_dockerfile(
            """
            FROM debian:bookworm
            RUN echo hello
            """
        )
        result = subprocess.run(
            [BASH, str(link), "--quiet", "--files", str(path)],
            cwd=self.directory,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    @unittest.skipIf(os.name == "nt", "POSIX shell tools are required")
    def test_help_works_without_python(self):
        bin_directory = self.directory / "bin"
        bin_directory.mkdir()
        for tool in ("dirname", "readlink", "cat"):
            source = shutil.which(tool)
            self.assertIsNotNone(source, f"{tool} must exist for this control")
            os.symlink(source, bin_directory / tool)
        result = subprocess.run(
            [BASH, str(CHECKER), "--help"],
            cwd=self.directory,
            env={"PATH": str(bin_directory), "HOME": str(self.directory)},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Usage:", result.stdout)

    def test_python_module_is_typed_standard_library_only(self):
        source = (REPO_ROOT / "scripts" / "check_dockerfile_portability.py").read_text(
            encoding="utf-8"
        )
        self.assertIn("from __future__ import annotations", source)
        self.assertIn("from dataclasses import dataclass", source)
        self.assertNotIn("import yaml", source)
        self.assertNotIn("import requests", source)


if __name__ == "__main__":
    unittest.main(verbosity=2)
