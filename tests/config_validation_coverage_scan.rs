//! Config-validation coverage analyzer (#213).
//!
//! The config seam has shipped a recurring defect class: a numeric knob that
//! is never consulted by any startup-validation guard, so a legal config
//! value silently defers a total-rejection or data-loss failure to request
//! time — zero total-rejection caps (#430/#431), the deferred
//! `default_max_players` mispairing, and the zero `inactive_room_timeout`
//! occupied-room GC were all exactly this shape (session-197 sweep).
//!
//! This scan closes the class structurally: **every numeric field of every
//! config struct under `src/config/` must either be referenced by a startup
//! validation guard (`validate_config_security` in `validation.rs`, or a
//! `validate*` function in a config module) or appear, with a recorded
//! rationale, in [`EXEMPT_NUMERIC_FIELDS`]**. Adding a numeric config field
//! without deciding its validation story fails the scan.
//!
//! A second scan covers consumption: **every public field of a config struct
//! and every variant of a config enum must be referenced by production code
//! outside `src/config/` or appear, with a recorded rationale, in
//! [`EXEMPT_CONFIG_FIELDS`] or [`EXEMPT_CONFIG_ENUM_VARIANTS`]**. An accepted
//! setting that only parses, defaults, or validates is not a runtime effect.
//!
//! Soundness scope (deliberate over-approximations, kept for simplicity):
//! - "Referenced by a guard" is approximated by identifier collection: ALL
//!   identifiers in `validation.rs` (its `mod tests` is skipped) and all
//!   identifiers in every `fn validate*` elsewhere under `src/config/`. A
//!   field whose name appears in `validation.rs` for an unrelated reason is
//!   counted as covered; the exemption list is the mechanism for fields with
//!   no true guard, and the Z3 config-closure proof set (proof set J) checks
//!   the admitted set's actual semantics.
//! - Field consumption is member-access based and requires the access owner
//!   type to match the config struct. Config and production type identities are
//!   module-qualified and kept separate; owner types come from a lightweight
//!   syntactic resolver over parameters, fields, locals, calls, patterns,
//!   iterator closures, match/if-let bindings, and evaluating macro field
//!   chains. Unresolved receiver chains do not count. Enum variants are resolved
//!   through module/block-scoped imports from the config module or qualified
//!   config paths. Test-only items, inline `mod tests`, and repository-only test
//!   modules are ignored. The behavioral control test records each variant it
//!   actually exercises and fails if any public config enum variant is missing.
//! - Guard detection is name-based (`fn validate*`). Every such function in
//!   `src/config/` is a real validation guard today; a future non-guard
//!   `validate*` function that merely mentions a field would mask it here.
//! - Repository-only test modules wired through `#[path = "..."]` behind a
//!   test-only cfg are skipped, as is their inline `mod tests` tail.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Attribute, Meta, Token};

/// Numeric fields that are deliberately NOT covered by a startup validation
/// guard, with the reason each is safe to leave unguarded. Every entry must
/// name a real numeric config field (stale entries fail the scan).
const EXEMPT_NUMERIC_FIELDS: &[(&str, &str)] = &[
    (
        "port",
        "0 is the OS ephemeral-port assignment; binding :0 is a standard \
         dynamic-deployment mode, not a misconfiguration",
    ),
    (
        "drain_grace_secs",
        "0 is the documented legacy-disable knob: immediate shutdown without \
         the drain grace (ServerConfig field doc)",
    ),
    (
        "empty_room_timeout",
        "rooms are always created occupied (creation seats the creator), so 0 \
         only shortens the post-vacation linger window; reconnection-protected \
         rooms are shielded by the GC's protection set",
    ),
    (
        "max_signal_errors",
        "0 legitimately suppresses every detailed rejection from the first \
         failure (anti-enumeration posture); the valid-signal budget is \
         independent and separately validated > 0",
    ),
    (
        "membership_snapshot_interval_secs",
        "reserved for a future membership-snapshot backend and currently \
         unconsumed (CoordinationConfig field doc)",
    ),
    (
        "dashboard_cache_refresh_interval_secs",
        "clamped to a >=1s floor at the consumption site (server.rs `.max(1)`)",
    ),
    (
        "dashboard_cache_ttl_secs",
        "clamped to a >=1s floor at the consumption site (server.rs `.max(1)`)",
    ),
    (
        "dashboard_cache_history_window_secs",
        "clamped to a >=1s floor at the consumption site (server.rs `.max(1)`)",
    ),
];

/// Public config fields that have no reference outside `src/config/` but do
/// have a recorded production effect or an explicit reserved status. Entries
/// use the module-qualified type identity, must name a real public
/// config field, and must have a non-empty rationale.
const EXEMPT_CONFIG_FIELDS: &[(&str, &str, &str)] = &[
    (
        "config::coordination::CoordinationConfig",
        "membership_snapshot_interval_secs",
        "reserved for a future membership-snapshot backend and currently \
         unconsumed (CoordinationConfig field doc)",
    ),
    (
        "config::protocol::ProtocolConfig",
        "enable_message_pack_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before admitting MessagePack",
    ),
    (
        "config::protocol::ProtocolConfig",
        "enable_rkyv_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before negotiating opaque rkyv frames",
    ),
    (
        "config::protocol::ProtocolConfig",
        "enable_protobuf_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before negotiating opaque protobuf frames",
    ),
    (
        "config::protocol::SdkCompatibilityConfig",
        "enforce",
        "read by SdkCompatibilityConfig::evaluate, which the handshake calls \
         before accepting the SDK version",
    ),
    (
        "config::protocol::SdkCompatibilityConfig",
        "capabilities",
        "read by SdkCompatibilityConfig::evaluate, which projects the \
         configured capability hints into the handshake report",
    ),
    (
        "config::protocol::SdkCompatibilityConfig",
        "notes",
        "read by SdkCompatibilityConfig::evaluate, which projects the \
         configured platform notes into the handshake report",
    ),
    (
        "config::protocol::SdkCompatibilityConfig",
        "minimum_versions",
        "read by SdkCompatibilityConfig::evaluate, which the handshake calls \
         before accepting the SDK version",
    ),
    (
        "config::protocol::SdkCompatibilityConfig",
        "recommended_versions",
        "read by SdkCompatibilityConfig::evaluate, which projects the \
         recommended SDK version into the handshake report",
    ),
    (
        "config::security::SecurityConfig",
        "app_auth_path",
        "resolved by config::loader into the runtime app registry; a missing \
         or invalid file fails startup",
    ),
    (
        "config::security::GameDataBytesLimits",
        "json",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the JSON payload cap",
    ),
    (
        "config::security::GameDataBytesLimits",
        "message_pack",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the MessagePack payload cap",
    ),
    (
        "config::security::GameDataBytesLimits",
        "rkyv",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the rkyv payload cap",
    ),
    (
        "config::security::GameDataBytesLimits",
        "protobuf",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the protobuf payload cap",
    ),
    (
        "config::security::ConnectTokenConfig",
        "required",
        "read by SecurityConfig::connect_token_required, which the server and \
         handshake call for the global enforcement default",
    ),
    (
        "config::security::ConnectTokenConfig",
        "public_key_path",
        "resolved by config::loader into public_key; a missing or invalid \
         file fails startup",
    ),
];

