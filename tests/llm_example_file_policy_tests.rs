#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;

fn run_checker_with_fixture(files: &[(&str, &str)], args: &[&str]) -> (i32, String) {
    let temp_root = unique_temp_dir("llm-example-policy");
    for name in ["check-llm-example-files.sh", "check_llm_example_files.py"] {
        let source = repo_root().join("scripts").join(name);
        let destination = temp_root.path().join("scripts").join(name);
        let script = fs::read_to_string(&source)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", source.display()));
        write_file(&destination, &script);
    }

    for (relative_path, content) in files {
        write_file(&temp_root.path().join(relative_path), content);
    }

    let mut command = bash_command();
    command.arg("scripts/check-llm-example-files.sh");
    for arg in args {
        command.arg(arg);
    }
    let output = command
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "Failed to run checker script in {}: {e}",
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

fn run_checker_in_repo(args: &[&str]) -> (i32, String) {
    let mut command = bash_command();
    command.arg("scripts/check-llm-example-files.sh");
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
}

#[test]
fn test_llm_example_policy_checker_data_driven_cases() {
    let cases = vec![
        ScriptCase {
            name: "passes_when_parent_skill_links_examples",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n## Real-World Cases\n\n- [example](references/example-cache.md)\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec![
                "[INFO] Checked 1 skill file(s)",
                "[OK] No inline example sections found in checked skill files.",
            ],
        },
        ScriptCase {
            name: "fails_when_inline_example_heading_exists",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n## Real-World Examples\n\n### Example 1: Cache mismatch\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "inline example heading is disallowed",
                "Move each example into the skill's references/ directory",
            ],
        },
        ScriptCase {
            name: "skips_reference_example_files",
            files: vec![(
                ".llm/skills/ci-guide/references/example-cache.md",
                "# Example\n\n## Example\n\nDetails\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[INFO] Checked 0 skill file(s)"],
        },
        ScriptCase {
            name: "passes_when_example_heading_is_inside_backtick_fence",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n```markdown\n## Example\n```\n\n## Overview\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec![
                "[INFO] Checked 1 skill file(s)",
                "[OK] No inline example sections found in checked skill files.",
            ],
        },
        ScriptCase {
            name: "passes_when_example_heading_is_inside_tilde_fence",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n~~~markdown\n### Examples\n~~~\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_example_heading_is_inside_indented_code",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n    ## Example\n\n## Overview\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_indented_code_follows_a_heading",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n    ## Example\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_indented_heading_follows_a_paragraph",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\nParagraph text.\n    ## Example\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_example_heading_is_inside_a_list_item_fence",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "- ```markdown\n  ## Example\n  ```\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_list_item_fence_content_is_indented",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "-   ```markdown\n    ## Example\n    ```\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_mixed_space_and_tab_indent_code",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# Guide\n\n \t## Example\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "passes_when_example_heading_is_inside_a_tab_indented_code_block",
            files: vec![(".llm/skills/ci-guide/SKILL.md", "# Guide\n\n\t## Example\n")],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["[OK] No inline example sections found in checked skill files."],
        },
        ScriptCase {
            name: "files_mode_ignores_fenced_example_heading",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n```markdown\n## Example\n```\n",
            )],
            args: vec!["--files", ".llm/skills/ci-guide/SKILL.md"],
            expected_exit: 0,
            must_contain: vec!["[INFO] Checked 1 explicitly provided file(s)"],
        },
        ScriptCase {
            name: "fails_when_example_heading_follows_a_closed_fence",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "# CI Guide\n\n```text\n## Example\n```\n\n## Real-World Example\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "SKILL.md:7: inline example heading is disallowed -> ## Real-World Example",
                "Move each example into the skill's references/ directory",
            ],
        },
        ScriptCase {
            name: "fails_when_heading_follows_a_list_item_fence_without_a_closer",
            files: vec![(
                ".llm/skills/ci-guide/SKILL.md",
                "- ```text\n  code\n## Example\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["SKILL.md:3: inline example heading is disallowed -> ## Example"],
        },
        ScriptCase {
            name: "files_mode_requires_arguments",
            files: vec![],
            args: vec!["--files"],
            expected_exit: 2,
            must_contain: vec!["[ERROR] --files requires at least one file argument"],
        },
    ];

    for case in cases {
        let (exit_code, output) = run_checker_with_fixture(&case.files, &case.args);

        assert_eq!(
            exit_code, case.expected_exit,
            "Case '{}' exit code mismatch.\nExpected: {}\nActual: {}\nOutput:\n{}",
            case.name, case.expected_exit, exit_code, output
        );

        for needle in case.must_contain {
            assert!(
                output.contains(needle),
                "Case '{}' missing expected output fragment: '{}'\nOutput:\n{}",
                case.name,
                needle,
                output
            );
        }
    }
}

#[test]
fn test_repository_llm_example_policy_checker_passes_on_current_repo() {
    let (exit_code, output) = run_checker_in_repo(&[]);

    assert_eq!(
        exit_code, 0,
        "Repository LLM example policy checker should pass on the current repo.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("[ERROR]"),
        "Repository LLM example policy checker reported errors unexpectedly.\nOutput:\n{output}"
    );
}
