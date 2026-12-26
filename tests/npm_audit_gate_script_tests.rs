#![cfg(unix)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Response<'a> {
    status: i32,
    stdout: &'a str,
    stderr: &'a str,
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    fake_bin: PathBuf,
}

impl Fixture {
    fn new(responses: &[Response<'_>]) -> Self {
        let temp = unique_temp_dir("npm-audit-gate");
        let root = temp.path().to_path_buf();
        Self::create(temp, root, responses)
    }

    fn new_in_directory(responses: &[Response<'_>], directory_name: &str) -> Self {
        let temp = unique_temp_dir("npm-audit-gate");
        let root = temp.path().join(directory_name);
        Self::create(temp, root, responses)
    }

    fn create(temp: tempfile::TempDir, root: PathBuf, responses: &[Response<'_>]) -> Self {
        let scripts_src = repo_root().join("scripts");
        let scripts_dst = root.join("scripts");
        for name in ["npm-audit-gate.sh", "npm_audit_gate.py"] {
            let source = scripts_src.join(name);
            let content = fs::read_to_string(&source)
                .unwrap_or_else(|error| panic!("Failed to read {}: {error}", source.display()));
            write_file(&scripts_dst.join(name), &content);
        }
        write_file(
            &root.join("benches/encoding/typescript/package.json"),
            "{\"name\":\"encoding-fixture\"}\n",
        );
        write_file(
            &root.join("clients/browser/package.json"),
            "{\"name\":\"browser-fixture\"}\n",
        );

        let responses_dir = root.join("responses");
        for (index, response) in responses.iter().enumerate() {
            let attempt = index + 1;
            write_file(
                &responses_dir.join(format!("stdout.{attempt}")),
                response.stdout,
            );
            write_file(
                &responses_dir.join(format!("stderr.{attempt}")),
                response.stderr,
            );
            write_file(
                &responses_dir.join(format!("status.{attempt}")),
                &response.status.to_string(),
            );
        }

        let fake_bin = root.join("bin");
        let root_literal = root
            .to_str()
            .expect("temporary fixture path must be UTF-8")
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let last_attempt = responses.len().max(1);
        let fake_npm = format!(
            "#!/usr/bin/env bash\n\
             set -u\n\
             root=\"{root_literal}\"\n\
             count_file=\"$root/attempts\"\n\
             count=0\n\
             if [ -f \"$count_file\" ]; then count=$(<\"$count_file\"); fi\n\
             count=$((count + 1))\n\
             printf '%s\\n' \"$count\" > \"$count_file\"\n\
             if [ \"$count\" -gt {last_attempt} ]; then count={last_attempt}; fi\n\
             if [ -f \"$root/responses/stderr.$count\" ]; then\n\
               cat \"$root/responses/stderr.$count\" >&2\n\
             fi\n\
             cat \"$root/responses/stdout.$count\"\n\
             exit \"$(cat \"$root/responses/status.$count\")\"\n"
        );
        let npm_path = fake_bin.join("npm");
        write_file(&npm_path, &fake_npm);
        let mut permissions = fs::metadata(&npm_path)
            .expect("fake npm metadata must be readable")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&npm_path, permissions).expect("fake npm must be executable");

        Self {
            _temp: temp,
            root,
            fake_bin,
        }
    }

    fn path_env(&self) -> String {
        let original = env::var("PATH").unwrap_or_default();
        format!("{}:{original}", self.fake_bin.display())
    }

    fn attempts(&self) -> usize {
        fs::read_to_string(self.root.join("attempts"))
            .unwrap_or_else(|error| panic!("attempt count must exist after the gate runs: {error}"))
            .trim()
            .parse()
            .expect("attempt count must be a number")
    }

    fn run_shell(&self, args: &[&str]) -> (i32, String) {
        let output = bash_command()
            .arg(self.root.join("scripts/npm-audit-gate.sh"))
            .args(args)
            .env("PATH", self.path_env())
            .current_dir(&self.root)
            .output()
            .expect("npm audit gate wrapper must execute");
        let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        (
            output.status.code().unwrap_or(-1),
            combined.replace("\r\n", "\n"),
        )
    }

    fn run_module_without_sleep(
        &self,
        args: &[&str],
        browser_allowlist: Option<&[&str]>,
    ) -> (i32, String) {
        let runner = self.root.join("runner.py");
        write_file(
            &runner,
            r#"import os
import sys
import time
time.sleep = lambda seconds: None
sys.path.insert(0, sys.argv[1])
import npm_audit_gate
browser = os.environ.get("NPM_AUDIT_TEST_BROWSER_ALLOWLIST")
if browser is not None:
    npm_audit_gate.BROWSER_ALLOWED_ADVISORIES = tuple(
        entry for entry in browser.split(",") if entry
    )
sys.exit(npm_audit_gate.main(sys.argv[2:]))
"#,
        );
        let mut command = Command::new("python3");
        command
            .arg(&runner)
            .arg(self.root.join("scripts"))
            .args(args)
            .env("PATH", self.path_env())
            .current_dir(&self.root);
        if let Some(allowlist) = browser_allowlist {
            command.env("NPM_AUDIT_TEST_BROWSER_ALLOWLIST", allowlist.join(","));
        } else {
            command.env_remove("NPM_AUDIT_TEST_BROWSER_ALLOWLIST");
        }
        let output = command
            .output()
            .expect("npm audit gate module must execute");
        let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
        (
            output.status.code().unwrap_or(-1),
            combined.replace("\r\n", "\n"),
        )
    }
}

fn advisory_report(advisory_id: &str) -> String {
    format!(
        "{{\"vulnerabilities\":{{\"left-pad\":{{\"name\":\"left-pad\",\
         \"severity\":\"moderate\",\"via\":[{{\"name\":\"left-pad\",\
         \"severity\":\"high\",\"title\":\"Prototype pollution\",\
         \"url\":\"https://github.com/advisories/{advisory_id}\"}}]}}}}}}\n"
    )
}

#[test]
fn clean_report_exits_zero_without_retry() {
    let fixture = Fixture::new(&[Response {
        status: 0,
        stdout: "{\"vulnerabilities\":{}}\n",
        stderr: "",
    }]);

    let (code, output) = fixture.run_shell(&["encoding"]);

    assert_eq!(code, 0, "a clean valid report must pass:\n{output}");
    assert!(output.contains("[OK] encoding: npm audit clean (unaccepted advisories: none)"));
    assert_eq!(fixture.attempts(), 1);
}

#[test]
fn findings_report_exits_nonzero_without_retry() {
    let report = advisory_report("GHSA-1234-abcd-5678");
    let fixture = Fixture::new(&[Response {
        status: 1,
        stdout: &report,
        stderr: "",
    }]);

    let (code, output) = fixture.run_shell(&["encoding"]);

    assert_eq!(code, 1, "an unaccepted finding must fail:\n{output}");
    assert!(
        output
            .contains("[FAIL] encoding: GHSA-1234-abcd-5678 (left-pad, high): Prototype pollution"),
        "finding details must be reported:\n{output}"
    );
    assert!(output.contains("https://github.com/advisories/GHSA-1234-abcd-5678"));
    assert!(output.contains("[FAIL] encoding: 1 unaccepted npm audit advisory/advisories."));
    assert_eq!(
        fixture.attempts(),
        1,
        "a usable findings report must not be retried away"
    );
}

#[test]
fn unusable_reports_retry_three_times_and_fail_closed() {
    let cases = [
        ("error-object", "{\"error\":{\"code\":\"ENOTFOUND\"}}\n"),
        ("missing-vulnerabilities", "{}\n"),
        ("null-vulnerabilities", "{\"vulnerabilities\":null}\n"),
        ("array-vulnerabilities", "{\"vulnerabilities\":[]}\n"),
        (
            "null-vulnerability-entry",
            "{\"vulnerabilities\":{\"left-pad\":null}}\n",
        ),
        (
            "object-via-container",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":{}}}}\n",
        ),
        (
            "null-via-entry",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":[null]}}}\n",
        ),
        (
            "missing-via-field",
            "{\"vulnerabilities\":{\"left-pad\":{\"name\":\"left-pad\"}}}\n",
        ),
        (
            "empty-via-list",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":[]}}}\n",
        ),
        (
            "empty-via-package-name",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":[\"\"]}}}\n",
        ),
        (
            "advisory-object-without-url",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":[{\"name\":\"left-pad\",\"title\":\"No URL\"}]}}}\n",
        ),
        (
            "advisory-object-without-ghsa-url",
            "{\"vulnerabilities\":{\"left-pad\":{\"via\":[{\"name\":\"left-pad\",\"url\":\"https://example.test/advisory\"}]}}}\n",
        ),
        (
            "nan-json-constant",
            "{\"vulnerabilities\":{},\"metadata\":{\"total\":NaN}}\n",
        ),
        (
            "infinity-json-constant",
            "{\"vulnerabilities\":{},\"metadata\":{\"total\":Infinity}}\n",
        ),
        (
            "negative-infinity-json-constant",
            "{\"vulnerabilities\":{},\"metadata\":{\"total\":-Infinity}}\n",
        ),
        ("top-level-array", "[]\n"),
        ("invalid-json", "not json\n"),
    ];

    for (name, payload) in cases {
        let responses: Vec<Response<'_>> = (0..3)
            .map(|_| Response {
                status: 0,
                stdout: payload,
                stderr: "registry error\n",
            })
            .collect();
        let fixture = Fixture::new(&responses);

        let (code, output) = fixture.run_module_without_sleep(&["encoding"], None);

        assert_eq!(
            code, 1,
            "{name}: unusable output on exit 0 must fail closed:\n{output}"
        );
        assert!(
            output.contains(
                "[FAIL] encoding: npm audit failed after 3 attempts without a usable report"
            ),
            "{name}: exhausted retries must report the bounded failure:\n{output}"
        );
        assert!(
            !output.contains("[OK] encoding: npm audit clean"),
            "{name}: unusable output must never report a clean audit:\n{output}"
        );
        assert!(
            !output.contains("SyntaxError") && !output.contains("Traceback"),
            "{name}: malformed output must not crash the parser:\n{output}"
        );
        assert!(
            output.contains("audit attempt 1 did not produce a report; retrying after backoff")
                && output
                    .contains("audit attempt 2 did not produce a report; retrying after backoff"),
            "{name}: transient attempts must report bounded retry diagnostics:\n{output}"
        );
        assert!(
            !output.contains("audit attempt 3 did not produce a report"),
            "{name}: the final attempt must not announce another retry:\n{output}"
        );
        assert!(output.contains("--- npm audit stderr (last 20 lines) ---"));
        assert_eq!(
            fixture.attempts(),
            3,
            "{name}: gate must stop after 3 attempts"
        );
    }
}

#[test]
fn clean_report_with_package_name_via_entries_succeeds() {
    let fixture = Fixture::new(&[Response {
        status: 0,
        stdout: "{\"vulnerabilities\":{\"left-pad\":{\"name\":\"left-pad\",\
                 \"severity\":\"low\",\"via\":[\"some-package\",\"other-package\"]}}}\n",
        stderr: "",
    }]);

    let (code, output) = fixture.run_shell(&["encoding"]);

    assert_eq!(
        code, 0,
        "package-name via entries are valid npm report data:\n{output}"
    );
    assert!(output.contains("[OK] encoding: npm audit clean (unaccepted advisories: none)"));
    assert_eq!(fixture.attempts(), 1);
}

#[test]
fn deeply_nested_json_retries_and_fails_closed() {
    let deep = format!("{}0{}", "[".repeat(5_000), "]".repeat(5_000));
    let responses: Vec<Response<'_>> = (0..3)
        .map(|_| Response {
            status: 0,
            stdout: &deep,
            stderr: "deep report\n",
        })
        .collect();
    let fixture = Fixture::new(&responses);

    let (code, output) = fixture.run_module_without_sleep(&["encoding"], None);

    assert_eq!(code, 1, "deeply nested JSON must fail closed:\n{output}");
    assert!(
        !output.contains("Traceback") && !output.contains("RecursionError"),
        "deeply nested JSON must not crash the parser:\n{output}"
    );
    assert!(
        output
            .contains("[FAIL] encoding: npm audit failed after 3 attempts without a usable report"),
        "deeply nested JSON must use the bounded failure diagnostic:\n{output}"
    );
    assert_eq!(fixture.attempts(), 3);
}

#[test]
fn worktree_path_ending_in_space_is_preserved() {
    let fixture = Fixture::new_in_directory(
        &[Response {
            status: 0,
            stdout: "{\"vulnerabilities\":{}}\n",
            stderr: "",
        }],
        "worktree trailing space ",
    );
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&fixture.root)
        .status()
        .expect("git init must run for the trailing-space worktree");
    assert!(status.success(), "git init must succeed");

    let (code, output) = fixture.run_shell(&["encoding"]);

    assert_eq!(
        code, 0,
        "a Git worktree path ending in a space must resolve to its package directory:\n{output}"
    );
    assert!(output.contains("[OK] encoding: npm audit clean (unaccepted advisories: none)"));
    assert_eq!(fixture.attempts(), 1);
}

#[test]
fn transient_unusable_attempt_then_clean_report_succeeds() {
    let fixture = Fixture::new(&[
        Response {
            status: 0,
            stdout: "not json\n",
            stderr: "temporary parse failure\n",
        },
        Response {
            status: 0,
            stdout: "{\"vulnerabilities\":{}}\n",
            stderr: "",
        },
    ]);

    let (code, output) = fixture.run_module_without_sleep(&["encoding"], None);

    assert_eq!(code, 0, "a later usable report must pass:\n{output}");
    assert!(output.contains("audit attempt 1 did not produce a report; retrying after backoff"));
    assert!(output.contains("[OK] encoding: npm audit clean (unaccepted advisories: none)"));
    assert_eq!(fixture.attempts(), 2);
}

#[test]
fn allowlisted_advisory_is_accepted_and_stale_entry_fails() {
    let advisory_id = "GHSA-1111-2222-3333";
    let report = advisory_report(advisory_id);
    let fixture = Fixture::new(&[Response {
        status: 1,
        stdout: &report,
        stderr: "",
    }]);

    let (code, output) = fixture.run_module_without_sleep(&["browser"], Some(&[advisory_id]));

    assert_eq!(code, 0, "an allowlisted advisory must pass:\n{output}");
    assert!(
        output.contains(&format!(
            "[OK]   browser: {advisory_id} (left-pad, high): accepted advisory - Prototype pollution"
        )),
        "accepted advisory must be identified:\n{output}"
    );

    let stale_fixture = Fixture::new(&[Response {
        status: 0,
        stdout: "{\"vulnerabilities\":{}}\n",
        stderr: "",
    }]);
    let (code, output) = stale_fixture.run_module_without_sleep(&["browser"], Some(&[advisory_id]));

    assert_eq!(code, 1, "a stale allowlist entry must fail:\n{output}");
    assert!(
        output.contains(&format!(
            "[FAIL] browser: allowlist entry {advisory_id} is no longer reported by npm audit; \
             remove it from scripts/npm_audit_gate.py"
        )),
        "stale allowlist diagnostic must identify the entry:\n{output}"
    );
}

#[test]
fn invalid_usage_and_missing_package_fail_with_exit_two() {
    let fixture = Fixture::new(&[Response {
        status: 0,
        stdout: "{\"vulnerabilities\":{}}\n",
        stderr: "",
    }]);

    for args in [vec![], vec!["root"], vec!["browser", "encoding"]] {
        let (code, output) = fixture.run_shell(&args);
        assert_eq!(code, 2, "invalid usage {args:?} must exit 2:\n{output}");
        assert!(
            output.contains("Usage: scripts/npm-audit-gate.sh [browser|encoding]"),
            "invalid usage {args:?} must print the usage line:\n{output}"
        );
    }

    fs::remove_file(fixture.root.join("clients/browser/package.json"))
        .expect("browser fixture package.json must exist");
    let (code, output) = fixture.run_shell(&["browser"]);
    assert_eq!(code, 2, "missing package.json must exit 2:\n{output}");
    assert!(
        output.contains("[FAIL] browser: no package.json at"),
        "missing package.json must name the graph and path:\n{output}"
    );
}

#[test]
fn repository_workflow_covers_both_gate_files() {
    let root = repo_root();
    let workflow =
        fs::read_to_string(root.join(".github/workflows/ci.yml")).expect("ci.yml must be readable");
    assert!(
        workflow.contains("scripts/npm-audit-gate.sh|scripts/npm_audit_gate.py"),
        "dependency-gate path filter must re-run audits for both the wrapper and module"
    );
    assert!(
        Path::new(&repo_root().join("scripts/npm_audit_gate.py")).is_file(),
        "typed npm audit gate module must exist beside the shell entrypoint"
    );
}
