#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;
use tempfile::TempDir;

fn run_checker_with_fixture_root(files: &[(&str, &str)], args: &[&str]) -> (i32, String, TempDir) {
    let temp_root = unique_temp_dir("md-link-text");
    let script_src = repo_root().join("scripts/check-markdown-link-text.sh");
    let script_dst = temp_root.path().join("scripts/check-markdown-link-text.sh");
    let script = fs::read_to_string(&script_src)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", script_src.display()));
    write_file(&script_dst, &script);

    for module_name in ["check_markdown_link_text.py", "markdown_code_spans.py"] {
        let module_src = repo_root().join("scripts").join(module_name);
        let module_dst = temp_root.path().join("scripts").join(module_name);
        let module = fs::read_to_string(&module_src)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", module_src.display()));
        write_file(&module_dst, &module);
    }

    // Script discovers files through git ls-files by default.
    // Initialize a local repo for deterministic fixture discovery.
    let init = bash_command()
        .arg("-lc")
        .arg("git init -q && git config user.email test@example.com && git config user.name test")
        .env_remove("GIT_INDEX_FILE")
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| panic!("Failed to initialize temporary git repo: {e}"));
    assert!(
        init.status.success(),
        "Failed to initialize temp git repo:\n{}",
        String::from_utf8_lossy(&init.stderr)
    );

    for (relative_path, content) in files {
        write_file(&temp_root.path().join(relative_path), content);
    }

    let add = bash_command()
        .arg("-lc")
        .arg("git add .")
        .env_remove("GIT_INDEX_FILE")
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| panic!("Failed to stage fixture files: {e}"));
    assert!(
        add.status.success(),
        "Failed to stage fixture files:\n{}",
        String::from_utf8_lossy(&add.stderr)
    );

    let mut command = bash_command();
    command.arg("scripts/check-markdown-link-text.sh");
    for arg in args {
        command.arg(arg);
    }

    let output = command
        .env_remove("GIT_INDEX_FILE")
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "Failed to run markdown link text checker in {}: {e}",
                temp_root.path().display()
            )
        });

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    (
        output.status.code().unwrap_or(-1),
        combined.replace("\r\n", "\n"),
        temp_root,
    )
}

fn run_checker_with_fixture(files: &[(&str, &str)], args: &[&str]) -> (i32, String) {
    let (exit_code, output, _temp_root) = run_checker_with_fixture_root(files, args);
    (exit_code, output)
}

fn run_checker_in_repo(args: &[&str]) -> (i32, String) {
    let mut command = bash_command();
    command.arg("scripts/check-markdown-link-text.sh");
    for arg in args {
        command.arg(arg);
    }
    let output = command
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("Failed to run checker script in repo root: {e}"));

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
    expected_files: Vec<(&'static str, &'static str)>,
}

