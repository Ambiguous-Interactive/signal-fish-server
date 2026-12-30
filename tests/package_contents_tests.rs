use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::{Attribute, ImplItem, Item, Meta, Token};

mod common;

use common::repo_root;

const PUBLISHED_CRATE_MAX_BYTES: u64 = 750_000;

/// Inline test modules that still ship inside `src/` files.
///
/// Extraction debt is a ratchet: remove entries as modules move to
/// repository-only `*_tests.rs` files, and never add entries. New tests belong
/// in a repository-only `*_tests.rs` module declared with
/// `#[cfg(all(test, signal_fish_repository_tests))]` and `#[path = "..."]`, or
/// in `tests/`.
const SHIPPED_INLINE_TEST_MODULE_BASELINE: &[(&str, &str)] = &[];

const REPOSITORY_ONLY_TEST_MODULES: [&str; 100] = [
    "src/auth/middleware_tests.rs",
    "src/auth/rate_limiter_tests.rs",
    "src/cli_tests.rs",
    "src/config/ice_url_tests.rs",
    "src/config/loader_tests.rs",
    "src/config/logging_tests.rs",
    "src/config/mod_tests.rs",
    "src/config/protocol_tests.rs",
    "src/config/security_tests.rs",
    "src/config/session_tests.rs",
    "src/config/turn_tests.rs",
    "src/config/types_tests.rs",
    "src/config/validation_tests.rs",
    "src/config/websocket_tests.rs",
    "src/connect_token_reload_tests.rs",
    "src/coordination/coordination_tests.rs",
    "src/coordination/lite_watch_tests.rs",
    "src/coordination/outbound_queue_tests.rs",
    "src/coordination/room_authority_transfer_tests.rs",
    "src/coordination/room_coordinator_tests.rs",
    "src/coordination/room_ready_commit_tests.rs",
    "src/coordination/room_signal_tests.rs",
    "src/database/database_tests.rs",
    "src/database/member_mutation_tests.rs",
    "src/database/room_code_tests.rs",
    "src/deadline_tests.rs",
    "src/distributed_tests.rs",
    "src/logging_tests.rs",
    "src/metrics_tests.rs",
    "src/protocol/binary_tests.rs",
    "src/protocol/compact_tests.rs",
    "src/protocol/delivery_tests.rs",
    "src/protocol/error_codes_tests.rs",
    "src/protocol/protocol_tests.rs",
    "src/protocol/raw_relay_tests.rs",
    "src/protocol/relay_value_tests.rs",
    "src/protocol/room_state_tests.rs",
    "src/protocol/types_tests.rs",
    "src/protocol/validation_tests.rs",
    "src/protocol_core_tests.rs",
    "src/rate_limit_tests.rs",
    "src/reconnection_tests.rs",
    "src/retry_tests.rs",
    "src/security/connect_token_tests.rs",
    "src/security/constant_time_eq_tests.rs",
    "src/security/crypto_tests.rs",
    "src/security/lean_tls_tests.rs",
    "src/security/origin_gate_tests.rs",
    "src/security/origin_tests.rs",
    "src/security/response_headers_tests.rs",
    "src/security/tls_tests.rs",
    "src/security/turn_credentials_tests.rs",
    "src/serve_stack_parity_tests.rs",
    "src/server/app_admission_tests.rs",
    "src/server/authority_tests.rs",
    "src/server/connect_token_tests.rs",
    "src/server/connection_manager_tests.rs",
    "src/server/constructor_validation_tests.rs",
    "src/server/dashboard_cache_tests.rs",
    "src/server/duration_conversion_tests.rs",
    "src/server/game_data_tests.rs",
    "src/server/heartbeat_tests.rs",
    "src/server/maintenance_admission_tests.rs",
    "src/server/maintenance_workers_tests.rs",
    "src/server/message_coordinator_tests.rs",
    "src/server/message_router_tests.rs",
    "src/server/moderation_tests.rs",
    "src/server/ready_state_tests.rs",
    "src/server/reconnection_replay_tests.rs",
    "src/server/relay_policy_tests.rs",
    "src/server/relay_projection_cache_tests.rs",
    "src/server/room_service_tests.rs",
    "src/server/session_policy_tests.rs",
    "src/server/shutdown_tests.rs",
    "src/server/signaling_json_length_tests.rs",
    "src/server/signaling_tests.rs",
    "src/server/spectator_service_tests.rs",
    "src/session_admission_tests.rs",
    "src/session_capability_tests.rs",
    "src/session_member_tests.rs",
    "src/session_records_tests.rs",
    "src/shutdown_drain_tests.rs",
    "src/trace_validation_tests.rs",
    "src/wall_time_tests.rs",
    "src/websocket/batching_tests.rs",
    "src/websocket/connection_tests.rs",
    "src/websocket/core_home_tests.rs",
    "src/websocket/core_rooms_tests.rs",
    "src/websocket/core_threads_tests.rs",
    "src/websocket/handler_tests.rs",
    "src/websocket/metrics_tests.rs",
    "src/websocket/mod_tests.rs",
    "src/websocket/prometheus_tests.rs",
    "src/websocket/reconnect_partial_write_tests.rs",
    "src/websocket/reconnect_tls_write_tests.rs",
    "src/websocket/routes_tests.rs",
    "src/websocket/sending_tests.rs",
    "src/websocket/socket_io_tests.rs",
    "src/websocket/token_binding_tests.rs",
    "src/websocket/upgrade_rejection_log_tests.rs",
];

