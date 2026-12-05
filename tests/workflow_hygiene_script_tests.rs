#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn utc_date_days_ago(days_ago: u64) -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock must be after the Unix epoch")
        .as_secs();
    let days = (seconds / 86_400) as i64 - days_ago as i64;

    // Howard Hinnant's civil-from-days conversion.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let mut year = yoe + era * 400;
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}")
}

fn run_hygiene_with_fixture(
    workflow_name: &str,
    workflow_content: &str,
    extra_files: &[(&str, &str)],
) -> (bool, String) {
    run_hygiene_with_fixture_env(workflow_name, workflow_content, extra_files, &[], None)
}

fn run_hygiene_with_fixture_env(
    workflow_name: &str,
    workflow_content: &str,
    extra_files: &[(&str, &str)],
    envs: &[(&str, &str)],
    path_prefix: Option<&std::path::Path>,
) -> (bool, String) {
    let temp_root = unique_temp_dir("workflow-hygiene");
    let workflow_path = temp_root
        .path()
        .join(format!(".github/workflows/{workflow_name}"));

    for name in ["check-workflow-hygiene.sh", "check_workflow_hygiene.py"] {
        let script_src = repo_root().join("scripts").join(name);
        let script_dst = temp_root.path().join("scripts").join(name);
        let script = fs::read_to_string(&script_src)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", script_src.display()));
        write_file(&script_dst, &script);
    }
    write_file(&workflow_path, workflow_content);
    for (relative_path, content) in extra_files {
        write_file(&temp_root.path().join(relative_path), content);
    }

    let mut command = bash_command();
    command
        .arg("scripts/check-workflow-hygiene.sh")
        .current_dir(temp_root.path());
    for (key, value) in envs {
        command.env(key, value);
    }
    if let Some(path_prefix) = path_prefix {
        let existing_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![path_prefix.to_path_buf()];
        paths.extend(std::env::split_paths(&existing_path));
        let joined = std::env::join_paths(paths).expect("failed to join PATH for fixture");
        command.env("PATH", joined);
    }

    let output = command.output().unwrap_or_else(|e| {
        panic!(
            "Failed to run workflow hygiene script in {}: {e}",
            temp_root.path().display()
        )
    });

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    (output.status.success(), combined)
}

fn run_hygiene_with_workflow(workflow_name: &str, workflow_content: &str) -> (bool, String) {
    run_hygiene_with_fixture(workflow_name, workflow_content, &[])
}

