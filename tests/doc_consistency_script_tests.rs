#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;
use std::process::Command;
use std::thread;

use regex::RegexBuilder;

fn base_fixture_files() -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            r#"[package]
name = "signal-fish-server"
version = "0.1.1"
edition = "2021"
"#
            .to_string(),
        ),
        (
            "docs/library-usage.md",
            r#"# Library Usage

```toml
[dependencies]
signal-fish-server = "0.1.1"
```

```toml
[dependencies]
signal-fish-server = { version = "0.1.1", features = ["tls"] }
```
"#
            .to_string(),
        ),
        (
            "docs/getting-started.md",
            "# Getting Started\n\nhttps://raw.githubusercontent.com/Ambiguous-Interactive/signal-fish-server/v0.1.1/config.example.json\n"
                .to_string(),
        ),
        (
            ".llm/context.md",
            r#"# Context

- **Version:** 0.1.1

[v2 client sample](code-samples/protocol/v2-client-messages.jsonl)
[v2 server sample](code-samples/protocol/v2-server-messages.jsonl)
[v3 client sample](code-samples/protocol/v3-client-messages.jsonl)
[v3 server sample](code-samples/protocol/v3-server-messages.jsonl)
"#
            .to_string(),
        ),
        (
            "README.md",
            "# README\n".to_string(),
        ),
        (
            "docs/protocol.md",
            r#"# Protocol Reference

[v2 client sample](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/main/.llm/code-samples/protocol/v2-client-messages.jsonl)
[v2 server sample](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/main/.llm/code-samples/protocol/v2-server-messages.jsonl)
[v3 client sample](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/main/.llm/code-samples/protocol/v3-client-messages.jsonl)
[v3 server sample](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/main/.llm/code-samples/protocol/v3-server-messages.jsonl)
"#
            .to_string(),
        ),
        (
            ".llm/code-samples/protocol/v2-client-messages.jsonl",
            r#"{"type":"Authenticate","data":{"app_id":"...","sdk_version":"1.2.3","platform":"unity"}}
{"type":"JoinRoom","data":{"game_name":"...","player_name":"Player1","room_code":"ABC123"}}
"#
            .to_string(),
        ),
        (
            ".llm/code-samples/protocol/v2-server-messages.jsonl",
            r#"{"type":"Authenticated","data":{"app_name":"my-game","rate_limits":{"per_minute":60}}}
{"type":"ProtocolInfo","data":{"capabilities":["reconnection"],"game_data_formats":["json"]}}
"#
            .to_string(),
        ),
        (
            ".llm/code-samples/protocol/v3-client-messages.jsonl",
            r#"{"type":"Authenticate","data":{"protocol_version":3}}
{"type":"Signal","data":{}}
{"type":"TransportStatus","data":{}}
"#
            .to_string(),
        ),
        (
            ".llm/code-samples/protocol/v3-server-messages.jsonl",
            r#"{"type":"DeliveryReport","data":{}}
{"type":"SessionPlan","data":{}}
{"type":"GoingAway","data":{}}
"#
            .to_string(),
        ),
        (
            "docs/guides/rust-client.md",
            r#"# Rust Client Guide

```rust
pub enum GameDataEncoding {
    Json,
    MessagePack,
}
```
"#
            .to_string(),
        ),
        (
            "CHANGELOG.md",
            r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Keep docs aligned with protocol payloads.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#
            .to_string(),
        ),
    ]
}

fn run_checker_with_fixture(
    overrides: &[(&str, &str)],
    extra_files: &[(&str, &str)],
    args: &[&str],
) -> (i32, String) {
    run_checker_with_fixture_and_tags(overrides, extra_files, args, &[])
}

fn run_checker_with_fixture_and_tags(
    overrides: &[(&str, &str)],
    extra_files: &[(&str, &str)],
    args: &[&str],
    tags: &[&str],
) -> (i32, String) {
    let temp_root = unique_temp_dir("doc-consistency");
    let script_src = repo_root().join("scripts/check-doc-consistency.sh");
    let script_dst = temp_root.path().join("scripts/check-doc-consistency.sh");

    let script = fs::read_to_string(&script_src)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", script_src.display()));
    write_file(&script_dst, &script);

    for path in [
        "scripts/check-rust-documentation.ps1",
        "scripts/hooks/rust-documentation.ps1",
    ] {
        write_file(
            &temp_root.path().join(path),
            &fs::read_to_string(repo_root().join(path)).unwrap(),
        );
    }

    for (path, content) in base_fixture_files() {
        write_file(&temp_root.path().join(path), &content);
    }

    for (path, content) in overrides {
        write_file(&temp_root.path().join(path), content);
    }

    for (path, content) in extra_files {
        write_file(&temp_root.path().join(path), content);
    }

    if !tags.is_empty() {
        for arguments in [
            vec!["init", "--quiet"],
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
            vec!["add", "."],
            vec!["commit", "--quiet", "-m", "fixture"],
        ] {
            let status = Command::new("git")
                .args(arguments)
                .current_dir(temp_root.path())
                .status()
                .expect("run fixture Git command");
            assert!(status.success(), "fixture Git setup failed");
        }
        for tag in tags {
            let status = Command::new("git")
                .args(["tag", tag])
                .current_dir(temp_root.path())
                .status()
                .expect("create fixture release tag");
            assert!(status.success(), "fixture tag creation failed for {tag}");
        }
    }

    let mut command = bash_command();
    command.arg("scripts/check-doc-consistency.sh");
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

#[test]
#[serial_test::serial]
fn test_release_compare_rejects_existing_tag_without_dated_section() {
    let changelog = "# Changelog\n\n\
        The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n\
        ## [Unreleased]\n\n### Changed\n- Pending.\n\n\
        ## [0.2.0] - 2026-02-24\n\n### Added\n- Release notes.\n\n\
        ## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n\
        [Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.2.0...HEAD\n\
        [0.2.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.1...v0.2.0\n\
        [0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n";

    let (tagless_exit_code, tagless_output) =
        run_checker_with_fixture(&[("CHANGELOG.md", changelog)], &[], &[]);
    let (exit_code, output) =
        run_checker_with_fixture_and_tags(&[("CHANGELOG.md", changelog)], &[], &[], &["v0.1.1"]);
    assert_eq!(
        (
            exit_code,
            output.contains("compare link references unknown previous version")
        ),
        (
            tagless_exit_code,
            tagless_output.contains("compare link references unknown previous version")
        ),
        "Fetched tags changed changelog validity.\nTagless:\n{tagless_output}\nTagged:\n{output}"
    );
    assert_ne!(
        exit_code, 0,
        "Fetched tags must not make an incomplete changelog valid.\nOutput:\n{output}"
    );
    assert!(
        output.contains("compare link references unknown previous version"),
        "The failure should identify the missing dated release section.\nOutput:\n{output}"
    );
}

#[derive(Debug)]
struct ScriptCase {
    name: &'static str,
    overrides: Vec<(&'static str, &'static str)>,
    args: Vec<&'static str>,
    expected_exit: i32,
    must_contain: Vec<&'static str>,
    /// Fragments that must NOT appear in the script output.
    ///
    /// Use error-line-specific prefixes (e.g., `"  - Cargo.lock"`) rather than
    /// bare filenames to avoid false positives from diagnostic help text.
    /// The `"  - "` prefix matches the error-listed file format produced by
    /// `scripts/check-doc-consistency.sh` (see the format-stability comment
    /// near its `is_internal_path` error loop).
    must_not_contain: Vec<&'static str>,
}

fn evaluate_script_case(case: ScriptCase) -> Option<String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_checker_with_fixture(&case.overrides, &[], &case.args)
    }));

    let (exit_code, output) = match result {
        Ok(result) => result,
        Err(payload) => {
            let message = if let Some(message) = payload.downcast_ref::<&str>() {
                *message
            } else if let Some(message) = payload.downcast_ref::<String>() {
                message.as_str()
            } else {
                "unknown panic"
            };
            return Some(format!("Case '{}' panicked: {message}", case.name));
        }
    };

    let mut failures = Vec::new();
    if exit_code != case.expected_exit {
        failures.push(format!(
            "exit code mismatch. Expected: {}. Actual: {}.",
            case.expected_exit, exit_code
        ));
    }

    for needle in &case.must_contain {
        if !output.contains(needle) {
            failures.push(format!("missing expected output fragment: '{needle}'"));
        }
    }

    for needle in &case.must_not_contain {
        if output.contains(needle) {
            failures.push(format!(
                "unexpectedly contains forbidden fragment: '{needle}'"
            ));
        }
    }

    if failures.is_empty() {
        None
    } else {
        Some(format!(
            "Case '{}' failed:\n{}\nFull output:\n{}",
            case.name,
            failures.join("\n"),
            output
        ))
    }
}

