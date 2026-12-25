#![cfg(test)]

mod common;

use common::{bash_command, repo_root, unique_temp_dir, write_file};
use std::fs;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn lychee_config_with_assignments(
    timeout_assignment: &str,
    concurrency_assignment: &str,
) -> String {
    format!(
        r#"# Test lychee config
{concurrency_assignment}

accept = [
    "100..=103",
    "200..=299",
]

exclude = [
    "^https?://localhost",
    "^https?://127\\.0\\.0\\.1",
    "^wss?://localhost",
    "^mailto:",
]

{timeout_assignment}

user_agent = "Signal Fish test"

exclude_path = [
    "target/",
    ".git/",
    "third_party/",
    "node_modules/",
]
"#
    )
}

fn copy_validator_script(temp_root: &Path) {
    for name in ["validate-lychee-config.sh", "validate_lychee_config.py"] {
        let script_src = repo_root().join("scripts").join(name);
        let script_dst = temp_root.join("scripts").join(name);
        let script = fs::read_to_string(&script_src)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", script_src.display()));
        write_file(&script_dst, &script);
    }
}

fn install_fake_lychee(temp_root: &Path) -> std::path::PathBuf {
    let fake_lychee = temp_root.join("bin/lychee");
    write_file(
        &fake_lychee,
        "#!/usr/bin/env bash\nset -euo pipefail\nhas_config=0\nhas_dump=0\nfor arg in \"$@\"; do\n    if [ \"$arg\" = \"--config\" ]; then has_config=1; fi\n    if [ \"$arg\" = \"--dump\" ]; then has_dump=1; fi\ndone\n[ \"$has_config\" -eq 1 ] && [ \"$has_dump\" -eq 1 ]\n",
    );

    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&fake_lychee)
            .unwrap_or_else(|e| panic!("Failed to stat {}: {e}", fake_lychee.display()))
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_lychee, permissions)
            .unwrap_or_else(|e| panic!("Failed to chmod {}: {e}", fake_lychee.display()));
    }

    fake_lychee
        .parent()
        .expect("fake lychee has parent")
        .to_path_buf()
}

fn run_validator_with_config(config: &str) -> (i32, String) {
    run_validator_with_config_and_env(config, &[])
}

fn run_validator_with_config_and_env(config: &str, envs: &[(&str, &str)]) -> (i32, String) {
    let temp_root = unique_temp_dir("validate-lychee-config");
    copy_validator_script(temp_root.path());
    write_file(&temp_root.path().join(".lychee.toml"), config);

    let fake_bin = install_fake_lychee(temp_root.path());
    let original_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(std::env::split_paths(&original_path)),
    )
    .expect("valid PATH");

    let output = bash_command()
        .arg("scripts/validate-lychee-config.sh")
        .env("PATH", path)
        .envs(envs.iter().copied())
        .current_dir(temp_root.path())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "Failed to run validate-lychee-config.sh in {}: {e}",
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

fn python_with_tomllib() -> Option<&'static str> {
    for name in ["python3", "python"] {
        if let Ok(output) = std::process::Command::new(name)
            .arg("-c")
            .arg("import tomllib")
            .output()
        {
            if output.status.success() {
                return Some(name);
            }
        }
    }
    None
}

fn run_validator_module_from_other_directory(config: &str) -> Option<(i32, String)> {
    let python = python_with_tomllib()?;
    let temp_root = unique_temp_dir("validate-lychee-config-module");
    copy_validator_script(temp_root.path());
    write_file(&temp_root.path().join(".lychee.toml"), config);

    let fake_bin = install_fake_lychee(temp_root.path());
    let original_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(std::env::split_paths(&original_path)),
    )
    .expect("valid PATH");

    let other_directory = unique_temp_dir("validate-lychee-config-cwd");
    let module = temp_root.path().join("scripts/validate_lychee_config.py");
    let output = std::process::Command::new(python)
        .arg(&module)
        .env("PATH", path)
        .current_dir(other_directory.path())
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "Failed to run {python} {} in {}: {e}",
                module.display(),
                other_directory.path().display()
            )
        });

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    Some((
        output.status.code().unwrap_or(-1),
        combined.replace("\r\n", "\n"),
    ))
}

