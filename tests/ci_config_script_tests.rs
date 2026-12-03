#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const REQUIRED_DOCKERFILE_PREFIX: &str = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
";

const VALID_HEALTHCHECK_3536: &str = "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n";
const VALID_HEALTHCHECK_9000: &str = "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:9000/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:9000/v2/health || exit 1\n";

fn copy_validator_script(temp_root: &Path) {
    for name in ["check-ci-config.sh", "check_ci_config.py"] {
        let source = repo_root().join("scripts").join(name);
        let destination = temp_root.join("scripts").join(name);
        let script = fs::read_to_string(&source)
            .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
        write_file(&destination, &script);
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    let mut permissions = fs::metadata(path)
        .unwrap_or_else(|error| panic!("Failed to stat {}: {error}", path.display()))
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)
        .unwrap_or_else(|error| panic!("Failed to chmod {}: {error}", path.display()));
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn install_fake_cargo_tools(temp_root: &Path) -> PathBuf {
    let fake_bin = temp_root.join("bin");
    for name in ["cargo", "cargo-deny"] {
        let path = fake_bin.join(name);
        write_file(&path, "#!/usr/bin/env bash\nexit 0\n");
        make_executable(&path);
        #[cfg(windows)]
        write_file(
            &fake_bin.join(format!("{name}.cmd")),
            "@echo off\r\nexit /b 0\r\n",
        );
    }
    fake_bin
}

#[test]
fn tla_runner_resolves_longest_module_prefix_fail_closed() {
    let temp_root = unique_temp_dir("tla-module-resolution");
    let tla_dir = temp_root.path().join("tla");
    write_file(
        &tla_dir.join("Simple.tla"),
        "---- MODULE Simple ----\n====\n",
    );
    write_file(
        &tla_dir.join("Module_With_Underscore.tla"),
        "---- MODULE Module_With_Underscore ----\n====\n",
    );

    for (config, expected) in [
        ("Simple_Multi_Word_ExpectedFailure", "Simple"),
        (
            "Module_With_Underscore_Stale_Release_ExpectedFailure.cfg",
            "Module_With_Underscore",
        ),
    ] {
        let output = bash_command()
            .arg(repo_root().join("scripts/run-tla-model-check.sh"))
            .args(["--tla-dir", tla_dir.to_str().unwrap()])
            .args(["--resolve-module", config])
            .output()
            .expect("TLA runner module resolution should execute");
        assert!(
            output.status.success(),
            "{config} should resolve: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }

    let output = bash_command()
        .arg(repo_root().join("scripts/run-tla-model-check.sh"))
        .args(["--tla-dir", tla_dir.to_str().unwrap()])
        .args(["--resolve-module", "Missing_Scenario_ExpectedFailure"])
        .output()
        .expect("TLA runner missing-module resolution should execute");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("no checked-in TLA+ module prefixes 'Missing_Scenario_ExpectedFailure'"),
        "missing modules must fail with an actionable diagnostic"
    );
}

const DEFAULT_CARGO_LOCK: &str = "# synthetic lockfile\nversion = 4\n";
const DEFAULT_CI_WORKFLOW: &str = "\
tool: cargo-deny@0.20.2
- name: Smoke test
  run: |
    for i in $(seq 1 3); do retry=true; done
    docker logs signal-fish
";

fn run_validator_fixture(
    dockerfile: &str,
    cargo_lock: Option<&str>,
    workflow: &str,
) -> (i32, String) {
    let temp_root = unique_temp_dir("ci-config");
    copy_validator_script(temp_root.path());
    if let Some(content) = cargo_lock {
        write_file(&temp_root.path().join("Cargo.lock"), content);
    }
    write_file(&temp_root.path().join("deny.toml"), "");
    write_file(&temp_root.path().join(".github/workflows/ci.yml"), workflow);
    write_file(&temp_root.path().join("Dockerfile"), dockerfile);

    let fake_bin = install_fake_cargo_tools(temp_root.path());
    let original_path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(std::iter::once(fake_bin).chain(env::split_paths(&original_path)))
        .expect("valid PATH");
    let output = bash_command()
        .arg("scripts/check-ci-config.sh")
        .env("PATH", path)
        .current_dir(temp_root.path())
        .output()
        .expect("CI config validator should execute");

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    (
        output.status.code().unwrap_or(-1),
        combined.replace("\r\n", "\n"),
    )
}

fn run_validator_with_dockerfile_content(dockerfile: &str) -> (i32, String) {
    run_validator_fixture(dockerfile, Some(DEFAULT_CARGO_LOCK), DEFAULT_CI_WORKFLOW)
}

fn run_validator_with_dockerfile(dockerfile_tail: &str) -> (i32, String) {
    run_validator_with_dockerfile_content(&format!("{REQUIRED_DOCKERFILE_PREFIX}{dockerfile_tail}"))
}

#[test]
fn test_ci_config_healthcheck_parser_accepts_logical_instruction_shapes() {
    let cases = [
        (
            "single-line",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
        ),
        (
            "multiline",
            "HEALTHCHECK --interval=30s --timeout=5s \\\n\
                 CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
        ),
        (
            "continued-comment",
            "HEALTHCHECK --interval=30s \\\n\
                 # ignored full-line comment\n\
                 CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
        ),
        (
            "crlf",
            "HEALTHCHECK --interval=30s \\\r\n\
                 CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\r\n",
        ),
        (
            "non-heredoc-angle-token",
            "LABEL documentation=<<not-a-heredoc\n\
             HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
        ),
    ];

    for (name, dockerfile_tail) in cases {
        let (exit_code, output) = run_validator_with_dockerfile(dockerfile_tail);
        assert_eq!(exit_code, 0, "{name} should pass.\nOutput:\n{output}");
        assert!(
            output.contains("HEALTHCHECK port (3536) matches EXPOSE port (3536).")
                && output.contains("All CI config checks passed."),
            "{name} should report the matching healthcheck.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_ci_config_healthcheck_parser_rejects_inactive_or_unsafe_shapes() {
    let cases = [
        (
            "commented-out",
            "# HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
            "No active HEALTHCHECK directive found in Dockerfile.",
        ),
        (
            "disabled",
            "HEALTHCHECK NONE\n",
            "Dockerfile disables its health probe with 'HEALTHCHECK NONE'.",
        ),
        (
            "absent",
            "CMD [\"./signal-fish-server\"]\n",
            "No active HEALTHCHECK directive found in Dockerfile.",
        ),
        (
            "malformed",
            "HEALTHCHECK http://localhost:3536/v2/health\n",
            "Dockerfile HEALTHCHECK must use 'CMD ...' or 'NONE' grammar.",
        ),
        (
            "malformed-continuation",
            "HEALTHCHECK --interval=30s \\ \n\
             CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must use 'CMD ...' or 'NONE' grammar.",
        ),
        (
            "wrong-port",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:9000/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:9000/v2/health || exit 1\n",
            "HEALTHCHECK port (9000) does not match EXPOSE port (3536).",
        ),
        (
            "probe-port-mismatch",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:4443/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK HTTP and HTTPS probes must use the same port.",
        ),
        (
            "http-only",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "https-without-mtls-config",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 https://localhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "unbounded-dual-probe",
            "HEALTHCHECK CMD curl -fsS http://localhost:3536/v2/health || curl -fkSs --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "builder-stage-only",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1\n\
             FROM scratch\n\
             CMD [\"./signal-fish-server\"]\n",
            "No active HEALTHCHECK directive found in Dockerfile.",
        ),
        (
            "arbitrary-command-with-url",
            "HEALTHCHECK CMD echo http://localhost:3536/v2/health\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "inert-comment-url",
            "HEALTHCHECK CMD true # curl -f http://localhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "different-host",
            "HEALTHCHECK CMD curl -f http://notlocalhost:3536/v2/health || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "wrong-path",
            "HEALTHCHECK CMD curl -f http://localhost:3536/metrics || exit 1\n",
            "Dockerfile HEALTHCHECK must run bounded localhost HTTP and HTTPS curl probes.",
        ),
        (
            "eof-after-continuation",
            "HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1 \\",
            "Dockerfile HEALTHCHECK has an unterminated backslash continuation.",
        ),
    ];

    for (name, dockerfile_tail, expected_diagnostic) in cases {
        let (exit_code, output) = run_validator_with_dockerfile(dockerfile_tail);
        assert_eq!(exit_code, 1, "{name} should fail.\nOutput:\n{output}");
        assert!(
            output.contains(expected_diagnostic),
            "{name} should report `{expected_diagnostic}`.\nOutput:\n{output}"
        );
    }

    for (name, opener) in [
        ("run", "RUN <<EOF"),
        ("copy", "COPY <<EOF /tmp/payload"),
        ("add", "ADD <<EOF /tmp/payload"),
        ("onbuild-add", "ONBUILD ADD <<EOF /tmp/payload"),
    ] {
        let dockerfile_tail = format!(
            "{opener}\n\
             FROM scratch\n\
             HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${{SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}}\" https://localhost:3536/v2/health || exit 1\n\
             EOF\n"
        );
        let (exit_code, output) = run_validator_with_dockerfile(&dockerfile_tail);
        assert_eq!(
            exit_code, 1,
            "{name} heredoc should fail closed.\nOutput:\n{output}"
        );
        assert!(
            output.contains(
                "Dockerfile healthcheck audit cannot safely inspect heredoc instructions."
            ),
            "{name} heredoc body must not impersonate FROM or HEALTHCHECK.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_ci_config_checks_only_active_dockerfile_instructions() {
    let commented_expose = "\
FROM debian:bookworm-slim AS runtime
# EXPOSE 3536
EXPOSE 9000
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:9000/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:9000/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(commented_expose);
    assert_eq!(
        exit_code, 1,
        "a commented EXPOSE must not satisfy the port policy.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile does not contain 'EXPOSE 3536'."),
        "the missing active EXPOSE must be reported.\nOutput:\n{output}"
    );
    assert!(
        output.contains("HEALTHCHECK port (9000) matches EXPOSE port (9000)."),
        "the active healthcheck must still be checked.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Dockerfile exposes port 3536."),
        "a comment must not report an active exposure.\nOutput:\n{output}"
    );

    let commented_env = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
# Never add ENV SIGNAL_FISH__FOO here; runtime configuration is external.
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(commented_env);
    assert_eq!(
        exit_code, 0,
        "a comment that mentions ENV SIGNAL_FISH__ must not fail the check.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile ships no SIGNAL_FISH__ ENV configuration."),
        "only active ENV instructions must count.\nOutput:\n{output}"
    );
    assert!(
        output.contains("All CI config checks passed."),
        "the valid Dockerfile must pass.\nOutput:\n{output}"
    );

    let env_value_mention = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
ENV DOCS=\"SIGNAL_FISH__ values are external\"
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(env_value_mention);
    assert_eq!(
        exit_code, 0,
        "an ENV value that mentions the prefix is not a server key.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile ships no SIGNAL_FISH__ ENV configuration."),
        "only server-prefixed ENV keys must fail.\nOutput:\n{output}"
    );

    let quoted_env_value = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
ENV DOCS=\"notes SIGNAL_FISH__FOO=bar\"
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(quoted_env_value);
    assert_eq!(
        exit_code, 0,
        "a quoted ENV value must not be split into a key.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile ships no SIGNAL_FISH__ ENV configuration."),
        "quoted values must stay with their key.\nOutput:\n{output}"
    );

    let inline_comment_expose = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 9000 # 3536
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:9000/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:9000/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(inline_comment_expose);
    assert_eq!(
        exit_code, 1,
        "an inline comment must not satisfy the port policy.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile does not contain 'EXPOSE 3536'."),
        "text after an EXPOSE argument must not count as a port.\nOutput:\n{output}"
    );

    let active_env = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
ENV RUST_LOG=info SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=true
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(active_env);
    assert_eq!(
        exit_code, 1,
        "an active ENV with a later server key must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile sets server configuration via ENV"),
        "the active server ENV must be reported.\nOutput:\n{output}"
    );

    let legacy_env = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536