#[test]
#[serial_test::serial]
fn native_extracted_test_modules_are_internal_but_runtime_stays_in_scope() {
    for (path, expected_exit) in [
        ("clients/native/src/engine_close_tests.rs", 0),
        ("clients/native/src/engine_task_tests.rs", 0),
        ("clients/native/src/engine_test.rs", 0),
        ("clients/native/src/nested/receive_tests.rs", 0),
        ("clients/native/src/engine/tests.rs", 0),
        ("clients/native/src/nested/engine/tests.rs", 0),
        ("clients/native/src/engine.rs", 1),
        ("clients/native/src/engine_tests.rs.bak", 1),
        ("clients/native/src/tests/runtime.rs", 1),
        ("clients/native/src/nested/tests/runtime.rs", 1),
    ] {
        let (exit, output) = run_checker_with_fixture(&[], &[], &["--changed-files", path]);
        assert_eq!(exit, expected_exit, "{path}: {output}");
        assert!(
            output.contains(if expected_exit == 0 {
                "No non-internal changed files detected"
            } else {
                "non-internal changes without CHANGELOG"
            }),
            "{path}: {output}"
        );
    }
}

fn evaluate_script_cases_in_batches(cases: Vec<ScriptCase>) -> Vec<String> {
    let parallelism = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, 6);
    let mut failures = Vec::new();
    let mut remaining = cases.into_iter();

    loop {
        let batch = remaining.by_ref().take(parallelism).collect::<Vec<_>>();
        if batch.is_empty() {
            break;
        }

        let batch_failures = thread::scope(|scope| {
            let handles = batch
                .into_iter()
                .map(|case| scope.spawn(move || evaluate_script_case(case)))
                .collect::<Vec<_>>();
            let mut failures = Vec::new();

            for handle in handles {
                match handle.join() {
                    Ok(Some(failure)) => failures.push(failure),
                    Ok(None) => {}
                    Err(_) => failures.push("script case worker panicked unexpectedly".to_string()),
                }
            }

            failures
        });

        failures.extend(batch_failures);
    }

    failures
}

#[test]
#[serial_test::serial]
fn test_markdown_discovery_prunes_generated_trees_at_any_depth() {
    let stale_dependency_doc =
        "# Generated\n\n```toml\n[dependencies]\nsignal-fish-server = \"0.0.9\"\n```\n";
    let generated_files = [
        "target/generated.md",
        "clients/native/target/generated.md",
        "third_party/rmp/generated.md",
        "clients/native/third_party/generated.md",
        "node_modules/package/generated.md",
        "clients/browser/node_modules/package/generated.md",
        "site/generated.md",
        "docs/site/generated.md",
        ".git/generated.md",
        ".github/test-fixtures/generated.md",
        "test-fixtures/generated.md",
        "mutants.out/generated.md",
        "fuzz/mutants.out/generated.md",
    ];

    let generated_stale_docs = generated_files
        .iter()
        .map(|path| (*path, stale_dependency_doc))
        .collect::<Vec<_>>();
    let (exit_code, output) = run_checker_with_fixture(&[], &generated_stale_docs, &[]);
    assert_eq!(
        exit_code, 0,
        "Generated/dependency Markdown trees must be pruned before version scanning.\n\
         Output:\n{output}"
    );

    let mut mixed_docs = generated_stale_docs;
    mixed_docs.push(("docs/normal-extra.md", stale_dependency_doc));
    let (exit_code, output) = run_checker_with_fixture(&[], &mixed_docs, &[]);
    assert_eq!(
        exit_code, 1,
        "A stale normal Markdown doc must still be validated.\nOutput:\n{output}"
    );
    assert!(
        output.contains("docs/normal-extra.md has stale signal-fish-server version '0.0.9'"),
        "The normal extra doc should be the reported stale dependency.\nOutput:\n{output}"
    );
    for generated_file in generated_files {
        assert!(
            !output.contains(generated_file),
            "Generated file {generated_file} should be pruned from diagnostics.\nOutput:\n{output}"
        );
    }
}