fn attribute_is_test_only_cfg(attribute: &Attribute) -> bool {
    let Meta::List(list) = &attribute.meta else {
        return false;
    };
    if !attribute.path().is_ident("cfg") {
        return false;
    }
    let Ok(meta) = Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
    else {
        return false;
    };
    meta.len() == 1 && meta.first().is_some_and(meta_requires_test)
}

fn meta_requires_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => {
            let Ok(items) =
                Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
            else {
                return false;
            };
            items.iter().any(meta_requires_test)
        }
        Meta::List(list) if list.path.is_ident("any") => {
            let Ok(items) =
                Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
            else {
                return false;
            };
            !items.is_empty() && items.iter().all(meta_requires_test)
        }
        _ => false,
    }
}

fn path_is_test(path: &syn::Path) -> bool {
    path.is_ident("test")
        || (path.segments.len() > 1
            && path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "test"))
}

fn meta_is_test_attr(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path_is_test(path),
        Meta::NameValue(name_value) => path_is_test(&name_value.path),
        Meta::List(list) => {
            if list.path.is_ident("cfg_attr") {
                let Ok(items) =
                    Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
                else {
                    return false;
                };
                return items.iter().skip(1).any(meta_is_test_attr);
            }
            path_is_test(&list.path)
        }
    }
}

fn attrs_have_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| meta_is_test_attr(&attr.meta))
}

fn item_has_direct_test(item: &Item) -> bool {
    match item {
        Item::Fn(function) => attrs_have_test(&function.attrs),
        Item::Impl(item_impl) => item_impl.items.iter().any(|impl_item| {
            matches!(impl_item, ImplItem::Fn(function) if attrs_have_test(&function.attrs))
        }),
        _ => false,
    }
}

fn collect_inline_test_modules(items: &[Item], prefix: &str, found: &mut Vec<String>) {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        let Some((_, inner)) = &module.content else {
            continue;
        };
        let name = module.ident.to_string();
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}::{name}")
        };
        let is_test_module = module.attrs.iter().any(attribute_is_test_only_cfg)
            || inner.iter().any(item_has_direct_test);
        if is_test_module {
            found.push(path);
            continue;
        }
        collect_inline_test_modules(inner, &path, found);
    }
}

fn inline_test_modules_in_source(file: &str, source: &str) -> Vec<String> {
    let parsed = syn::parse_file(source)
        .unwrap_or_else(|error| panic!("{file} must parse as Rust syntax: {error}"));
    let mut found = Vec::new();
    collect_inline_test_modules(&parsed.items, "", &mut found);
    found.sort();
    found
}

#[test]
fn shipped_src_contains_no_inline_test_modules() {
    let repository_only = REPOSITORY_ONLY_TEST_MODULES
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let mut actual = Vec::new();
    for path in command_stdout("git", &["ls-files", "src"])
        .lines()
        .filter(|path| path.ends_with(".rs") && !repository_only.contains(*path))
    {
        let source = std::fs::read_to_string(repo_root().join(path))
            .unwrap_or_else(|error| panic!("failed to read {path}: {error}"));
        for module in inline_test_modules_in_source(path, &source) {
            actual.push((path.to_owned(), module));
        }
    }
    actual.sort();
    let baseline = SHIPPED_INLINE_TEST_MODULE_BASELINE
        .iter()
        .map(|(path, module)| ((*path).to_owned(), (*module).to_owned()))
        .collect::<Vec<_>>();

    assert_eq!(
        actual, baseline,
        "inline test modules must not ship in src/. Move tests to a repository-only \
         *_tests.rs module declared with #[cfg(all(test, signal_fish_repository_tests))] \
         and #[path = \"...\"] or to tests/. Lower SHIPPED_INLINE_TEST_MODULE_BASELINE \
         when an existing inline module is extracted."
    );
}