ENV SIGNAL_FISH__FOO value=bar
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(legacy_env);
    assert_eq!(
        exit_code, 1,
        "legacy ENV keys must be checked even when the value contains '='.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile sets server configuration via ENV"),
        "the legacy server ENV must be reported.\nOutput:\n{output}"
    );

    let multiple_ports = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536 9000
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:9000/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:9000/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(multiple_ports);
    assert_eq!(
        exit_code, 1,
        "the healthcheck must match the first exposed port.\nOutput:\n{output}"
    );
    assert!(
        output.contains("HEALTHCHECK port (9000) does not match EXPOSE port (3536)."),
        "a later exposed port must not satisfy the healthcheck.\nOutput:\n{output}"
    );

    let multiple_ports_first_match = "\
FROM debian:bookworm-slim AS runtime
EXPOSE 3536 9000
HEALTHCHECK CMD curl -fsS --max-time 2 http://localhost:3536/v2/health || curl -fkSs --max-time 2 --config \"${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}\" https://localhost:3536/v2/health || exit 1
";
    let (exit_code, output) = run_validator_with_dockerfile_content(multiple_ports_first_match);
    assert_eq!(
        exit_code, 0,
        "the first exposed port must satisfy the healthcheck.\nOutput:\n{output}"
    );
    assert!(
        output.contains("HEALTHCHECK port (3536) matches EXPOSE port (3536)."),
        "the first port match must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_ci_config_rejects_unsafe_dockerfile_shapes() {
    let unicode_separator = format!(
        "FROM debian:bookworm-slim AS runtime\n\
         RUN echo \"not an instruction\u{2028}EXPOSE 3536\"\n\
         EXPOSE 9000\n{VALID_HEALTHCHECK_9000}"
    );
    let (exit_code, output) = run_validator_with_dockerfile_content(&unicode_separator);
    assert_eq!(
        exit_code, 1,
        "a Unicode separator must not create an EXPOSE instruction.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile does not contain 'EXPOSE 3536'."),
        "only physical Dockerfile lines may form instructions.\nOutput:\n{output}"
    );

    let empty_continuation =
        format!("RUN \\\n\n<<EOF\nFROM scratch\n{VALID_HEALTHCHECK_3536}EOF\n");
    let (exit_code, output) = run_validator_with_dockerfile(&empty_continuation);
    assert_eq!(
        exit_code, 1,
        "an empty line must not close a continued heredoc opener.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile healthcheck audit cannot safely inspect heredoc instructions."),
        "the joined RUN heredoc must fail closed.\nOutput:\n{output}"
    );

    let non_default_escape = format!(
        "# escape=`\nFROM debian:bookworm-slim AS runtime\nEXPOSE 3536\n\
         ENV DOCS=notes\nSIGNAL_FISH__FOO=bar\n{VALID_HEALTHCHECK_3536}"
    );
    let (exit_code, output) = run_validator_with_dockerfile_content(&non_default_escape);
    assert_eq!(
        exit_code, 1,
        "a non-default escape directive must fail closed.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile uses a non-default escape directive"),
        "the unsupported escape directive must be reported.\nOutput:\n{output}"
    );

    let escape_after_comment = format!(
        "# documentation\n# escape=`\nFROM debian:bookworm-slim AS runtime\n\
         EXPOSE 3536\n{VALID_HEALTHCHECK_3536}"
    );
    let (exit_code, output) = run_validator_with_dockerfile_content(&escape_after_comment);
    assert_eq!(
        exit_code, 0,
        "an escape-looking line after an ordinary comment is not a directive.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Dockerfile uses a non-default escape directive"),
        "ordinary comments must end the parser-directive section.\nOutput:\n{output}"
    );

    let invalid_expose = "EXPOSE 3536 # note\n".to_string() + VALID_HEALTHCHECK_3536;
    let (exit_code, output) = run_validator_with_dockerfile(&invalid_expose);
    assert_eq!(
        exit_code, 1,
        "trailing EXPOSE text is not a comment.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Dockerfile EXPOSE has invalid argument(s)"),
        "invalid EXPOSE arguments must be reported.\nOutput:\n{output}"
    );
}

