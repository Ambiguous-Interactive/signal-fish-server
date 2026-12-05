#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;
use std::path::Path;

fn copy_checker_scripts(temp_root: &Path) {
    for source in [
        "scripts/check-readme-badges.sh",
        "scripts/check_readme_badges.py",
        "scripts/markdown_code_spans.py",
    ] {
        let source_path = repo_root().join(source);
        let content = fs::read_to_string(&source_path)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", source_path.display()));
        write_file(&temp_root.join(source), &content);
    }
}

fn run_checker_with_files(files: &[(&str, &str)], args: &[&str]) -> (i32, String) {
    let temp_root = unique_temp_dir("readme-badge");
    copy_checker_scripts(temp_root.path());

    for (relative_path, content) in files {
        write_file(&temp_root.path().join(relative_path), content);
    }

    let mut command = bash_command();
    command.arg("scripts/check-readme-badges.sh");
    for arg in args {
        command.arg(arg);
    }
    let output = command
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "Failed to run README badge checker in {}: {e}",
                temp_root.path().display()
            )
        });

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    (
        output.status.code().unwrap_or(-1),
        combined.replace("\r\n", "\n"),
    )
}

#[derive(Debug)]
struct ScriptCase {
    name: &'static str,
    files: Vec<(&'static str, &'static str)>,
    args: Vec<&'static str>,
    expected_exit: i32,
    must_contain: Vec<&'static str>,
    must_not_contain: Vec<&'static str>,
}