#[test]
fn inline_test_module_detector_flags_added_module_and_clears_after_removal() {
    let production = "pub fn ready() -> bool {\n    true\n}\n";
    let cases = [
        ("production-only", production, Vec::<String>::new()),
        (
            "cfg-test-module",
            "pub fn ready() -> bool {\n    true\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn ready() {\n        assert!(super::ready());\n    }\n}\n",
            vec!["tests".to_owned()],
        ),
        (
            "cfg-all-test-module",
            "#[cfg(all(test, feature = \"tls\"))]\nmod gated {\n    #[test]\n    fn ready() {}\n}\n",
            vec!["gated".to_owned()],
        ),
        (
            "nested-test-module",
            "mod outer {\n    #[cfg(test)]\n    mod tests {\n        #[test]\n        fn ready() {}\n    }\n}\n",
            vec!["outer::tests".to_owned()],
        ),
        (
            "direct-test-module",
            "mod embedded {\n    #[test]\n    fn ready() {}\n}\n",
            vec!["embedded".to_owned()],
        ),
        (
            "cfg-attr-test-module",
            "mod tests {\n    #[cfg_attr(test, test)]\n    fn added_test() {}\n}\n",
            vec!["tests".to_owned()],
        ),
        (
            "cfg-attr-nested-test-module",
            "mod support {\n    #[cfg_attr(test, tokio::test)]\n    async fn added_test() {}\n}\n",
            vec!["support".to_owned()],
        ),
        (
            "cfg-attr-non-test-module",
            "mod support {\n    #[cfg_attr(test, allow(dead_code))]\n    fn helper() {}\n}\n",
            Vec::new(),
        ),
        (
            "cfg-any-test-module",
            "#[cfg(any(test))]\nmod support {\n    pub fn sample() {}\n}\n",
            vec!["support".to_owned()],
        ),
        (
            "cfg-any-all-test-module",
            "#[cfg(any(test, all(test, feature = \"tls\")))]\nmod gated {\n    pub fn sample() {}\n}\n",
            vec!["gated".to_owned()],
        ),
        (
            "runtime-gated-module",
            "#[cfg(any(test, feature = \"x\"))]\nmod sometimes {\n    #[test]\n    fn ready() {}\n}\n",
            vec!["sometimes".to_owned()],
        ),
        (
            "runtime-only-module",
            "#[cfg(any(test, feature = \"x\"))]\nmod sometimes {\n    pub fn ready() {}\n}\n",
            Vec::new(),
        ),
    ];

    for (name, source, expected) in cases {
        assert_eq!(
            inline_test_modules_in_source(name, source),
            expected,
            "detector case {name}"
        );
    }

    let added = format!(
        "{production}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn ready() {{\n        assert!(super::ready());\n    }}\n}}\n"
    );
    assert_eq!(
        inline_test_modules_in_source("fixture.rs", &added),
        ["tests".to_owned()]
    );
    let removed = added.replacen(
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn ready() {\n        assert!(super::ready());\n    }\n}\n",
        "",
        1,
    );
    assert_eq!(removed, format!("{production}\n"));
    assert!(inline_test_modules_in_source("fixture.rs", &removed).is_empty());
}

#[test]
fn repository_only_test_module_inventory_matches_tracked_test_modules() {
    let tracked = command_stdout("git", &["ls-files", "src"])
        .lines()
        .filter(|path| {
            path.ends_with("_tests.rs") || path.ends_with("_test.rs") || path.ends_with("/tests.rs")
        })
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let inventoried = REPOSITORY_ONLY_TEST_MODULES
        .iter()
        .map(|path| (*path).to_owned())
        .collect::<BTreeSet<_>>();
    let missing = tracked
        .difference(&inventoried)
        .cloned()
        .collect::<Vec<_>>();
    let unexpected = inventoried
        .difference(&tracked)
        .cloned()
        .collect::<Vec<_>>();

    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "standalone repository test module inventory drifted from tracked src files\n\
         missing from REPOSITORY_ONLY_TEST_MODULES: {missing:#?}\n\
         listed but not a tracked test module: {unexpected:#?}"
    );
}