#[test]
fn test_ci_config_lockfile_and_tool_pin_variants() {
    let dockerfile = format!("{REQUIRED_DOCKERFILE_PREFIX}{VALID_HEALTHCHECK_3536}");
    let spaced_tool_pin = DEFAULT_CI_WORKFLOW.replace("tool: cargo-deny", "tool:  cargo-deny");
    let (exit_code, output) = run_validator_fixture(
        &dockerfile,
        Some("# synthetic lockfile\nversion=4\n"),
        &spaced_tool_pin,
    );
    assert_eq!(
        exit_code, 0,
        "a valid TOML version assignment with no spaces must parse.\nOutput:\n{output}"
    );
    assert!(
        output.contains("CI installs pinned cargo-deny natively."),
        "the spaced tool pin must be recognized.\nOutput:\n{output}"
    );

    let (exit_code, output) = run_validator_fixture(
        &dockerfile,
        Some("# synthetic lockfile without a version\n"),
        DEFAULT_CI_WORKFLOW,
    );
    assert_eq!(
        exit_code, 0,
        "an existing lockfile without a version is unknown, not missing.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Cargo.lock version: unknown")
            && output.contains("Cargo.lock version unknown is compatible."),
        "the unknown version must be reported separately from a missing file.\nOutput:\n{output}"
    );

    let (exit_code, output) = run_validator_fixture(
        &dockerfile,
        Some("[[package]]\nname = \"fixture\"\nversion = \"1.2.3\"\n"),
        DEFAULT_CI_WORKFLOW,
    );
    assert_eq!(
        exit_code, 0,
        "a package version must not become the format version.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Cargo.lock version: unknown"),
        "only the top-level format version may be reported.\nOutput:\n{output}"
    );

    let (exit_code, output) = run_validator_fixture(&dockerfile, None, DEFAULT_CI_WORKFLOW);
    assert_eq!(
        exit_code, 1,
        "a missing Cargo.lock must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Cargo.lock not found"),
        "the missing-file diagnostic must be retained.\nOutput:\n{output}"
    );
}