#[test]
#[serial_test::serial]
fn test_markdown_discovery_excludes_only_root_session_notes() {
    let path_dependency_doc =
        "# Local note\n\nsignal-fish-server = { path = \"../signal-fish-server\" }\n";
    let stale_dependency_doc = "# Example\n\nsignal-fish-server = \"0.0.9\"\n";
    for tags in [&[][..], &["v0.1.0"][..]] {
        let ignored_files = [
            (".gitignore", "/progress/\n"),
            ("progress/session notes/reproducer.md", path_dependency_doc),
            ("progress/session notes/stale.md", stale_dependency_doc),
        ];
        let (exit_code, output) = run_checker_with_fixture_and_tags(&[], &ignored_files, &[], tags);
        assert_eq!(
            exit_code, 0,
            "Local session notes must not enter version scanning; tags={tags:?}.\n{output}"
        );

        for path in [
            "docs/first-party.md",
            ".llm/skills/first-party.md",
            "docs/progress/first-party.md",
        ] {
            let mut mixed_files = ignored_files.to_vec();
            mixed_files.push((path, stale_dependency_doc));
            let (exit_code, output) =
                run_checker_with_fixture_and_tags(&[], &mixed_files, &[], tags);
            assert_eq!(
                exit_code, 1,
                "First-party docs must retain version checks; path={path}, tags={tags:?}.\n{output}"
            );
            assert!(
                output.contains(&format!(
                    "{path} has stale signal-fish-server version '0.0.9'"
                )),
                "The checker must name the first-party error.\n{output}"
            );
            assert!(
                !output.contains("progress/session notes/"),
                "Ignored notes must stay outside diagnostics.\n{output}"
            );
        }
    }
}

#[test]
#[serial_test::serial]
fn test_markdown_discovery_keeps_llm_guidance_in_version_sync_scope() {
    let stale_llm_doc =
        "# Agent Guidance\n\n```toml\n[dependencies]\nsignal-fish-server = \"0.0.9\"\n```\n";

    let (exit_code, output) = run_checker_with_fixture(
        &[],
        &[(".llm/skills/dependency-example.md", stale_llm_doc)],
        &[],
    );

    assert_eq!(
        exit_code, 1,
        "First-party .llm Markdown guidance that quotes the crate dependency \
         must remain in version-sync scope.\nOutput:\n{output}"
    );
    assert!(
        output.contains(
            ".llm/skills/dependency-example.md has stale signal-fish-server version '0.0.9'"
        ),
        "The stale .llm dependency example should be reported explicitly.\nOutput:\n{output}"
    );
}

