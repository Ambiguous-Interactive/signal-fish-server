//! Keep test ownership complete without linking the server into repository checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn metadata(manifest: &Path) -> serde_json::Value {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .expect("read Cargo target inventory");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("Cargo metadata JSON")
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tools")
        .parent()
        .expect("repository")
        .to_path_buf()
}

#[test]
fn every_root_test_source_has_exactly_one_cargo_owner() {
    let root = root();
    let mut owners: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for manifest in [
        root.join("Cargo.toml"),
        root.join("tools/repo-checks/Cargo.toml"),
    ] {
        let data = metadata(&manifest);
        for package in data["packages"].as_array().expect("packages") {
            for target in package["targets"].as_array().expect("targets") {
                if target["kind"] == serde_json::json!(["test"]) {
                    let source = Path::new(target["src_path"].as_str().expect("source path"))
                        .canonicalize()
                        .expect("test source exists");
                    owners
                        .entry(source)
                        .or_default()
                        .push(package["name"].as_str().expect("package name").to_owned());
                }
            }
        }
    }
    for directory in [root.join("tests"), root.join("tools/repo-checks/tests")] {
        for entry in std::fs::read_dir(directory).expect("test sources") {
            let source = entry.expect("directory entry").path();
            // Cargo also auto-discovers tests/<target>/main.rs. Helper module
            // directories with only mod.rs are not independent targets.
            let source = if source.is_dir() {
                source.join("main.rs")
            } else {
                source
            };
            if source.is_file()
                && source
                    .extension()
                    .is_some_and(|extension| extension == "rs")
            {
                let source = source.canonicalize().expect("source exists");
                assert_eq!(
                    owners.get(&source).map(Vec::len),
                    Some(1),
                    "{} must have exactly one Cargo test owner",
                    source.display()
                );
            }
        }
    }
}

#[test]
fn tooling_has_no_server_or_path_runtime_dependency() {
    let data = metadata(&root().join("tools/repo-checks/Cargo.toml"));
    for dependency in data["packages"][0]["dependencies"]
        .as_array()
        .expect("dependencies")
    {
        assert_ne!(dependency["name"], "signal-fish-server");
        assert!(
            dependency["path"].is_null(),
            "repository checks must not depend on runtime path crates: {dependency}"
        );
    }
}

fn repository_only_test_modules() -> BTreeSet<String> {
    let source = std::fs::read_to_string(root().join("tests/package_contents_tests.rs"))
        .expect("read package contents tests");
    let parsed = syn::parse_file(&source).expect("parse package contents tests");
    let declaration = parsed
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Const(item) if item.ident == "REPOSITORY_ONLY_TEST_MODULES" => Some(item),
            _ => None,
        })
        .expect("tests/package_contents_tests.rs must declare REPOSITORY_ONLY_TEST_MODULES");
    let syn::Expr::Array(entries) = declaration.expr.as_ref() else {
        panic!("REPOSITORY_ONLY_TEST_MODULES must be an array literal");
    };
    entries
        .elems
        .iter()
        .map(|entry| match entry {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(path),
                ..
            }) => path.value(),
            _ => panic!("REPOSITORY_ONLY_TEST_MODULES entries must be string literals"),
        })
        .collect()
}

fn cargo_package_include_exclusions(manifest: &str) -> BTreeSet<String> {
    let parsed: toml::Value = toml::from_str(manifest).expect("Cargo.toml must parse as TOML");
    parsed
        .get("package")
        .and_then(|package| package.get("include"))
        .and_then(toml::Value::as_array)
        .expect("Cargo.toml [package] must define an include array")
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .expect("Cargo.toml package include entries must be strings")
        })
        .filter_map(|entry| {
            entry.strip_prefix('!').map(|excluded| {
                let normalized = excluded.replace('\\', "/");
                let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
                normalized
                    .strip_prefix('/')
                    .unwrap_or(normalized)
                    .to_owned()
            })
        })
        .collect()
}

fn package_include_exclusion_violations(
    repository_only: &BTreeSet<String>,
    cargo_exclusions: &BTreeSet<String>,
) -> Vec<String> {
    let mut violations = BTreeSet::new();
    for path in repository_only.difference(cargo_exclusions) {
        violations.insert(format!(
            "REPOSITORY_ONLY_TEST_MODULES entry `{path}` is missing from the Cargo.toml package include exclusions (`!/{path}`)"
        ));
    }
    for path in cargo_exclusions
        .iter()
        .filter(|path| path.starts_with("src/"))
        .filter(|path| !repository_only.contains(*path))
    {
        violations.insert(format!(
            "Cargo.toml package include exclusion `!/{path}` is stale and is missing from REPOSITORY_ONLY_TEST_MODULES"
        ));
    }
    violations.into_iter().collect()
}

#[test]
fn cargo_package_include_exclusions_cover_repository_only_test_modules() {
    let manifest =
        std::fs::read_to_string(root().join("Cargo.toml")).expect("read root Cargo.toml");
    let violations = package_include_exclusion_violations(
        &repository_only_test_modules(),
        &cargo_package_include_exclusions(&manifest),
    );
    assert!(
        violations.is_empty(),
        "Cargo.toml package include exclusions drifted from REPOSITORY_ONLY_TEST_MODULES:\n{}",
        violations.join("\n")
    );
}

#[test]
fn cargo_package_include_exclusion_control_requires_example_checks_exclusion() {
    let inventory = BTreeSet::from(["src/example_checks.rs".to_owned()]);
    let missing_manifest = r#"[package]
name = "fixture"
include = ["/src/**", "/README.md"]
"#;
    let missing = package_include_exclusion_violations(
        &inventory,
        &cargo_package_include_exclusions(missing_manifest),
    );
    assert_eq!(missing.len(), 1, "{missing:#?}");
    assert!(
        missing[0].contains("`!/src/example_checks.rs`"),
        "{missing:#?}"
    );

    let stale_manifest = r#"[package]
name = "fixture"
include = ["/src/**", "!/src/example_checks.rs"]
"#;
    let stale = package_include_exclusion_violations(
        &BTreeSet::new(),
        &cargo_package_include_exclusions(stale_manifest),
    );
    assert_eq!(stale.len(), 1, "{stale:#?}");
    assert!(
        stale[0].contains("stale") && stale[0].contains("`!/src/example_checks.rs`"),
        "{stale:#?}"
    );

    let excluded_manifest = r#"[package]
name = "fixture"
include = [
    "/src/**",
    '!src/example_checks.rs',
    "!./src/custom_checks.rs",
    "!/docs/extra.md",
    "/README.md",
]
"#;
    let inventory_with_custom = BTreeSet::from([
        "src/example_checks.rs".to_owned(),
        "src/custom_checks.rs".to_owned(),
    ]);
    assert!(package_include_exclusion_violations(
        &inventory_with_custom,
        &cargo_package_include_exclusions(excluded_manifest),
    )
    .is_empty());
}