/// Public config enum variants that have no path reference outside
/// `src/config/` but are consumed by an exhaustive local match or a typed
/// branch. Entries use the module-qualified enum identity and must name a real
/// variant of a public config enum.
const EXEMPT_CONFIG_ENUM_VARIANTS: &[(&str, &str, &str)] = &[
    (
        "config::logging::LogLevel",
        "Trace",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "config::logging::LogLevel",
        "Debug",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "config::logging::LogLevel",
        "Info",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "config::logging::LogLevel",
        "Warn",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "config::logging::LogLevel",
        "Error",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "config::security::ClientAuthMode",
        "Require",
        "strict verifier branch selected by the non-None, non-Optional path in \
         security::tls and pinned by tls_provider_construction",
    ),
    (
        "config::protocol::SdkCompatibilityError",
        "PlatformMissing",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "config::protocol::SdkCompatibilityError",
        "VersionMissing",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "config::protocol::SdkCompatibilityError",
        "PlatformUnknown",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "config::protocol::SdkCompatibilityError",
        "VersionInvalid",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "config::protocol::SdkCompatibilityError",
        "VersionTooLow",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
];

fn is_exempt_config_field(identity: &str, field: &str) -> bool {
    EXEMPT_CONFIG_FIELDS
        .iter()
        .any(|(exempt_identity, exempt_field, _)| {
            *exempt_identity == identity && *exempt_field == field
        })
}

fn is_exempt_config_enum_variant(identity: &str, variant: &str) -> bool {
    EXEMPT_CONFIG_ENUM_VARIANTS
        .iter()
        .any(|(exempt_identity, exempt_variant, _)| {
            *exempt_identity == identity && *exempt_variant == variant
        })
}

#[test]
fn test_every_numeric_config_field_is_validated_or_exempt_with_rationale() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_dir = root.join("src").join("config");
    assert!(
        config_dir.is_dir(),
        "scan root {} is missing — update the scan if the config module moved",
        config_dir.display()
    );

    let files: Vec<(String, String)> = rust_source_files(&config_dir)
        .into_iter()
        .map(|path| {
            let display = relative_path_for_display(&root, &path);
            let content = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {display}: {error}"));
            (display, content)
        })
        .collect();

    let validated = validated_identifiers(&files);
    let mut violations = Vec::new();
    for (file, content) in &files {
        for (struct_name, field_name) in numeric_config_fields(file, content) {
            if validated.contains(field_name.as_str()) {
                continue;
            }
            if EXEMPT_NUMERIC_FIELDS
                .iter()
                .any(|(name, _)| *name == field_name)
            {
                continue;
            }
            violations.push(format!(
                "{file}: `{struct_name}.{field_name}` is numeric and is referenced by no \
                 startup validation guard — either validate it in \
                 `validate_config_security`/its delegated `validate()` (reject or bound the \
                 dangerous values) or add it to EXEMPT_NUMERIC_FIELDS with a recorded rationale"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Every numeric config field must have a decided validation story \
         (startup guard or documented exemption):\n{}",
        violations.join("\n")
    );
}

#[test]
fn test_exempt_entries_name_real_numeric_config_fields() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_dir = root.join("src").join("config");
    let files: Vec<(String, String)> = rust_source_files(&config_dir)
        .into_iter()
        .map(|path| {
            let content = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
            (relative_path_for_display(&root, &path), content)
        })
        .collect();

    let all_fields: Vec<String> = files
        .iter()
        .flat_map(|(file, content)| {
            numeric_config_fields(file, content)
                .into_iter()
                .map(|(_, field)| field)
        })
        .collect();

    let stale: Vec<&str> = EXEMPT_NUMERIC_FIELDS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !all_fields.iter().any(|field| field == *name))
        .collect();

    assert!(
        stale.is_empty(),
        "EXEMPT_NUMERIC_FIELDS lists names that are no longer numeric config fields \
         (renamed or removed?): {stale:?} — drop or update the stale entries"
    );
}

#[test]
fn test_detector_flags_unvalidated_numeric_fields_only() {
    let validated_module = (
        "config_good.rs".to_string(),
        r#"
            pub struct AlphaConfig { pub retries: u32 }
            impl AlphaConfig {
                fn validate(&self) { let _ = self.retries; }
            }
        "#
        .to_string(),
    );
    let unvalidated_module = (
        "config_bad.rs".to_string(),
        "pub struct BetaConfig { pub window: u64 }".to_string(),
    );

    let files = vec![validated_module, unvalidated_module];
    let validated = validated_identifiers(&files);
    let mut violations = Vec::new();
    for (file, content) in &files {
        for (struct_name, field_name) in numeric_config_fields(file, content) {
            if !validated.contains(field_name.as_str()) {
                violations.push(format!("{file}: {struct_name}.{field_name}"));
            }
        }
    }

    assert_eq!(
        violations,
        vec!["config_bad.rs: BetaConfig.window".to_string()],
        "the detector must flag exactly the field with no validate* reference"
    );
}

#[test]
fn test_every_config_field_is_consumed_or_exempt_with_rationale() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_files = config_source_files(&root);
    let production_files = production_source_files(&root);
    let consumption = production_consumption(&config_files, &production_files);
    let mut violations = Vec::new();
    for (file, content) in &config_files {
        for (struct_id, field_name) in config_fields(file, content) {
            if consumption
                .field_accesses
                .contains(&(struct_id.clone(), field_name.clone()))
            {
                continue;
            }
            let struct_name = type_name_from_identity(&struct_id);
            if is_exempt_config_field(&struct_id, &field_name) {
                continue;
            }
            violations.push(format!(
                "{file}: `{struct_name}.{field_name}` is parsed configuration but has no \
                 production consumption reference outside src/config — give it a runtime \
                 effect or add it to EXEMPT_CONFIG_FIELDS with a recorded rationale"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "Every public config field must have a production consumption reference or a \
         recorded exemption:\n{}",
        violations.join("\n")
    );
}

#[test]
fn test_config_field_exemptions_name_real_fields_with_rationale() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fields: BTreeSet<(String, String)> = config_source_files(&root)
        .iter()
        .flat_map(|(file, content)| config_fields(file, content))
        .collect();
    let mut stale = Vec::new();
    for (struct_id, field_name, rationale) in EXEMPT_CONFIG_FIELDS {
        assert!(
            !rationale.trim().is_empty(),
            "EXEMPT_CONFIG_FIELDS entry {struct_id}.{field_name} needs a rationale"
        );
        if !fields.contains(&(struct_id.to_string(), field_name.to_string())) {
            stale.push(format!("{struct_id}.{field_name}"));
        }
    }
    assert!(
        stale.is_empty(),
        "EXEMPT_CONFIG_FIELDS lists fields that are not public config fields: {stale:?}"
    );
}

#[test]
fn test_every_config_enum_variant_is_consumed_or_exempt_with_rationale() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_files = config_source_files(&root);
    let production_files = production_source_files(&root);
    let consumption = production_consumption(&config_files, &production_files);
    let mut violations = Vec::new();
    for (file, content) in &config_files {
        for (enum_id, variant_name) in config_enum_variants(file, content) {
            if consumption
                .enum_variants
                .contains(&(enum_id.clone(), variant_name.clone()))
            {
                continue;
            }
            let enum_name = type_name_from_identity(&enum_id);
            if is_exempt_config_enum_variant(&enum_id, &variant_name) {
                continue;
            }
            violations.push(format!(
                "{file}: `{enum_name}::{variant_name}` is an accepted config enum variant but \
                 has no production consumption reference outside src/config — give it a \
                 runtime effect or add it to EXEMPT_CONFIG_ENUM_VARIANTS with a recorded \
                 rationale"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "Every public config enum variant must have a production consumption reference or a \
         recorded exemption:\n{}",
        violations.join("\n")
    );
}

#[test]
fn test_config_enum_variant_exemptions_name_real_variants_with_rationale() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let variants: BTreeSet<(String, String)> = config_source_files(&root)
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .collect();
    let mut stale = Vec::new();
    for (enum_id, variant_name, rationale) in EXEMPT_CONFIG_ENUM_VARIANTS {
        assert!(
            !rationale.trim().is_empty(),
            "EXEMPT_CONFIG_ENUM_VARIANTS entry {enum_id}::{variant_name} needs a rationale"
        );
        if !variants.contains(&(enum_id.to_string(), variant_name.to_string())) {
            stale.push(format!("{enum_id}::{variant_name}"));
        }
    }
    assert!(
        stale.is_empty(),
        "EXEMPT_CONFIG_ENUM_VARIANTS lists variants that are not public config variants: \
         {stale:?}"
    );
}

#[test]
fn test_detector_flags_unused_config_fields_and_enum_variants() {
    let config_files = [(
        "src/config/fixture.rs".to_string(),
        r#"
            #[derive(Deserialize)]
            pub struct UsedConfig {
                pub used: bool,
                pub ignored: bool,
                pub macro_used: bool,
                pub guard_used: bool,
                pub alias_used: bool,
                pub nested_used: bool,
                pub import_used: bool,
                cache: bool,
                #[cfg(test)]
                pub test_only_field: bool,
            }
            pub enum Choice {
                Used,
                Ignored,
                #[cfg(test)]
                TestOnlyVariant,
            }
            #[cfg(test)]
            pub struct TestFixture { pub unused: bool }
            #[cfg(test)]
            pub enum TestChoice { Hidden }
        "#
        .to_string(),
    )];
    let production_files = [(
        "src/server.rs".to_string(),
        r#"
            use crate::config::UsedConfig as ConfigAlias;
            use crate::config::{Choice, UsedConfig};
            use self::imported_read as run_alias;
            pub struct Other { pub ignored: bool }
            mod unrelated {
                enum Choice { Used, Ignored }
                fn uses() {
                    let _ = Choice::Used;
                    let _ = Choice::Ignored;
                }
            }
            mod other {
                pub struct UsedConfig { pub ignored: bool }
                fn reads(value: &UsedConfig) {
                    if value.ignored {}
                }
            }
            fn qualified_other(value: &other::UsedConfig) {
                if value.ignored {}
            }
            pub fn via_alias(config: &ConfigAlias) {
                if config.alias_used {}
            }
            mod helper {
                pub fn make() -> super::Other {
                    Other { ignored: false }
                }
            }
            fn make(config: &UsedConfig) -> &UsedConfig {
                config
            }
            pub fn via_qualified_fn() {
                let value = helper::make();
                if value.ignored {}
            }
            pub fn read_map_values(values: &std::collections::HashMap<UsedConfig, Other>) {
                for (_, value) in values {
                    if value.ignored {}
                }
            }
            fn imported_read(config: &UsedConfig) {
                if config.import_used {}
            }
            pub fn import_driver(config: &UsedConfig) {
                run_alias(config);
            }
            pub fn nested_driver(config: &UsedConfig) {
                fn read(config: &UsedConfig) -> bool {
                    config.nested_used
                }
                let _ = read(config);
            }
            pub fn nested_uncalled(config: &UsedConfig) {
                fn dead_read(config: &UsedConfig) -> bool {
                    config.ignored
                }
                let _ = config;
            }
            fn consume_macro(config: &UsedConfig) {
                if config.ignored {}
            }
            pub fn macro_driver() {
                let _ = stringify!(consume_macro);
                let _ = format!("{}", stringify!(consume_macro));
            }
            struct MethodA;
            impl MethodA {
                fn flush(&self) {}
            }
            struct MethodDead;
            impl MethodDead {
                fn flush(&self, config: &UsedConfig) {
                    if config.ignored {}
                }
            }
            pub fn method_driver(value: &MethodA) {
                value.flush();
            }
            pub fn handle_field() {}
            pub fn handle_enum() {}
            mod dead {
                fn handle_field(config: &UsedConfig) {
                    if config.ignored {}
                }
                fn handle_enum() {
                    if let Choice::Ignored = Choice::Ignored {}
                }
            }
            pub fn production(config: &UsedConfig, other: &Other, configs: &[UsedConfig]) {
                for mapped in configs.iter().map(|_| Other { ignored: false }) {
                    if mapped.ignored {}
                }
                let ignored = true;
                let _ = ignored;
                let _ = other.ignored;
                if config.used {}
                let _ = format!("{}", config.macro_used);
                let _ = match () {
                    _ if config.guard_used => true,
                    _ => false,
                };
                let _ = stringify!(config.ignored);
                let _ = stringify!(Choice::Ignored);
                let _ = format!("{}", stringify!(config.ignored));
                let _ = format!("{}", stringify!(Choice::Ignored));
                let _ = config.ignored;
                let _ = Choice::Ignored;
                if let Choice::Used = Choice::Used {}
                {
                    enum Choice { Used, Ignored }
                    let _ = Choice::Ignored;
                }
                #[cfg(test)]
                let _ = config.ignored;
                #[cfg(test)]
                let _ = Choice::Ignored;
                // Choice::Ignored in a comment is not consumption.
            }
            #[test]
            fn standalone_test(config: &UsedConfig) {
                let _ = config.ignored;
                let _ = Choice::Ignored;
            }
            #[tokio::test]
            async fn async_test(config: &UsedConfig) {
                let _ = config.ignored;
                let _ = Choice::Ignored;
            }
            #[cfg(test)]
            mod tests {
                fn test_only(config: &UsedConfig) {
                    let _ = config.ignored;
                    let _ = Choice::Ignored;
                }
            }
        "#
        .to_string(),
    )];
    let consumption = production_consumption(&config_files, &production_files);
    let unused_fields: Vec<(String, String)> = config_files
        .iter()
        .flat_map(|(file, content)| config_fields(file, content))
        .filter(|(struct_id, field)| {
            !consumption
                .field_accesses
                .contains(&(struct_id.clone(), field.clone()))
        })
        .collect();
    let unused_variants: Vec<(String, String)> = config_files
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .filter(|variant| !consumption.enum_variants.contains(variant))
        .collect();
    assert_eq!(
        unused_fields,
        vec![(
            "config::fixture::UsedConfig".to_string(),
            "ignored".to_string()
        )],
        "the detector must flag the field with no production consumption reference"
    );
    assert_eq!(
        unused_variants,
        vec![("config::fixture::Choice".to_string(), "Ignored".to_string())],
        "the detector must flag the variant with no production consumption reference"
    );
}

#[test]
fn test_config_exemptions_match_module_qualified_identity() {
    assert!(is_exempt_config_field(
        "config::coordination::CoordinationConfig",
        "membership_snapshot_interval_secs"
    ));
    assert!(!is_exempt_config_field(
        "config::other::CoordinationConfig",
        "membership_snapshot_interval_secs"
    ));
    assert!(is_exempt_config_enum_variant(
        "config::logging::LogLevel",
        "Info"
    ));
    assert!(!is_exempt_config_enum_variant(
        "config::other::LogLevel",
        "Info"
    ));
}

#[test]
fn test_same_named_config_types_in_different_modules_keep_distinct_consumption() {
    let config_files = vec![
        (
            "src/config/mod.rs".to_string(),
            r#"
                pub mod first;
                pub mod second;
                pub mod z_facade;
                pub use z_facade::{Mode, Settings};
            "#
            .to_string(),
        ),
        (
            "src/config/first.rs".to_string(),
            r#"
                #[derive(Deserialize)]
                pub struct Settings { pub enabled: bool }
                pub enum Mode { On, Off }
            "#
            .to_string(),
        ),
        (
            "src/config/second.rs".to_string(),
            r#"
                #[derive(Deserialize)]
                pub struct Settings { pub enabled: bool }
                pub enum Mode { On, Off }
            "#
            .to_string(),
        ),
        (
            "src/config/z_facade.rs".to_string(),
            r#"
                pub use super::first::{Mode, Settings};
            "#
            .to_string(),
        ),
    ];
    let production_files = [(
        "src/server.rs".to_string(),
        r#"
            use crate::config::{Mode, Settings};
            pub fn uses(settings: &Settings) {
                if settings.enabled {}
                if let Mode::On = Mode::On {}
            }
        "#
        .to_string(),
    )];
    let consumption = production_consumption(&config_files, &production_files);
    assert!(
        consumption
            .field_accesses
            .contains(&("config::first::Settings".to_string(), "enabled".to_string())),
        "the re-exported settings struct must count as consumed"
    );
    assert!(
        !consumption.field_accesses.contains(&(
            "config::second::Settings".to_string(),
            "enabled".to_string()
        )),
        "a same-named struct in another config module must stay unconsumed"
    );
    assert!(
        consumption
            .enum_variants
            .contains(&("config::first::Mode".to_string(), "On".to_string())),
        "the re-exported enum must count as consumed"
    );
    assert!(
        !consumption
            .enum_variants
            .contains(&("config::second::Mode".to_string(), "On".to_string())),
        "a same-named enum in another config module must stay unconsumed"
    );
    let discovered_fields: BTreeSet<_> = config_files
        .iter()
        .flat_map(|(file, content)| config_fields(file, content))
        .collect();
    assert!(
        discovered_fields.contains(&("config::first::Settings".to_string(), "enabled".to_string()))
    );
    assert!(discovered_fields.contains(&(
        "config::second::Settings".to_string(),
        "enabled".to_string()
    )));
    let discovered_variants: BTreeSet<_> = config_files
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .collect();
    assert!(discovered_variants.contains(&("config::first::Mode".to_string(), "On".to_string())));
    assert!(discovered_variants.contains(&("config::second::Mode".to_string(), "On".to_string())));
}

#[test]
fn test_config_enum_variants_have_behavioral_controls() {
    use signal_fish_server::config::{
        ClientAuthMode, ClientIpSource, DashboardHistoryField, LogFormat, LogLevel,
        SdkCompatibilityConfig, SdkCompatibilityError, TlsCryptoProvider,
    };
    use std::collections::HashMap;

    let mut exercised = BTreeSet::new();
    let levels = [
        ("trace", LogLevel::Trace),
        ("debug", LogLevel::Debug),
        ("info", LogLevel::Info),
        ("warn", LogLevel::Warn),
        ("error", LogLevel::Error),
    ];
    for (wire, variant) in levels {
        let parsed: LogLevel =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(variant.as_str(), wire);
        assert_eq!(variant.to_string(), wire);
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
        exercised.insert((
            "config::logging::LogLevel".to_string(),
            format!("{variant:?}"),
        ));
    }
    assert_eq!(
        serde_json::from_str::<LogLevel>(r#""warning""#).unwrap(),
        LogLevel::Warn
    );
    assert_eq!(
        serde_json::from_str::<LogLevel>(r#""err""#).unwrap(),
        LogLevel::Error
    );

    let formats = [("json", LogFormat::Json), ("text", LogFormat::Text)];
    for (wire, variant) in formats {
        let parsed: LogFormat =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(variant.as_str(), wire);
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
        exercised.insert((
            "config::logging::LogFormat".to_string(),
            format!("{variant:?}"),
        ));
    }

    let auth_modes = [
        ("none", ClientAuthMode::None),
        ("optional", ClientAuthMode::Optional),
        ("require", ClientAuthMode::Require),
    ];
    for (wire, variant) in auth_modes {
        let parsed: ClientAuthMode =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(variant.as_str(), wire);
        assert_eq!(variant.to_string(), wire);
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
        exercised.insert((
            "config::security::ClientAuthMode".to_string(),
            format!("{variant:?}"),
        ));
    }

    let providers = [
        ("ring", TlsCryptoProvider::Ring),
        ("aws-lc-rs", TlsCryptoProvider::AwsLcRs),
    ];
    for (wire, variant) in providers {
        let parsed: TlsCryptoProvider =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(variant.as_str(), wire);
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
        exercised.insert((
            "config::security::TlsCryptoProvider".to_string(),
            format!("{variant:?}"),
        ));
    }

    let sources = [
        (
            "cloudfront-viewer-address",
            ClientIpSource::CloudfrontViewerAddress,
        ),
        ("x-forwarded-for", ClientIpSource::XForwardedFor),
    ];
    for (wire, variant) in sources {
        let parsed: ClientIpSource =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
        exercised.insert((
            "config::security::ClientIpSource".to_string(),
            format!("{variant:?}"),
        ));
    }

    let history_fields = [
        ("active_rooms", DashboardHistoryField::ActiveRooms),
        ("rooms_by_game", DashboardHistoryField::RoomsByGame),
        (
            "player_percentiles",
            DashboardHistoryField::PlayerPercentiles,
        ),
        ("game_percentiles", DashboardHistoryField::GamePercentiles),
        (
            "active_connections",
            DashboardHistoryField::ActiveConnections,
        ),
        ("rooms_created", DashboardHistoryField::RoomsCreated),
    ];
    for (wire, variant) in history_fields {
        let parsed: DashboardHistoryField =
            serde_json::from_value(serde_json::Value::String(wire.to_string())).unwrap();
        assert_eq!(parsed, variant);
        assert_eq!(variant.as_str(), wire);
        assert_eq!(variant.to_string(), wire);
        assert_eq!(serde_json::to_value(&variant).unwrap(), wire);
        exercised.insert((
            "config::defaults::DashboardHistoryField".to_string(),
            format!("{variant:?}"),
        ));
    }

    let compatibility = SdkCompatibilityConfig {
        enforce: true,
        minimum_versions: HashMap::from([("unity".to_string(), "1.0.0".to_string())]),
        recommended_versions: HashMap::from([("unity".to_string(), "2.0.0".to_string())]),
        ..SdkCompatibilityConfig::default()
    };
    let mut record_sdk_error = |error: SdkCompatibilityError, expected: &str| {
        let actual = match error {
            SdkCompatibilityError::PlatformMissing => "PlatformMissing",
            SdkCompatibilityError::VersionMissing { .. } => "VersionMissing",
            SdkCompatibilityError::PlatformUnknown { .. } => "PlatformUnknown",
            SdkCompatibilityError::VersionInvalid { .. } => "VersionInvalid",
            SdkCompatibilityError::VersionTooLow { .. } => "VersionTooLow",
        };
        assert_eq!(actual, expected);
        exercised.insert((
            "config::protocol::SdkCompatibilityError".to_string(),
            actual.to_string(),
        ));
    };
    record_sdk_error(
        compatibility
            .evaluate(None, None)
            .expect_err("missing platform"),
        "PlatformMissing",
    );
    record_sdk_error(
        compatibility
            .evaluate(Some("godot"), None)
            .expect_err("unknown platform"),
        "PlatformUnknown",
    );
    record_sdk_error(
        compatibility
            .evaluate(Some("unity"), None)
            .expect_err("missing version"),
        "VersionMissing",
    );
    record_sdk_error(
        compatibility
            .evaluate(Some("unity"), Some("not-a-version"))
            .expect_err("invalid version"),
        "VersionInvalid",
    );
    record_sdk_error(
        compatibility
            .evaluate(Some("unity"), Some("0.9.0"))
            .expect_err("too low version"),
        "VersionTooLow",
    );
    let report = compatibility
        .evaluate(Some("unity"), Some("1.5.0"))
        .expect("a version within the minimum is accepted");
    assert_eq!(report.minimum_version.as_deref(), Some("1.0.0"));
    assert_eq!(report.recommended_version.as_deref(), Some("2.0.0"));

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let discovered: BTreeSet<(String, String)> = config_source_files(&root)
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .collect();
    let missing: Vec<_> = discovered.difference(&exercised).cloned().collect();
    let stale: Vec<_> = exercised.difference(&discovered).cloned().collect();
    assert!(
        missing.is_empty(),
        "Every public config enum variant needs an exercised behavioral control:\n{missing:?}"
    );
    assert!(
        stale.is_empty(),
        "Behavioral controls name variants that are not public config variants:\n{stale:?}"
    );
}

#[test]
fn test_repository_only_test_modules_are_not_scanned_as_config_files() {
    let fixture = tempfile::tempdir().expect("fixture directory must be created");
    fs::write(
        fixture.path().join("config.rs"),
        "#[cfg(all(test, signal_fish_repository_tests))]\n\
         #[path = \"config_tests.rs\"]\n\
         mod tests;\n\
         #[path = \"production_tests.rs\"]\n\
         mod production;\n\
         #[cfg(signal_fish_repository_tests)]\n\
         #[path = \"repository_cfg.rs\"]\n\
         mod repository_cfg;\n",
    )
    .expect("declaring module must be written");
    fs::write(fixture.path().join("config_tests.rs"), "").expect("test module must be written");
    fs::write(fixture.path().join("production_tests.rs"), "")
        .expect("production module must be written");
    fs::write(fixture.path().join("repository_cfg.rs"), "")
        .expect("repository cfg module must be written");

    let files = rust_source_files(fixture.path());
    assert_eq!(
        files,
        vec![
            fixture.path().join("config.rs"),
            fixture.path().join("production_tests.rs"),
            fixture.path().join("repository_cfg.rs"),
        ],
        "only modules declared behind a cfg that requires test may be skipped"
    );
}

// ---------------------------------------------------------------------------
// Mechanics
// ---------------------------------------------------------------------------

const NUMERIC_TYPES: &[&str] = &[
    "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize",
];

/// `(struct name, field name)` pairs for every numeric field of every struct
/// in a config module file.
fn numeric_config_fields(file: &str, content: &str) -> Vec<(String, String)> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
    let mut visitor = NumericFieldVisitor::default();
    visitor.visit_file(&parsed);
    visitor.fields
}

#[derive(Default)]
struct NumericFieldVisitor {
    current_struct: Option<String>,
    fields: Vec<(String, String)>,
}

impl<'ast> Visit<'ast> for NumericFieldVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        // Test-helper structs must not join the coverage contract.
        if item.ident == "tests" {
            return;
        }
        self.current_struct = None;
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        self.current_struct = Some(item.ident.to_string());
        syn::visit::visit_item_struct(self, item);
        self.current_struct = None;
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if let (Some(struct_name), Some(type_name)) =
            (&self.current_struct, field_type_ident(field))
        {
            if NUMERIC_TYPES.contains(&type_name.as_str()) {
                if let Some(field_name) = field.ident.as_ref() {
                    self.fields
                        .push((struct_name.clone(), field_name.to_string()));
                }
            }
        }
        syn::visit::visit_field(self, field);
    }
}

fn field_type_ident(field: &syn::Field) -> Option<String> {
    let syn::Type::Path(path) = &field.ty else {
        return None;
    };
    // Only bare primitive paths (no `std::…`, no generics).
    if path.qself.is_some() || path.path.segments.len() != 1 {
        return None;
    }
    Some(path.path.segments.last()?.ident.to_string())
}

/// Every identifier referenced by `validation.rs` (the whole guard set)
/// plus the bodies of every `fn validate*` in the config modules (the
/// delegated per-struct guards).
fn validated_identifiers(files: &[(String, String)]) -> std::collections::BTreeSet<String> {
    let mut identifiers = std::collections::BTreeSet::new();
    for (file, content) in files {
        let parsed = syn::parse_file(content)
            .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));

        if file.ends_with("validation.rs") {
            // Whole-file identifier collection, minus the test module:
            // test-only references must not count as guard coverage.
            let mut collector = IdentCollector::default();
            for item in &parsed.items {
                if let syn::Item::Mod(item_mod) = item {
                    if item_mod.ident == "tests" {
                        continue;
                    }
                }
                collector.visit_item(item);
            }
            identifiers.extend(collector.identifiers);
            continue;
        }

        for item in &parsed.items {
            match item {
                syn::Item::Fn(function) if is_guard_fn(&function.sig) => {
                    let mut collector = IdentCollector::default();
                    collector.visit_item_fn(function);
                    identifiers.extend(collector.identifiers);
                }
                syn::Item::Impl(item_impl) => {
                    for impl_item in &item_impl.items {
                        if let syn::ImplItem::Fn(method) = impl_item {
                            if is_guard_fn(&method.sig) {
                                let mut collector = IdentCollector::default();
                                collector.visit_impl_item_fn(method);
                                identifiers.extend(collector.identifiers);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    identifiers
}

fn is_guard_fn(sig: &syn::Signature) -> bool {
    sig.ident.to_string().starts_with("validate")
}

#[derive(Default)]
struct IdentCollector {
    identifiers: Vec<String>,
}

impl<'ast> Visit<'ast> for IdentCollector {
    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        self.identifiers.push(ident.to_string());
    }
}

fn rust_source_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rust_source_files(dir, &mut files);
    files.sort();
    files
}

fn collect_rust_source_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let test_modules = repository_only_test_module_paths(dir);
    for entry in fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", dir.display()))
    {
        let entry = entry.unwrap_or_else(|error| panic!("failed to read directory entry: {error}"));
        let path = entry.path();
        if path.is_dir() {
            collect_rust_source_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && !test_modules.contains(&path)
        {
            files.push(path);
        }
    }
}

#[derive(Default)]
struct FunctionCatalog {
    defined_keys: HashSet<String>,
    free_function_keys: HashSet<String>,
    root_functions: HashSet<String>,
    module_function_imports: HashMap<String, HashMap<String, String>>,
}

impl FunctionCatalog {
    fn build(parsed_production: &[(String, syn::File)], index: &TypeIndex) -> Self {
        let mut catalog = Self::default();
        for (file, parsed) in parsed_production {
            let mut module = production_module_path(file);
            collect_catalog_functions(&parsed.items, &mut module, index, None, &mut catalog);
        }
        for (file, parsed) in parsed_production {
            let mut module = production_module_path(file);
            collect_catalog_imports(&parsed.items, &mut module, &mut catalog);
        }
        catalog
    }
}

fn impl_self_type_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string()),
        syn::Type::Reference(reference) => impl_self_type_name(&reference.elem),
        syn::Type::Paren(paren) => impl_self_type_name(&paren.elem),
        syn::Type::Group(group) => impl_self_type_name(&group.elem),
        _ => None,
    }
}

fn collect_block_local_functions(
    block: &syn::Block,
    parent_key: &str,
    catalog: &mut FunctionCatalog,
) {
    for statement in &block.stmts {
        let syn::Stmt::Item(syn::Item::Fn(function)) = statement else {
            continue;
        };
        if attrs_are_test_only(&function.attrs) {
            continue;
        }
        let key = format!("{parent_key}::{}", function.sig.ident);
        catalog.defined_keys.insert(key.clone());
        collect_block_local_functions(&function.block, &key, catalog);
    }
}

fn collect_catalog_functions(
    items: &[syn::Item],
    module: &mut Vec<String>,
    index: &TypeIndex,
    parent_key: Option<&str>,
    catalog: &mut FunctionCatalog,
) {
    let bindings = collect_config_type_bindings(items, index);
    for item in items {
        if item_attributes(item).is_some_and(attrs_are_test_only) {
            continue;
        }
        match item {
            syn::Item::Fn(function) => {
                let name = function.sig.ident.to_string();
                let key = if let Some(parent_key) = parent_key {
                    format!("{parent_key}::{name}")
                } else {
                    qualified_identity("prod", module, &name)
                };
                catalog.defined_keys.insert(key.clone());
                if parent_key.is_none() {
                    catalog.free_function_keys.insert(key.clone());
                    if !matches!(function.vis, syn::Visibility::Inherited)
                        || function.sig.ident == "main"
                    {
                        catalog.root_functions.insert(key.clone());
                    }
                    collect_block_local_functions(&function.block, &key, catalog);
                }
            }
            syn::Item::Impl(item_impl) => {
                let self_type =
                    self_type_identity(&item_impl.self_ty, index, &bindings, module, false)
                        .or_else(|| {
                            impl_self_type_name(&item_impl.self_ty)
                                .map(|name| qualified_identity("prod", module, &name))
                        });
                let Some(self_type) = self_type else {
                    continue;
                };
                for impl_item in &item_impl.items {
                    let syn::ImplItem::Fn(method) = impl_item else {
                        continue;
                    };
                    if attrs_are_test_only(&method.attrs) {
                        continue;
                    }
                    let method_key = format!("{self_type}::{}", method.sig.ident);
                    catalog.defined_keys.insert(method_key.clone());
                    if item_impl.trait_.is_some()
                        || !matches!(method.vis, syn::Visibility::Inherited)
                    {
                        catalog.root_functions.insert(method_key.clone());
                    }
                    collect_block_local_functions(&method.block, &method_key, catalog);
                }
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    collect_catalog_functions(items, module, index, None, catalog);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

fn production_call_candidates(current_module: &[String], path: &[String]) -> Vec<Vec<String>> {
    let Some((_, prefix)) = path.split_last() else {
        return Vec::new();
    };
    if prefix.iter().any(|segment| segment == "config") {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    if prefix.is_empty() {
        candidates.push(current_module.to_vec());
    } else if prefix[0] == "self" {
        let mut module = current_module.to_vec();
        module.extend_from_slice(&prefix[1..]);
        candidates.push(module);
    } else if prefix[0] == "super" {
        let mut module = current_module.to_vec();
        let mut cursor = 0;
        while cursor < prefix.len() && prefix[cursor] == "super" {
            module.pop();
            cursor += 1;
        }
        module.extend_from_slice(&prefix[cursor..]);
        candidates.push(module);
    } else if prefix[0] == "crate" {
        candidates.push(prefix[1..].to_vec());
    } else {
        let mut relative = current_module.to_vec();
        relative.extend_from_slice(prefix);
        candidates.push(relative);
        candidates.push(prefix.to_vec());
    }
    candidates
}

fn resolve_catalog_import_target(
    current_module: &[String],
    prefix: &[String],
    name: &str,
    catalog: &FunctionCatalog,
) -> Option<String> {
    let mut path = prefix.to_vec();
    path.push(name.to_string());
    for module in production_call_candidates(current_module, &path) {
        let key = qualified_identity("prod", &module, name);
        if catalog.free_function_keys.contains(&key) {
            return Some(key);
        }
    }
    None
}

fn collect_catalog_use_tree(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    current_module: &[String],
    catalog: &mut FunctionCatalog,
) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_catalog_use_tree(&path.tree, prefix, current_module, catalog);
            prefix.pop();
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_catalog_use_tree(item, prefix, current_module, catalog);
            }
        }
        syn::UseTree::Name(name) => {
            let local = name.ident.to_string();
            let resolved = resolve_catalog_import_target(current_module, prefix, &local, catalog);
            if let Some(target) = resolved {
                catalog
                    .module_function_imports
                    .entry(module_owner("prod", current_module))
                    .or_default()
                    .insert(local, target);
            }
        }
        syn::UseTree::Rename(rename) => {
            let original = rename.ident.to_string();
            let local = rename.rename.to_string();
            let resolved =
                resolve_catalog_import_target(current_module, prefix, &original, catalog);
            if let Some(target) = resolved {
                catalog
                    .module_function_imports
                    .entry(module_owner("prod", current_module))
                    .or_default()
                    .insert(local, target);
            }
        }
        syn::UseTree::Glob(_) => {}
    }
}

fn collect_catalog_imports(
    items: &[syn::Item],
    module: &mut Vec<String>,
    catalog: &mut FunctionCatalog,
) {
    for item in items {
        if item_attributes(item).is_some_and(attrs_are_test_only) {
            continue;
        }
        match item {
            syn::Item::Use(use_item) => {
                let current_module = module.clone();
                collect_catalog_use_tree(&use_item.tree, &mut Vec::new(), &current_module, catalog);
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    collect_catalog_imports(items, module, catalog);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct ProductionConsumption {
    field_accesses: BTreeSet<(String, String)>,
    enum_variants: BTreeSet<(String, String)>,
}

#[derive(Default)]
struct TypeIndex {
    config_types: HashSet<String>,
    production_types: HashSet<String>,
    config_types_by_name: HashMap<String, BTreeSet<String>>,
    production_types_by_name: HashMap<String, BTreeSet<String>>,
    config_module_exports: HashMap<String, HashMap<String, String>>,
    struct_fields: HashMap<String, HashMap<String, Option<String>>>,
    free_fn_returns: HashMap<(String, String), String>,
    method_returns: HashMap<(String, String), String>,
}

fn qualified_identity(prefix: &str, module: &[String], name: &str) -> String {
    if module.is_empty() {
        format!("{prefix}::{name}")
    } else {
        format!("{prefix}::{}::{name}", module.join("::"))
    }
}

fn module_owner(prefix: &str, module: &[String]) -> String {
    if module.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}::{}", module.join("::"))
    }
}

fn type_name_from_identity(identity: &str) -> &str {
    identity.rsplit("::").next().unwrap_or(identity)
}

fn module_path_from_file(file: &str, base: &str, root_file_stems: &[&str]) -> Vec<String> {
    let normalized = file.replace('\\', "/");
    let relative = normalized
        .strip_prefix(base)
        .map(|rest| rest.trim_start_matches('/'))
        .unwrap_or(normalized.as_str());
    let without_extension = relative.strip_suffix(".rs").unwrap_or(relative);
    let mut segments: Vec<String> = without_extension
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    if segments
        .last()
        .is_some_and(|last| root_file_stems.contains(&last.as_str()))
    {
        segments.pop();
    }
    segments
}

fn config_module_path(file: &str) -> Vec<String> {
    module_path_from_file(file, "src/config", &["mod"])
}

fn production_module_path(file: &str) -> Vec<String> {
    module_path_from_file(file, "src", &["lib", "mod"])
}

fn production_consumption(
    config_files: &[(String, String)],
    production_files: &[(String, String)],
) -> ProductionConsumption {
    let parsed_config: Vec<(String, syn::File)> = config_files
        .iter()
        .map(|(file, content)| {
            let parsed = syn::parse_file(content)
                .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
            (file.clone(), parsed)
        })
        .collect();
    let parsed_production: Vec<(String, syn::File)> = production_files
        .iter()
        .map(|(file, content)| {
            let parsed = syn::parse_file(content)
                .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
            (file.clone(), parsed)
        })
        .collect();
    let mut index = TypeIndex::default();
    for (file, parsed) in &parsed_config {
        let mut module = config_module_path(file);
        collect_known_types(
            &parsed.items,
            &mut module,
            "config",
            &mut index.config_types,
            &mut index.config_types_by_name,
        );
    }
    for (file, parsed) in &parsed_production {
        let mut module = production_module_path(file);
        collect_known_types(
            &parsed.items,
            &mut module,
            "prod",
            &mut index.production_types,
            &mut index.production_types_by_name,
        );
    }
    loop {
        let before = index.config_module_exports.clone();
        for (file, parsed) in &parsed_config {
            let mut module = config_module_path(file);
            collect_config_exports(&parsed.items, &mut module, &mut index);
        }
        if index.config_module_exports == before {
            break;
        }
    }
    for (file, parsed) in &parsed_config {
        let mut module = config_module_path(file);
        collect_config_type_definitions(&parsed.items, &mut module, &mut index);
    }
    for (file, parsed) in &parsed_production {
        let mut module = production_module_path(file);
        let bindings = collect_config_type_bindings(&parsed.items, &index);
        collect_production_type_definitions(&parsed.items, &mut module, &mut index, &bindings);
    }
    let config_enum_types: HashSet<String> = config_files
        .iter()
        .flat_map(|(file, content)| {
            config_enum_variants(file, content)
                .into_iter()
                .map(|(enum_identity, _)| enum_identity)
        })
        .collect();
    let catalog = FunctionCatalog::build(&parsed_production, &index);
    let mut walker = ConsumptionWalker::new(&index, &config_enum_types, &catalog);
    loop {
        for (file, parsed) in &parsed_production {
            let bindings = collect_config_type_bindings(&parsed.items, &index);
            walker.module_path = production_module_path(file);
            walker.config_type_bindings.push(bindings);
            walker.visit_file(parsed);
            walker.config_type_bindings.pop();
        }
        if !walker.promote_discovered_functions() {
            break;
        }
    }
    walker.result
}

fn collect_known_types(
    items: &[syn::Item],
    module: &mut Vec<String>,
    prefix: &str,
    types: &mut HashSet<String>,
    by_name: &mut HashMap<String, BTreeSet<String>>,
) {
    for item in items {
        match item {
            syn::Item::Struct(item) if !attrs_are_test_only(&item.attrs) => {
                let name = item.ident.to_string();
                let identity = qualified_identity(prefix, module, &name);
                types.insert(identity.clone());
                by_name.entry(name).or_default().insert(identity);
            }
            syn::Item::Enum(item) if !attrs_are_test_only(&item.attrs) => {
                let name = item.ident.to_string();
                let identity = qualified_identity(prefix, module, &name);
                types.insert(identity.clone());
                by_name.entry(name).or_default().insert(identity);
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    collect_known_types(items, module, prefix, types, by_name);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

fn resolve_config_type_reference(
    index: &TypeIndex,
    module: &[String],
    name: &str,
) -> Option<String> {
    let direct = qualified_identity("config", module, name);
    if index.config_types.contains(&direct) {
        return Some(direct);
    }
    if let Some(mapped) = index
        .config_module_exports
        .get(&module.join("::"))
        .and_then(|exports| exports.get(name))
    {
        return Some(mapped.clone());
    }
    if module.is_empty() {
        if let Some(candidates) = index.config_types_by_name.get(name) {
            if candidates.len() == 1 {
                return candidates.iter().next().cloned();
            }
        }
    }
    None
}

fn config_use_module_candidates(current_module: &[String], prefix: &[String]) -> Vec<Vec<String>> {
    let mut candidates = Vec::new();
    if let Some(position) = prefix.iter().rposition(|segment| segment == "config") {
        candidates.push(prefix[position + 1..].to_vec());
        return candidates;
    }
    if prefix.first().map(String::as_str) == Some("crate") {
        candidates.push(prefix[1..].to_vec());
        return candidates;
    }
    if prefix.first().map(String::as_str) == Some("self") {
        let mut module = current_module.to_vec();
        module.extend_from_slice(&prefix[1..]);
        candidates.push(module);
        return candidates;
    }
    if prefix.first().map(String::as_str) == Some("super") {
        let mut module = current_module.to_vec();
        let mut cursor = 0;
        while cursor < prefix.len() && prefix[cursor] == "super" {
            module.pop();
            cursor += 1;
        }
        module.extend_from_slice(&prefix[cursor..]);
        candidates.push(module);
    }
    let mut relative = current_module.to_vec();
    relative.extend_from_slice(prefix);
    if !candidates.contains(&relative) {
        candidates.push(relative);
    }
    if !candidates.contains(&prefix.to_vec()) {
        candidates.push(prefix.to_vec());
    }
    candidates
}

fn resolve_config_use_target(
    index: &TypeIndex,
    current_module: &[String],
    prefix: &[String],
    name: &str,
) -> Option<String> {
    for module in config_use_module_candidates(current_module, prefix) {
        if let Some(identity) = resolve_config_type_reference(index, &module, name) {
            return Some(identity);
        }
    }
    None
}

fn collect_config_exports(items: &[syn::Item], module: &mut Vec<String>, index: &mut TypeIndex) {
    for item in items {
        if item_attributes(item).is_some_and(attrs_are_test_only) {
            continue;
        }
        match item {
            syn::Item::Use(use_item) => {
                let current_module = module.clone();
                collect_config_use_exports(&use_item.tree, &mut Vec::new(), &current_module, index);
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    collect_config_exports(items, module, index);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

fn collect_config_use_exports(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    current_module: &[String],
    index: &mut TypeIndex,
) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_config_use_exports(&path.tree, prefix, current_module, index);
            prefix.pop();
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_config_use_exports(item, prefix, current_module, index);
            }
        }
        syn::UseTree::Name(name) => {
            let original = name.ident.to_string();
            let resolved = resolve_config_use_target(index, current_module, prefix, &original);
            if let Some(identity) = resolved {
                index
                    .config_module_exports
                    .entry(current_module.join("::"))
                    .or_default()
                    .insert(original, identity);
            }
        }
        syn::UseTree::Rename(rename) => {
            let original = rename.ident.to_string();
            let resolved = resolve_config_use_target(index, current_module, prefix, &original);
            if let Some(identity) = resolved {
                index
                    .config_module_exports
                    .entry(current_module.join("::"))
                    .or_default()
                    .insert(rename.rename.to_string(), identity);
            }
        }
        syn::UseTree::Glob(_) => {
            let mut imported = Vec::new();
            for candidate in config_use_module_candidates(current_module, prefix) {
                let module_prefix = if candidate.is_empty() {
                    "config::".to_string()
                } else {
                    format!("config::{}::", candidate.join("::"))
                };
                for identity in &index.config_types {
                    if let Some(rest) = identity.strip_prefix(&module_prefix) {
                        if !rest.contains("::") {
                            imported.push((rest.to_string(), identity.clone()));
                        }
                    }
                }
                if let Some(exports) = index.config_module_exports.get(&candidate.join("::")) {
                    imported.extend(exports.iter().map(|(name, id)| (name.clone(), id.clone())));
                }
                if !imported.is_empty() {
                    break;
                }
            }
            let exports = index
                .config_module_exports
                .entry(current_module.join("::"))
                .or_default();
            for (name, identity) in imported {
                exports.insert(name, identity);
            }
        }
    }
}

fn collect_config_type_bindings(items: &[syn::Item], index: &TypeIndex) -> HashMap<String, String> {
    let mut bindings = HashMap::new();
    for item in items {
        apply_config_type_item(item, index, &mut bindings);
    }
    bindings
}

fn apply_config_type_item(
    item: &syn::Item,
    index: &TypeIndex,
    bindings: &mut HashMap<String, String>,
) {
    if item_attributes(item).is_some_and(attrs_are_test_only) {
        return;
    }
    match item {
        syn::Item::Use(use_item) => {
            collect_use_tree_bindings(&use_item.tree, &mut Vec::new(), index, bindings);
        }
        syn::Item::Enum(item) => {
            bindings.remove(&item.ident.to_string());
        }
        syn::Item::Struct(item) => {
            bindings.remove(&item.ident.to_string());
        }
        syn::Item::Type(item) => {
            bindings.remove(&item.ident.to_string());
        }
        _ => {}
    }
}

fn collect_use_tree_bindings(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    index: &TypeIndex,
    bindings: &mut HashMap<String, String>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_tree_bindings(&path.tree, prefix, index, bindings);
            prefix.pop();
        }
        syn::UseTree::Name(name) => {
            let local = name.ident.to_string();
            bindings.remove(&local);
            if let Some(config_position) = prefix.iter().rposition(|segment| segment == "config") {
                if let Some(identity) =
                    resolve_config_type_reference(index, &prefix[config_position + 1..], &local)
                {
                    bindings.insert(local, identity);
                }
            }
        }
        syn::UseTree::Rename(rename) => {
            let original = rename.ident.to_string();
            let local = rename.rename.to_string();
            bindings.remove(&local);
            if let Some(config_position) = prefix.iter().rposition(|segment| segment == "config") {
                if let Some(identity) =
                    resolve_config_type_reference(index, &prefix[config_position + 1..], &original)
                {
                    bindings.insert(local, identity);
                }
            }
        }
        syn::UseTree::Glob(_) => {
            let Some(config_position) = prefix.iter().rposition(|segment| segment == "config")
            else {
                return;
            };
            let scope = prefix[config_position + 1..].to_vec();
            let mut imported = Vec::new();
            let scope_key = scope.join("::");
            if let Some(exports) = index.config_module_exports.get(&scope_key) {
                imported.extend(exports.iter().map(|(name, id)| (name.clone(), id.clone())));
            }
            let module_prefix = if scope.is_empty() {
                "config::".to_string()
            } else {
                format!("config::{}::", scope.join("::"))
            };
            for identity in &index.config_types {
                if let Some(rest) = identity.strip_prefix(&module_prefix) {
                    if !rest.contains("::") {
                        imported.push((rest.to_string(), identity.clone()));
                    }
                }
            }
            for (name, identity) in imported {
                bindings.insert(name, identity);
            }
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree_bindings(item, prefix, index, bindings);
            }
        }
    }
}

fn resolve_path_identity(
    path: &syn::Path,
    index: &TypeIndex,
    bindings: &HashMap<String, String>,
    self_type: Option<&str>,
    current_module: &[String],
    in_config_module: bool,
) -> Option<String> {
    let segments: Vec<String> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let name = segments.last()?;
    if name == "Self" {
        return self_type.map(str::to_string);
    }
    let prefix = &segments[..segments.len().saturating_sub(1)];
    if in_config_module {
        for module in config_use_module_candidates(current_module, prefix) {
            if let Some(identity) = resolve_config_type_reference(index, &module, name) {
                return Some(identity);
            }
        }
        if let Some(actual) = bindings.get(name) {
            if index.config_types.contains(actual) {
                return Some(actual.clone());
            }
        }
        if prefix.is_empty() || (prefix.len() == 1 && prefix[0] == "self") {
            if let Some(candidates) = index.config_types_by_name.get(name) {
                if candidates.len() == 1 {
                    return candidates.iter().next().cloned();
                }
            }
        }
        return None;
    }
    if let Some(config_position) = prefix.iter().rposition(|segment| segment == "config") {
        return resolve_config_type_reference(index, &prefix[config_position + 1..], name);
    }
    let unqualified = prefix.is_empty() || (prefix.len() == 1 && prefix[0] == "self");
    if unqualified {
        if let Some(actual) = bindings.get(name) {
            if index.config_types.contains(actual) {
                return Some(actual.clone());
            }
        }
    }
    let mut production_candidates: Vec<Vec<String>> = Vec::new();
    if prefix.is_empty() {
        production_candidates.push(current_module.to_vec());
    } else if prefix[0] == "self" {
        let mut module = current_module.to_vec();
        module.extend_from_slice(&prefix[1..]);
        production_candidates.push(module);
    } else if prefix[0] == "super" {
        let mut module = current_module.to_vec();
        let mut cursor = 0;
        while cursor < prefix.len() && prefix[cursor] == "super" {
            module.pop();
            cursor += 1;
        }
        module.extend_from_slice(&prefix[cursor..]);
        production_candidates.push(module);
    } else if prefix[0] == "crate" {
        production_candidates.push(prefix[1..].to_vec());
    } else {
        let mut relative = current_module.to_vec();
        relative.extend_from_slice(prefix);
        production_candidates.push(relative);
        production_candidates.push(prefix.to_vec());
    }
    for module in production_candidates {
        let identity = qualified_identity("prod", &module, name);
        if index.production_types.contains(&identity) {
            return Some(identity);
        }
    }
    if let Some(candidates) = index.production_types_by_name.get(name) {
        if candidates.len() == 1 {
            return candidates.iter().next().cloned();
        }
    }
    if unqualified {
        if let Some(candidates) = index.config_types_by_name.get(name) {
            if candidates.len() == 1 {
                return candidates.iter().next().cloned();
            }
        }
    }
    None
}

fn resolve_type_identity(
    ty: &syn::Type,
    index: &TypeIndex,
    bindings: &HashMap<String, String>,
    self_type: Option<&str>,
    current_module: &[String],
    in_config_module: bool,
) -> Option<String> {
    match ty {
        syn::Type::Path(path) => {
            let segment = path.path.segments.last()?;
            if let Some(identity) = resolve_path_identity(
                &path.path,
                index,
                bindings,
                self_type,
                current_module,
                in_config_module,
            ) {
                return Some(identity);
            }
            if let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments {
                let type_arguments: Vec<&syn::Type> = arguments
                    .args
                    .iter()
                    .filter_map(|argument| match argument {
                        syn::GenericArgument::Type(ty) => Some(ty),
                        _ => None,
                    })
                    .collect();
                if type_arguments.len() == 1 {
                    return resolve_type_identity(
                        type_arguments[0],
                        index,
                        bindings,
                        self_type,
                        current_module,
                        in_config_module,
                    );
                }
            }
            None
        }
        syn::Type::Reference(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        syn::Type::Paren(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        syn::Type::Group(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        syn::Type::Ptr(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        syn::Type::Slice(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        syn::Type::Array(ty) => resolve_type_identity(
            &ty.elem,
            index,
            bindings,
            self_type,
            current_module,
            in_config_module,
        ),
        _ => None,
    }
}

fn collect_config_type_definitions(
    items: &[syn::Item],
    module: &mut Vec<String>,
    index: &mut TypeIndex,
) {
    let bindings = HashMap::new();
    for item in items {
        match item {
            syn::Item::Struct(item) if !attrs_are_test_only(&item.attrs) => {
                let identity = qualified_identity("config", module, &item.ident.to_string());
                let mut fields_to_insert = Vec::new();
                for field in &item.fields {
                    if attrs_are_test_only(&field.attrs) {
                        continue;
                    }
                    let Some(field_name) = field.ident.as_ref() else {
                        continue;
                    };
                    let field_type =
                        resolve_type_identity(&field.ty, index, &bindings, None, module, true);
                    fields_to_insert.push((field_name.to_string(), field_type));
                }
                let fields = index.struct_fields.entry(identity).or_default();
                for (field_name, field_type) in fields_to_insert {
                    fields.entry(field_name).or_insert(field_type);
                }
            }
            syn::Item::Fn(item) if !attrs_are_test_only(&item.attrs) => {
                if let Some(return_type) =
                    return_type_identity(&item.sig.output, index, &bindings, None, module, true)
                {
                    index.free_fn_returns.insert(
                        (module_owner("config", module), item.sig.ident.to_string()),
                        return_type,
                    );
                }
            }
            syn::Item::Impl(item) if !attrs_are_test_only(&item.attrs) => {
                let Some(self_type) =
                    self_type_identity(&item.self_ty, index, &bindings, module, true)
                else {
                    continue;
                };
                for impl_item in &item.items {
                    let syn::ImplItem::Fn(function) = impl_item else {
                        continue;
                    };
                    if attrs_are_test_only(&function.attrs) {
                        continue;
                    }
                    if let Some(return_type) = return_type_identity(
                        &function.sig.output,
                        index,
                        &bindings,
                        Some(&self_type),
                        module,
                        true,
                    ) {
                        index
                            .method_returns
                            .entry((self_type.clone(), function.sig.ident.to_string()))
                            .or_insert(return_type);
                    }
                }
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    collect_config_type_definitions(items, module, index);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

fn collect_production_type_definitions(
    items: &[syn::Item],
    module: &mut Vec<String>,
    index: &mut TypeIndex,
    bindings: &HashMap<String, String>,
) {
    for item in items {
        match item {
            syn::Item::Struct(item) if !attrs_are_test_only(&item.attrs) => {
                let identity = qualified_identity("prod", module, &item.ident.to_string());
                let mut fields_to_insert = Vec::new();
                for field in &item.fields {
                    if attrs_are_test_only(&field.attrs) {
                        continue;
                    }
                    let Some(field_name) = field.ident.as_ref() else {
                        continue;
                    };
                    let field_type =
                        resolve_type_identity(&field.ty, index, bindings, None, module, false);
                    fields_to_insert.push((field_name.to_string(), field_type));
                }
                let fields = index.struct_fields.entry(identity).or_default();
                for (field_name, field_type) in fields_to_insert {
                    fields.entry(field_name).or_insert(field_type);
                }
            }
            syn::Item::Fn(item) if !attrs_are_test_only(&item.attrs) => {
                if let Some(return_type) =
                    return_type_identity(&item.sig.output, index, bindings, None, module, false)
                {
                    index.free_fn_returns.insert(
                        (module_owner("prod", module), item.sig.ident.to_string()),
                        return_type,
                    );
                }
            }
            syn::Item::Impl(item) if !attrs_are_test_only(&item.attrs) => {
                let Some(self_type) =
                    self_type_identity(&item.self_ty, index, bindings, module, false)
                else {
                    continue;
                };
                for impl_item in &item.items {
                    let syn::ImplItem::Fn(function) = impl_item else {
                        continue;
                    };
                    if attrs_are_test_only(&function.attrs) {
                        continue;
                    }
                    if let Some(return_type) = return_type_identity(
                        &function.sig.output,
                        index,
                        bindings,
                        Some(&self_type),
                        module,
                        false,
                    ) {
                        index
                            .method_returns
                            .entry((self_type.clone(), function.sig.ident.to_string()))
                            .or_insert(return_type);
                    }
                }
            }
            syn::Item::Mod(module_item)
                if module_item.ident != "tests" && !attrs_are_test_only(&module_item.attrs) =>
            {
                if let Some((_, items)) = &module_item.content {
                    module.push(module_item.ident.to_string());
                    let module_bindings = collect_config_type_bindings(items, index);
                    collect_production_type_definitions(items, module, index, &module_bindings);
                    module.pop();
                }
            }
            _ => {}
        }
    }
}

fn return_type_identity(
    output: &syn::ReturnType,
    index: &TypeIndex,
    bindings: &HashMap<String, String>,
    self_type: Option<&str>,
    current_module: &[String],
    in_config_module: bool,
) -> Option<String> {
    let syn::ReturnType::Type(_, ty) = output else {
        return None;
    };
    resolve_type_identity(
        ty,
        index,
        bindings,
        self_type,
        current_module,
        in_config_module,
    )
}

fn self_type_identity(
    ty: &syn::Type,
    index: &TypeIndex,
    bindings: &HashMap<String, String>,
    current_module: &[String],
    in_config_module: bool,
) -> Option<String> {
    resolve_type_identity(ty, index, bindings, None, current_module, in_config_module)
}

struct ConsumptionWalker<'a> {
    index: &'a TypeIndex,
    config_enum_names: &'a HashSet<String>,
    catalog: &'a FunctionCatalog,
    reachable_functions: HashSet<String>,
    discovered_functions: HashSet<String>,
    current_function_key: Option<String>,
    result: ProductionConsumption,
    scopes: Vec<HashMap<String, String>>,
    config_type_bindings: Vec<HashMap<String, String>>,
    module_path: Vec<String>,
    self_type: Option<String>,
}

impl<'a> ConsumptionWalker<'a> {
    fn new(
        index: &'a TypeIndex,
        config_enum_names: &'a HashSet<String>,
        catalog: &'a FunctionCatalog,
    ) -> Self {
        Self {
            index,
            config_enum_names,
            catalog,
            reachable_functions: catalog.root_functions.clone(),
            discovered_functions: HashSet::new(),
            current_function_key: None,
            result: ProductionConsumption::default(),
            scopes: Vec::new(),
            config_type_bindings: Vec::new(),
            module_path: Vec::new(),
            self_type: None,
        }
    }

    fn promote_discovered_functions(&mut self) -> bool {
        let discovered = std::mem::take(&mut self.discovered_functions);
        let mut changed = false;
        for key in discovered {
            if self.reachable_functions.insert(key) {
                changed = true;
            }
        }
        changed
    }

    fn discover_function_key(&mut self, key: &str) {
        if self.catalog.defined_keys.contains(key) && !self.reachable_functions.contains(key) {
            self.discovered_functions.insert(key.to_string());
        }
    }

    fn discover_unqualified_function(&mut self, name: &str) {
        if let Some(parent) = &self.current_function_key {
            let local = format!("{parent}::{name}");
            if self.catalog.defined_keys.contains(&local) {
                self.discover_function_key(&local);
                return;
            }
        }
        let module_key = module_owner("prod", &self.module_path);
        if let Some(target) = self
            .catalog
            .module_function_imports
            .get(&module_key)
            .and_then(|imports| imports.get(name))
        {
            self.discover_function_key(target);
            return;
        }
        let direct = qualified_identity("prod", &self.module_path, name);
        if self.catalog.free_function_keys.contains(&direct) {
            self.discover_function_key(&direct);
            return;
        }
        let suffix = format!("::{name}");
        let mut matches = self
            .catalog
            .free_function_keys
            .iter()
            .filter(|key| key.ends_with(&suffix));
        if let Some(first) = matches.next() {
            if matches.next().is_none() {
                let first = first.clone();
                self.discover_function_key(&first);
            }
        }
    }

    fn discover_call_path(&mut self, path: &syn::Path) {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let Some((name, prefix)) = segments.split_last() else {
            return;
        };
        if !prefix.is_empty() {
            let mut owners = Vec::new();
            if prefix.len() == 1 && prefix[0] == "Self" {
                if let Some(self_type) = &self.self_type {
                    owners.push(self_type.clone());
                }
            } else if !prefix.iter().any(|segment| segment == "config") {
                let type_name = prefix.last().expect("prefix is non-empty");
                if prefix.len() == 1 {
                    let candidate = qualified_identity("prod", &self.module_path, type_name);
                    if self.index.production_types.contains(&candidate) {
                        owners.push(candidate);
                    } else if let Some(types) = self.index.production_types_by_name.get(type_name) {
                        if types.len() == 1 {
                            owners.extend(types.iter().cloned());
                        }
                    }
                } else {
                    let module_prefix = &prefix[..prefix.len() - 1];
                    let mut modules = Vec::new();
                    if module_prefix[0] == "self" {
                        let mut module = self.module_path.clone();
                        module.extend_from_slice(&module_prefix[1..]);
                        modules.push(module);
                    } else if module_prefix[0] == "super" {
                        let mut module = self.module_path.clone();
                        let mut cursor = 0;
                        while cursor < module_prefix.len() && module_prefix[cursor] == "super" {
                            module.pop();
                            cursor += 1;
                        }
                        module.extend_from_slice(&module_prefix[cursor..]);
                        modules.push(module);
                    } else if module_prefix[0] == "crate" {
                        modules.push(module_prefix[1..].to_vec());
                    } else {
                        let mut relative = self.module_path.clone();
                        relative.extend_from_slice(module_prefix);
                        modules.push(relative);
                        modules.push(module_prefix.to_vec());
                    }
                    for module in modules {
                        let candidate = qualified_identity("prod", &module, type_name);
                        if self.index.production_types.contains(&candidate) {
                            owners.push(candidate);
                        }
                    }
                }
            }
            for owner in owners {
                let method_key = format!("{owner}::{name}");
                if self.catalog.defined_keys.contains(&method_key) {
                    self.discover_function_key(&method_key);
                    return;
                }
            }
        }
        if prefix.is_empty() {
            self.discover_unqualified_function(name);
            return;
        }
        if !production_call_candidates(&self.module_path, &segments).is_empty() {
            for module in production_call_candidates(&self.module_path, &segments) {
                let key = qualified_identity("prod", &module, name);
                if self.catalog.free_function_keys.contains(&key) {
                    self.discover_function_key(&key);
                    return;
                }
            }
        }
        let suffix = format!("::{name}");
        let mut matches = self
            .catalog
            .free_function_keys
            .iter()
            .filter(|key| key.ends_with(&suffix));
        if let Some(first) = matches.next() {
            if matches.next().is_none() {
                let first = first.clone();
                self.discover_function_key(&first);
            }
        }
    }

    fn resolve_type_name(&self, ty: &syn::Type) -> Option<String> {
        let empty = HashMap::new();
        let bindings = self.config_type_bindings.last().unwrap_or(&empty);
        resolve_type_identity(
            ty,
            self.index,
            bindings,
            self.self_type.as_deref(),
            &self.module_path,
            false,
        )
    }

    fn resolve_path_type(&self, path: &syn::Path) -> Option<String> {
        let empty = HashMap::new();
        let bindings = self.config_type_bindings.last().unwrap_or(&empty);
        resolve_path_identity(
            path,
            self.index,
            bindings,
            self.self_type.as_deref(),
            &self.module_path,
            false,
        )
    }

    fn record_enum_path(&mut self, path: &syn::Path) {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let Some(variant) = segments.last() else {
            return;
        };
        let Some(owner_name) = segments.len().checked_sub(2).and_then(|i| segments.get(i)) else {
            return;
        };
        let owner = if let Some(config_position) = segments[..segments.len().saturating_sub(2)]
            .iter()
            .position(|segment| segment == "config")
        {
            let module = &segments[config_position + 1..segments.len().saturating_sub(2)];
            resolve_config_type_reference(self.index, module, owner_name)
                .filter(|owner| self.config_enum_names.contains(owner))
        } else {
            let prefix = &segments[..segments.len().saturating_sub(2)];
            let unqualified = prefix.is_empty() || (prefix.len() == 1 && prefix[0] == "self");
            if unqualified {
                self.config_type_bindings
                    .last()
                    .and_then(|bindings| bindings.get(owner_name).cloned())
                    .filter(|owner| self.config_enum_names.contains(owner))
            } else {
                None
            }
        };
        if let Some(owner) = owner {
            self.result.enum_variants.insert((owner, variant.clone()));
        }
    }

    fn record_macro_enum(&mut self, owner: &str, variant: &str) {
        if let Some(actual) = self
            .config_type_bindings
            .last()
            .and_then(|bindings| bindings.get(owner).cloned())
            .filter(|actual| self.config_enum_names.contains(actual))
        {
            self.result
                .enum_variants
                .insert((actual, variant.to_string()));
        }
    }

    fn lookup_variable(&self, name: &str) -> Option<String> {
        if name == "self" {
            return self.self_type.clone();
        }
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    fn closure_param_type(
        &self,
        closure: &syn::ExprClosure,
        ident: &str,
        default_type: Option<&str>,
    ) -> Option<String> {
        for input in &closure.inputs {
            match input {
                syn::Pat::Type(typed) => {
                    if let syn::Pat::Ident(pattern) = typed.pat.as_ref() {
                        if pattern.ident == ident {
                            return self
                                .resolve_type_name(&typed.ty)
                                .or_else(|| default_type.map(str::to_string));
                        }
                    }
                }
                syn::Pat::Ident(pattern) if pattern.ident == ident => {
                    return default_type.map(str::to_string);
                }
                _ => {}
            }
        }
        None
    }

    fn closure_expr_type(
        &self,
        closure: &syn::ExprClosure,
        expr: &syn::Expr,
        default_type: Option<&str>,
    ) -> Option<String> {
        match expr {
            syn::Expr::Path(path) if path.path.segments.len() == 1 => self.closure_param_type(
                closure,
                &path.path.segments[0].ident.to_string(),
                default_type,
            ),
            syn::Expr::MethodCall(call)
                if matches!(
                    call.method.to_string().as_str(),
                    "clone" | "as_ref" | "as_deref" | "as_mut" | "unwrap" | "expect"
                ) =>
            {
                self.closure_expr_type(closure, &call.receiver, default_type)
            }
            syn::Expr::Struct(struct_expr) => self.resolve_path_type(&struct_expr.path),
            syn::Expr::Call(call) => {
                let syn::Expr::Path(path) = call.func.as_ref() else {
                    return None;
                };
                let last = path.path.segments.last()?.ident.to_string();
                if matches!(last.as_str(), "Some" | "Ok" | "Err") {
                    return call
                        .args
                        .first()
                        .and_then(|arg| self.closure_expr_type(closure, arg, default_type));
                }
                None
            }
            _ => None,
        }
    }

    fn closure_output_type(
        &self,
        closure: &syn::ExprClosure,
        default_type: Option<&str>,
    ) -> Option<String> {
        if !matches!(closure.output, syn::ReturnType::Default) {
            if let syn::ReturnType::Type(_, ty) = &closure.output {
                return self.resolve_type_name(ty);
            }
        }
        self.closure_expr_type(closure, &closure.body, default_type)
    }

    fn bind_pattern(&mut self, pattern: &syn::Pat, ty: Option<String>) {
        match pattern {
            syn::Pat::Ident(pattern) => {
                if let Some(scope) = self.scopes.last_mut() {
                    scope.insert(pattern.ident.to_string(), ty.clone().unwrap_or_default());
                }
                if let Some((_, subpattern)) = &pattern.subpat {
                    self.bind_pattern(subpattern, ty);
                }
            }
            syn::Pat::Reference(pattern) => self.bind_pattern(&pattern.pat, ty),
            syn::Pat::Paren(pattern) => self.bind_pattern(&pattern.pat, ty),
            syn::Pat::Type(pattern) => self.bind_pattern(&pattern.pat, ty),
            syn::Pat::Guard(pattern) => self.bind_pattern(&pattern.pat, ty),
            syn::Pat::Tuple(pattern) => {
                for element in &pattern.elems {
                    self.bind_pattern(element, ty.clone());
                }
            }
            syn::Pat::TupleStruct(pattern) => {
                for element in &pattern.elems {
                    self.bind_pattern(element, ty.clone());
                }
            }
            syn::Pat::Slice(pattern) => {
                for element in &pattern.elems {
                    self.bind_pattern(element, ty.clone());
                }
            }
            syn::Pat::Struct(pattern) => {
                let struct_ty = self.resolve_path_type(&pattern.path).or_else(|| ty.clone());
                for field in &pattern.fields {
                    let field_ty = match (&struct_ty, &field.member) {
                        (Some(struct_ty), syn::Member::Named(member)) => self
                            .index
                            .struct_fields
                            .get(struct_ty)
                            .and_then(|fields| fields.get(&member.to_string()))
                            .cloned()
                            .flatten(),
                        _ => None,
                    };
                    self.bind_pattern(&field.pat, field_ty.or_else(|| ty.clone()));
                }
            }
            _ => {}
        }
    }

    fn record_field(&mut self, owner: &str, member: &syn::Member) {
        let syn::Member::Named(name) = member else {
            return;
        };
        let is_field = self
            .index
            .struct_fields
            .get(owner)
            .is_some_and(|fields| fields.contains_key(&name.to_string()));
        if is_field {
            self.result
                .field_accesses
                .insert((owner.to_string(), name.to_string()));
        }
    }

    fn unique_free_fn_return_type(&self, name: &str, owner_prefix: &str) -> Option<String> {
        let mut matches = self
            .index
            .free_fn_returns
            .iter()
            .filter(|((owner, function_name), _)| {
                function_name == name && owner.starts_with(owner_prefix)
            })
            .map(|((_, _), return_type)| return_type.clone());
        let first = matches.next();
        if first.is_some() && matches.next().is_some() {
            None
        } else {
            first
        }
    }

    fn resolve_free_fn_return_type(&self, path: &syn::Path) -> Option<String> {
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let name = segments.last()?.clone();
        let prefix = &segments[..segments.len().saturating_sub(1)];
        if prefix.is_empty() {
            let owner = module_owner("prod", &self.module_path);
            if let Some(return_type) = self.index.free_fn_returns.get(&(owner, name.clone())) {
                return Some(return_type.clone());
            }
            return self.unique_free_fn_return_type(&name, "");
        }
        if let Some(config_position) = prefix.iter().rposition(|segment| segment == "config") {
            let module = &prefix[config_position + 1..];
            let owner = module_owner("config", module);
            if let Some(return_type) = self.index.free_fn_returns.get(&(owner, name.clone())) {
                return Some(return_type.clone());
            }
            return self.unique_free_fn_return_type(&name, "config");
        }
        let mut candidates: Vec<Vec<String>> = Vec::new();
        if prefix[0] == "self" {
            let mut module = self.module_path.clone();
            module.extend_from_slice(&prefix[1..]);
            candidates.push(module);
        } else if prefix[0] == "super" {
            let mut module = self.module_path.clone();
            let mut cursor = 0;
            while cursor < prefix.len() && prefix[cursor] == "super" {
                module.pop();
                cursor += 1;
            }
            module.extend_from_slice(&prefix[cursor..]);
            candidates.push(module);
        } else if prefix[0] == "crate" {
            candidates.push(prefix[1..].to_vec());
        } else {
            let mut relative = self.module_path.clone();
            relative.extend_from_slice(prefix);
            candidates.push(relative);
            candidates.push(prefix.to_vec());
        }
        for module in candidates {
            let owner = module_owner("prod", &module);
            if let Some(return_type) = self.index.free_fn_returns.get(&(owner, name.clone())) {
                return Some(return_type.clone());
            }
        }
        None
    }

    fn expr_type(&self, expr: &syn::Expr) -> Option<String> {
        match expr {
            syn::Expr::Path(path) if path.path.segments.len() == 1 => {
                self.lookup_variable(&path.path.segments[0].ident.to_string())
            }
            syn::Expr::Field(field) => {
                let owner = self.expr_type(&field.base)?;
                let syn::Member::Named(name) = &field.member else {
                    return None;
                };
                self.index
                    .struct_fields
                    .get(&owner)?
                    .get(&name.to_string())?
                    .clone()
            }
            syn::Expr::MethodCall(call) => {
                let receiver_type = self.expr_type(&call.receiver);
                let method = call.method.to_string();
                if matches!(
                    method.as_str(),
                    "clone"
                        | "as_ref"
                        | "as_deref"
                        | "as_mut"
                        | "borrow"
                        | "borrow_mut"
                        | "unwrap"
                        | "expect"
                        | "iter"
                        | "iter_mut"
                        | "into_iter"
                        | "enumerate"
                        | "filter"
                        | "any"
                        | "all"
                        | "find"
                        | "for_each"
                ) {
                    return receiver_type;
                }
                if matches!(
                    method.as_str(),
                    "map" | "filter_map" | "flat_map" | "find_map"
                ) {
                    let closure = call.args.first().and_then(|argument| match argument {
                        syn::Expr::Closure(closure) => Some(closure),
                        _ => None,
                    })?;
                    return self.closure_output_type(closure, receiver_type.as_deref());
                }
                let receiver_type = receiver_type?;
                self.index
                    .method_returns
                    .get(&(receiver_type, method))
                    .cloned()
            }
            syn::Expr::Call(call) => {
                let syn::Expr::Path(path) = call.func.as_ref() else {
                    return None;
                };
                let segments: Vec<String> = path
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                let last = segments.last()?;
                let second_last = segments
                    .len()
                    .checked_sub(2)
                    .and_then(|index| segments.get(index));
                if (*last == "new" || *last == "clone")
                    && second_last.is_some_and(|name| {
                        matches!(
                            name.as_str(),
                            "Arc" | "Box" | "Rc" | "RefCell" | "Mutex" | "RwLock"
                        )
                    })
                {
                    return call.args.first().and_then(|arg| self.expr_type(arg));
                }
                if matches!(last.as_str(), "Some" | "Ok" | "Err") {
                    return call.args.first().and_then(|arg| self.expr_type(arg));
                }
                self.resolve_free_fn_return_type(&path.path)
            }
            syn::Expr::Try(try_expr) => self.expr_type(&try_expr.expr),
            syn::Expr::Await(await_expr) => self.expr_type(&await_expr.base),
            syn::Expr::Paren(paren) => self.expr_type(&paren.expr),
            syn::Expr::Group(group) => self.expr_type(&group.expr),
            syn::Expr::Reference(reference) => self.expr_type(&reference.expr),
            syn::Expr::Unary(unary) => self.expr_type(&unary.expr),
            syn::Expr::Index(index) => self.expr_type(&index.expr),
            syn::Expr::Struct(struct_expr) => self.resolve_path_type(&struct_expr.path),
            syn::Expr::Match(match_expr) => {
                let scrutinee_type = self.expr_type(&match_expr.expr);
                for arm in &match_expr.arms {
                    if let syn::Expr::Path(path) = arm.body.as_ref() {
                        if path.path.segments.len() == 1
                            && pattern_binds_ident(
                                &arm.pat,
                                &path.path.segments[0].ident.to_string(),
                            )
                        {
                            return scrutinee_type;
                        }
                    }
                }
                None
            }
            syn::Expr::Block(block) => {
                block
                    .block
                    .stmts
                    .last()
                    .and_then(|statement| match statement {
                        syn::Stmt::Expr(expr, _) => self.expr_type(expr),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    fn visit_closure_with_default(
        &mut self,
        closure: &syn::ExprClosure,
        default_type: Option<String>,
    ) {
        self.scopes.push(HashMap::new());
        for input in &closure.inputs {
            self.visit_pat(input);
            match input {
                syn::Pat::Type(typed) => {
                    let ty = self
                        .resolve_type_name(&typed.ty)
                        .or_else(|| default_type.clone());
                    self.bind_pattern(&typed.pat, ty);
                }
                pattern => self.bind_pattern(pattern, default_type.clone()),
            }
        }
        self.visit_expr(&closure.body);
        self.scopes.pop();
    }

    fn record_macro_accesses(&mut self, tokens: TokenStream) {
        let mut flat = Vec::new();
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut token_index = 0;
        while token_index < trees.len() {
            if token_index + 2 < trees.len() {
                if let (TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group)) = (
                    &trees[token_index],
                    &trees[token_index + 1],
                    &trees[token_index + 2],
                ) {
                    if bang.as_char() == '!' {
                        if macro_name_evaluates_arguments(&name.to_string()) {
                            self.record_macro_accesses(group.stream());
                        }
                        token_index += 3;
                        continue;
                    }
                }
            }
            match &trees[token_index] {
                TokenTree::Group(group) => self.record_macro_accesses(group.stream()),
                other => flat.push(other.clone()),
            }
            token_index += 1;
        }
        for token in &flat {
            if let TokenTree::Ident(ident) = token {
                self.discover_unqualified_function(&ident.to_string());
            }
        }
        for window in flat.windows(4) {
            if let (
                TokenTree::Ident(owner),
                TokenTree::Punct(first_colon),
                TokenTree::Punct(second_colon),
                TokenTree::Ident(variant),
            ) = (&window[0], &window[1], &window[2], &window[3])
            {
                if first_colon.as_char() == ':' && second_colon.as_char() == ':' {
                    self.record_macro_enum(&owner.to_string(), &variant.to_string());
                }
            }
        }
        let mut index = 0;
        while index < flat.len() {
            let TokenTree::Ident(first) = &flat[index] else {
                index += 1;
                continue;
            };
            let mut chain = vec![first.to_string()];
            let mut cursor = index.saturating_add(1);
            while cursor.saturating_add(1) < flat.len() {
                let (TokenTree::Punct(dot), TokenTree::Ident(next)) =
                    (&flat[cursor], &flat[cursor + 1])
                else {
                    break;
                };
                if dot.as_char() != '.' {
                    break;
                }
                chain.push(next.to_string());
                cursor = cursor.saturating_add(2);
            }
            if chain.len() > 1 {
                self.record_typed_chain(&chain);
                index = cursor;
            } else {
                index += 1;
            }
        }
    }

    fn record_typed_chain(&mut self, chain: &[String]) {
        let mut current_type = self.lookup_variable(&chain[0]);
        for segment in &chain[1..] {
            let Some(owner) = current_type else {
                break;
            };
            let Some(field_type) = self
                .index
                .struct_fields
                .get(&owner)
                .and_then(|fields| fields.get(segment))
            else {
                break;
            };
            self.result.field_accesses.insert((owner, segment.clone()));
            current_type = field_type.clone();
        }
    }
}

impl<'ast> Visit<'ast> for ConsumptionWalker<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if item_attributes(item).is_some_and(attrs_are_test_only) {
            return;
        }
        if let syn::Item::Mod(module) = item {
            if module.ident == "tests" {
                return;
            }
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.ident == "tests" || attrs_are_test_only(&item.attrs) {
            return;
        }
        let bindings = item
            .content
            .as_ref()
            .map(|(_, items)| collect_config_type_bindings(items, self.index))
            .unwrap_or_default();
        self.module_path.push(item.ident.to_string());
        self.config_type_bindings.push(bindings);
        syn::visit::visit_item_mod(self, item);
        self.config_type_bindings.pop();
        self.module_path.pop();
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        let previous = self.self_type.take();
        let empty = HashMap::new();
        let bindings = self.config_type_bindings.last().unwrap_or(&empty);
        self.self_type = self_type_identity(
            &item.self_ty,
            self.index,
            bindings,
            &self.module_path,
            false,
        );
        syn::visit::visit_item_impl(self, item);
        self.self_type = previous;
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        let key = if let Some(parent) = &self.current_function_key {
            format!("{parent}::{}", item.sig.ident)
        } else {
            qualified_identity("prod", &self.module_path, &item.sig.ident.to_string())
        };
        if attrs_are_test_only(&item.attrs) || !self.reachable_functions.contains(&key) {
            return;
        }
        let previous_key = self.current_function_key.replace(key);
        let previous_self = self.self_type.take();
        self.visit_function_body(&item.sig, &item.block);
        self.self_type = previous_self;
        self.current_function_key = previous_key;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if impl_item_attributes(item).is_some_and(attrs_are_test_only) {
            return;
        }
        syn::visit::visit_impl_item(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let key = match &self.self_type {
            Some(self_type) => format!("{self_type}::{}", item.sig.ident),
            None => qualified_identity("prod", &self.module_path, &item.sig.ident.to_string()),
        };
        if attrs_are_test_only(&item.attrs) || !self.reachable_functions.contains(&key) {
            return;
        }
        let previous_key = self.current_function_key.replace(key);
        self.visit_function_body(&item.sig, &item.block);
        self.current_function_key = previous_key;
    }

    fn visit_block(&mut self, item: &'ast syn::Block) {
        let mut type_bindings = self
            .config_type_bindings
            .last()
            .cloned()
            .unwrap_or_default();
        for statement in &item.stmts {
            if let syn::Stmt::Item(item) = statement {
                apply_config_type_item(item, self.index, &mut type_bindings);
            }
        }
        self.config_type_bindings.push(type_bindings);
        self.scopes.push(HashMap::new());
        syn::visit::visit_block(self, item);
        self.scopes.pop();
        self.config_type_bindings.pop();
    }

    fn visit_stmt(&mut self, item: &'ast syn::Stmt) {
        let attrs = match item {
            syn::Stmt::Local(local) => Some(local.attrs.as_slice()),
            syn::Stmt::Item(item) => item_attributes(item),
            syn::Stmt::Expr(expr, _) => expr_attributes(expr),
            syn::Stmt::Macro(item) => Some(item.attrs.as_slice()),
        };
        if attrs.is_some_and(attrs_are_test_only) {
            return;
        }
        if let syn::Stmt::Expr(expr, Some(_)) = item {
            if expression_is_pure_value_read(expr) {
                return;
            }
        }
        syn::visit::visit_stmt(self, item);
    }

    fn visit_local(&mut self, item: &'ast syn::Local) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        if let Some(init) = &item.init {
            let discarded =
                pattern_is_wildcard(&item.pat) && expression_is_pure_value_read(&init.expr);
            if !discarded {
                self.visit_expr(&init.expr);
            }
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        self.visit_pat(&item.pat);
        let (explicit_type, binding_pattern) = match &item.pat {
            syn::Pat::Type(typed) => (self.resolve_type_name(&typed.ty), typed.pat.as_ref()),
            pattern => (None, pattern),
        };
        let inferred_type = item
            .init
            .as_ref()
            .and_then(|init| self.expr_type(&init.expr));
        let _ = explicit_type;
        self.bind_pattern(binding_pattern, explicit_type.or(inferred_type));
    }

    fn visit_arm(&mut self, item: &'ast syn::Arm) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        syn::visit::visit_arm(self, item);
    }

    fn visit_expr(&mut self, item: &'ast syn::Expr) {
        if expr_attributes(item).is_some_and(attrs_are_test_only) {
            return;
        }
        syn::visit::visit_expr(self, item);
    }

    fn visit_expr_field(&mut self, item: &'ast syn::ExprField) {
        if let Some(owner) = self.expr_type(&item.base) {
            self.record_field(&owner, &item.member);
        }
        syn::visit::visit_expr_field(self, item);
    }

    fn visit_pat_struct(&mut self, item: &'ast syn::PatStruct) {
        let owner = self.resolve_path_type(&item.path);
        if let Some(owner) = owner {
            for field in &item.fields {
                self.record_field(&owner, &field.member);
            }
        }
        syn::visit::visit_pat_struct(self, item);
    }

    fn visit_expr_call(&mut self, item: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = item.func.as_ref() {
            self.discover_call_path(&path.path);
        }
        syn::visit::visit_expr_call(self, item);
    }

    fn visit_expr_method_call(&mut self, item: &'ast syn::ExprMethodCall) {
        let receiver_type = self.expr_type(&item.receiver);
        if let Some(owner) = &receiver_type {
            if !owner.is_empty() {
                let method_key = format!("{owner}::{}", item.method);
                self.discover_function_key(&method_key);
            }
        }
        self.visit_expr(&item.receiver);
        for argument in &item.args {
            if let syn::Expr::Closure(closure) = argument {
                self.visit_closure_with_default(closure, receiver_type.clone());
            } else {
                self.visit_expr(argument);
            }
        }
    }

    fn visit_expr_for_loop(&mut self, item: &'ast syn::ExprForLoop) {
        let iterable_type = self.expr_type(&item.expr);
        self.visit_expr(&item.expr);
        self.scopes.push(HashMap::new());
        self.visit_pat(&item.pat);
        self.bind_pattern(&item.pat, iterable_type);
        self.visit_block(&item.body);
        self.scopes.pop();
    }

    fn visit_expr_match(&mut self, item: &'ast syn::ExprMatch) {
        let scrutinee_type = self.expr_type(&item.expr);
        self.visit_expr(&item.expr);
        for arm in &item.arms {
            if attrs_are_test_only(&arm.attrs) {
                continue;
            }
            self.scopes.push(HashMap::new());
            self.bind_pattern(&arm.pat, scrutinee_type.clone());
            self.visit_pat(&arm.pat);
            self.visit_expr(&arm.body);
            self.scopes.pop();
        }
    }

    fn visit_expr_if(&mut self, item: &'ast syn::ExprIf) {
        let let_binding = match item.cond.as_ref() {
            syn::Expr::Let(binding) => {
                let ty = self.expr_type(&binding.expr);
                self.visit_expr(&binding.expr);
                Some((binding.pat.as_ref(), ty))
            }
            condition => {
                self.visit_expr(condition);
                None
            }
        };
        if let Some((pattern, ty)) = let_binding {
            self.scopes.push(HashMap::new());
            self.visit_pat(pattern);
            self.bind_pattern(pattern, ty);
            self.visit_block(&item.then_branch);
            self.scopes.pop();
        } else {
            self.visit_block(&item.then_branch);
        }
        if let Some((_, else_branch)) = &item.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_closure(&mut self, item: &'ast syn::ExprClosure) {
        self.visit_closure_with_default(item, None);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.record_enum_path(path);
        syn::visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if macro_evaluates_arguments(&mac.path) {
            self.record_macro_accesses(mac.tokens.clone());
        }
        syn::visit::visit_macro(self, mac);
    }
}

impl ConsumptionWalker<'_> {
    fn visit_function_body(&mut self, signature: &syn::Signature, block: &syn::Block) {
        self.scopes.push(HashMap::new());
        for input in &signature.inputs {
            let syn::FnArg::Typed(parameter) = input else {
                continue;
            };
            self.visit_pat(&parameter.pat);
            let ty = self.resolve_type_name(&parameter.ty);
            self.bind_pattern(&parameter.pat, ty);
        }
        self.visit_block(block);
        self.scopes.pop();
    }
}

fn pattern_is_wildcard(pattern: &syn::Pat) -> bool {
    match pattern {
        syn::Pat::Wild(_) => true,
        syn::Pat::Type(pattern) => pattern_is_wildcard(&pattern.pat),
        syn::Pat::Paren(pattern) => pattern_is_wildcard(&pattern.pat),
        syn::Pat::Reference(pattern) => pattern_is_wildcard(&pattern.pat),
        syn::Pat::Tuple(pattern) => pattern.elems.iter().all(pattern_is_wildcard),
        _ => false,
    }
}

fn expression_is_pure_value_read(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Path(_) => true,
        syn::Expr::Field(field) => expression_is_pure_value_read(&field.base),
        syn::Expr::Paren(paren) => expression_is_pure_value_read(&paren.expr),
        syn::Expr::Group(group) => expression_is_pure_value_read(&group.expr),
        syn::Expr::Reference(reference) => expression_is_pure_value_read(&reference.expr),
        syn::Expr::Unary(unary) => expression_is_pure_value_read(&unary.expr),
        syn::Expr::Tuple(tuple) => tuple.elems.iter().all(expression_is_pure_value_read),
        syn::Expr::Array(array) => array.elems.iter().all(expression_is_pure_value_read),
        _ => false,
    }
}

fn pattern_binds_ident(pattern: &syn::Pat, target: &str) -> bool {
    match pattern {
        syn::Pat::Ident(pattern) => {
            pattern.ident == target
                || pattern
                    .subpat
                    .as_ref()
                    .is_some_and(|(_, subpat)| pattern_binds_ident(subpat, target))
        }
        syn::Pat::Reference(pattern) => pattern_binds_ident(&pattern.pat, target),
        syn::Pat::Paren(pattern) => pattern_binds_ident(&pattern.pat, target),
        syn::Pat::Type(pattern) => pattern_binds_ident(&pattern.pat, target),
        syn::Pat::Tuple(pattern) => pattern
            .elems
            .iter()
            .any(|element| pattern_binds_ident(element, target)),
        syn::Pat::TupleStruct(pattern) => pattern
            .elems
            .iter()
            .any(|element| pattern_binds_ident(element, target)),
        syn::Pat::Slice(pattern) => pattern
            .elems
            .iter()
            .any(|element| pattern_binds_ident(element, target)),
        syn::Pat::Struct(pattern) => pattern
            .fields
            .iter()
            .any(|field| pattern_binds_ident(&field.pat, target)),
        syn::Pat::Or(pattern) => pattern
            .cases
            .iter()
            .any(|case| pattern_binds_ident(case, target)),
        _ => false,
    }
}

fn macro_evaluates_arguments(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| macro_name_evaluates_arguments(&segment.ident.to_string()))
}

fn macro_name_evaluates_arguments(name: &str) -> bool {
    matches!(
        name,
        "format"
            | "format_args"
            | "write"
            | "writeln"
            | "print"
            | "println"
            | "eprint"
            | "eprintln"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "panic"
            | "unreachable"
            | "todo"
            | "unimplemented"
            | "dbg"
            | "matches"
            | "pin"
            | "select"
            | "vec"
            | "json"
            | "trace"
            | "debug"
            | "info"
            | "warn"
            | "error"
            | "event"
            | "span"
            | "instrument"
    )
}

fn item_attributes(item: &syn::Item) -> Option<&[Attribute]> {
    Some(match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => return None,
    })
}

fn impl_item_attributes(item: &syn::ImplItem) -> Option<&[Attribute]> {
    Some(match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        _ => return None,
    })
}

fn expr_attributes(expr: &syn::Expr) -> Option<&[Attribute]> {
    Some(match expr {
        syn::Expr::Array(item) => &item.attrs,
        syn::Expr::Assign(item) => &item.attrs,
        syn::Expr::Async(item) => &item.attrs,
        syn::Expr::Await(item) => &item.attrs,
        syn::Expr::Binary(item) => &item.attrs,
        syn::Expr::Block(item) => &item.attrs,
        syn::Expr::Break(item) => &item.attrs,
        syn::Expr::Call(item) => &item.attrs,
        syn::Expr::Cast(item) => &item.attrs,
        syn::Expr::Closure(item) => &item.attrs,
        syn::Expr::Const(item) => &item.attrs,
        syn::Expr::Continue(item) => &item.attrs,
        syn::Expr::Field(item) => &item.attrs,
        syn::Expr::ForLoop(item) => &item.attrs,
        syn::Expr::Group(item) => &item.attrs,
        syn::Expr::If(item) => &item.attrs,
        syn::Expr::Index(item) => &item.attrs,
        syn::Expr::Infer(item) => &item.attrs,
        syn::Expr::Let(item) => &item.attrs,
        syn::Expr::Lit(item) => &item.attrs,
        syn::Expr::Loop(item) => &item.attrs,
        syn::Expr::Macro(item) => &item.attrs,
        syn::Expr::Match(item) => &item.attrs,
        syn::Expr::MethodCall(item) => &item.attrs,
        syn::Expr::Paren(item) => &item.attrs,
        syn::Expr::Path(item) => &item.attrs,
        syn::Expr::Range(item) => &item.attrs,
        syn::Expr::RawAddr(item) => &item.attrs,
        syn::Expr::Reference(item) => &item.attrs,
        syn::Expr::Repeat(item) => &item.attrs,
        syn::Expr::Return(item) => &item.attrs,
        syn::Expr::Struct(item) => &item.attrs,
        syn::Expr::Try(item) => &item.attrs,
        syn::Expr::TryBlock(item) => &item.attrs,
        syn::Expr::Tuple(item) => &item.attrs,
        syn::Expr::Unary(item) => &item.attrs,
        syn::Expr::Unsafe(item) => &item.attrs,
        syn::Expr::While(item) => &item.attrs,
        syn::Expr::Yield(item) => &item.attrs,
        _ => return None,
    })
}

fn attrs_are_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        attribute_is_test_only_cfg(attribute) || attribute_is_test_marker(attribute)
    })
}

fn attribute_is_test_marker(attribute: &Attribute) -> bool {
    attribute
        .path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "test")
}

fn config_source_files(root: &Path) -> Vec<(String, String)> {
    let config_dir = root.join("src").join("config");
    rust_source_files(&config_dir)
        .into_iter()
        .map(|path| {
            let display = relative_path_for_display(root, &path);
            let content = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {display}: {error}"));
            (display, content)
        })
        .collect()
}

fn production_source_files(root: &Path) -> Vec<(String, String)> {
    let source_dir = root.join("src");
    let config_dir = source_dir.join("config");
    rust_source_files(&source_dir)
        .into_iter()
        .filter(|path| !path.starts_with(&config_dir))
        .map(|path| {
            let display = relative_path_for_display(root, &path);
            let content = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {display}: {error}"));
            (display, content)
        })
        .collect()
}

/// `(type identity, field name)` pairs for every public field of every public
/// struct in a config module file. Identities include the module path so
/// same-named types in different config modules stay distinct.
fn config_fields(file: &str, content: &str) -> Vec<(String, String)> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
    let mut visitor = ConfigFieldVisitor {
        module: config_module_path(file),
        ..Default::default()
    };
    visitor.visit_file(&parsed);
    visitor.fields
}

fn derives_deserialize(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        if !attribute.path().is_ident("derive") {
            return false;
        }
        let Meta::List(list) = &attribute.meta else {
            return false;
        };
        list.tokens
            .clone()
            .into_iter()
            .any(|token| matches!(token, TokenTree::Ident(ident) if ident == "Deserialize"))
    })
}

#[derive(Default)]
struct ConfigFieldVisitor {
    module: Vec<String>,
    current_struct: Option<String>,
    fields: Vec<(String, String)>,
}

impl<'ast> Visit<'ast> for ConfigFieldVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.ident == "tests" || attrs_are_test_only(&item.attrs) {
            return;
        }
        let previous = self.current_struct.take();
        self.module.push(item.ident.to_string());
        syn::visit::visit_item_mod(self, item);
        self.module.pop();
        self.current_struct = previous;
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        if matches!(item.vis, syn::Visibility::Public(_)) && derives_deserialize(&item.attrs) {
            let previous = self.current_struct.take();
            self.current_struct = Some(qualified_identity(
                "config",
                &self.module,
                &item.ident.to_string(),
            ));
            syn::visit::visit_item_struct(self, item);
            self.current_struct = previous;
        } else {
            syn::visit::visit_item_struct(self, item);
        }
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if matches!(field.vis, syn::Visibility::Public(_)) && !attrs_are_test_only(&field.attrs) {
            if let (Some(struct_id), Some(field_name)) =
                (&self.current_struct, field.ident.as_ref())
            {
                self.fields
                    .push((struct_id.clone(), field_name.to_string()));
            }
        }
        syn::visit::visit_field(self, field);
    }
}

/// `(enum identity, variant name)` pairs for every variant of every public
/// enum in a config module file. Identities include the module path.
fn config_enum_variants(file: &str, content: &str) -> Vec<(String, String)> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
    let mut visitor = ConfigEnumVisitor {
        module: config_module_path(file),
        ..Default::default()
    };
    visitor.visit_file(&parsed);
    visitor.variants
}

#[derive(Default)]
struct ConfigEnumVisitor {
    module: Vec<String>,
    variants: Vec<(String, String)>,
}

impl<'ast> Visit<'ast> for ConfigEnumVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.ident == "tests" || attrs_are_test_only(&item.attrs) {
            return;
        }
        self.module.push(item.ident.to_string());
        syn::visit::visit_item_mod(self, item);
        self.module.pop();
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        if matches!(item.vis, syn::Visibility::Public(_)) {
            let enum_id = qualified_identity("config", &self.module, &item.ident.to_string());
            for variant in &item.variants {
                if attrs_are_test_only(&variant.attrs) {
                    continue;
                }
                self.variants
                    .push((enum_id.clone(), variant.ident.to_string()));
            }
        }
        syn::visit::visit_item_enum(self, item);
    }
}

/// Files declared by a sibling module through `#[path = "..."]` under a
/// test-only cfg. Test-like file names alone are not enough.
fn repository_only_test_module_paths(directory: &Path) -> BTreeSet<PathBuf> {
    let mut declared = BTreeSet::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return declared;
    };
    let candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    let sibling_names: BTreeSet<&std::ffi::OsStr> = candidates
        .iter()
        .filter_map(|path| path.file_name())
        .collect();
    for candidate in &candidates {
        let Ok(content) = fs::read_to_string(candidate) else {
            continue;
        };
        let Ok(parsed) = syn::parse_file(&content) else {
            continue;
        };
        for item in &parsed.items {
            let syn::Item::Mod(module) = item else {
                continue;
            };
            if module.content.is_some() || !module.attrs.iter().any(attribute_is_test_only_cfg) {
                continue;
            }
            let module_path = module.attrs.iter().find_map(|attribute| {
                if !attribute.path().is_ident("path") {
                    return None;
                }
                match &attribute.meta {
                    Meta::NameValue(name_value) => match &name_value.value {
                        syn::Expr::Lit(expression) => match &expression.lit {
                            syn::Lit::Str(literal) => Some(literal.value()),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                }
            });
            if let Some(module_path) = module_path {
                if sibling_names.contains(std::ffi::OsStr::new(&module_path)) {
                    declared.insert(directory.join(module_path));
                }
            }
        }
    }
    declared
}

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
        _ => false,
    }
}

fn relative_path_for_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}