#[test]
fn test_validate_lychee_config_accepts_toml_assignment_whitespace_variants() {
    let cases = [
        ("no-spaces", "timeout=20", "max_concurrency=16"),
        ("single-spaces", "timeout = 20", "max_concurrency = 16"),
        ("tabs", "timeout\t=\t20", "max_concurrency\t=\t16"),
        (
            "leading-space-and-comments",
            "  timeout = 20 # seconds",
            "  max_concurrency = 16 # workers",
        ),
    ];

    for (name, timeout_assignment, concurrency_assignment) in cases {
        let config = lychee_config_with_assignments(timeout_assignment, concurrency_assignment);
        let (exit_code, output) = run_validator_with_config(&config);

        assert_eq!(
            exit_code, 0,
            "case {name} should pass validation.\nOutput:\n{output}"
        );
        assert!(
            output.contains("Timeout is reasonable (20 seconds)"),
            "case {name} should parse timeout despite TOML whitespace variants.\nOutput:\n{output}"
        );
        assert!(
            output.contains("max_concurrency is reasonable (16)"),
            "case {name} should parse max_concurrency despite TOML whitespace variants.\nOutput:\n{output}"
        );
    }
}

/// #2143: a Windows console uses cp1252, which cannot encode the summary marks.
#[test]
fn test_validate_lychee_config_emits_utf8_under_a_narrow_stdout_encoding() {
    let valid = lychee_config_with_assignments("timeout = 20", "max_concurrency = 10");
    let long_timeout = lychee_config_with_assignments("timeout = 90", "max_concurrency = 10");
    let bad_timeout = lychee_config_with_assignments("timeout = \"20\"", "max_concurrency = 10");
    for (config, expected_code, summary) in [
        (&valid, 0, "✓ All validations passed"),
        (&long_timeout, 0, "⚠ Validation passed with 2 warning(s)"),
        (
            &bad_timeout,
            1,
            "✗ Validation failed with 1 error(s) and 0 warning(s)",
        ),
    ] {
        let (exit_code, output) =
            run_validator_with_config_and_env(config, &[("PYTHONIOENCODING", "cp1252")]);
        assert_eq!(exit_code, expected_code, "Output:\n{output}");
        assert!(output.contains(summary), "Output:\n{output}");
        assert!(!output.contains("Traceback"), "Output:\n{output}");
    }
}

#[test]
fn test_validate_lychee_config_accepts_single_quoted_toml_arrays() {
    let config = r#"
max_concurrency = 16

accept = ['200..=299']

exclude = [
    '^https?://localhost',
    '^https?://127\.0\.0\.1',
    '^wss?://localhost',
    '^mailto:',
]

timeout = 20
user_agent = 'Signal Fish test'
exclude_path = ['target/', '.git/', 'third_party/', 'node_modules/']
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 0,
        "single-quoted TOML strings should pass validation.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Excludes: http://127.0.0.1") && output.contains("Excludes: node_modules/"),
        "single-quoted exclude arrays should be parsed.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_accepts_hash_inside_single_quoted_array_value() {
    let config = r#"