#[test]
fn test_repository_readme_passes_badge_policy() {
    let root = repo_root();
    let output = bash_command()
        .arg("scripts/check-readme-badges.sh")
        .arg("README.md")
        .current_dir(&root)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run README badge checker: {e}"));

    assert!(
        output.status.success(),
        "README.md must keep every rendered Shields badge on style=for-the-badge.\n\
         stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_readme_badge_checker_data_driven_cases() {
    let cases = vec![
        ScriptCase {
            name: "passes_when_no_shields_urls_exist",
            files: vec![("README.md", "# README\n\nNo badges here.\n")],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "passes_with_compliant_badge",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/docs-ok-blue?style=for-the-badge\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec![
                "PASS: All 1 Shields badge URL(s) use style=for-the-badge in README.md.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_style_is_missing",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/docs-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:1",
                "URL: https://img.shields.io/badge/docs-blue",
                "FAILED: 1 Shields badge URL(s) missing style=for-the-badge in README.md.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "treats_tab_as_url_terminator",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/docs-tab-blue\t?style=for-the-badge\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:1",
                "URL: https://img.shields.io/badge/docs-tab-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "strict_mode_requires_at_least_one_badge",
            files: vec![("README.md", "# README\n\nNo badges here.\n")],
            args: vec!["--require-at-least-one", "README.md"],
            expected_exit: 1,
            must_contain: vec![
                "FAILED: README.md requires at least one Shields badge URL, but none were found.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "ignores_fenced_code_example",
            files: vec![(
                "README.md",
                "```markdown\n<img src=\"https://img.shields.io/badge/example-blue\">\n```\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["example-blue"],
        },
        ScriptCase {
            name: "ignores_inline_code_example",
            files: vec![(
                "README.md",
                "Use `<img src=\"https://img.shields.io/badge/inline-blue\">` as the example.\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["inline-blue"],
        },
        ScriptCase {
            name: "ignores_html_comment_example",
            files: vec![(
                "README.md",
                "<!-- <img src=\"https://img.shields.io/badge/comment-blue\"> -->\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["comment-blue"],
        },
        ScriptCase {
            name: "reports_only_real_badge_after_examples",
            files: vec![(
                "README.md",
                "# README\n\n```markdown\n<img src=\"https://img.shields.io/badge/example-blue\">\n```\n\nInline example: `<img src=\"https://img.shields.io/badge/inline-blue\">`.\n\n<!-- <img src=\"https://img.shields.io/badge/comment-blue\"> -->\n\n<img src=\"https://img.shields.io/badge/real-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:11",
                "URL: https://img.shields.io/badge/real-blue",
                "FAILED: 1 Shields badge URL(s) missing style=for-the-badge in README.md.",
            ],
            must_not_contain: vec!["example-blue", "inline-blue", "comment-blue"],
        },
        ScriptCase {
            name: "ignores_tilde_fence",
            files: vec![(
                "README.md",
                "~~~markdown\n<img src=\"https://img.shields.io/badge/tilde-blue\">\n~~~\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["tilde-blue"],
        },
        ScriptCase {
            name: "ignores_indented_fence",
            files: vec![(
                "README.md",
                "   ```markdown\n<img src=\"https://img.shields.io/badge/indented-blue\">\n   ```\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["indented-blue"],
        },
        ScriptCase {
            name: "ignores_blockquoted_fence",
            files: vec![(
                "README.md",
                "> ```markdown\n> <img src=\"https://img.shields.io/badge/quote-blue\">\n> ```\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["quote-blue"],
        },
        ScriptCase {
            name: "ignores_list_item_fence",
            files: vec![(
                "README.md",
                "- ```markdown\n  <img src=\"https://img.shields.io/badge/list-blue\">\n  ```\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["list-blue"],
        },
        ScriptCase {
            name: "unclosed_fence_masks_to_end",
            files: vec![(
                "README.md",
                "```markdown\n<img src=\"https://img.shields.io/badge/open-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["open-blue"],
        },
        ScriptCase {
            name: "ignores_double_backtick_code_span",
            files: vec![(
                "README.md",
                "Use ``<img src=\"https://img.shields.io/badge/double-blue\">`` here.\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["double-blue"],
        },
        ScriptCase {
            name: "ignores_multiline_code_span",
            files: vec![(
                "README.md",
                "Use `<img src=\"https://img.shields.io/badge/multiline-blue\">\nstill code` here.\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["multiline-blue"],
        },
        ScriptCase {
            name: "unmatched_backtick_does_not_hide_real_badge",
            files: vec![(
                "README.md",
                "Use ` here.\n<img src=\"https://img.shields.io/badge/unmatched-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/unmatched-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "inline_code_comment_marker_does_not_hide_real_badge",
            files: vec![(
                "README.md",
                "Use `<!--` as an inline example.\n<img src=\"https://img.shields.io/badge/after-inline-comment-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/after-inline-comment-blue",
            ],
            must_not_contain: vec!["after-inline-comment-blue</"],
        },
        ScriptCase {
            name: "comment_backtick_does_not_hide_real_badge",
            files: vec![(
                "README.md",
                "<!-- ` -->\n<img src=\"https://img.shields.io/badge/after-comment-backtick-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/after-comment-backtick-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "comment_with_code_span_does_not_hide_real_badge",
            files: vec![(
                "README.md",
                "<!-- `code` -->\n<img src=\"https://img.shields.io/badge/after-comment-code-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/after-comment-code-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "code_span_does_not_cross_blank_line",
            files: vec![(
                "README.md",
                "First paragraph has an unmatched ` backtick.\n\n<img src=\"https://img.shields.io/badge/after-paragraph-blue\">\n\nA later paragraph has a closing ` backtick.\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:3",
                "URL: https://img.shields.io/badge/after-paragraph-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "code_span_does_not_cross_atx_heading",
            files: vec![(
                "README.md",
                "First paragraph has an unmatched ` backtick.\n# Heading has a closing ` backtick\n<img src=\"https://img.shields.io/badge/after-heading-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:3",
                "URL: https://img.shields.io/badge/after-heading-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "code_span_does_not_cross_list_items",
            files: vec![(
                "README.md",
                "- first item with an unmatched ` backtick\n- second item with a closing ` backtick\n<img src=\"https://img.shields.io/badge/after-list-item-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:3",
                "URL: https://img.shields.io/badge/after-list-item-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "ignores_nested_list_blockquote_fence",
            files: vec![(
                "README.md",
                "- > ```markdown\n  > <img src=\"https://img.shields.io/badge/nested-fence-blue\">\n  > ```\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["nested-fence-blue"],
        },
        ScriptCase {
            name: "root_fence_ignores_list_marker_lines",
            files: vec![(
                "README.md",
                "~~~text\n- ~~~\n<img src=\"https://img.shields.io/badge/inside-root-fence-blue\">\n~~~\n",
            )],
            args: vec!["README.md"],
            expected_exit: 0,
            must_contain: vec!["PASS: No Shields badge URLs found in README.md."],
            must_not_contain: vec!["inside-root-fence-blue"],
        },
        ScriptCase {
            name: "code_span_does_not_cross_blockquote",
            files: vec![(
                "README.md",
                "Paragraph has an unmatched ` backtick.\n> ` <img src=\"https://img.shields.io/badge/after-blockquote-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/after-blockquote-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "escaped_closing_backtick_keeps_badge_visible",
            files: vec![(
                "README.md",
                "`code\\` <img src=\"https://img.shields.io/badge/escaped-close-blue\"> `\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:1",
                "URL: https://img.shields.io/badge/escaped-close-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "escaped_comment_opener_keeps_badge_visible",
            files: vec![(
                "README.md",
                "Use \\<!-- as text.\n<img src=\"https://img.shields.io/badge/after-escaped-comment-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:2",
                "URL: https://img.shields.io/badge/after-escaped-comment-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "code_span_does_not_cross_quoted_heading",
            files: vec![(
                "README.md",
                "> Paragraph has an unmatched ` backtick.\n> # Quoted heading has a closing ` backtick\n> <img src=\"https://img.shields.io/badge/after-quoted-heading-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:3",
                "URL: https://img.shields.io/badge/after-quoted-heading-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "escaped_backticks_do_not_form_code_span",
            files: vec![(
                "README.md",
                "Use \\`<img src=\"https://img.shields.io/badge/escaped-blue\">\\` here.\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:1",
                "URL: https://img.shields.io/badge/escaped-blue",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "strict_mode_still_ignores_code_examples",
            files: vec![(
                "README.md",
                "```markdown\n<img src=\"https://img.shields.io/badge/strict-blue\">\n```\n",
            )],
            args: vec!["--require-at-least-one", "README.md"],
            expected_exit: 1,
            must_contain: vec![
                "FAILED: README.md requires at least one Shields badge URL, but none were found.",
            ],
            must_not_contain: vec!["strict-blue"],
        },
        ScriptCase {
            name: "checks_style_query_boundaries",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/ok-blue?a=b&style=for-the-badge&c=d#readme\">\n<img src=\"https://img.shields.io/badge/nostyle-blue?nostyle=for-the-badge\">\n<img src=\"https://img.shields.io/badge/path-blue/path/style=for-the-badge\">\n<img src=\"https://img.shields.io/badge/suffix-blue?style=for-the-badge-extra\">\n![badge](https://img.shields.io/badge/a<b-blue?style=for-the-badge)\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec!["FAILED: 3 Shields badge URL(s) missing style=for-the-badge in README.md."],
            must_not_contain: vec!["ok-blue", "a<b-blue"],
        },
        ScriptCase {
            name: "reports_multiple_violations",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/one-blue\">\n<img src=\"https://img.shields.io/badge/two-blue\">\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "Missing style=for-the-badge: README.md:1",
                "Missing style=for-the-badge: README.md:2",
                "FAILED: 2 Shields badge URL(s) missing style=for-the-badge in README.md.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "stops_url_at_markdown_link_delimiter",
            files: vec![(
                "README.md",
                "[![badge](https://img.shields.io/badge/link-blue)](https://example.com)\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec![
                "URL: https://img.shields.io/badge/link-blue",
                "FAILED: 1 Shields badge URL(s)",
            ],
            must_not_contain: vec!["link-blue)"],
        },
        ScriptCase {
            name: "preserves_crlf_line_numbers",
            files: vec![(
                "README.md",
                "# README\r\n\r\n<img src=\"https://img.shields.io/badge/crlf-blue\">\r\n",
            )],
            args: vec!["README.md"],
            expected_exit: 1,
            must_contain: vec!["Missing style=for-the-badge: README.md:3"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "default_target_is_readme",
            files: vec![(
                "README.md",
                "<img src=\"https://img.shields.io/badge/default-blue?style=for-the-badge\">\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec![
                "PASS: All 1 Shields badge URL(s) use style=for-the-badge in README.md.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "double_dash_allows_option_like_filename",
            files: vec![(
                "-README.md",
                "<img src=\"https://img.shields.io/badge/dash-blue?style=for-the-badge\">\n",
            )],
            args: vec!["--", "-README.md"],
            expected_exit: 0,
            must_contain: vec![
                "PASS: All 1 Shields badge URL(s) use style=for-the-badge in -README.md.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unknown_option_exits_two",
            files: vec![("README.md", "# README\n")],
            args: vec!["--bogus"],
            expected_exit: 2,
            must_contain: vec!["ERROR: Unknown option: --bogus", "Usage:"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "too_many_positionals_exits_two",
            files: vec![("README.md", "# README\n"), ("OTHER.md", "# Other\n")],
            args: vec!["README.md", "OTHER.md"],
            expected_exit: 2,
            must_contain: vec!["ERROR: Too many positional arguments.", "Usage:"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "missing_file_exits_two",
            files: vec![],
            args: vec!["missing.md"],
            expected_exit: 2,
            must_contain: vec!["ERROR: File not found: missing.md"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "help_exits_zero",
            files: vec![],
            args: vec!["--help"],
            expected_exit: 0,
            must_contain: vec![
                "Usage:",
                "--require-at-least-one  Fail if no Shields badge URLs are found.",
            ],
            must_not_contain: vec![],
        },
    ];

    for case in cases {
        let (exit_code, output) = run_checker_with_files(&case.files, &case.args);
        assert_eq!(
            exit_code, case.expected_exit,
            "case `{}` exited {exit_code}, expected {}.\nOutput:\n{output}",
            case.name, case.expected_exit
        );
        for expected in case.must_contain {
            assert!(
                output.contains(expected),
                "case `{}` output must contain `{expected}`.\nOutput:\n{output}",
                case.name
            );
        }
        for forbidden in case.must_not_contain {
            assert!(
                !output.contains(forbidden),
                "case `{}` output must not contain `{forbidden}`.\nOutput:\n{output}",
                case.name
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn test_standalone_help_works_without_python_on_path() {
    let temp_root = unique_temp_dir("readme-badge-help");
    copy_checker_scripts(temp_root.path());

    let bin_dir = temp_root.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("create restricted bin directory");
    for tool in ["bash", "dirname", "cat"] {
        let source = ["/usr/bin", "/bin"]
            .iter()
            .map(|directory| Path::new(directory).join(tool))
            .find(|path| path.exists())
            .unwrap_or_else(|| panic!("{tool} not found in /usr/bin or /bin"));
        std::os::unix::fs::symlink(source, bin_dir.join(tool)).expect("create tool symlink");
    }

    let output = bash_command()
        .arg("scripts/check-readme-badges.sh")
        .arg("--help")
        .env("PATH", &bin_dir)
        .current_dir(temp_root.path())
        .output()
        .expect("run README badge help without Python");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        output.status.success(),
        "standalone --help must exit 0 without a Python interpreter.\nOutput:\n{combined}"
    );
    assert!(
        combined.contains("Usage:"),
        "standalone --help must print the usage text.\nOutput:\n{combined}"
    );
}

#[test]
#[cfg(unix)]
fn test_unreadable_target_returns_exit_two() {
    use std::os::unix::fs::PermissionsExt;

    let temp_root = unique_temp_dir("readme-badge-unreadable");
    copy_checker_scripts(temp_root.path());
    let blocked = temp_root.path().join("blocked");
    write_file(&blocked.join("README.md"), "# README\n");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))
        .expect("make fixture directory unreadable");

    let output = bash_command()
        .arg("scripts/check-readme-badges.sh")
        .arg("blocked/README.md")
        .current_dir(temp_root.path())
        .output();
    let root_can_read = fs::read(blocked.join("README.md")).is_ok();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))
        .expect("restore fixture directory permissions");

    let output = output.expect("run README badge checker on an unreadable target");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if root_can_read {
        eprintln!("Skipping unreadable-target control because the test user can read mode 000.");
        return;
    }

    assert_eq!(
        output.status.code(),
        Some(2),
        "an unreadable target must return exit 2.\nOutput:\n{combined}"
    );
    assert!(
        combined.contains("ERROR: File not found: blocked/README.md"),
        "an unreadable target must use the input-error message.\nOutput:\n{combined}"
    );
}