#[test]
fn test_workflow_hygiene_scopes_docker_metadata_policy_to_named_step() {
    let workflow = r#"name: Docker Publish
on: [push]
# Historical note: docker/metadata-action used to be called here.
jobs:
  publish:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Prepare Docker metadata
        shell: bash
        # Historical note: docker/metadata-action used to be called here.
        env:
          IMAGE: ${{ steps.image.outputs.name }}
        run: echo "tags=${IMAGE}:latest" >> "$GITHUB_OUTPUT"
      - name: Document unrelated API client
        run: echo "curl api.github.com is not part of metadata generation"
"#;

    let (success, output) = run_hygiene_with_workflow("docker-publish.yml", workflow);

    assert!(
        success,
        "Docker metadata hygiene must ignore comments and unrelated steps.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("local metadata step must not use repository API"),
        "Only the named local metadata step belongs to this policy.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_rejects_api_lookup_inside_docker_metadata_step() {
    let workflow = r#"name: Docker Publish
on: [push]
jobs:
  publish:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Prepare Docker metadata
        shell: bash
        env:
          IMAGE: ${{ steps.image.outputs.name }}
        run: curl https://api.github.com/repos/example/repository
      - name: Build
        run: echo done
"#;

    let (success, output) = run_hygiene_with_workflow("docker-publish.yml", workflow);

    assert!(
        !success,
        "Network metadata lookup must fail Docker workflow hygiene.\nOutput:\n{output}"
    );
    assert!(
        output.contains("local metadata step must not use repository API"),
        "Expected a metadata-step API lookup diagnostic.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_detects_missing_locked_in_multiline_cargo_command() {
    let workflow = r#"name: Test Workflow
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run tests
        run: |
          cargo test \
            --all-features \
            --no-fail-fast
"#;

    let (success, output) = run_hygiene_with_workflow("missing-locked.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should exit success for warning-only cases.\nOutput:\n{output}"
    );
    assert!(
        output.contains("missing --locked flag"),
        "Expected missing --locked warning for multiline cargo command.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_accepts_locked_flag_on_later_multiline_line() {
    let workflow = r#"name: Test Workflow
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run tests
        run: |
          cargo test \
            --all-features \
            --locked \
            --no-fail-fast
"#;

    let (success, output) = run_hygiene_with_workflow("locked-on-next-line.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed when no errors are found.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("missing --locked flag"),
        "Did not expect missing --locked warning when --locked is present on a continued line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_ignores_cargo_strings_outside_run_blocks() {
    let workflow = r#"name: Cache cargo registry and build
on: [push]
jobs:
  cache:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Cache cargo registry
        uses: actions/cache@v4
        with:
          path: ~/.cargo/registry
          key: test-cargo-cache
"#;

    let (success, output) = run_hygiene_with_workflow("non-run-cargo.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should not fail on metadata-only cargo strings.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("missing --locked flag"),
        "Metadata-only cargo strings should not be interpreted as cargo commands.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_ignores_cargo_version_probe_commands() {
    let workflow = r#"name: Tool Versions
on: [push]
jobs:
  versions:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Show versions
        run: |
          cargo -V
          cargo --version
          cargo version
          cargo clippy -V
          cargo fmt --version
"#;

    let (success, output) = run_hygiene_with_workflow("cargo-version-probes.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed for version-only cargo commands.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("missing --locked flag"),
        "Cargo version probe commands should not require --locked.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_does_not_let_pipeline_version_probe_exempt_build_command() {
    let workflow = r#"name: Pipeline Cargo Commands
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Test with diagnostic probe
        run: cargo test | cargo --version
"#;

    let (success, output) = run_hygiene_with_workflow("pipeline-cargo.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should exit success for warning-only cases.\nOutput:\n{output}"
    );
    assert!(
        output.contains("'cargo test' missing --locked flag"),
        "A later cargo version probe in a pipeline must not exempt an earlier cargo test command.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_does_not_let_background_version_probe_exempt_build_command() {
    let workflow = r#"name: Background Cargo Commands
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Test with backgrounded diagnostic probe
        run: |
          cargo test & cargo --version
          cargo clippy --version & cargo test
"#;

    let (success, output) = run_hygiene_with_workflow("background-cargo.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should exit success for warning-only cases.\nOutput:\n{output}"
    );

    let cargo_test_warning_count = output.matches("'cargo test' missing --locked flag").count();
    assert_eq!(
        cargo_test_warning_count, 2,
        "Standalone background operators must split cargo statements without letting version probes exempt cargo test commands.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_exempts_cargo_audit_from_locked_warning() {
    let workflow = r#"name: Audit Workflow
on: [push]
jobs:
  audit:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run cargo-audit
        run: cargo audit
"#;

    let (success, output) = run_hygiene_with_workflow("audit.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed for cargo-audit.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("missing --locked flag"),
        "cargo-audit reads Cargo.lock directly and should not require --locked.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_exempts_cargo_fuzz_from_locked_warning() {
    // cargo-fuzz (0.12/0.13) rejects --locked on `cargo fuzz run`, so the
    // checker must not warn that `cargo fuzz` is missing --locked.
    let workflow = r#"name: Fuzz Workflow
on: [push]
jobs:
  fuzz:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run cargo-fuzz
        run: cargo fuzz run target -- -runs=1000
"#;

    let (success, output) = run_hygiene_with_workflow("fuzz.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed for cargo-fuzz.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("missing --locked flag"),
        "cargo-fuzz rejects --locked and should be exempt from the requirement.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_still_requires_locked_for_cargo_mutants() {
    // cargo-mutants is NOT exempt: it forwards --locked via --cargo-arg=--locked,
    // so a bare `cargo mutants` must still warn.
    let workflow = r#"name: Mutants Workflow
on: [push]
jobs:
  mutants:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run cargo-mutants
        run: cargo mutants --no-shuffle --shard 0/6 -j 4
"#;

    let (success, output) = run_hygiene_with_workflow("mutants-missing-locked.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should exit success for warning-only cases.\nOutput:\n{output}"
    );
    assert!(
        output.contains("'cargo mutants' missing --locked flag"),
        "cargo mutants must still require --locked (forwarded via --cargo-arg=--locked).\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_accepts_cargo_mutants_with_cargo_arg_locked() {
    // --cargo-arg=--locked satisfies the substring check and is the correct way
    // to pin cargo-mutants to Cargo.lock (a bare --locked is rejected by the tool).
    let workflow = r#"name: Mutants Workflow
on: [push]
jobs:
  mutants:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Run cargo-mutants
        run: cargo mutants --no-shuffle --shard 0/6 -j 4 --cargo-arg=--locked
"#;

    let (success, output) = run_hygiene_with_workflow("mutants-with-locked.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed when cargo mutants pins --locked.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("'cargo mutants' missing --locked flag"),
        "Did not expect a missing --locked warning when --cargo-arg=--locked is present.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_flags_multiline_cargo_sbom_locked_as_error() {
    let workflow = r#"name: SBOM Workflow
on: [push]
jobs:
  sbom:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Generate SBOM
        run: |
          cargo sbom \
            --locked \
            --output-format cyclone_dx_json_1_5 > sbom.cdx.json
"#;

    let (success, output) = run_hygiene_with_workflow("sbom-locked.yml", workflow);

    assert!(
        !success,
        "Workflow hygiene script must fail when cargo sbom uses --locked.\nOutput:\n{output}"
    );
    assert!(
        output.contains("cargo sbom does not support --locked"),
        "Expected cargo sbom incompatibility error.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_fails_on_npx_usage_in_automation_scripts() {
    let workflow = r#"name: Minimal Workflow
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - run: echo "ok"
"#;

    let (success, output) = run_hygiene_with_fixture(
        "npx-policy.yml",
        workflow,
        &[(
            "scripts/check-docs.sh",
            "#!/usr/bin/env bash\nnpx --yes markdownlint-cli2 '**/*.md'\n",
        )],
    );

    assert!(
        !success,
        "Workflow hygiene script must fail when automation scripts use npx.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Uses npx invocation in automation"),
        "Expected npx policy violation message.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_fails_on_external_latest_image_usage() {
    let workflow = r#"name: Minimal Workflow
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - run: echo "ok"
"#;

    let (success, output) = run_hygiene_with_fixture(
        "external-latest.yml",
        workflow,
        &[(
            "scripts/check-docs.sh",
            "#!/usr/bin/env bash\ndocker run davidanson/markdownlint-cli2:latest '**/*.md'\n",
        )],
    );

    assert!(
        !success,
        "Workflow hygiene script must fail when automation scripts use external ':latest' image tags.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Uses mutable Docker tag ':latest'"),
        "Expected Docker latest-tag policy violation message.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_allows_first_party_latest_image_usage() {
    let workflow = r#"name: Minimal Workflow
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - run: echo "ok"
"#;

    let (success, output) = run_hygiene_with_fixture(
        "first-party-latest.yml",
        workflow,
        &[(
            "scripts/check-docs.sh",
            "#!/usr/bin/env bash\ndocker run ghcr.io/ambiguous-interactive/signal-fish-server:latest --help\n",
        )],
    );

    assert!(
        success,
        "Workflow hygiene script should allow first-party image ':latest' tags.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Uses mutable Docker tag ':latest'"),
        "Did not expect external-latest policy error for first-party image usage.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_fails_on_malformed_remote_action_reference() {
    let workflow = r#"name: Malformed Uses
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("malformed-uses.yml", workflow);

    assert!(
        !success,
        "Workflow hygiene script must fail on malformed remote action refs.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Malformed remote action reference"),
        "Expected malformed action reference violation message.\nOutput:\n{output}"
    );
    assert!(
        output.contains("owner/repo@ref"),
        "Expected remediation guidance to include owner/repo@ref syntax.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_fails_on_commit_hash_action_reference() {
    let workflow = r#"name: Commit Hash Uses
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("commit-hash-uses.yml", workflow);

    assert!(
        !success,
        "Workflow hygiene script must fail on commit-hash action refs.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Action uses commit hash ref (disallowed)"),
        "Expected commit-hash policy violation message.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_accepts_explicit_version_action_references() {
    let workflow = r#"name: Versioned Uses
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout@v6.0.3
      - uses: docker/build-push-action@v6.19.2
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("versioned-uses.yml", workflow);

    assert!(
        success,
        "Workflow hygiene script should succeed when remote actions use explicit version tags.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Action uses commit hash ref (disallowed)"),
        "Did not expect commit-hash policy violations for explicit version tags.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Action uses invalid ref format"),
        "Did not expect invalid-ref errors for explicit version tags.\nOutput:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn test_workflow_hygiene_validates_action_tags_when_enabled() {
    let temp_root = unique_temp_dir("workflow-hygiene-fake-git");
    let fake_bin = temp_root.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_git = fake_bin.join("git");
    write_file(
        &fake_git,
        r#"#!/usr/bin/env bash
set -euo pipefail

if [ "${1:-}" = "remote" ]; then
  exit 1
fi

if [ "${1:-}" = "ls-remote" ]; then
  tag_ref="${@: -1}"
  case "$tag_ref" in
    refs/tags/v1.2.3)
      exit 0
      ;;
    *)
      exit 2
      ;;
  esac
fi

exit 1
"#,
    );
    let mut perms = fs::metadata(&fake_git)
        .expect("failed to stat fake git")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_git, perms).expect("failed to chmod fake git");

    let valid_workflow = r#"name: Existing Action Tag
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout@v1.2.3
      - run: echo ok
"#
    .replace('\n', "\r\n");
    let (success, output) = run_hygiene_with_fixture_env(
        "existing-action-tag.yml",
        &valid_workflow,
        &[],
        &[("SIGNAL_FISH_CHECK_ACTION_REF_TAGS", "1")],
        Some(&fake_bin),
    );
    assert!(
        success,
        "Workflow hygiene script should accept existing action tags when live tag \
         validation is enabled.\nOutput:\n{output}"
    );
    assert!(
        output.contains("All checked GitHub Actions version tags exist upstream"),
        "Expected live tag validation success message.\nOutput:\n{output}"
    );

    let invalid_workflow = r#"name: Missing Action Tag
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout@v9.9.9
      - run: echo ok
"#;
    let (success, output) = run_hygiene_with_fixture_env(
        "missing-action-tag.yml",
        invalid_workflow,
        &[],
        &[("SIGNAL_FISH_CHECK_ACTION_REF_TAGS", "1")],
        Some(&fake_bin),
    );
    assert!(
        !success,
        "Workflow hygiene script must fail when an explicit action tag does not \
         exist upstream and live validation is enabled.\nOutput:\n{output}"
    );
    assert!(
        output.contains("GitHub Actions tag does not exist upstream: actions/checkout@v9.9.9"),
        "Expected missing tag diagnostic.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_pull_request_rust_cache_save_if_policy_matrix() {
    struct Case<'a> {
        name: &'a str,
        workflow: &'a str,
        expect_success: bool,
        expected_substrings: &'a [&'a str],
        forbidden_substrings: &'a [&'a str],
    }

    let cases = [
        Case {
            name: "rust-cache-missing-save-if.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
    push:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
            - run: cargo test --locked
"#,
            expect_success: false,
            expected_substrings: &[
                "rust-cache step in pull_request workflow must define with.save-if",
            ],
            forbidden_substrings: &[],
        },
        Case {
            name: "rust-cache-with-save-if.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
    push:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: ${{ github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository }}
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "1 fork-gated, 0 restore-only",
            ],
            forbidden_substrings: &[
                "rust-cache step in pull_request workflow must define with.save-if",
                "rust-cache save-if must gate fork PR writes",
            ],
        },
        Case {
            name: "rust-cache-with-double-quoted-pr-literal.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: ${{ github.event_name != "pull_request" || github.event.pull_request.head.repo.full_name == github.repository }}
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "1 fork-gated, 0 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-with-multiline-save-if.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: |
                        ${{ github.event_name != 'pull_request' ||
                                github.event.pull_request.head.repo.full_name == github.repository }}
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "1 fork-gated, 0 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-weak-save-if.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: ${{ true }}
            - run: cargo test --locked
"#,
            expect_success: false,
            expected_substrings: &[
                "rust-cache save-if must gate fork PR writes",
                "Detected save-if expression (normalized):",
            ],
            forbidden_substrings: &[],
        },
        Case {
            name: "rust-cache-weak-partial-gate.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: ${{ github.event_name != 'pull_request' }}
            - run: cargo test --locked
"#,
            expect_success: false,
            expected_substrings: &[
                "rust-cache save-if must gate fork PR writes",
                "Detected save-if expression (normalized):",
            ],
            forbidden_substrings: &[],
        },
        Case {
            name: "rust-cache-restore-only-save-if-false.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: false
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "0 fork-gated, 1 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-restore-only-save-if-false-with-comment.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: false # restore only
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "0 fork-gated, 1 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-restore-only-save-if-expression.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: ${{ false }}
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "0 fork-gated, 1 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-restore-only-save-if-quoted.yml",
            workflow: r#"name: Rust Cache Policy
on:
    pull_request:
jobs:
    lint:
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
              with:
                save-if: "false"
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[
                "define safe save-if policies",
                "0 fork-gated, 1 restore-only",
            ],
            forbidden_substrings: &["rust-cache save-if must gate fork PR writes"],
        },
        Case {
            name: "rust-cache-non-pr-string.yml",
            workflow: r#"name: Rust Cache Policy
on: [push]
jobs:
    lint:
        if: contains(github.event.pull_request.labels.*.name, 'deps')
        runs-on: ubuntu-latest
        timeout-minutes: 10
        steps:
            - uses: actions/checkout@v6.0.3
            - uses: Swatinem/rust-cache@v2.9.1
            - run: cargo test --locked
"#,
            expect_success: true,
            expected_substrings: &[],
            forbidden_substrings: &[
                "rust-cache step in pull_request workflow must define with.save-if",
            ],
        },
    ];

    for case in cases {
        let (success, output) = run_hygiene_with_workflow(case.name, case.workflow);

        assert_eq!(
            success, case.expect_success,
            "Workflow hygiene script success mismatch for {}.\nOutput:\n{}",
            case.name, output
        );

        for expected in case.expected_substrings {
            assert!(
                output.contains(expected),
                "Expected output for {} to include '{}'.\nOutput:\n{}",
                case.name,
                expected,
                output
            );
        }

        for forbidden in case.forbidden_substrings {
            assert!(
                !output.contains(forbidden),
                "Did not expect output for {} to include '{}'.\nOutput:\n{}",
                case.name,
                forbidden,
                output
            );
        }
    }
}

#[test]
fn test_workflow_hygiene_accepts_shared_review_workflow_commit() {
    let workflow = r#"name: Shared Review
on: [push]
jobs:
  review:
    uses: Ambiguous-Interactive/review-tools/.github/workflows/openai-review.yml@e37d0ef1195ee247382c92dd8f6370c0b732960b
    with:
      timeout-minutes: 15
"#;
    let (success, output) = run_hygiene_with_workflow("shared-review.yml", workflow);
    assert!(success, "Shared workflow commit must be accepted: {output}");
}

#[test]
fn test_workflow_hygiene_rejects_python_cache_without_python_project() {
    let workflow = r#"name: Python Cache
on: [push]
jobs:
  python:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/setup-python@v5.0.0
        with:
          cache: pip
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("python-cache.yml", workflow);
    assert!(
        !success,
        "A pip cache without a Python project must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Uses Python pip cache but no Python project files found"),
        "Expected the pip-cache diagnostic.\nOutput:\n{output}"
    );

    let (success, output) =
        run_hygiene_with_fixture("python-cache.yml", workflow, &[("requirements.txt", "")]);
    assert!(
        success,
        "A declared Python project may use the pip cache.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Uses Python pip cache but no Python project files found"),
        "Did not expect a pip-cache diagnostic for a Python project.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_rejects_moving_toolchain_aliases() {
    let moving = r#"name: Moving Toolchain
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: stable
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("moving-toolchain.yml", moving);
    assert!(
        !success,
        "A moving toolchain alias must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Uses moving Rust toolchain alias in workflow: "),
        "Expected the moving-toolchain diagnostic.\nOutput:\n{output}"
    );

    let pinned = moving.replace("toolchain: stable", "toolchain: 1.94.0");
    let (success, output) = run_hygiene_with_workflow("pinned-toolchain.yml", &pinned);
    assert!(success, "A pinned toolchain must pass.\nOutput:\n{output}");
    assert!(
        !output.contains("Uses moving Rust toolchain alias in workflow: "),
        "Did not expect a moving-toolchain diagnostic for a pin.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_rejects_missing_trailing_newline_and_empty_files() {
    let no_newline = "name: No Newline\non: [push]\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    timeout-minutes: 10\n    steps:\n      - run: echo ok";
    let (success, output) = run_hygiene_with_workflow("no-newline.yml", no_newline);
    assert!(
        !success,
        "A workflow without a trailing newline must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing trailing newline at end of file"),
        "Expected the trailing-newline diagnostic.\nOutput:\n{output}"
    );

    let (success, output) = run_hygiene_with_workflow("empty-workflow.yml", "");
    assert!(!success, "An empty workflow must fail.\nOutput:\n{output}");
    assert!(
        output.contains("File is empty"),
        "Expected the empty-file diagnostic.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_warns_when_jobs_have_no_timeout() {
    let workflow = r#"name: No Timeout
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("no-timeout.yml", workflow);
    assert!(
        success,
        "A missing timeout is a warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("No timeout-minutes found"),
        "Expected the missing-timeout diagnostic.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_rejects_windows_bash_syntax_without_shell() {
    let workflow = r#"name: Windows Bash
on: [push]
jobs:
  windows:
    runs-on: windows-latest
    timeout-minutes: 10
    steps:
      - name: Build
        run: |
          set -euo pipefail
          echo "ok"
"#;

    let (success, output) = run_hygiene_with_workflow("windows-bash.yml", workflow);
    assert!(
        !success,
        "Bash syntax in a Windows job without shell: bash must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains(r#"Step "Build" uses Bash syntax without shell: bash"#),
        "Expected the Windows shell diagnostic.\nOutput:\n{output}"
    );

    let explicit = workflow.replace(
        "      - name: Build\n",
        "      - name: Build\n        shell: bash\n",
    );
    let (success, output) = run_hygiene_with_workflow("windows-bash-explicit.yml", &explicit);
    assert!(
        success,
        "Bash syntax in a Windows job with shell: bash must pass.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("uses Bash syntax without shell: bash"),
        "Did not expect a Windows shell diagnostic for an explicit shell.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_reports_stale_and_recent_nightly_toolchains() {
    let stale = r#"name: Stale Nightly
# Nightly Version: 2020-01-01
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: nightly-2020-01-01
      - run: echo ok
"#;

    let (success, output) = run_hygiene_with_workflow("stale-nightly.yml", stale);
    assert!(
        !success,
        "A nightly toolchain over one year old must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Nightly toolchain is over 1 year old"),
        "Expected the stale-nightly diagnostic.\nOutput:\n{output}"
    );

    let recent_date = utc_date_days_ago(1);
    let recent = stale.replace("2020-01-01", &recent_date);
    let (success, output) = run_hygiene_with_workflow("recent-nightly.yml", &recent);
    assert!(
        success,
        "A recent nightly toolchain must pass.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Nightly toolchain is recent"),
        "Expected the recent-nightly success message.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_detects_multiline_windows_bash_if() {
    let workflow = r#"name: Windows If
on: [push]
jobs:
  windows:
    runs-on: windows-latest
    timeout-minutes: 10
    steps:
      - name: Conditional
        run: |
          if true;
          then
            echo ok
          fi
"#;

    let (success, output) = run_hygiene_with_workflow("windows-if.yml", workflow);
    assert!(
        !success,
        "A multiline Bash if/then must fail without shell: bash.\nOutput:\n{output}"
    );
    assert!(
        output.contains(r#"Step "Conditional" uses Bash syntax without shell: bash"#),
        "Expected the multiline Windows shell diagnostic.\nOutput:\n{output}"
    );

    let explicit = workflow.replace(
        "      - name: Conditional\n",
        "      - name: Conditional\n        shell: bash\n",
    );
    let (success, output) = run_hygiene_with_workflow("windows-if-explicit.yml", &explicit);
    assert!(
        success,
        "A multiline Bash if/then must pass with shell: bash.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_ignores_unicode_line_separators() {
    let workflow = "name: Unicode\non: [push]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    timeout-minutes: 10\n    steps:\n      - name: \"before\u{2028}uses: notes\"\n        run: echo ok\n";
    let (success, output) = run_hygiene_with_workflow("unicode.yml", workflow);
    assert!(
        success,
        "A Unicode line separator inside a scalar must not become a uses key.\n\
         Output:\n{output}"
    );
    assert!(
        !output.contains("Malformed remote action reference"),
        "Did not expect a malformed action from a quoted scalar.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_ignores_dot_prefixed_workflows_and_scripts() {
    let workflow = r#"name: Minimal
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - run: echo ok
"#;
    let (success, output) = run_hygiene_with_fixture(
        "minimal.yml",
        workflow,
        &[
            (".github/workflows/.draft.yml", ""),
            (
                "scripts/.hidden.sh",
                "#!/usr/bin/env bash\nnpx --yes example\n",
            ),
        ],
    );
    assert!(
        success,
        "Dot-prefixed wildcard entries must stay outside the scan scope.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("File is empty"),
        "Did not expect the hidden workflow to be scanned.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Uses npx invocation"),
        "Did not expect the hidden script to be scanned.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_ignores_cargo_example_with_repeated_spaces() {
    let workflow = r#"name: Cargo Example
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Documentation example
        run: echo "Use cargo  sbom --locked as an example"
"#;
    let (success, output) = run_hygiene_with_workflow("cargo-example.yml", workflow);
    assert!(
        success,
        "A quoted example with repeated spaces is not a cargo command.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("cargo sbom does not support --locked"),
        "Did not expect a cargo diagnostic from quoted example text.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_flushes_final_windows_step_before_next_job() {
    let workflow = r#"name: Windows Then Linux
on: [push]
jobs:
  windows:
    runs-on: windows-latest
    timeout-minutes: 10
    steps:
      - name: Final
        run: |
          set -euo pipefail
  linux:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - run: echo ok
"#;
    let (success, output) = run_hygiene_with_workflow("windows-final.yml", workflow);
    assert!(
        !success,
        "A pending Windows step must be checked before the next job starts.\n\
         Output:\n{output}"
    );
    assert!(
        output.contains(r#"Step "Final" uses Bash syntax without shell: bash"#),
        "Expected the final Windows step diagnostic.\nOutput:\n{output}"
    );

    let explicit = workflow.replace(
        "      - name: Final\n",
        "      - name: Final\n        shell: bash\n",
    );
    let (success, output) = run_hygiene_with_workflow("windows-final-explicit.yml", &explicit);
    assert!(
        success,
        "An explicit shell must exempt the final Windows step.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_hygiene_rejects_unsafe_save_if_alternative() {
    let workflow = r#"name: Unsafe Save If
on:
  pull_request:
jobs:
  lint:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: Swatinem/rust-cache@v2.9.1
        with:
          save-if: ${{ true || github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository }}
      - run: cargo test --locked
"#;
    let (success, output) = run_hygiene_with_workflow("unsafe-save-if.yml", workflow);
    assert!(
        !success,
        "An always-true alternative must not count as a fork gate.\nOutput:\n{output}"
    );
    assert!(
        output.contains("rust-cache save-if must gate fork PR writes"),
        "Expected the unsafe save-if diagnostic.\nOutput:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn test_workflow_hygiene_preserves_git_root_with_trailing_space() {
    let temp_root = unique_temp_dir("workflow-hygiene-space");
    let repo = temp_root.path().join("repo ");
    fs::create_dir_all(repo.join("scripts")).expect("create scripts directory");
    fs::create_dir_all(repo.join("sub")).expect("create subdirectory");
    let init = std::process::Command::new("git")
        .arg("init")
        .arg("--quiet")
        .current_dir(&repo)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run git init");
    assert!(init.success(), "git init must succeed in the fixture root");

    for name in ["check-workflow-hygiene.sh", "check_workflow_hygiene.py"] {
        let source = repo_root().join("scripts").join(name);
        let content = fs::read_to_string(&source)
            .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
        write_file(&repo.join("scripts").join(name), &content);
    }
    write_file(
        &repo.join(".github/workflows/bad.yml"),
        "name: Bad\non: [push]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    timeout-minutes: 10\n    steps:\n      - uses: actions/checkout\n      - run: echo ok\n",
    );

    let output = bash_command()
        .arg(repo.join("scripts/check-workflow-hygiene.sh"))
        .current_dir(repo.join("sub"))
        .output()
        .expect("run hygiene checker from a subdirectory");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "The checker must find the violation from a subdirectory.\nOutput:\n{combined}"
    );
    assert!(
        combined.contains("Malformed remote action reference"),
        "Expected the repository violation after changing to the git root.\n\
         Output:\n{combined}"
    );
}

#[test]
fn test_workflow_hygiene_wrapper_ignores_cdpath_output() {
    let temp_root = unique_temp_dir("workflow-hygiene-cdpath");
    for name in ["check-workflow-hygiene.sh", "check_workflow_hygiene.py"] {
        let source = repo_root().join("scripts").join(name);
        let content = fs::read_to_string(&source)
            .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
        write_file(&temp_root.path().join("scripts").join(name), &content);
    }
    write_file(
        &temp_root.path().join(".github/workflows/minimal.yml"),
        "name: Minimal\non: [push]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    timeout-minutes: 10\n    steps:\n      - run: echo ok\n",
    );
    let cdpath = temp_root.path().to_string_lossy().to_string();
    let output = bash_command()
        .arg("scripts/check-workflow-hygiene.sh")
        .current_dir(temp_root.path())
        .env("CDPATH", &cdpath)
        .output()
        .unwrap_or_else(|error| panic!("Failed to run hygiene checker: {error}"));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "CDPATH output must not corrupt the script directory.\nOutput:\n{combined}"
    );
}

fn run_toolchain_with_fixtures(
    workflows: &[(&str, &str)],
    extra_files: &[(&str, &str)],
) -> (i32, String) {
    run_toolchain_with_fixtures_env(workflows, extra_files, &[])
}

fn run_toolchain_with_fixtures_env(
    workflows: &[(&str, &str)],
    extra_files: &[(&str, &str)],
    envs: &[(&str, &str)],
) -> (i32, String) {
    run_toolchain_with_raw_fixtures_env(workflows, extra_files, &[], envs)
}

fn run_toolchain_with_raw_fixtures_env(
    workflows: &[(&str, &str)],
    extra_files: &[(&str, &str)],
    raw_files: &[(&str, &[u8])],
    envs: &[(&str, &str)],
) -> (i32, String) {
    let temp_root = unique_temp_dir("workflow-toolchain");
    for name in ["check-workflow-toolchain.sh", "check_workflow_toolchain.py"] {
        let source = repo_root().join("scripts").join(name);
        let content = fs::read_to_string(&source)
            .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
        write_file(&temp_root.path().join("scripts").join(name), &content);
    }

    for (name, content) in workflows {
        let path = temp_root.path().join(format!(".github/workflows/{name}"));
        write_file(&path, content);
    }
    for (relative_path, content) in extra_files {
        write_file(&temp_root.path().join(relative_path), content);
    }
    for (relative_path, content) in raw_files {
        let path = temp_root.path().join(relative_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|error| panic!("Failed to create {}: {error}", parent.display()));
        }
        fs::write(&path, content)
            .unwrap_or_else(|error| panic!("Failed to write {}: {error}", path.display()));
    }

    let mut command = bash_command();
    command
        .arg("scripts/check-workflow-toolchain.sh")
        .current_dir(temp_root.path())
        .env_remove("GITHUB_ACTIONS");
    for (key, value) in envs {
        command.env(key, value);
    }

    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "Failed to run check-workflow-toolchain.sh in {}: {error}",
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
fn test_workflow_toolchain_ignores_comments_and_quoted_action_values() {
    let workflow = r#"name: Comment
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: "dtolnay/rust-toolchain@v1" # pinned action
        with:
          toolchain: 1.94.0
      # - uses: dtolnay/rust-toolchain@v1
      - run: echo done
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("comment.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A commented usage must not be validated as live config.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the quoted live usage should count.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_accepts_inputs_after_other_with_keys() {
    let workflow = r#"name: Distant
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          components: rustfmt, clippy
          targets: x86_64-unknown-linux-gnu
          profile: minimal
          override: false
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("distant.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A toolchain input after other with keys must be accepted.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The valid usage should still be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_block_scalar_pretender_input() {
    let workflow = r#"name: Fake
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        env:
          NOTE: |
            toolchain: 1.94.0
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("fake.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "Text inside a block scalar must not satisfy the toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("fake.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The real usage must be reported at its line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The block scalar text must not be counted as another usage.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_uses_pinned_channel_in_annotation_and_guidance() {
    let workflow = r#"name: Pin
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;
    let toolchain = "[toolchain]\nchannel\t=\t\"1.94.0\"\n";

    let (status, output) = run_toolchain_with_fixtures_env(
        &[("pin.yml", workflow)],
        &[("rust-toolchain.toml", toolchain)],
        &[("GITHUB_ACTIONS", "true")],
    );

    assert_eq!(
        status, 1,
        "The step without a toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains(
            "::error file=.github/workflows/pin.yml,line=7::\
             dtolnay/rust-toolchain used without explicit toolchain input"
        ),
        "GitHub Actions should receive a line annotation.\nOutput:\n{output}"
    );
    assert!(
        output.contains("toolchain: 1.94.0  # use an exact pinned version"),
        "Guidance should show the pinned channel.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("toolchain: stable"),
        "Guidance must not suggest a moving alias.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_inline_with_mapping() {
    let workflow = r#"name: Inline
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { toolchain: "1.94.0", components: rustfmt }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("inline.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A valid inline with mapping must pass.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The inline usage should still be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_finds_input_before_uses() {
    let workflow = r#"name: Ordered
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Toolchain
        with:
          components: rustfmt
          toolchain: 1.94.0
        uses: dtolnay/rust-toolchain@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("ordered.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A toolchain input before uses must belong to the same step.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The ordered usage should still be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_keeps_keys_after_sequence_block_scalars() {
    let workflow = r#"name: Sequence
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: |
          script line
        uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("sequence.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "Keys after a block scalar in the same sequence item must stay active.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The step after the block scalar should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_explicit_block_scalar_bodies() {
    let workflow = r#"name: Explicit indent
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: |2
          - {
          toolchain: 1.94.0
          steps: [{ uses: dtolnay/rust-toolchain@v1 }]
      - name: |2
          }
        uses: dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("explicit.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An explicit block scalar body must not satisfy the toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("explicit.yml:13: dtolnay/rust-toolchain used without explicit"),
        "The real usage must be reported at its line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Actions inside the scalar must not be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_accepts_quoted_input_key() {
    let workflow = r#"name: Quoted
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          "toolchain": 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("quoted.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A quoted toolchain key must count as the input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The quoted usage should still be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_nested_input_key() {
    let workflow = r#"name: Nested
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          components:
            toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("nested.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A nested toolchain key is not a direct input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("nested.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The real usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_unrelated_uses_keys() {
    let workflow = r#"name: Env
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Set environment
        env:
          uses: dtolnay/rust-toolchain@v1
        run: echo done
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("env.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "An environment key named uses must not count as an action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 0 dtolnay/rust-toolchain usage(s)"),
        "The environment value must not be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_nested_inline_input_key() {
    let workflow = r#"name: Inline nested
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { components: { toolchain: 1.94.0 } }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("inline-nested.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A nested inline toolchain key is not a direct input.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_accepts_quoted_with_key() {
    let workflow = r#"name: Quoted with
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        "with":
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("quoted-with.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A quoted with key must still contain the action inputs.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_quoted_uses_key() {
    let workflow = r#"name: Quoted uses
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - "uses": dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("quoted-uses.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A quoted uses key with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("quoted-uses.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The quoted usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_flow_style_step_mapping() {
    let workflow = r#"name: Flow step
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - { uses: dtolnay/rust-toolchain@v1, with: { toolchain: 1.94.0 } }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("flow-step.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A flow-style step mapping with a direct toolchain input must pass.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The flow-style usage should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_block_scalar_uses_value() {
    let workflow = r#"name: Block uses
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: |-
          dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("block-uses.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A block-scalar uses value with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("block-uses.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The block-scalar usage must be reported at its key line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_indentless_step_sequence() {
    let workflow = r#"name: Indentless
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@v1
      with:
        components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("indentless.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An indentless step sequence with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("indentless.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The indentless usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_multiline_flow_step_mapping() {
    let workflow = r#"name: Multiline flow
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - {
          uses: dtolnay/rust-toolchain@v1
        }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("multiline-flow.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A multiline flow step with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("multiline-flow.yml:8: dtolnay/rust-toolchain used without explicit"),
        "The multiline usage must be reported at its uses line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_flow_comment_braces() {
    let workflow = r#"name: Flow comment
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - { uses: dtolnay/rust-toolchain@v1, # {
          with: { components: rustfmt }
        }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("flow-comment.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A brace in a flow mapping comment must not change the flow depth.\nOutput:\n{output}"
    );
    assert!(
        output.contains("flow-comment.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The flow usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_flow_comment_lines() {
    let workflow = r#"name: Flow comment line
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - {
          # Install Rust
          uses: dtolnay/rust-toolchain@v1
        }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("flow-comment-line.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A comment line inside a flow mapping must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("flow-comment-line.yml:9: dtolnay/rust-toolchain used without explicit"),
        "The flow usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_accepts_with_as_first_step_key() {
    let workflow = r#"name: With first
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - with:
          toolchain: 1.94.0
        uses: dtolnay/rust-toolchain@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("with-first.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A with block on the first step key must satisfy the input.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_comment_after_with() {
    let workflow = r#"name: With comment
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: # Rust inputs
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("with-comment.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A comment after with must not change the block-mapping path.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_flow_start_inside_block_scalar() {
    let workflow = r#"name: Block join
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: |
          - {
        run: echo first
      - uses: dtolnay/rust-toolchain@v1
      - name: |
          }
        run: echo last
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("block-join.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "Flow markers inside block scalars must not consume real steps.\nOutput:\n{output}"
    );
    assert!(
        output.contains("block-join.yml:10: dtolnay/rust-toolchain used without explicit"),
        "The real usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_preserves_step_across_blank_lines() {
    let workflow = r#"name: Blank line
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Install

        uses: dtolnay/rust-toolchain@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("blank-line.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A blank line must not detach the step from its uses key.\nOutput:\n{output}"
    );
    assert!(
        output.contains("blank-line.yml:9: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_bare_sequence_marker_step() {
    let workflow = r#"name: Bare marker
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      -
        uses: dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("bare-marker.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A bare sequence marker step with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("bare-marker.yml:8: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_multiline_flow_with_mapping() {
    let workflow = r#"name: Multiline with
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: {
          toolchain: 1.94.0
        }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("multiline-with.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A multiline flow with mapping must supply the toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The usage should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_flow_style_steps_sequence() {
    let workflow = r#"name: Flow steps
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [{ uses: dtolnay/rust-toolchain@v1 }]
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("flow-steps.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A flow-style steps sequence with no toolchain input must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("flow-steps.yml:6: dtolnay/rust-toolchain used without explicit"),
        "The flow usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_uses_value_on_next_line() {
    let workflow = r#"name: Next line
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses:
          dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("next-line.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A uses value on the next line must still require a toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("next-line.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at the uses key.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_empty_toolchain_values() {
    let block = r#"name: Empty block
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: ""
"#;
    let flow = r#"name: Empty flow
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { toolchain: "" }
"#;

    for (name, workflow) in [("empty-block.yml", block), ("empty-flow.yml", flow)] {
        let (status, output) = run_toolchain_with_fixtures(&[(name, workflow)], &[]);
        assert_eq!(
            status, 1,
            "An empty toolchain value must fail.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_workflow_toolchain_uses_bare_marker_content_indent() {
    let workflow = r#"name: Bare indent
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      -
          uses: dtolnay/rust-toolchain@v1
          with:
            components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("bare-indent.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A bare marker with a four-space key indent must be validated.\nOutput:\n{output}"
    );
    assert!(
        output.contains("bare-indent.yml:8: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at its line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_matrix_include_entries() {
    let workflow = r#"name: Matrix
on: [push]
jobs:
  test:
    strategy:
      matrix:
        include:
          - uses: dtolnay/rust-toolchain@v1
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("matrix.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "Matrix include entries are data, not workflow steps.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_clears_indentless_steps_at_sibling_key() {
    let workflow = r#"name: Indentless end
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@v1
      with:
        toolchain: 1.94.0
    env:
      uses: dtolnay/rust-toolchain@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("indentless-end.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A job-level env entry must not be treated as a step action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_normalizes_quoted_flow_action() {
    let workflow = r#"name: Quoted flow
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [{ uses: "dtolnay/rust-toolchain@v1", with: { toolchain: 1.94.0 } }]
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("quoted-flow.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A quoted flow action with a toolchain input must pass.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The quoted flow action should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_warns_for_missing_and_empty_workflow_directories() {
    let (missing_status, missing_output) = run_toolchain_with_fixtures(&[], &[]);
    assert_eq!(missing_status, 0);
    assert!(
        missing_output.contains("No .github/workflows directory found"),
        "A missing workflows directory should keep its warning.\nOutput:\n{missing_output}"
    );

    let (empty_status, empty_output) = run_toolchain_with_fixtures(
        &[],
        &[(".github/workflows/README.md", "No workflows here.\n")],
    );
    assert_eq!(empty_status, 0);
    assert!(
        empty_output.contains("No workflow files found in .github/workflows"),
        "An empty workflows directory should have its own warning.\nOutput:\n{empty_output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_anchored_with_mapping() {
    let workflow = r#"name: Anchored with
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: &rust_inputs
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("anchored-with.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "An anchor before a with mapping must not hide its toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The anchored step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_anchored_block_scalar_body() {
    let workflow = r#"name: Anchored block scalar
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: &description |
          steps:
            uses: dtolnay/rust-toolchain@v1
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("anchored-block-scalar.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "An anchor before a block scalar indicator must hide its body.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_anchored_steps_block() {
    let workflow = r#"name: Anchored steps
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: &steps
      - uses: dtolnay/rust-toolchain@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("anchored-steps.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An anchored block steps sequence must still be scanned.\nOutput:\n{output}"
    );
    assert!(
        output.contains("anchored-steps.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The anchored usage must be reported at its line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The anchored usage must be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_anchored_flow_steps() {
    let workflow = r#"name: Anchored flow steps
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: &steps [{ uses: dtolnay/rust-toolchain@v1 }]
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("anchored-flow-steps.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An anchored flow steps sequence must still be scanned.\nOutput:\n{output}"
    );
    assert!(
        output.contains("anchored-flow-steps.yml:6: dtolnay/rust-toolchain used without explicit"),
        "The anchored flow usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_next_line_block_scalar_header() {
    let workflow = r#"name: Next line scalar
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: heredoc
        run:
        # heredoc body
          |
          steps: [{ uses: dtolnay/rust-toolchain@v1 }]
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("next-line-scalar.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A block scalar header on the next line must hide its body.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_uses_after_comment() {
    let workflow = r#"name: Commented uses
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses:
          # Install Rust
          dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("commented-uses.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A comment before a continued uses value must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("commented-uses.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The commented usage must be reported at its key line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_apostrophe_in_flow_mapping() {
    let workflow = r#"name: Apostrophe mapping
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - { name: Don't install, uses: dtolnay/rust-toolchain@v1 }
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("apostrophe-mapping.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An apostrophe in a plain flow value must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("apostrophe-mapping.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The flow mapping usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_apostrophe_in_flow_sequence() {
    let workflow = r#"name: Apostrophe sequence
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [{ name: Don't install, uses: dtolnay/rust-toolchain@v1 }]
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("apostrophe-sequence.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An apostrophe in a plain flow sequence value must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("apostrophe-sequence.yml:6: dtolnay/rust-toolchain used without explicit"),
        "The flow sequence usage must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_flow_with_on_next_line() {
    let workflow = r#"name: Flow with next line
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          { toolchain: 1.94.0 }
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("next-line-with.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A flow with mapping on the next line must supply the toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The usage should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_toolchain_on_next_line() {
    let workflow = r#"name: Toolchain next line
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain:
            1.94.0
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("next-line-toolchain.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A toolchain value continued on the next line must be accepted.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The usage should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_toolchain_followed_by_sibling_key() {
    let workflow = r#"name: Toolchain sibling
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("toolchain-sibling.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A toolchain key without a value must not pass because a sibling follows.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_matrix_axis_named_steps() {
    let workflow = r#"name: Matrix steps
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        steps: [{ uses: dtolnay/rust-toolchain@v1 }]
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("matrix-steps.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A matrix axis named steps is data, not a job steps sequence.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real job step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reports_each_flow_sequence_action_line() {
    let workflow = r#"name: Flow sequence lines
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [
      { uses: dtolnay/rust-toolchain@v1 }, { uses: dtolnay/rust-toolchain@v1 },
      { uses: dtolnay/rust-toolchain@v1 }
    ]
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("flow-sequence-lines.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "Every multiline flow sequence action must fail.\nOutput:\n{output}"
    );
    assert_eq!(
        output
            .matches("flow-sequence-lines.yml:7: dtolnay/rust-toolchain used without explicit")
            .count(),
        2,
        "Both actions on the first line must use that line.\nOutput:\n{output}"
    );
    assert_eq!(
        output
            .matches("flow-sequence-lines.yml:8: dtolnay/rust-toolchain used without explicit")
            .count(),
        1,
        "The action on the second line must use that line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_skips_valid_flow_sequence_actions_when_numbering() {
    let workflow = r#"name: Flow sequence numbering
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [
      { uses: dtolnay/rust-toolchain@v1, with: { toolchain: 1.94.0 } },
      { uses: dtolnay/rust-toolchain@v1 }
    ]
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("flow-sequence-numbering.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "The second flow sequence action must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains(
            "flow-sequence-numbering.yml:8: dtolnay/rust-toolchain used without explicit"
        ),
        "The invalid action must use its own line after a valid action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/2 valid)"),
        "The first action must count as valid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_apostrophe_in_multiline_flow() {
    let workflow = r#"name: Multiline apostrophe
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - {
          name: Don't install,
          uses: dtolnay/rust-toolchain@v1
        }
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("multiline-apostrophe.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An apostrophe in a multiline flow value must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("multiline-apostrophe.yml:9: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at its uses line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The action must be counted once.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_comment_brace_after_apostrophe() {
    let workflow = r#"name: Comment apostrophe
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - { name: Don't install, # {
          uses: dtolnay/rust-toolchain@v1
        }
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("comment-apostrophe.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A brace in a comment after a plain apostrophe must not hide the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("comment-apostrophe.yml:8: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at its uses line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The action must be counted once.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_null_toolchain_values() {
    let workflow = r#"name: Null toolchain
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { toolchain: null }
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: ~
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: NULL
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("null-toolchain.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "YAML null toolchain values must not count as inputs.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(0/3 valid)"),
        "Every null value must be rejected.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reports_real_action_after_uses_like_name() {
    let workflow = r#"name: Uses like name
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [
      { name: "uses: dtolnay/rust-toolchain@v1", run: echo },
      { uses: dtolnay/rust-toolchain@v1 }
    ]
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("uses-like-name.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A string that looks like uses must not replace the real action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("uses-like-name.yml:8: dtolnay/rust-toolchain used without explicit"),
        "The real action must use its own source line.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("uses-like-name.yml:7:"),
        "The name string must not be reported as the action.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_next_line_block_scalar_uses() {
    let workflow = r#"name: Next line block uses
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses:
          |-
          dtolnay/rust-toolchain@v1
        with:
          components: rustfmt
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("next-line-block-uses.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A block scalar uses value must still require a toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("next-line-block-uses.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The usage must be reported at the uses key.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_quoted_next_line_uses() {
    let workflow = r#"name: Quoted next line uses
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses:
          "dtolnay/rust-toolchain@v1"
        with:
          components: rustfmt
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("quoted-next-line.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A quoted uses continuation must still require a toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("quoted-next-line.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The quoted continuation must be decoded before matching.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_reads_next_line_flow_steps() {
    let workflow = r#"name: Next line flow steps
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      [{ uses: dtolnay/rust-toolchain@v1 }]
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("next-line-flow-steps.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A flow sequence on the line after steps must be scanned.\nOutput:\n{output}"
    );
    assert!(
        output.contains("next-line-flow-steps.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The flow usage must be reported at its line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The next-line flow usage must be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_inline_flow_jobs() {
    let workflow = r#"name: Inline flow jobs
on: [push]
jobs: {test: {runs-on: ubuntu-latest, steps: [{uses: dtolnay/rust-toolchain@v1}]}}
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("inline-flow-jobs.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A steps sequence inside an inline jobs mapping must be scanned.\nOutput:\n{output}"
    );
    assert!(
        output.contains("inline-flow-jobs.yml:3: dtolnay/rust-toolchain used without explicit"),
        "The flow job usage must be reported.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The flow job usage must be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_checks_multiline_flow_jobs() {
    let workflow = r#"name: Multiline flow jobs
on: [push]
jobs: {
  test: {
    runs-on: ubuntu-latest,
    steps: [{ uses: dtolnay/rust-toolchain@v1 }]
  }
}
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("multiline-flow-jobs.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A multiline flow jobs mapping must be scanned.\nOutput:\n{output}"
    );
    assert!(
        output.contains("multiline-flow-jobs.yml:6: dtolnay/rust-toolchain used without explicit"),
        "The flow job usage must use its original source line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_ignores_nested_jobs_data() {
    let workflow = r#"name: Nested jobs data
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
    env:
      jobs: {demo: {steps: [{uses: dtolnay/rust-toolchain@v1}]}}
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("nested-jobs.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "Nested jobs data must not be scanned as workflow jobs.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "Only the real step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_stops_indentless_step_at_job_key() {
    let workflow = r#"name: Indentless boundary
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@v1
    env:
      with: '{toolchain: 1.94.0}'
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("indentless-boundary.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "A job-level with key must not satisfy an indentless step.\nOutput:\n{output}"
    );
    assert!(
        output.contains("indentless-boundary.yml:7: dtolnay/rust-toolchain used without explicit"),
        "The action must be reported at its own line.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_with_alias() {
    let workflow = r#"name: With alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: &rust_inputs
          toolchain: 1.94.0
      - uses: dtolnay/rust-toolchain@v1
        with: *rust_inputs
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("with-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "An alias to a with mapping with a toolchain must pass.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 2 dtolnay/rust-toolchain usage(s)"),
        "Both aliased steps should be counted.\nOutput:\n{output}"
    );
    assert!(
        output.contains("[OK] All 2 dtolnay/rust-toolchain usage(s)"),
        "Both aliased steps should be valid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_uses_alias() {
    let workflow = r#"name: Uses alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: &rust_action dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
      - uses: *rust_action
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("uses-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "The aliased action must still require its own toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("uses-alias.yml:10: dtolnay/rust-toolchain used without explicit"),
        "The alias must resolve and report the second action line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/2 valid)"),
        "The first action should be valid and the alias invalid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_uses_alias_from_other_key() {
    let workflow = r#"name: External uses alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      rust_action: &rust_action dtolnay/rust-toolchain@v1
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
      - uses: *rust_action
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("external-uses-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An alias anchored on another key must still resolve to the action.\nOutput:\n{output}"
    );
    assert!(
        output.contains("external-uses-alias.yml:12: dtolnay/rust-toolchain used without explicit"),
        "The alias must resolve and report the aliased action line.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/2 valid)"),
        "The first action should be valid and the alias invalid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_toolchain_value_aliases() {
    let workflow = r#"name: Toolchain value alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      empty: &empty ""
      pin: &pin "1.94.0"
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { toolchain: *empty }
      - uses: dtolnay/rust-toolchain@v1
        with: { toolchain: *pin }
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: *empty
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("toolchain-value-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An empty aliased toolchain must not count as an input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/3 valid)"),
        "Only the nonempty aliased pin should be valid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_flow_uses_alias() {
    let workflow = r#"name: Flow uses alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps: [{uses: &rust_action dtolnay/rust-toolchain@v1, with: {toolchain: 1.94.0}}, {uses: *rust_action}]
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("flow-uses-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "The aliased flow action must still require its own toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 2 dtolnay/rust-toolchain usage(s)"),
        "Both flow actions should be counted.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/2 valid)"),
        "Only the first flow action should be valid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_with_alias_from_other_key() {
    let workflow = r#"name: External with alias
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      rust_inputs: &rust_inputs
        toolchain: 1.94.0
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: *rust_inputs
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("external-with-alias.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A with alias may reference a mapping anchored on another key.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 1 dtolnay/rust-toolchain usage(s)"),
        "The aliased step should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_aliases_in_document_order() {
    let workflow = r#"name: Anchor order
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      first: &rust_action dtolnay/rust-toolchain@v1
    steps:
      - uses: *rust_action
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: 1.94.0
          note: &rust_action dtolnay/other-tool@v1
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("anchor-order.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An alias must use the anchor definition that precedes it.\nOutput:\n{output}"
    );
    assert!(
        output.contains("anchor-order.yml:9: dtolnay/rust-toolchain used without explicit"),
        "The earlier alias must still be reported.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(1/2 valid)"),
        "The earlier alias is invalid and the later pinned step is valid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_resolves_merged_with_inputs() {
    let workflow = r#"name: Merged with
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      rust_inputs: &rust_inputs
        toolchain: 1.94.0
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: { <<: *rust_inputs }
      - uses: dtolnay/rust-toolchain@v1
        with:
          <<: *rust_inputs
"#;

    let (status, output) = run_toolchain_with_fixtures(&[("merged-with.yml", workflow)], &[]);

    assert_eq!(
        status, 0,
        "A merged with mapping must supply the toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found 2 dtolnay/rust-toolchain usage(s)"),
        "Both merged steps should be counted.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_alias_without_toolchain() {
    let workflow = r#"name: Alias without toolchain
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with: &inputs
          components: rustfmt
      - uses: dtolnay/rust-toolchain@v1
        with: *inputs
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("alias-without-toolchain.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An alias must not hide a missing toolchain input.\nOutput:\n{output}"
    );
    assert!(
        output.contains("(0/2 valid)"),
        "Both steps using the alias should be invalid.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_rejects_empty_block_toolchain_value() {
    let workflow = r#"name: Empty block scalar
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@v1
        with:
          toolchain: |
"#;

    let (status, output) =
        run_toolchain_with_fixtures(&[("empty-block-scalar.yml", workflow)], &[]);

    assert_eq!(
        status, 1,
        "An empty block-scalar toolchain value must fail.\nOutput:\n{output}"
    );
}

#[test]
fn test_workflow_toolchain_fails_closed_on_unreadable_workflow() {
    let (status, output) = run_toolchain_with_raw_fixtures_env(
        &[],
        &[],
        &[(".github/workflows/broken.yml", &[0xff, 0xfe, 0xfd])],
        &[],
    );

    assert_eq!(
        status, 1,
        "An unreadable workflow must fail closed.\nOutput:\n{output}"
    );
    assert!(
        output.contains("cannot read workflow file"),
        "The read failure should be reported.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Workflow scan could not read 1 file(s)"),
        "The summary should name the unreadable file count.\nOutput:\n{output}"
    );
}

#[cfg(unix)]
#[test]
fn test_workflow_hygiene_checks_shared_workflow_commit_upstream() {
    let temp = unique_temp_dir("shared-ref");
    let fake_bin = temp.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("create fake bin");
    let fake_git = fake_bin.join("git");
    write_file(
        &fake_git,
        "#!/bin/sh\n[ \"$1\" = ls-remote ] || exit 1\nprintf '%s\\t%s\\n' \"$ADVERTISED_COMMIT\" \"$ADVERTISED_REF\"\n",
    );
    let mut perms = fs::metadata(&fake_git)
        .expect("stat fake git")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_git, perms).expect("chmod fake git");
    let workflow = "name: Shared Metrics\non: [push]\njobs:\n  metrics:\n    uses: Ambiguous-Interactive/review-tools/.github/workflows/agent-metrics.yml@e37d0ef1195ee247382c92dd8f6370c0b732960b\n    with:\n      timeout-minutes: 15\n";
    for (advertised, advertised_ref, expected) in [
        (
            "e37d0ef1195ee247382c92dd8f6370c0b732960b",
            "refs/tags/v1.0.0",
            true,
        ),
        (
            "e37d0ef1195ee247382c92dd8f6370c0b732960b",
            "refs/tags/v1.0.0^{}",
            true,
        ),
        (
            "e37d0ef1195ee247382c92dd8f6370c0b732960b",
            "refs/heads/main",
            false,
        ),
        (
            "0000000000000000000000000000000000000000",
            "refs/tags/v1.0.0",
            false,
        ),
    ] {
        let (success, output) = run_hygiene_with_fixture_env(
            "shared-metrics.yml",
            workflow,
            &[],
            &[
                ("SIGNAL_FISH_CHECK_ACTION_REF_TAGS", "1"),
                ("ADVERTISED_COMMIT", advertised),
                ("ADVERTISED_REF", advertised_ref),
            ],
            Some(&fake_bin),
        );
        assert_eq!(success, expected, "Unexpected commit validation: {output}");
    }
}