max_concurrency = 16
accept = ['200..=299']
exclude = ['^https?://literal#fragment', '^https?://localhost', '^https?://127\.0\.0\.1', '^wss?://localhost', '^mailto:']
timeout = 20
user_agent = 'Signal Fish test'
exclude_path = ['target/', '.git/', 'third_party/', 'node_modules/']
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 0,
        "single-quoted # characters are literal TOML content, not comments.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Excludes: http://localhost") && output.contains("Excludes: mailto:"),
        "inline single-quoted arrays with # must preserve later values.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_rejects_non_integer_numeric_policy_values() {
    let cases = [
        (
            "quoted-timeout",
            "timeout = \"20\"",
            "max_concurrency = 16",
            "timeout must be an integer",
        ),
        (
            "boolean-timeout",
            "timeout = true",
            "max_concurrency = 16",
            "timeout must be an integer",
        ),
        (
            "negative-timeout",
            "timeout = -1",
            "max_concurrency = 16",
            "timeout must be an integer",
        ),
        (
            "quoted-concurrency",
            "timeout = 20",
            "max_concurrency = \"16\"",
            "max_concurrency must be an integer",
        ),
        (
            "negative-concurrency",
            "timeout = 20",
            "max_concurrency = -1",
            "max_concurrency must be an integer",
        ),
    ];

    for (name, timeout_assignment, concurrency_assignment, expected) in cases {
        let config = lychee_config_with_assignments(timeout_assignment, concurrency_assignment);
        let (exit_code, output) = run_validator_with_config(&config);

        assert_eq!(
            exit_code, 1,
            "case {name} should fail validation.\nOutput:\n{output}"
        );
        assert!(
            output.contains(expected),
            "case {name} should report a useful integer diagnostic.\nExpected: {expected}\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_validate_lychee_config_matches_exact_toml_keys() {
    let config = r#"
max_concurrency_limit = 16

accept = ["200..=299"]
exclude = ["^https?://localhost", "^https?://127\\.0\\.0\\.1", "^wss?://localhost", "^mailto:"]
timeout_seconds = 20
user_agent = "Signal Fish test"
exclude_path = ["target/", ".git/", "third_party/", "node_modules/"]
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 1,
        "prefix keys must not satisfy required bare keys.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing required field: max_concurrency")
            && output.contains("Missing required field: timeout"),
        "validator should require exact TOML keys, not prefixes.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_requires_root_keys_not_table_keys() {
    let config = r#"
[policy]
max_concurrency = 16
accept = ['200..=299']
exclude = ['^https?://localhost', '^https?://127\.0\.0\.1', '^wss?://localhost', '^mailto:']
timeout = 20
user_agent = 'Signal Fish test'
exclude_path = ['target/', '.git/', 'third_party/', 'node_modules/']
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 1,
        "required lychee settings must be root-level TOML keys.\nOutput:\n{output}"
    );

    for field in [
        "max_concurrency",
        "accept",
        "exclude",
        "timeout",
        "user_agent",
    ] {
        assert!(
            output.contains(&format!("Missing required field: {field}")),
            "table-scoped {field} must not satisfy required root key.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_validate_lychee_config_ignores_root_like_lines_inside_multiline_strings() {
    let config = r#"
max_concurrency = 16
accept = ["200..=299"]
exclude = [
    "^https?://localhost",
    "^https?://127\\.0\\.0\\.1",
    "^wss?://localhost",
    "^mailto:",
]
user_agent = "Signal Fish test"
exclude_path = ["target/", ".git/", "third_party/", "node_modules/"]
notes = """
timeout = 20
"""
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 1,
        "a root-like line inside a multiline string must not satisfy a required key.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing required field: timeout"),
        "the validator must report the real missing root key.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_accepts_quoted_root_keys() {
    let config = r#"
max_concurrency = 16
accept = ["200..=299"]
exclude = [
    "^https?://localhost",
    "^https?://127\\.0\\.0\\.1",
    "^wss?://localhost",
    "^mailto:",
]
"timeout" = 20
user_agent = "Signal Fish test"
exclude_path = ["target/", ".git/", "third_party/", "node_modules/"]
"#;

    let (exit_code, output) = run_validator_with_config(config);

    assert_eq!(
        exit_code, 0,
        "quoted TOML root keys must satisfy the required-key checks.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found: timeout") && output.contains("Timeout is reasonable (20 seconds)"),
        "quoted root keys must be parsed as their bare key names.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_accepts_valid_toml_integer_bases() {
    let cases = [
        ("hex", "timeout = 0x14"),
        ("octal", "timeout = 0o24"),
        ("binary", "timeout = 0b10100"),
        ("underscored", "timeout = 2_0"),
        ("signed", "timeout = +20"),
    ];

    for (name, timeout_assignment) in cases {
        let config = lychee_config_with_assignments(timeout_assignment, "max_concurrency = 16");
        let (exit_code, output) = run_validator_with_config(&config);

        assert_eq!(
            exit_code, 0,
            "case {name} is a valid TOML integer and should pass.\nOutput:\n{output}"
        );
        assert!(
            output.contains("Timeout is reasonable (20 seconds)"),
            "case {name} should decode to 20 seconds.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_validate_lychee_config_reports_invalid_toml_without_lychee_syntax_check() {
    let (exit_code, output) = run_validator_with_config("this is not toml\n");

    assert_eq!(
        exit_code, 1,
        "invalid TOML must fail even when the external syntax check passes.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Configuration has syntax errors"),
        "the checker must report its own TOML parse failure.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_python_only_regex_syntax() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "\"^https?://localhost\",",
        "\"(?=http://localhost)http://localhost\",",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "an unsupported exclusion regex is a warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "a lookahead must not count as a Lychee exclusion.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Excludes: http://localhost"),
        "a Python-only regex must not claim exclusion coverage.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_does_not_flag_multiline_boolean_strings() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "user_agent = \"Signal Fish test\"",
        "user_agent = \"\"\"true\"\"\"",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a multiline string that decodes to true is not a quoted boolean.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Boolean values should not be quoted"),
        "decoded string values must not drive the quoted-boolean check.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_rejects_single_line_quoted_booleans() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "user_agent = \"Signal Fish test\"",
        "user_agent = \"Signal Fish test\"\nstrict = \"true\"",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 1,
        "a single-line quoted boolean assignment must still fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Boolean values should not be quoted"),
        "the source check must retain the existing quoted-boolean error.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_renders_array_diagnostics_as_toml() {
    let config = lychee_config_with_assignments("timeout = [\"x\"]", "max_concurrency = 16");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 1,
        "a non-integer array timeout must fail.\nOutput:\n{output}"
    );
    assert!(
        output.contains("timeout must be an integer, got: [\"x\"]"),
        "array diagnostics must use TOML string quoting.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_assignments_inside_multiline_strings() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "user_agent = \"Signal Fish test\"",
        "user_agent = \"\"\"\nstrict = \"true\"\n\"\"\"",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "assignment-like text inside a multiline string is not a key.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Boolean values should not be quoted"),
        "only parsed scalar keys may trigger the quoted-boolean check.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_python_only_regex_flags() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", "\"(?a)^http://localhost\",");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a Python-only flag is a warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "a Python-only flag must not count as a Lychee exclusion.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Excludes: http://localhost"),
        "a Python-only flag must not claim exclusion coverage.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_resolves_config_from_module_location() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16");
    let Some((exit_code, output)) = run_validator_module_from_other_directory(&config) else {
        return;
    };

    assert_eq!(
        exit_code, 0,
        "direct module use from another directory must find the repository config.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Found: timeout"),
        "the module must resolve .lychee.toml from its own location.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_python_named_unicode_escapes() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "\"^https?://localhost\",",
        "'http://local\\N{LATIN SMALL LETTER H}ost',",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a Python named Unicode escape is a warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "a Python named Unicode escape must not count as a Lychee exclusion.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Excludes: http://localhost"),
        "a Python named Unicode escape must not claim exclusion coverage.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_non_portable_regex_classes() {
    let cases = [
        ("posix-space", "http://localho[[:space:]]t"),
        ("class-intersection", "http://local[a&&h]ost"),
        ("class-difference", "http://local[a--h]ost"),
    ];

    for (name, pattern) in cases {
        let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
            .replace("\"^https?://localhost\",", &format!("'{pattern}',"));
        let (exit_code, output) = run_validator_with_config(&config);

        assert_eq!(
            exit_code, 0,
            "case {name} is a conservative warning, not an error.\nOutput:\n{output}"
        );
        assert!(
            output.contains("Missing exclusion for: http://localhost"),
            "case {name} must not count as a portable Lychee exclusion.\nOutput:\n{output}"
        );
        assert!(
            !output.contains("Excludes: http://localhost"),
            "case {name} must not claim exclusion coverage.\nOutput:\n{output}"
        );
    }
}