#[test]
fn test_repository_ci_config_has_active_matching_healthcheck() {
    let temp_root = unique_temp_dir("ci-config-repository-tools");
    let fake_bin = install_fake_cargo_tools(temp_root.path());
    let original_path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(std::iter::once(fake_bin).chain(env::split_paths(&original_path)))
        .expect("valid PATH");
    let output = bash_command()
        .arg("scripts/check-ci-config.sh")
        .env("PATH", path)
        .current_dir(repo_root())
        .output()
        .expect("repository CI config validator should execute");

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    let combined = combined.replace("\r\n", "\n");

    assert!(
        output.status.success(),
        "checked-in CI configuration should pass.\nOutput:\n{combined}"
    );
    assert!(
        combined.contains("CI installs pinned cargo-deny natively.")
            && combined.contains("HEALTHCHECK port (3536) matches EXPOSE port (3536).")
            && combined.contains("All CI config checks passed."),
        "checked-in Dockerfile healthcheck should be recognized.\nOutput:\n{combined}"
    );
}

/// Extract one shell function body verbatim from a script, so a test drives
/// the shipped code rather than a copy of it.
fn extract_shell_function(script: &str, name: &str) -> String {
    let header = format!("{name}() {{");
    let start = script
        .find(&header)
        .unwrap_or_else(|| panic!("scripts/run-turn-interop.sh must define {name}()"));
    let rest = &script[start..];
    let end = rest
        .find("\n}\n")
        .unwrap_or_else(|| panic!("{name}() must close with a brace at column 0"));
    rest[..end + 3].to_string()
}