#[test]
fn test_markdown_link_text_checker_data_driven_cases() {
    let cases = vec![
        ScriptCase {
            name: "passes_when_repository_has_no_markdown_files",
            files: vec![("placeholder.txt", "no markdown\n")],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_filename_style_link_text",
            files: vec![(
                "docs/a.md",
                "See [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "[testing](../.llm/skills/testing/SKILL.md) -> [Testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_human_readable_link_text",
            files: vec![(
                "docs/a.md",
                "See [Testing Core Patterns](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fix_mode_rewrites_filename_style_link",
            files: vec![(
                "docs/a.md",
                "See [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec!["--fix"],
            expected_exit: 0,
            must_contain: vec!["[OK] Applied auto-fixes for all reported links."],
            expected_files: vec![(
                "docs/a.md",
                "See [Testing](../.llm/skills/testing/SKILL.md).\n",
            )],
        },
        ScriptCase {
            name: "passes_on_inline_code_example",
            files: vec![(
                "docs/a.md",
                "Use `[testing](../.llm/skills/testing/SKILL.md)` as the anti-pattern.\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_multiline_inline_code",
            files: vec![(
                "docs/a.md",
                "Use `\n[testing](../.llm/skills/testing/SKILL.md)\nas the anti-pattern` here.\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_multiline_inline_code",
            files: vec![(
                "docs/a.md",
                "Use `\n[testing](../.llm/skills/testing/SKILL.md)\nas the anti-pattern` here.\n\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:5: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_backslash_inside_code_span",
            files: vec![(
                "docs/a.md",
                "Use `example\\` [testing](../.llm/skills/testing/SKILL.md) more`\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:1: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_between_escaped_backticks",
            files: vec![(
                "docs/a.md",
                "Use \\` and [testing](../.llm/skills/testing/SKILL.md) and \\`.\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:1: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_escaped_backtick",
            files: vec![(
                "docs/a.md",
                "Use \\` as a literal mark and see [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:1: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_unmatched_inline_backtick",
            files: vec![(
                "docs/a.md",
                "Use ` an unterminated example.\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:2: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_in_a_later_paragraph",
            files: vec![(
                "docs/a.md",
                "Use ` an unterminated example.\n\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:3: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_html_block",
            files: vec![(
                "docs/a.md",
                "Use ` literal\n<script>\n</script>\n[testing](../.llm/skills/testing/SKILL.md)\nclosing `\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:4: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_setext_heading",
            files: vec![(
                "docs/a.md",
                "Use ` literal\nTitle\n===\n[testing](../.llm/skills/testing/SKILL.md)\nclosing `\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:4: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_blockquote_boundary",
            files: vec![(
                "docs/a.md",
                "Use ` literal\n> # Heading\n[testing](../.llm/skills/testing/SKILL.md)`\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:3: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_lazy_blockquote_continuation",
            files: vec![(
                "docs/a.md",
                "> Use `\n[testing](../.llm/skills/testing/SKILL.md)\n> closing`\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_multiline_inline_code_inside_blockquote",
            files: vec![(
                "docs/a.md",
                "> Use `literal\n> [testing](../.llm/skills/testing/SKILL.md)\n> closing`\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_inline_code_in_link_label",
            files: vec![("docs/a.md", "See [`API`testing.md](./testing.md).\n")],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fix_preserves_inline_code_in_link_label",
            files: vec![("docs/a.md", "See [`API`testing.md](./testing.md).\n")],
            args: vec!["--fix"],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![("docs/a.md", "See [`API`testing.md](./testing.md).\n")],
        },
        ScriptCase {
            name: "fails_on_real_link_after_heading_backtick",
            files: vec![(
                "docs/a.md",
                "# `heading\n[testing](../.llm/skills/testing/SKILL.md)`\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:2: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_invalid_backtick_fence_opener",
            files: vec![(
                "docs/a.md",
                "```bad`info\n[testing](../.llm/skills/testing/SKILL.md)\n```\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:2: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_fenced_block_inside_blockquote",
            files: vec![(
                "docs/a.md",
                "> ~~~md\n> [testing](../.llm/skills/testing/SKILL.md)\n> ~~~\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_after_blockquote_fence",
            files: vec![(
                "docs/a.md",
                "> ~~~md\n> code\n> ~~~\n[testing](../.llm/skills/testing/SKILL.md)\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:4: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "passes_on_fenced_and_tilde_code_blocks",
            files: vec![(
                "docs/a.md",
                "```md\n[testing](../.llm/skills/testing/SKILL.md)\n```\n\n~~~md\n[other](../.llm/skills/other/SKILL.md)\n~~~\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No filename-style internal markdown links found."],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fails_on_real_link_beside_inline_code",
            files: vec![(
                "docs/a.md",
                "Use `[testing](../.llm/skills/testing/SKILL.md)`.\n\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "Found 1 filename-style internal markdown link(s).",
                "docs/a.md:3: [testing]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "fix_preserves_inline_code_and_rewrites_real_link",
            files: vec![(
                "docs/a.md",
                "Use `[testing](../.llm/skills/testing/SKILL.md)`.\n\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec!["--fix"],
            expected_exit: 0,
            must_contain: vec!["[OK] Applied auto-fixes for all reported links."],
            expected_files: vec![(
                "docs/a.md",
                "Use `[testing](../.llm/skills/testing/SKILL.md)`.\n\nSee [Testing](../.llm/skills/testing/SKILL.md).\n",
            )],
        },
        ScriptCase {
            name: "fix_preserves_multiline_inline_code",
            files: vec![(
                "docs/a.md",
                "Use `\n[testing](../.llm/skills/testing/SKILL.md)\nas the anti-pattern` here.\n\nSee [testing](../.llm/skills/testing/SKILL.md).\n",
            )],
            args: vec!["--fix"],
            expected_exit: 0,
            must_contain: vec!["[OK] Applied auto-fixes for all reported links."],
            expected_files: vec![(
                "docs/a.md",
                "Use `\n[testing](../.llm/skills/testing/SKILL.md)\nas the anti-pattern` here.\n\nSee [Testing](../.llm/skills/testing/SKILL.md).\n",
            )],
        },
        ScriptCase {
            name: "humanizes_skill_directory_with_anchor",
            files: vec![(
                "docs/a.md",
                "See [testing-core](../.llm/skills/testing-core/SKILL.md#patterns).\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "[testing-core](../.llm/skills/testing-core/SKILL.md#patterns) -> [Testing Core]",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "accepts_explicit_files_mode",
            files: vec![
                ("docs/a.md", "See [Testing](../.llm/skills/testing/SKILL.md).\n"),
                ("docs/b.md", "See [testing](../.llm/skills/testing/SKILL.md).\n"),
            ],
            args: vec!["--files", "docs/a.md"],
            expected_exit: 0,
            must_contain: vec![
                "Scanning 1 explicitly provided file(s)...",
                "[OK] No filename-style internal markdown links found.",
            ],
            expected_files: vec![],
        },
        ScriptCase {
            name: "warns_for_missing_explicit_file",
            files: vec![("placeholder.txt", "no markdown\n")],
            args: vec!["--files", "docs/missing.md"],
            expected_exit: 0,
            must_contain: vec![
                "[WARN] Skipping non-existent file: docs/missing.md",
                "Skipped 1 missing file argument(s).",
            ],
            expected_files: vec![],
        },
    ];

    for case in cases {
        let (exit_code, output, temp_root) = run_checker_with_fixture_root(&case.files, &case.args);
        assert_eq!(
            exit_code, case.expected_exit,
            "Case '{}' exit code mismatch.\nExpected: {}\nActual: {}\nOutput:\n{}",
            case.name, case.expected_exit, exit_code, output
        );

        for needle in case.must_contain {
            assert!(
                output.contains(needle),
                "Case '{}' missing expected output fragment: '{}'.\nOutput:\n{}",
                case.name,
                needle,
                output
            );
        }

        for (relative_path, expected) in case.expected_files {
            let actual =
                fs::read_to_string(temp_root.path().join(relative_path)).unwrap_or_else(|e| {
                    panic!("Case '{}' failed to read {relative_path}: {e}", case.name)
                });
            assert_eq!(
                actual, expected,
                "Case '{}' file content mismatch for {relative_path}",
                case.name
            );
        }
    }
}

#[test]
fn test_help_and_usage_errors() {
    let (exit_code, output) = run_checker_with_fixture(&[], &["--help"]);
    assert_eq!(exit_code, 0, "--help must succeed.\nOutput:\n{output}");
    assert!(
        output.contains("Usage:") && output.contains("--fix") && output.contains("--files"),
        "--help must print the checker usage.\nOutput:\n{output}"
    );

    let (exit_code, output) = run_checker_with_fixture(&[], &["--unknown"]);
    assert_eq!(
        exit_code, 2,
        "unknown options must be usage errors.\nOutput:\n{output}"
    );
    assert!(
        output.contains("[ERROR] Unknown argument: --unknown"),
        "the usage error must name the unknown argument.\nOutput:\n{output}"
    );

    let (exit_code, output) = run_checker_with_fixture(&[], &["--files"]);
    assert_eq!(
        exit_code, 2,
        "--files without paths must be a usage error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("[ERROR] --files requires at least one file argument"),
        "the usage error must explain --files.\nOutput:\n{output}"
    );
}

#[test]
fn test_fix_preserves_crlf_line_endings() {
    let (exit_code, output, temp_root) = run_checker_with_fixture_root(
        &[(
            "docs/a.md",
            "See [testing](../.llm/skills/testing/SKILL.md).\r\n",
        )],
        &["--fix"],
    );

    assert_eq!(exit_code, 0, "fix mode must succeed.\nOutput:\n{output}");
    let actual = fs::read(temp_root.path().join("docs/a.md"))
        .unwrap_or_else(|e| panic!("Failed to read fixed fixture: {e}"));
    assert_eq!(
        actual, b"See [Testing](../.llm/skills/testing/SKILL.md).\r\n",
        "fix mode must preserve CRLF line endings"
    );
}

#[test]
fn test_repository_markdown_link_text_checker_passes_on_current_repo() {
    let (exit_code, output) = run_checker_in_repo(&[]);

    assert_eq!(
        exit_code, 0,
        "Repository markdown link text checker should pass on current repo.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("[ERROR]"),
        "Repository markdown link text checker reported errors unexpectedly.\nOutput:\n{output}"
    );
}