fn command_output(program: &str, args: &[&str]) -> Output {
    let output = Command::new(program)
        .args(args)
        // CI deliberately enables colored Cargo output. Keep nested command
        // diagnostics deterministic so warning classification compares text,
        // not terminal presentation escape sequences.
        .env("CARGO_TERM_COLOR", "never")
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program} {args:?}: {error}"));

    assert!(
        output.status.success(),
        "{program} {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    output
}

fn command_stdout(program: &str, args: &[&str]) -> String {
    String::from_utf8(command_output(program, args).stdout).expect("command output must be UTF-8")
}

fn strict_cargo_output(args: &[&str]) -> Output {
    let output = Command::new("cargo")
        .args(args)
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("RUSTFLAGS", "-D warnings")
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|error| panic!("failed to run strict cargo {args:?}: {error}"));

    assert!(
        output.status.success(),
        "strict cargo {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    output
}

fn compile_package_build_script(output_dir: &Path) -> PathBuf {
    let mut executable = output_dir.join("package-build-script-test");
    if cfg!(windows) {
        executable.set_extension("exe");
    }
    let output = Command::new("rustc")
        .arg(repo_root().join("build.rs"))
        .arg("-o")
        .arg(&executable)
        .output()
        .expect("rustc must execute while compiling the package build-script regression");
    assert!(
        output.status.success(),
        "build.rs regression fixture must compile:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    executable
}

fn normalize_package_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn is_cargo_lock_progress(line: &str) -> bool {
    matches!(
        line.trim_start(),
        "Blocking waiting for file lock on package cache"
            | "Blocking waiting for file lock on build directory"
    )
}

fn is_cargo_build_progress(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("Verifying signal-fish-server ")
        || trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Finished `dev` profile ")
}

fn is_expected_package_diagnostic(line: &str) -> bool {
    let trimmed = line.trim_start();
    is_cargo_lock_progress(line)
        || is_cargo_build_progress(line)
        || is_registry_transport_warning(line)
        || line.starts_with("warning: ignoring test `")
        || line.starts_with("warning: ignoring benchmark `")
        || line.replace('\\', "/") == "warning: ignoring example `embedded_server` as `examples/embedded_server.rs` is not included in the published package"
        || trimmed.starts_with("Packaging signal-fish-server ")
        || trimmed.starts_with("Updating crates.io index")
        || trimmed.starts_with("Packaged ")
}

/// Registry transport noise, not packaging hygiene. Cargo retries these
/// internally and recovers; a command that cannot recover exits non-zero and
/// fails loudly in `command_output`/`strict_cargo_output` before any
/// assertion reads its stderr. Tolerating the warning lines keeps the
/// zero-diagnostics assertions pointed at packaging defects (missing files,
/// broken metadata) instead of crates.io flakiness, which failed the hosted
/// ASan lane with ~90 spurious HTTP2 warnings on an otherwise-green tree
/// (issue #733, run 37089452222). The same class as the npm advisory
/// endpoint's transient 503s (#533). The `(N tries remaining)` suffix is
/// part of cargo's retry notice and keeps the class scoped to recovered
/// attempts rather than any string starting with a similar prefix.
fn is_registry_transport_warning(line: &str) -> bool {
    line.trim_start()
        .starts_with("warning: spurious network error (")
}

fn assert_published_readme_links_resolve(package: &BTreeSet<String>) {
    let readme =
        std::fs::read_to_string(repo_root().join("README.md")).expect("README.md must be readable");

    let mut targets = Vec::new();
    let mut remainder = readme.as_str();
    while let Some((_, after_marker)) = remainder.split_once("](") {
        let Some((target, after_target)) = after_marker.split_once(')') else {
            break;
        };
        remainder = after_target;
        targets.push(target);
    }

    for attribute in ["href=\"", "src=\""] {
        let mut remainder = readme.as_str();
        while let Some((_, after_attribute)) = remainder.split_once(attribute) {
            let Some((target, after_target)) = after_attribute.split_once('"') else {
                break;
            };
            remainder = after_target;
            targets.push(target);
        }
    }

    for line in readme.lines() {
        if let Some((_, target)) = line
            .strip_prefix('[')
            .and_then(|line| line.split_once("]: "))
        {
            targets.push(
                target
                    .split_ascii_whitespace()
                    .next()
                    .unwrap_or_default()
                    .trim_matches(['<', '>']),
            );
        }
    }

    let unresolved = targets
        .into_iter()
        .filter(|target| {
            let path = target.split('#').next().unwrap_or_default();
            !path.is_empty()
                && !path.starts_with("https://")
                && !path.starts_with("http://")
                && !path.starts_with("mailto:")
                && !package.contains(path)
        })
        .collect::<Vec<_>>();

    assert!(
        unresolved.is_empty(),
        "published README has package-relative links to omitted files: {unresolved:#?}"
    );
}

#[test]
fn published_crate_contains_only_runtime_sources_and_metadata() {
    let package = command_output("cargo", &["package", "--locked", "--allow-dirty", "--list"]);
    let actual = String::from_utf8(package.stdout)
        .expect("cargo package output must be UTF-8")
        .lines()
        // Cargo renders native separators on Windows; compare the logical
        // archive inventory in Git's repository-relative path form.
        .map(normalize_package_path)
        .collect::<BTreeSet<_>>();

    let mut expected = command_stdout("git", &["ls-files", "src"])
        .lines()
        .filter(|path| !REPOSITORY_ONLY_TEST_MODULES.contains(path))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    expected.extend(
        [
            ".cargo_vcs_info.json",
            "build.rs",
            "Cargo.lock",
            "Cargo.toml",
            "Cargo.toml.orig",
            "LICENSE",
            "README.md",
            "config.example.json",
        ]
        .map(str::to_owned),
    );

    let unexpected = actual.difference(&expected).cloned().collect::<Vec<_>>();
    let missing = expected.difference(&actual).cloned().collect::<Vec<_>>();

    assert!(
        unexpected.is_empty() && missing.is_empty(),
        "published crate contents drifted from the minimal allowlist\n\
         unexpected files: {unexpected:#?}\n\
        missing files: {missing:#?}"
    );

    let list_diagnostics =
        String::from_utf8(package.stderr).expect("cargo package --list diagnostics must be UTF-8");
    let unexpected_list_diagnostics = list_diagnostics
        .lines()
        .filter(|line| !is_cargo_lock_progress(line))
        .filter(|line| !is_registry_transport_warning(line))
        .collect::<Vec<_>>();
    assert!(
        unexpected_list_diagnostics.is_empty(),
        "cargo package --list emitted unexpected diagnostics: {unexpected_list_diagnostics:#?}"
    );
    assert_published_readme_links_resolve(&actual);

    let package_test_target = repo_root().join("target").join("package-contents-tests");
    let package_test_target = package_test_target
        .to_str()
        .expect("package test target path must be UTF-8");
    let packaged = strict_cargo_output(&[
        "package",
        "--locked",
        "--allow-dirty",
        "--all-features",
        "--target-dir",
        package_test_target,
    ]);
    let warnings = String::from_utf8(packaged.stderr).expect("cargo warnings must be UTF-8");
    let unexpected_warnings = warnings
        .lines()
        .filter(|line| !is_expected_package_diagnostic(line))
        .collect::<Vec<_>>();
    assert!(
        unexpected_warnings.is_empty(),
        "cargo package emitted unexpected warnings: {unexpected_warnings:#?}"
    );
    assert!(
        warnings.contains("is not included in the published package"),
        "Cargo must explain that repository-only test/benchmark targets are intentionally omitted"
    );

    let archive = PathBuf::from(package_test_target)
        .join("package")
        .join(format!(
            "{}-{}.crate",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION")
        ));
    let archive_size = std::fs::metadata(&archive)
        .unwrap_or_else(|error| {
            panic!(
                "published crate archive {} must exist after packaging: {error}",
                archive.display()
            )
        })
        .len();
    assert!(
        archive_size <= PUBLISHED_CRATE_MAX_BYTES,
        "published crate archive is {archive_size} bytes, above the {PUBLISHED_CRATE_MAX_BYTES}-byte ceiling; exclude test modules or runtime-unused sources from Cargo.toml"
    );

    let packaged_manifest = repo_root()
        .join("target")
        .join("package-contents-tests")
        .join("package")
        .join(format!(
            "{}-{}",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION")
        ))
        .join("Cargo.toml");
    let packaged_manifest = packaged_manifest
        .to_str()
        .expect("generated package manifest path must be UTF-8");
    strict_cargo_output(&[
        "test",
        "--locked",
        "--manifest-path",
        packaged_manifest,
        "--lib",
        "--all-features",
        "--no-run",
        "--target-dir",
        package_test_target,
    ]);
}

#[test]
fn package_paths_are_normalized_across_platforms() {
    assert_eq!(
        normalize_package_path("src/auth/error.rs"),
        "src/auth/error.rs"
    );
    assert_eq!(
        normalize_package_path("src\\auth\\error.rs"),
        "src/auth/error.rs"
    );
    assert_eq!(normalize_package_path("README.md"), "README.md");
}

#[test]
fn package_build_script_distinguishes_checkout_archive_and_partial_sources() {
    struct Case {
        name: &'static str,
        present_modules: usize,
        package_markers: &'static [&'static str],
        cargo_chef_skeleton: bool,
        succeeds: bool,
        enables_repository_tests: bool,
    }

    let cases = [
        Case {
            name: "complete-checkout",
            present_modules: REPOSITORY_ONLY_TEST_MODULES.len(),
            package_markers: &[],
            cargo_chef_skeleton: false,
            succeeds: true,
            enables_repository_tests: true,
        },
        Case {
            name: "generated-package",
            present_modules: 0,
            package_markers: &["Cargo.toml.orig", ".cargo_vcs_info.json"],
            cargo_chef_skeleton: false,
            succeeds: true,
            enables_repository_tests: false,
        },
        Case {
            name: "empty-checkout",
            present_modules: 0,
            package_markers: &[],
            cargo_chef_skeleton: false,
            succeeds: false,
            enables_repository_tests: false,
        },
        Case {
            name: "partial-generated-package",
            present_modules: 1,
            package_markers: &["Cargo.toml.orig", ".cargo_vcs_info.json"],
            cargo_chef_skeleton: false,
            succeeds: false,
            enables_repository_tests: false,
        },
        Case {
            name: "cargo-chef-skeleton",
            present_modules: 0,
            package_markers: &[],
            cargo_chef_skeleton: true,
            succeeds: true,
            enables_repository_tests: false,
        },
        Case {
            name: "cargo-toml-orig-only",
            present_modules: 0,
            package_markers: &["Cargo.toml.orig"],
            cargo_chef_skeleton: false,
            succeeds: false,
            enables_repository_tests: false,
        },
        Case {
            name: "cargo-vcs-info-only",
            present_modules: 0,
            package_markers: &[".cargo_vcs_info.json"],
            cargo_chef_skeleton: false,
            succeeds: false,
            enables_repository_tests: false,
        },
    ];

    let fixture = tempfile::tempdir().expect("build-script fixture directory must be created");
    let executable = compile_package_build_script(fixture.path());

    for case in cases {
        let manifest_dir = fixture.path().join(case.name);
        std::fs::create_dir_all(&manifest_dir).expect("case manifest directory must be created");
        for path in REPOSITORY_ONLY_TEST_MODULES
            .iter()
            .take(case.present_modules)
        {
            let path = manifest_dir.join(path);
            std::fs::create_dir_all(path.parent().expect("test module must have a parent"))
                .expect("test module parent must be created");
            std::fs::write(path, []).expect("test module fixture must be written");
        }
        for &marker in case.package_markers {
            std::fs::write(manifest_dir.join(marker), [])
                .expect("package marker fixture must be written");
        }

        let mut command = Command::new(&executable);
        command.env("CARGO_MANIFEST_DIR", &manifest_dir);
        if case.cargo_chef_skeleton {
            command.env("SIGNAL_FISH_CARGO_CHEF_SKELETON", "1");
            command.env("CARGO_PKG_VERSION", "0.0.1");
        } else {
            command.env_remove("SIGNAL_FISH_CARGO_CHEF_SKELETON");
            command.env("CARGO_PKG_VERSION", env!("CARGO_PKG_VERSION"));
        }
        let output = command.output().expect("build-script fixture must execute");
        assert_eq!(
            output.status.success(),
            case.succeeds,
            "build-script case `{}` emitted stderr:\n{}",
            case.name,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("build-script output must be UTF-8");
        let mut rerun_paths = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("cargo::rerun-if-changed="))
            .collect::<Vec<_>>();
        rerun_paths.sort_unstable();
        let mut expected_rerun_paths = vec!["build.rs"];
        expected_rerun_paths.extend(
            REPOSITORY_ONLY_TEST_MODULES
                .iter()
                .take(case.present_modules)
                .copied(),
        );
        expected_rerun_paths.extend(case.package_markers.iter().copied());
        expected_rerun_paths.sort_unstable();
        assert_eq!(
            rerun_paths, expected_rerun_paths,
            "build-script case `{}` must watch exactly its existing inputs:\n{stdout}",
            case.name
        );
        let rerun_env = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("cargo::rerun-if-env-changed="))
            .collect::<Vec<_>>();
        assert_eq!(
            rerun_env,
            ["SIGNAL_FISH_CARGO_CHEF_SKELETON"],
            "build-script case `{}` must watch exactly the Cargo Chef classifier:\n{stdout}",
            case.name
        );
        assert_eq!(
            stdout.contains("cargo::rustc-cfg=signal_fish_repository_tests"),
            case.enables_repository_tests,
            "build-script case `{}` emitted unexpected cfg output:\n{stdout}",
            case.name
        );
    }
}