/// The TURN reachability gate must actually retry (issue #276).
///
/// Under `set -e` a bare `probe_turn_udp` call would end the script on the
/// first unanswered probe, collapsing the twenty-attempt wait into one attempt
/// while every symptom — a green run whose probe answered immediately — stayed
/// identical. That is exactly the hollow guard this drives out: the loop is
/// exercised with a stubbed probe whose answer arrives late, never, or not at
/// all.
#[test]
fn test_turn_reachability_gate_retries_until_answered() {
    let script = fs::read_to_string(repo_root().join("scripts/run-turn-interop.sh"))
        .expect("read scripts/run-turn-interop.sh");
    let gate = extract_shell_function(&script, "wait_for_turn_udp_reachable");

    // (probe outcome program, expected exit status, expected marker)
    let cases: [(&str, i32, &str); 4] = [
        // Answered immediately.
        (
            "[ \"${ATTEMPT}\" -ge 1 ] && return 0; return 1",
            0,
            "attempt 1/20",
        ),
        // Answered only on the fifth probe: the wait must absorb the first four.
        (
            "[ \"${ATTEMPT}\" -ge 5 ] && return 0; return 1",
            0,
            "attempt 5/20",
        ),
        // Never answered: the gate fails with its own diagnosis, not silently.
        ("return 1", 1, "cannot reach coturn"),
        // No `/dev/udp` on this host: measurement is impossible, so the gate
        // must stand aside rather than invent a negative result.
        ("return 2", 0, "skipping the reachability gate"),
    ];

    for (probe_program, expected_status, expected_marker) in cases {
        let temp_root = unique_temp_dir("turn-reachability-gate");
        let artifact_dir = temp_root.path().join("artifacts");
        fs::create_dir_all(&artifact_dir).expect("create artifact dir");
        let counter = temp_root.path().join("attempts");
        // Relative names, resolved against the harness's own working
        // directory: a `Path::display()` interpolation would embed Windows
        // backslashes, which bash then eats as escapes.
        let harness = format!(
            "set -euo pipefail\n\
             ARTIFACT_DIR=artifacts\n\
             TURN_HOST=203.0.113.9\n\
             LISTEN_PORT=3478\n\
             COUNTER=attempts\n\
             printf '0' >\"${{COUNTER}}\"\n\
             # Stubbed probe: the gate's contract is what it does with the\n\
             # status, not how the datagram is sent.\n\
             probe_turn_udp() {{\n\
             ATTEMPT=$(( $(cat \"${{COUNTER}}\") + 1 ))\n\
             printf '%s' \"${{ATTEMPT}}\" >\"${{COUNTER}}\"\n\
             {probe_program}\n\
             }}\n\
             # Keep the wall clock out of it; the retry count is the contract.\n\
             sleep() {{ :; }}\n\
             {gate}\n\
             wait_for_turn_udp_reachable\n",
        );
        write_file(&temp_root.path().join("gate.sh"), &harness);

        let output = bash_command()
            .arg("gate.sh")
            .current_dir(temp_root.path())
            .output()
            .expect("reachability gate harness should execute");
        let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        let combined = combined.replace("\r\n", "\n");
        let attempts = fs::read_to_string(&counter).unwrap_or_default();

        assert_eq!(
            output.status.code().unwrap_or(-1),
            expected_status,
            "probe `{probe_program}` must exit {expected_status} \
             (attempts: {attempts})\nOutput:\n{combined}"
        );
        assert!(
            combined.contains(expected_marker),
            "probe `{probe_program}` must report `{expected_marker}` \
             (attempts: {attempts})\nOutput:\n{combined}"
        );
    }
}