#[test]
#[serial_test::serial]
fn test_doc_consistency_script_data_driven_cases() {
    let cases = vec![
        // ---------------------------------------------------------------
        // Basic fixture validation
        // ---------------------------------------------------------------
        ScriptCase {
            name: "passes_with_valid_fixture",
            overrides: vec![],
            args: vec![],
            expected_exit: 0,
            must_contain: vec!["Doc consistency checks passed"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // Version sync checks (gate 1)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "fails_on_stale_dependency_version",
            overrides: vec![(
                "docs/library-usage.md",
                "# Library Usage\n\n```toml\n[dependencies]\nsignal-fish-server = \"0.1\"\n```\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["stale signal-fish-server version '0.1'"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_stale_context_version",
            overrides: vec![(
                ".llm/context.md",
                "# Context\n\n- **Version:** 0.0.9\n\n[v2 client sample](code-samples/protocol/v2-client-messages.jsonl)\n[v2 server sample](code-samples/protocol/v2-server-messages.jsonl)\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![".llm/context.md must contain exact line"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_stale_release_config_url",
            overrides: vec![(
                "docs/getting-started.md",
                "# Getting Started\n\nhttps://raw.githubusercontent.com/Ambiguous-Interactive/signal-fish-server/v0.1.0/config.example.json\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["stale release config URL version '0.1.0'"],
            must_not_contain: vec![],
        },
        // Superset coverage: the scan validates EVERY doc that quotes the crate
        // version, not just docs/library-usage.md. A new doc that drifts must be
        // caught -- this is the class of bug that broke six CI jobs after a bump.
        // (Before the filesystem-scan rewrite this case passed silently.)
        ScriptCase {
            name: "fails_on_stale_version_in_additional_doc",
            overrides: vec![(
                "docs/quickstart.md",
                "# Quickstart\n\n```toml\n[dependencies]\nsignal-fish-server = \"0.0.9\"\n```\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "quickstart.md has stale signal-fish-server version '0.0.9'",
            ],
            must_not_contain: vec![],
        },
        // Versionless dependency examples cannot be auto-synced when
        // Cargo.toml changes and must not be allowed to pass silently.
        ScriptCase {
            name: "fails_on_path_dependency_example_without_version",
            overrides: vec![(
                "docs/contributing.md",
                "# Contributing\n\n```toml\nsignal-fish-server = { path = \"../signal-fish-server\" }\n```\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["without a parseable version"],
            must_not_contain: vec!["Doc consistency checks passed"],
        },
        ScriptCase {
            name: "fails_on_git_dependency_example_without_version_even_with_matching_tag",
            overrides: vec![(
                "docs/contributing.md",
                "# Contributing\n\n```toml\nsignal-fish-server = { git = \"https://example.invalid/repo.git\", tag = \"0.1.1\" }\n```\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["without a parseable version"],
            must_not_contain: vec!["Doc consistency checks passed"],
        },
        ScriptCase {
            name: "passes_context_version_check_with_crlf_line_endings",
            overrides: vec![(
                ".llm/context.md",
                "# Context\r\n\r\n- **Version:** 0.1.1\r\n\r\n[v2 client sample](code-samples/protocol/v2-client-messages.jsonl)\r\n[v2 server sample](code-samples/protocol/v2-server-messages.jsonl)\r\n[v3 client sample](code-samples/protocol/v3-client-messages.jsonl)\r\n[v3 server sample](code-samples/protocol/v3-server-messages.jsonl)\r\n",
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec![".llm/context.md version line matches Cargo.toml"],
            must_not_contain: vec![".llm/context.md must contain exact line"],
        },
        // ---------------------------------------------------------------
        // Changelog format checks (gate 2)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "fails_on_non_standard_unreleased_section",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n### Notes\n- Not allowed.\n\n## [0.1.0] - 2026-02-15\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["non-keep-a-changelog section"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_missing_unreleased_heading",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["must contain an exact '## [Unreleased]' heading"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_unbracketed_unreleased_heading",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## Unreleased\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["[Unreleased]' (bracketed)"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_undated_current_version_header",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.1]\n\n### Added\n- Something.\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["undated current-version header"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_missing_unreleased_link_reference",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["must define a [Unreleased]: link reference"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_release_compare_link_references_unknown_previous_version",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.2.0] - 2026-02-24\n\n### Added\n- Release notes.\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial release.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.2.0...HEAD\n[0.2.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.9.0...v0.2.0\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["compare link references unknown previous version"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_release_sections_are_not_strictly_descending",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial.\n\n## [0.2.0] - 2026-02-24\n\n### Added\n- Later.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.2.0...HEAD\n[0.2.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...v0.2.0\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["strictly descending semantic-version order"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_release_section_is_duplicated",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial.\n\n## [0.1.0] - 2026-02-16\n\n### Fixed\n- Duplicate.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["duplicate dated release section for 0.1.0"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_release_date_is_not_a_real_calendar_date",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-30\n\n### Added\n- Initial.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["invalid calendar date 2026-02-30"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_release_compare_skips_adjacent_section",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.3.0] - 2026-03-01\n\n### Added\n- Third.\n\n## [0.2.0] - 2026-02-24\n\n### Added\n- Second.\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.3.0...HEAD\n[0.3.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...v0.3.0\n[0.2.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...v0.2.0\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["must compare adjacent releases v0.2.0...v0.3.0"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_oldest_release_uses_a_compare_link",
            overrides: vec![(
                "CHANGELOG.md",
                "# Changelog\n\nThe format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n## [Unreleased]\n\n## [0.1.0] - 2026-02-15\n\n### Added\n- Initial.\n\n[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD\n[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.0.0...v0.1.0\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["oldest release [0.1.0] must link directly"],
            must_not_contain: vec![],
        },
        // ---------------------------------------------------------------
        // Protocol anti-drift checks (gate 3)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "fails_on_stale_protocol_token_in_readme",
            overrides: vec![
                (
                    "README.md",
                    "# README\n\n{\"type\":\"Authenticated\",\"data\":{\"server_version\":\"2.0.0\"}}\n",
                ),
            ],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["stale protocol token 'server_version'"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_on_stale_protocol_token_in_sample_file",
            overrides: vec![(
                ".llm/code-samples/protocol/v2-server-messages.jsonl",
                "{\"type\":\"Authenticated\",\"data\":{\"server_version\":\"2.0.0\"}}\n",
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec!["stale protocol token 'server_version'"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "allows_rust_client_guide_to_list_opt_in_rkyv_with_defaults",
            overrides: vec![(
                "docs/guides/rust-client.md",
                r#"# Rust Client Guide

```rust
pub enum GameDataEncoding {
    Json,
    MessagePack,
    Rkyv,
}
```
"#,
            )],
            args: vec![],
            expected_exit: 0,
            must_contain: vec![],
            must_not_contain: vec![
                "must not list Rkyv",
                "must include MessagePack",
                "must include Json",
            ],
        },
        ScriptCase {
            name: "fails_when_rust_client_guide_lists_opt_in_encodings_without_defaults",
            overrides: vec![(
                "docs/guides/rust-client.md",
                r#"# Rust Client Guide

```rust
pub enum GameDataEncoding {
    Protobuf,
}
```
"#,
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "GameDataEncoding sample 1 must include MessagePack",
                "GameDataEncoding sample 1 must include Json",
                "must not list opt-in Rkyv or Protobuf without the default Json and MessagePack variants",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_each_rust_client_game_data_encoding_sample_is_individually_incomplete",
            overrides: vec![(
                "docs/guides/rust-client.md",
                r#"# Rust Client Guide

```rust
pub enum GameDataEncoding {
    Json,
}
```

```rust
pub enum GameDataEncoding {
    MessagePack,
}
```
"#,
            )],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                "GameDataEncoding sample 1 must include MessagePack",
                "GameDataEncoding sample 2 must include Json",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "fails_when_context_omits_canonical_sample_references",
            overrides: vec![(".llm/context.md", "# Context\n\n- **Version:** 0.1.1\n")],
            args: vec![],
            expected_exit: 1,
            must_contain: vec![
                ".llm/context.md must reference canonical protocol sample: code-samples/protocol/v2-client-messages.jsonl",
                ".llm/context.md must reference canonical protocol sample: code-samples/protocol/v2-server-messages.jsonl",
                ".llm/context.md must reference canonical protocol sample: code-samples/protocol/v3-client-messages.jsonl",
                ".llm/context.md must reference canonical protocol sample: code-samples/protocol/v3-server-messages.jsonl",
            ],
            must_not_contain: vec![],
        },
        // ---------------------------------------------------------------
        // Changelog gate: basic non-internal detection (gate 4)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "fails_changed_files_gate_when_non_internal_without_changelog",
            overrides: vec![],
            args: vec!["--changed-files", "src/main.rs"],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG.md update",
                "src/main.rs",
                "before and after blobs in .github/internal-refactor.json",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "passes_changed_files_gate_when_non_internal_with_changelog",
            overrides: vec![],
            args: vec!["--changed-files", "src/main.rs", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["CHANGELOG.md updated alongside non-internal changes"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "client_scope_browser_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/browser/tests/deep/control.js"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_nested_runtime_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/src/tests/runtime.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_deep_runtime_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/src/nested/tests/runtime.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_tests_like",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/tests_like/runtime.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_uppercase_tests",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/Tests/control.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_client_manifest",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/Cargo.toml"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_native_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/tests/interop_e2e.rs"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_fortress_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress/tests/multiprocess.rs"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_deep_client_test",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress-wasm/tests/deep/fixtures/control.json"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_client_runtime",
            overrides: vec![],
            args: vec!["--changed-files", "clients/native/src/client.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "client_scope_compatibility_fixture_test_and_source",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress/tests/multiprocess.rs", "clients/fortress/src/main.rs"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "client_scope_wasm_compatibility_fixture_source",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress-wasm/src/nested/peer.rs"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "client_scope_fixture_plus_native_runtime",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress/src/main.rs", "clients/native/src/client.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG", "clients/native/src/client.rs"],
            must_not_contain: vec!["  - clients/fortress/src/main.rs"],
        },
        ScriptCase {
            name: "client_scope_fixture_plus_server_runtime",
            overrides: vec![],
            args: vec!["--changed-files", "clients/fortress-wasm/src/lib.rs", "src/server.rs"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG", "src/server.rs"],
            must_not_contain: vec!["  - clients/fortress-wasm/src/lib.rs"],
        },
        ScriptCase {
            name: "passes_changed_files_gate_for_internal_only_changes",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "scripts/run-local-ci.sh",
                "tests/integration_tests.rs",
                "src/server/message_router_tests.rs",
            ],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "passes_changed_files_gate_for_development_records",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "docs/development/arm-capacity-audit.md",
                "docs/development.md",
            ],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "multiple_non_internal_files_all_listed_in_error",
            overrides: vec![],
            args: vec!["--changed-files", "src/main.rs", "Cargo.toml", "README.md"],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG.md update",
                "src/main.rs",
                "Cargo.toml",
                "README.md",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "changelog_alone_does_not_fail",
            overrides: vec![],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // [Unreleased] user-visibility lint (issue #722)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "unreleased_tests_bullet_fails_user_visibility_lint",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added
- Tests: pin an internal invariant.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec!["not user-visible", "issue #722", "- Tests: pin an internal invariant."],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unreleased_ci_bullet_fails_user_visibility_lint",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added
- ci: rework the workflow matrix.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec!["not user-visible", "- ci: rework the workflow matrix."],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unreleased_bold_tests_bullet_fails_user_visibility_lint",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added
- **Tests:** pin an internal invariant.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec!["not user-visible", "- **Tests:** pin an internal invariant."],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "released_section_test_bullet_is_not_relinted",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Keep docs aligned with protocol payloads.

## [0.1.0] - 2026-02-15

### Added
- Initial release.
- Tests: frozen history is not re-linted.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // [Unreleased] single-line entry layout (issue #2059)
        // ---------------------------------------------------------------
        ScriptCase {
            name: "unreleased_wrapped_bullet_fails_single_line_style",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- A wrapped changelog entry that should be
  joined onto one line.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec![
                "[Unreleased] line 11 must stay on one line (no wrapped text)",
                "  joined onto one line.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unreleased_lazy_continuation_fails_single_line_style",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- A wrapped changelog entry that should be
joined without indentation.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec![
                "[Unreleased] line 11 must stay on one line (no wrapped text)",
                "joined without indentation.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unreleased_indented_sub_bullet_fails_single_line_style",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- A change with a second line:
  - Nested detail that should be one line.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 1,
            must_contain: vec![
                "[Unreleased] line 11 must stay on one line (no wrapped text)",
                "Nested detail that should be one line.",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "released_section_wrapped_bullet_is_not_relinted",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Keep docs aligned with protocol payloads.

## [0.1.0] - 2026-02-15

### Added
- Initial release.
- A historical wrapped entry that is
  not re-linted until its cleanup batch.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "prose_mentioning_tests_passes_user_visibility_lint",
            overrides: vec![(
                "CHANGELOG.md",
                r#"# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Improve the hosted test diagnostics visible to operators.

## [0.1.0] - 2026-02-15

### Added
- Initial release.

[Unreleased]: https://github.com/Ambiguous-Interactive/signal-fish-server/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Ambiguous-Interactive/signal-fish-server/releases/tag/v0.1.0
"#,
            )],
            args: vec!["--changed-files", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // Changelog gate: Cargo.toml / Cargo.lock edge cases
        // ---------------------------------------------------------------
        ScriptCase {
            name: "cargo_toml_is_non_internal_without_skip_flag",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.toml"],
            expected_exit: 1,
            must_contain: vec!["non-internal changes without CHANGELOG"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "cargo_lock_is_internal",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.lock"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "cargo_toml_plus_lock_fails_without_skip_flag",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.toml", "Cargo.lock"],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG",
                "Cargo.toml",
            ],
            must_not_contain: vec!["  - Cargo.lock"],
        },
        ScriptCase {
            name: "cargo_toml_plus_src_fails_without_skip_flag",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.toml", "src/lib.rs"],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG",
                "Cargo.toml",
                "src/lib.rs",
            ],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "cargo_toml_plus_lock_with_changelog_passes",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.toml", "Cargo.lock", "CHANGELOG.md"],
            expected_exit: 0,
            must_contain: vec!["CHANGELOG.md updated alongside non-internal changes"],
            must_not_contain: vec!["[ERROR]"],
        },
        // Regression test: the diagnostic help text that explains internal
        // path patterns must never cause "  - Cargo.lock" to appear as if
        // it were a non-internal error-listed file.
        ScriptCase {
            name: "cargo_toml_alone_does_not_list_lock_as_non_internal",
            overrides: vec![],
            args: vec!["--changed-files", "Cargo.toml"],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG",
                "Cargo.toml",
            ],
            must_not_contain: vec!["  - Cargo.lock"],
        },
        // ---------------------------------------------------------------
        // --skip-changelog-gate flag
        // ---------------------------------------------------------------
        ScriptCase {
            name: "skip_changelog_gate_passes_with_non_internal_changes",
            overrides: vec![],
            args: vec![
                "--skip-changelog-gate",
                "--changed-files",
                "src/main.rs",
            ],
            expected_exit: 0,
            must_contain: vec!["Changelog gate skipped"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "skip_changelog_gate_passes_with_cargo_toml_change",
            overrides: vec![],
            args: vec![
                "--skip-changelog-gate",
                "--changed-files",
                "Cargo.toml",
                "Cargo.lock",
            ],
            expected_exit: 0,
            must_contain: vec!["Changelog gate skipped"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "skip_flag_bypasses_gate_for_internal_only_cargo_lock",
            overrides: vec![],
            args: vec![
                "--skip-changelog-gate",
                "--changed-files",
                "Cargo.lock",
            ],
            expected_exit: 0,
            must_contain: vec!["Changelog gate skipped"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // Internal path classification: deeply nested paths
        // ---------------------------------------------------------------
        ScriptCase {
            name: "deep_nested_github_is_internal",
            overrides: vec![],
            args: vec!["--changed-files", ".github/workflows/deep/nested.yml"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "deep_nested_llm_is_internal",
            overrides: vec![],
            args: vec!["--changed-files", ".llm/skills/sub/deep/file.md"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "deep_nested_tests_is_internal",
            overrides: vec![],
            args: vec!["--changed-files", "tests/integration/sub/test.rs"],
            expected_exit: 0,
            must_contain: vec!["No non-internal changed files detected"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // Mixed internal + non-internal combinations
        // ---------------------------------------------------------------
        ScriptCase {
            name: "mix_internal_and_non_internal_without_changelog_fails",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "scripts/foo.sh",
                "src/main.rs",
                ".github/workflows/ci.yml",
            ],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG",
                "src/main.rs",
            ],
            must_not_contain: vec!["  - scripts/foo.sh", "  - .github/workflows/ci.yml"],
        },
        ScriptCase {
            name: "mix_internal_and_non_internal_with_changelog_passes",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "scripts/foo.sh",
                "src/main.rs",
                ".github/workflows/ci.yml",
                "CHANGELOG.md",
            ],
            expected_exit: 0,
            must_contain: vec!["CHANGELOG.md updated alongside non-internal changes"],
            must_not_contain: vec!["[ERROR]"],
        },
        // ---------------------------------------------------------------
        // Argument parsing edge cases
        // ---------------------------------------------------------------
        ScriptCase {
            name: "changed_files_without_paths_exits_with_code_2",
            overrides: vec![],
            args: vec!["--changed-files"],
            expected_exit: 2,
            must_contain: vec!["--changed-files requires at least one file path"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "unknown_argument_exits_with_code_2",
            overrides: vec![],
            args: vec!["--nonexistent-flag"],
            expected_exit: 2,
            must_contain: vec!["Unknown argument"],
            must_not_contain: vec![],
        },
        ScriptCase {
            name: "skip_flag_after_changed_files_is_rejected",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "src/main.rs",
                "--skip-changelog-gate",
            ],
            expected_exit: 2,
            must_contain: vec![
                "Unexpected flag '--skip-changelog-gate' after --changed-files",
                "must come before --changed-files",
            ],
            must_not_contain: vec![],
        },
        // ---------------------------------------------------------------
        // Dependabot squash-merge scenario (the original CI failure)
        //
        // When a human squash-merges a Dependabot PR, the changed files
        // are Cargo.toml + Cargo.lock, but the actor is the human, not
        // dependabot[bot]. The CI dep-detect step uses commit message
        // pattern matching to handle this. The script itself only sees
        // --skip-changelog-gate (set by CI) or --changed-files. This
        // test verifies the script correctly handles the skip flag for
        // the exact file set from a dependency bump.
        // ---------------------------------------------------------------
        ScriptCase {
            name: "dependabot_squash_merge_with_skip_flag_passes",
            overrides: vec![],
            args: vec![
                "--skip-changelog-gate",
                "--changed-files",
                "Cargo.toml",
                "Cargo.lock",
            ],
            expected_exit: 0,
            must_contain: vec!["Changelog gate skipped"],
            must_not_contain: vec!["[ERROR]"],
        },
        ScriptCase {
            name: "dependabot_squash_merge_without_skip_flag_fails",
            overrides: vec![],
            args: vec![
                "--changed-files",
                "Cargo.toml",
                "Cargo.lock",
                ".github/dependabot.yml",
            ],
            expected_exit: 1,
            must_contain: vec![
                "non-internal changes without CHANGELOG",
                "Cargo.toml",
            ],
            must_not_contain: vec![
                "  - Cargo.lock",
                "  - .github/dependabot.yml",
            ],
        },
    ];

    let failures = evaluate_script_cases_in_batches(cases);
    assert!(
        failures.is_empty(),
        "Doc consistency script cases failed:\n\n{}",
        failures.join("\n\n")
    );
}

/// The CI workflow's dep-detect step uses a grep ERE pattern to identify
/// dependency-bump commit messages. This test verifies that pattern against
/// real-world and edge-case commit messages.
///
/// The pattern from ci.yml (with `-i` for case-insensitive matching):
///   `(^bump |^chore\(deps\)|dependabot|dependency.bump|update.*dependencies)`
#[test]
#[serial_test::serial]
fn test_dep_detect_commit_message_pattern_data_driven() {
    // This is the ERE pattern from the CI workflow, converted to Rust regex.
    // The CI uses `grep -qiE`, so we replicate case-insensitive matching.
    let pattern = r"(^bump |^chore\(deps\)|dependabot|dependency.bump|update.*dependencies)";
    let re = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|e| panic!("Failed to compile dep-detect pattern: {e}"));

    struct CommitMsgCase {
        message: &'static str,
        should_match: bool,
        description: &'static str,
    }

    let cases = [
        // Patterns that SHOULD match (dependency bumps)
        CommitMsgCase {
            message: "chore(deps): Bump tempfile from 3.26.0 to 3.27.0 (#50)",
            should_match: true,
            description: "standard Dependabot squash-merge commit (fixed PR title)",
        },
        CommitMsgCase {
            message: "chore(deps)(deps): Bump uuid from 1.21.0 to 1.22.0 (#43)",
            should_match: true,
            description: "doubled (deps) scope from earlier Dependabot config",
        },
        CommitMsgCase {
            message: "Bump tokio from 1.49.0 to 1.50.0",
            should_match: true,
            description: "bare Bump prefix (default Dependabot title)",
        },
        CommitMsgCase {
            message: "bump serde from 1.0.200 to 1.0.201",
            should_match: true,
            description: "lowercase bump prefix",
        },
        CommitMsgCase {
            message: "chore(deps): update dependencies",
            should_match: true,
            description: "manual dependency update with chore(deps) scope",
        },
        CommitMsgCase {
            message: "Update all dependencies to latest",
            should_match: true,
            description: "manual bulk update message",
        },
        CommitMsgCase {
            message: "dependency bump: serde_json 1.0 -> 1.1",
            should_match: true,
            description: "dependency bump with space separator",
        },
        CommitMsgCase {
            message: "dependency-bump: serde_json 1.0 -> 1.1",
            should_match: true,
            description: "dependency-bump with hyphen separator (dot matches any char)",
        },
        CommitMsgCase {
            message: "Merged dependabot PR for axum update",
            should_match: true,
            description: "commit message mentioning dependabot by name",
        },
        CommitMsgCase {
            message: "chore(deps): Bump the patch-updates group with 2 updates",
            should_match: true,
            description: "grouped Dependabot PR",
        },
        // Patterns that should NOT match (real code changes)
        CommitMsgCase {
            message: "feat: add WebSocket reconnection support",
            should_match: false,
            description: "feature commit",
        },
        CommitMsgCase {
            message: "fix: resolve race condition in room cleanup",
            should_match: false,
            description: "bugfix commit",
        },
        CommitMsgCase {
            message: "refactor: extract room management into submodule",
            should_match: false,
            description: "refactoring commit",
        },
        CommitMsgCase {
            message: "docs: update API documentation for v2 protocol",
            should_match: false,
            description: "documentation commit",
        },
        CommitMsgCase {
            message: "test: add integration tests for player authority",
            should_match: false,
            description: "test-only commit",
        },
        CommitMsgCase {
            message: "chore: clean up unused imports",
            should_match: false,
            description: "chore commit without deps scope",
        },
        CommitMsgCase {
            message: "chore(ci): update workflow permissions",
            should_match: false,
            description: "CI chore without deps scope",
        },
        CommitMsgCase {
            message: "perf: optimize message serialization",
            should_match: false,
            description: "performance commit",
        },
    ];

    for case in cases {
        let matched = re.is_match(case.message);
        assert_eq!(
            matched,
            case.should_match,
            "Commit message pattern {} for '{}' ({}).\n\
             Pattern: {pattern}\n\
             Expected match: {}\n\
             Actual match: {matched}",
            if case.should_match {
                "failed to match"
            } else {
                "unexpectedly matched"
            },
            case.message,
            case.description,
            case.should_match,
        );
    }
}

// ---------------------------------------------------------------------------
// Changelog gate: test-module-only Rust diffs (issue #722)
//
// A non-internal Rust file whose hunks all start at or after the file's last
// top-level `#[cfg(test)]` line carries only unit-test work and needs no
// changelog entry, provided the marker opens the file-final test module.
// These cases need a real Git object graph (committed base plus a
// working-tree delta), so they run the checker with --diff-base HEAD inside
// a throwaway repository instead of the plain fixture runner.
// ---------------------------------------------------------------------------

const TEST_MODULE_SRC_BASE: &str = r#"pub fn ready() -> bool {
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn ready_true() {
        assert!(super::ready());
    }
}
"#;

fn run_checker_with_git_base(
    base_overrides: &[(&str, &str)],
    head_overrides: &[(&str, &str)],
    args: &[&str],
) -> (i32, String) {
    run_checker_with_committed_range(base_overrides, head_overrides, &[], &[], args)
}

fn run_checker_with_committed_range(
    base_overrides: &[(&str, &str)],
    head_overrides: &[(&str, &str)],
    worktree_overrides: &[(&str, &str)],
    executable_paths: &[&str],
    args: &[&str],
) -> (i32, String) {
    let temp_root = unique_temp_dir("doc-consistency-git-base");
    let script_src = repo_root().join("scripts/check-doc-consistency.sh");
    let script = fs::read_to_string(&script_src)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", script_src.display()));
    write_file(
        &temp_root.path().join("scripts/check-doc-consistency.sh"),
        &script,
    );

    for path in [
        "scripts/check-rust-documentation.ps1",
        "scripts/hooks/rust-documentation.ps1",
    ] {
        write_file(
            &temp_root.path().join(path),
            &fs::read_to_string(repo_root().join(path)).unwrap(),
        );
    }

    for (path, content) in base_fixture_files() {
        write_file(&temp_root.path().join(path), &content);
    }
    for (path, content) in base_overrides {
        write_file(&temp_root.path().join(path), content);
    }

    for arguments in [
        vec!["init", "--quiet"],
        vec!["config", "user.name", "Fixture"],
        vec!["config", "user.email", "fixture@example.invalid"],
        vec!["add", "."],
        vec!["commit", "--quiet", "-m", "fixture base"],
    ] {
        let status = Command::new("git")
            .args(arguments)
            .current_dir(temp_root.path())
            .status()
            .expect("run fixture Git command");
        assert!(status.success(), "fixture Git setup failed");
    }

    for (path, content) in head_overrides {
        write_file(&temp_root.path().join(path), content);
    }
    if !executable_paths.is_empty() {
        for arguments in [
            vec!["config", "core.fileMode", "false"],
            vec!["add", "."],
            [
                vec!["update-index", "--chmod=+x", "--"],
                executable_paths.to_vec(),
            ]
            .concat(),
        ] {
            let status = Command::new("git")
                .args(arguments)
                .current_dir(temp_root.path())
                .status()
                .unwrap();
            assert!(status.success(), "set fixture executable mode");
        }
    }
    if !worktree_overrides.is_empty() {
        for arguments in [
            vec!["add", "."],
            vec!["commit", "--quiet", "-m", "fixture head"],
        ] {
            let status = Command::new("git")
                .args(arguments)
                .current_dir(temp_root.path())
                .status()
                .unwrap();
            assert!(status.success(), "commit fixture range head");
        }
        for (path, content) in worktree_overrides {
            write_file(&temp_root.path().join(path), content);
        }
    }

    let mut command = bash_command();
    command.arg("scripts/check-doc-consistency.sh");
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

#[test]
#[serial_test::serial]
fn empty_staged_diff_passes_changelog_gate() {
    let (exit, output) = run_checker_with_git_base(&[], &[], &["--staged"]);

    assert_eq!(exit, 0, "an empty staged diff must pass.\n{output}");
    assert!(
        output.contains("No non-internal changed files detected"),
        "an empty staged diff must reach the gate result.\n{output}"
    );
}

#[test]
#[serial_test::serial]
fn test_only_rust_diff_passes_changelog_gate_with_diff_base() {
    let insertion = "        assert!(super::ready());\n    }\n";
    let replacement = "        assert!(super::ready());\n    }\n\n    #[test]\n    fn ready_still_true() {\n        assert!(super::ready());\n    }\n";
    let head = TEST_MODULE_SRC_BASE.replacen(insertion, replacement, 1);
    assert_ne!(head, TEST_MODULE_SRC_BASE, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", TEST_MODULE_SRC_BASE)],
        &[("src/main.rs", head.as_str())],
        &["--diff-base", "HEAD", "--changed-files", "src/main.rs"],
    );

    assert_eq!(
        exit, 0,
        "a test-module-only Rust diff must pass the changelog gate without a CHANGELOG.md update.\n{output}"
    );
    assert!(
        !output.contains("without CHANGELOG.md update"),
        "the gate must not list the test-only file as an offender.\n{output}"
    );
}

#[test]
#[serial_test::serial]
fn production_hunk_above_test_module_still_requires_changelog() {
    let head = TEST_MODULE_SRC_BASE.replace("    true", "    false");
    assert_ne!(head, TEST_MODULE_SRC_BASE, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", TEST_MODULE_SRC_BASE)],
        &[("src/main.rs", head.as_str())],
        &["--diff-base", "HEAD", "--changed-files", "src/main.rs"],
    );

    assert_ne!(
        exit, 0,
        "a production hunk above the test module must still require a changelog entry.\n{output}"
    );
    assert!(output.contains("without CHANGELOG.md update"));
    assert!(output.contains("src/main.rs"));
}

#[test]
#[serial_test::serial]
fn changed_files_mode_without_diff_base_stays_conservative() {
    // Same test-only delta as the passing case, but without --diff-base the
    // gate cannot see hunks and must keep the file in scope; the failure
    // names the flag so a missing CI wiring is diagnosable.
    let insertion = "        assert!(super::ready());\n    }\n";
    let replacement = "        assert!(super::ready());\n    }\n\n    #[test]\n    fn ready_still_true() {\n        assert!(super::ready());\n    }\n";
    let head = TEST_MODULE_SRC_BASE.replacen(insertion, replacement, 1);
    assert_ne!(head, TEST_MODULE_SRC_BASE, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", TEST_MODULE_SRC_BASE)],
        &[("src/main.rs", head.as_str())],
        &["--changed-files", "src/main.rs"],
    );

    assert_ne!(
        exit, 0,
        "without a diff base the gate must stay conservative.\n{output}"
    );
    assert!(output.contains("without CHANGELOG.md update"), "{output}");
    assert!(output.contains("--diff-base"), "{output}");
}

#[test]
#[serial_test::serial]
fn deleting_production_code_after_test_module_requires_changelog() {
    // The base file violates the file-final convention (production code
    // continues past the test module). Deleting that trailing production
    // code is a production change and must not inherit the exemption, even
    // though the deleted lines sit below the old marker.
    let base = format!("{TEST_MODULE_SRC_BASE}\npub fn after_tests() -> u8 {{\n    7\n}}\n");
    let head = format!("{TEST_MODULE_SRC_BASE}\n");
    assert_ne!(head, base, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", base.as_str())],
        &[("src/main.rs", head.as_str())],
        &["--diff-base", "HEAD", "--changed-files", "src/main.rs"],
    );

    assert_ne!(
        exit, 0,
        "deleting production code that followed the test module must require a changelog entry.\n{output}"
    );
    assert!(output.contains("without CHANGELOG.md update"));
}

#[test]
#[serial_test::serial]
fn deleting_from_a_file_without_a_test_module_requires_changelog() {
    // The base file has no test module at all, so there is no test region
    // to delete from: every non-blank deletion is a production change.
    let head = TEST_MODULE_SRC_BASE
        .lines()
        .filter(|line| line.trim() != "true")
        .collect::<Vec<_>>()
        .join("\n");
    let base = "pub fn ready() -> bool {\n    true\n}\n";
    assert_ne!(head, base, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", base)],
        &[("src/main.rs", head.as_str())],
        &["--diff-base", "HEAD", "--changed-files", "src/main.rs"],
    );

    assert_ne!(
        exit, 0,
        "a deletion from a file that never had a test module must require a changelog entry.\n{output}"
    );
    assert!(output.contains("without CHANGELOG.md update"), "{output}");
}

#[test]
#[serial_test::serial]
fn deleting_test_code_from_a_clean_module_stays_exempt() {
    // Both sides satisfy the file-final convention; removing part of the
    // test module is internal work and needs no entry.
    let head = TEST_MODULE_SRC_BASE.replacen(
        "    #[test]\n    fn ready_true() {\n        assert!(super::ready());\n    }\n",
        "",
        1,
    );
    assert_ne!(head, TEST_MODULE_SRC_BASE, "fixture edit must apply");

    let (exit, output) = run_checker_with_git_base(
        &[("src/main.rs", TEST_MODULE_SRC_BASE)],
        &[("src/main.rs", head.as_str())],
        &["--diff-base", "HEAD", "--changed-files", "src/main.rs"],
    );

    assert_eq!(
        exit, 0,
        "removing test code from a file-final test module must stay exempt.\n{output}"
    );
}

#[test]
#[serial_test::serial]
fn rustdoc_only_diff_passes_checker_but_literal_and_runtime_changes_do_not() {
    let base = "pub fn ready() -> bool { true }\n";
    for (name, changed, expected) in [
        (
            "line docs",
            "/// Readiness.\npub fn ready() -> bool { true }\n",
            0,
        ),
        (
            "block docs",
            "/** Readiness. */\npub fn ready() -> bool { true }\n",
            0,
        ),
        (
            "mixed runtime",
            "/// Readiness.\npub fn ready() -> bool { false }\n",
            1,
        ),
        (
            "attribute",
            "/// Readiness.\n#[inline]\npub fn ready() -> bool { true }\n",
            1,
        ),
    ] {
        let (code, output) = run_checker_with_git_base(
            &[("src/core.rs", base)],
            &[("src/core.rs", changed)],
            &["--diff-base", "HEAD", "--changed-files", "src/core.rs"],
        );
        assert_eq!(code, expected, "{name}: {output}");
    }
}

#[test]
#[serial_test::serial]
fn rustdoc_text_inside_a_raw_literal_still_requires_a_changelog() {
    let base = "const S: &str = r##\"\n/// Old value.\n\"##;\n";
    let changed = base.replace("Old", "New");
    let (code, output) = run_checker_with_git_base(
        &[("src/core.rs", base)],
        &[("src/core.rs", &changed)],
        &["--diff-base", "HEAD", "--changed-files", "src/core.rs"],
    );
    assert_eq!(code, 1, "literal data must stay user-visible: {output}");
}

#[test]
#[serial_test::serial]
fn rustdoc_checker_uses_both_committed_range_trees_instead_of_unstaged_content() {
    let base = "pub fn ready() -> bool { true }\n";
    let runtime = "pub fn ready() -> bool { false }\n";
    let docs = "/// Readiness.\npub fn ready() -> bool { true }\n";
    for range in ["HEAD~1...HEAD", "HEAD~1..HEAD"] {
        for (committed, disk, expected) in [(runtime, docs, 1), (docs, runtime, 0)] {
            let (code, output) = run_checker_with_committed_range(
                &[("src/core.rs", base)],
                &[("src/core.rs", committed)],
                &[("src/core.rs", disk)],
                &[],
                &["--diff-base", range, "--changed-files", "src/core.rs"],
            );
            assert_eq!(
                code, expected,
                "range={range}, committed={committed:?}, disk={disk:?}: {output}"
            );
        }
    }
}

#[test]
#[serial_test::serial]
fn rustdoc_with_mode_change_still_requires_a_changelog() {
    for args in [
        vec!["--staged"],
        vec!["--diff-base", "HEAD", "--changed-files", "src/core.rs"],
    ] {
        let (code, output) = run_checker_with_committed_range(
            &[("src/core.rs", "pub fn ready() -> bool { true }\n")],
            &[(
                "src/core.rs",
                "/// Readiness.\npub fn ready() -> bool { true }\n",
            )],
            &[],
            &["src/core.rs"],
            &args,
        );
        assert_ne!(code, 0, "mode change must require a changelog: {output}");
        assert!(output.contains("without CHANGELOG.md update"), "{output}");
    }
}