#[test]
fn test_validate_lychee_config_accepts_double_dash_outside_classes() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "\"^https?://localhost\",",
        "'http://localhost|https://example--host',",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "double dashes outside a class are literal text.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Excludes: http://localhost"),
        "a literal double dash must not hide a valid exclusion.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_survives_deeply_nested_regex() {
    let deeply_nested = format!("{}a{}", "(".repeat(2_000), ")".repeat(2_000));
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", &format!("'{deeply_nested}',"));

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a regex recursion failure is a warning, not a crash.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "the nested pattern must not count as an exclusion.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_masks_multiline_strings_before_the_boolean_scan() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "user_agent = \"Signal Fish test\"",
        "user_agent = \"Signal Fish test\"\nnotes = \"\"\"true\"\"\"\nstrict = \"\"\"\nstrict = \"true\"\n\"\"\"",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a decoded boolean string must not expose text inside another multiline string.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Boolean values should not be quoted"),
        "multiline bodies must be masked before the quoted-boolean scan.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_triple_quotes_in_comments() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16").replace(
        "user_agent = \"Signal Fish test\"",
        "user_agent = \"Signal Fish test\"\n# \"\"\"\nstrict = \"true\"",
    );

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 1,
        "a triple quote in a comment must not hide a real quoted boolean.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Boolean values should not be quoted"),
        "comments must be skipped, not treated as multiline strings.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_accepts_rust_unicode_escapes() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", "'\\u0068ttp://localhost',");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "Rust regex accepts the \\u escape.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Excludes: http://localhost"),
        "a Rust-supported Unicode escape must count as an exclusion.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_verbose_mode_differences() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", "'(?x)http://local[ -~]ost',");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "verbose mode is a conservative warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "Python and Rust class whitespace rules differ in verbose mode.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Excludes: http://localhost"),
        "verbose mode must not claim exclusion coverage.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_ignores_surrogate_escapes() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", "'http://localhost|x\\ud800',");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "a surrogate escape is a conservative warning, not an error.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "Rust rejects surrogate escapes, so the alternative must not count.\nOutput:\n{output}"
    );
    assert!(
        !output.contains("Excludes: http://localhost"),
        "a surrogate escape must not claim exclusion coverage.\nOutput:\n{output}"
    );
}

#[test]
fn test_validate_lychee_config_survives_oversized_repetition() {
    let config = lychee_config_with_assignments("timeout = 20", "max_concurrency = 16")
        .replace("\"^https?://localhost\",", "'a{999999999999}',");

    let (exit_code, output) = run_validator_with_config(&config);

    assert_eq!(
        exit_code, 0,
        "an oversized repetition is a warning, not a crash.\nOutput:\n{output}"
    );
    assert!(
        output.contains("Missing exclusion for: http://localhost"),
        "an oversized repetition must not claim exclusion coverage.\nOutput:\n{output}"
    );
}