#[test]
fn cargo_package_diagnostics_classify_cache_contention_without_hiding_warnings() {
    let cases = [
        (
            "    Blocking waiting for file lock on package cache",
            true,
            "ordinary indented cache contention",
        ),
        (
            "Blocking waiting for file lock on package cache",
            true,
            "ordinary unindented cache contention",
        ),
        (
            "warning: ignoring test `integration_tests` as `tests/integration_tests.rs` is not included in the published package",
            true,
            "expected omitted test target",
        ),
        (
            "warning: ignoring benchmark `relay_allocations` as `benches/relay_allocations.rs` is not included in the published package",
            true,
            "expected omitted benchmark target",
        ),
        (
            "warning: ignoring example `embedded_server` as `examples/embedded_server.rs` is not included in the published package",
            true,
            "repository-only embedding starter",
        ),
        (
            "warning: ignoring example `embedded_server` as `examples\\embedded_server.rs` is not included in the published package",
            true,
            "repository-only embedding starter on Windows",
        ),
        (
            "warning: ignoring example `other` as `examples/other.rs` is not included in the published package",
            false,
            "unreviewed example omission",
        ),
        (
            "warning: ignoring example `embedded_server` because it is invalid",
            false,
            "invalid starter must still fail",
        ),
        (
            "warning: spurious network error (3 tries remaining): [16] Error in the HTTP2 framing layer",
            true,
            "recovered registry transport warning (#733)",
        ),
        (
            "error: spurious network error (3 tries remaining): failed to get registry index",
            false,
            "unrecovered transport failure near miss",
        ),
        (
            "warning: spurious network errors during dependency resolution",
            false,
            "prefix-widening near miss",
        ),
        (
            "warning: package `signal-fish-server` has no documentation",
            false,
            "unrelated Cargo warning",
        ),
        (
            "Blocking waiting for file lock on build directory",
            true,
            "ordinary build contention",
        ),
        (
            "Blocking waiting for file lock on package cache forever",
            false,
            "cache-lock near miss",
        ),
        (
            "   Verifying signal-fish-server v0.7.0 (/tmp/package)",
            true,
            "package verification progress",
        ),
        (
            "   Compiling signal-fish-server v0.7.0 (/tmp/package)",
            true,
            "package compilation progress",
        ),
        (
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.00s",
            true,
            "package verification completion",
        ),
    ];

    for (line, expected, description) in cases {
        assert_eq!(
            is_expected_package_diagnostic(line),
            expected,
            "diagnostic case `{description}`: {line:?}"
        );
    }
}

#[test]
fn progress_notes_remain_local_only() {
    let tracked = command_stdout("git", &["ls-files", "progress"]);
    assert!(
        tracked.is_empty(),
        "progress notes must not be tracked; remove these paths from the index:\n{tracked}"
    );

    let ignored = command_stdout(
        "git",
        &[
            "check-ignore",
            "--no-index",
            "--verbose",
            "progress/session-local.md",
        ],
    );
    assert!(
        ignored.starts_with(".gitignore:"),
        "progress/session-local.md must be ignored by the repository .gitignore, got: {ignored}"
    );
}
