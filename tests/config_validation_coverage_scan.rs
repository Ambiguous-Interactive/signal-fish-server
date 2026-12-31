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
//! - Field consumption is member-access based (`.field`, struct-pattern
//!   fields, and member access inside macro tokens). Type resolution is
//!   syntactic, so an unrelated type with the same member name can still count
//!   as consumption. Enum variants are matched by full path pair. Test-only
//!   items, inline `mod tests`, and repository-only test modules are ignored.
//!   The behavior controls and their tracked variant list cover every public
//!   config enum.
//! - Guard detection is name-based (`fn validate*`). Every such function in
//!   `src/config/` is a real validation guard today; a future non-guard
//!   `validate*` function that merely mentions a field would mask it here.
//! - Repository-only test modules wired through `#[path = "..."]` behind a
//!   test-only cfg are skipped, as is their inline `mod tests` tail.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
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
/// have a recorded production effect or an explicit reserved status. Every
/// entry must name a real public config field, and the rationale must be
/// non-empty.
const EXEMPT_CONFIG_FIELDS: &[(&str, &str, &str)] = &[
    (
        "CoordinationConfig",
        "membership_snapshot_interval_secs",
        "reserved for a future membership-snapshot backend and currently \
         unconsumed (CoordinationConfig field doc)",
    ),
    (
        "ProtocolConfig",
        "enable_message_pack_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before admitting MessagePack",
    ),
    (
        "ProtocolConfig",
        "enable_rkyv_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before negotiating opaque rkyv frames",
    ),
    (
        "ProtocolConfig",
        "enable_protobuf_game_data",
        "read by ProtocolConfig::supported_game_data_formats, which the \
         handshake calls before negotiating opaque protobuf frames",
    ),
    (
        "SdkCompatibilityConfig",
        "minimum_versions",
        "read by SdkCompatibilityConfig::evaluate, which the handshake calls \
         before accepting the SDK version",
    ),
    (
        "SdkCompatibilityConfig",
        "recommended_versions",
        "read by SdkCompatibilityConfig::evaluate, which projects the \
         recommended SDK version into the handshake report",
    ),
    (
        "SecurityConfig",
        "app_auth_path",
        "resolved by config::loader into the runtime app registry; a missing \
         or invalid file fails startup",
    ),
    (
        "GameDataBytesLimits",
        "json",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the JSON payload cap",
    ),
    (
        "GameDataBytesLimits",
        "message_pack",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the MessagePack payload cap",
    ),
    (
        "GameDataBytesLimits",
        "rkyv",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the rkyv payload cap",
    ),
    (
        "GameDataBytesLimits",
        "protobuf",
        "read by GameDataBytesLimits::effective_cap, which the game-data lanes \
         call for the protobuf payload cap",
    ),
    (
        "ConnectTokenConfig",
        "public_key_path",
        "resolved by config::loader into public_key; a missing or invalid \
         file fails startup",
    ),
];

/// Public config enum variants that have no path reference outside
/// `src/config/` but are consumed by an exhaustive local match or a typed
/// branch. Every entry must name a real variant of a public config enum.
const EXEMPT_CONFIG_ENUM_VARIANTS: &[(&str, &str, &str)] = &[
    (
        "LogLevel",
        "Trace",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "LogLevel",
        "Debug",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "LogLevel",
        "Info",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "LogLevel",
        "Warn",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "LogLevel",
        "Error",
        "projected by the exhaustive LogLevel::as_str match consumed in logging.rs",
    ),
    (
        "ClientAuthMode",
        "Require",
        "strict verifier branch selected by the non-None, non-Optional path in \
         security::tls and pinned by tls_provider_construction",
    ),
    (
        "SdkCompatibilityError",
        "PlatformMissing",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "SdkCompatibilityError",
        "VersionMissing",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "SdkCompatibilityError",
        "PlatformUnknown",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "SdkCompatibilityError",
        "VersionInvalid",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
    (
        "SdkCompatibilityError",
        "VersionTooLow",
        "constructed and returned by SdkCompatibilityConfig::evaluate",
    ),
];

/// Public config enum variants that have a behavioral control in
/// `test_config_enum_variants_have_behavioral_controls` or the dashboard
/// projection control. A new enum or variant fails the scan until it is added
/// here and covered by a behavioral check.
const BEHAVIORALLY_CONTROLLED_CONFIG_ENUM_VARIANTS: &[(&str, &str)] = &[
    ("DashboardHistoryField", "ActiveRooms"),
    ("DashboardHistoryField", "RoomsByGame"),
    ("DashboardHistoryField", "PlayerPercentiles"),
    ("DashboardHistoryField", "GamePercentiles"),
    ("DashboardHistoryField", "ActiveConnections"),
    ("DashboardHistoryField", "RoomsCreated"),
    ("LogLevel", "Trace"),
    ("LogLevel", "Debug"),
    ("LogLevel", "Info"),
    ("LogLevel", "Warn"),
    ("LogLevel", "Error"),
    ("LogFormat", "Json"),
    ("LogFormat", "Text"),
    ("ClientIpSource", "CloudfrontViewerAddress"),
    ("ClientIpSource", "XForwardedFor"),
    ("TlsCryptoProvider", "Ring"),
    ("TlsCryptoProvider", "AwsLcRs"),
    ("ClientAuthMode", "None"),
    ("ClientAuthMode", "Optional"),
    ("ClientAuthMode", "Require"),
    ("SdkCompatibilityError", "PlatformMissing"),
    ("SdkCompatibilityError", "VersionMissing"),
    ("SdkCompatibilityError", "PlatformUnknown"),
    ("SdkCompatibilityError", "VersionInvalid"),
    ("SdkCompatibilityError", "VersionTooLow"),
];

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
    let consumption = production_consumption(&production_files);
    let mut violations = Vec::new();
    for (file, content) in &config_files {
        for (struct_name, field_name) in config_fields(file, content) {
            if consumption.field_accesses.contains(&field_name) {
                continue;
            }
            if EXEMPT_CONFIG_FIELDS
                .iter()
                .any(|(exempt_struct, exempt_field, _)| {
                    *exempt_struct == struct_name && *exempt_field == field_name
                })
            {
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
    for (struct_name, field_name, rationale) in EXEMPT_CONFIG_FIELDS {
        assert!(
            !rationale.trim().is_empty(),
            "EXEMPT_CONFIG_FIELDS entry {struct_name}.{field_name} needs a rationale"
        );
        if !fields.contains(&(struct_name.to_string(), field_name.to_string())) {
            stale.push(format!("{struct_name}.{field_name}"));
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
    let consumption = production_consumption(&production_files);
    let mut violations = Vec::new();
    for (file, content) in &config_files {
        for (enum_name, variant_name) in config_enum_variants(file, content) {
            if consumption
                .enum_variants
                .contains(&(enum_name.clone(), variant_name.clone()))
            {
                continue;
            }
            if EXEMPT_CONFIG_ENUM_VARIANTS
                .iter()
                .any(|(exempt_enum, exempt_variant, _)| {
                    *exempt_enum == enum_name && *exempt_variant == variant_name
                })
            {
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
    for (enum_name, variant_name, rationale) in EXEMPT_CONFIG_ENUM_VARIANTS {
        assert!(
            !rationale.trim().is_empty(),
            "EXEMPT_CONFIG_ENUM_VARIANTS entry {enum_name}::{variant_name} needs a rationale"
        );
        if !variants.contains(&(enum_name.to_string(), variant_name.to_string())) {
            stale.push(format!("{enum_name}::{variant_name}"));
        }
    }
    assert!(
        stale.is_empty(),
        "EXEMPT_CONFIG_ENUM_VARIANTS lists variants that are not public config variants: \
         {stale:?}"
    );
}

#[test]
fn test_every_config_enum_variant_has_a_behavioral_control() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let discovered: BTreeSet<(String, String)> = config_source_files(&root)
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .collect();
    let controlled: BTreeSet<(String, String)> = BEHAVIORALLY_CONTROLLED_CONFIG_ENUM_VARIANTS
        .iter()
        .map(|(enum_name, variant_name)| (enum_name.to_string(), variant_name.to_string()))
        .collect();
    assert_eq!(
        controlled.len(),
        BEHAVIORALLY_CONTROLLED_CONFIG_ENUM_VARIANTS.len(),
        "behavioral control list must not contain duplicate enum variants"
    );
    let uncovered: Vec<_> = discovered.difference(&controlled).cloned().collect();
    let stale: Vec<_> = controlled.difference(&discovered).cloned().collect();
    assert!(
        uncovered.is_empty(),
        "Every public config enum variant needs a tracked behavioral control:\n{uncovered:?}"
    );
    assert!(
        stale.is_empty(),
        "Behavioral control list names variants that are not public config variants:\n{stale:?}"
    );
}

#[test]
fn test_detector_flags_unused_config_fields_and_enum_variants() {
    let config_files = [(
        "src/config/fixture.rs".to_string(),
        r#"
            pub struct UsedConfig {
                pub used: bool,
                pub ignored: bool,
                pub macro_used: bool,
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
            fn production(config: &UsedConfig) {
                let ignored = true;
                let _ = ignored;
                let _ = config.used;
                let _ = format!("{}", config.macro_used);
                let _ = Choice::Used;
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
    let consumption = production_consumption(&production_files);
    let unused_fields: Vec<(String, String)> = config_files
        .iter()
        .flat_map(|(file, content)| config_fields(file, content))
        .filter(|(_, field)| !consumption.field_accesses.contains(field))
        .collect();
    let unused_variants: Vec<(String, String)> = config_files
        .iter()
        .flat_map(|(file, content)| config_enum_variants(file, content))
        .filter(|variant| !consumption.enum_variants.contains(variant))
        .collect();
    assert_eq!(
        unused_fields,
        vec![("UsedConfig".to_string(), "ignored".to_string())],
        "the detector must flag the field with no production consumption reference"
    );
    assert_eq!(
        unused_variants,
        vec![("Choice".to_string(), "Ignored".to_string())],
        "the detector must flag the variant with no production consumption reference"
    );
}

#[test]
fn test_config_enum_variants_have_behavioral_controls() {
    use signal_fish_server::config::{
        ClientAuthMode, ClientIpSource, DashboardHistoryField, LogFormat, LogLevel,
        SdkCompatibilityConfig, SdkCompatibilityError, TlsCryptoProvider,
    };
    use std::collections::HashMap;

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
        assert_eq!(serde_json::to_value(variant).unwrap(), wire);
    }

    let compatibility = SdkCompatibilityConfig {
        enforce: true,
        minimum_versions: HashMap::from([("unity".to_string(), "1.0.0".to_string())]),
        recommended_versions: HashMap::from([("unity".to_string(), "2.0.0".to_string())]),
        ..SdkCompatibilityConfig::default()
    };
    assert!(matches!(
        compatibility.evaluate(None, None),
        Err(SdkCompatibilityError::PlatformMissing)
    ));
    assert!(matches!(
        compatibility.evaluate(Some("godot"), None),
        Err(SdkCompatibilityError::PlatformUnknown { .. })
    ));
    assert!(matches!(
        compatibility.evaluate(Some("unity"), None),
        Err(SdkCompatibilityError::VersionMissing { .. })
    ));
    assert!(matches!(
        compatibility.evaluate(Some("unity"), Some("not-a-version")),
        Err(SdkCompatibilityError::VersionInvalid { .. })
    ));
    assert!(matches!(
        compatibility.evaluate(Some("unity"), Some("0.9.0")),
        Err(SdkCompatibilityError::VersionTooLow { .. })
    ));
    let report = compatibility
        .evaluate(Some("unity"), Some("1.5.0"))
        .expect("a version within the minimum is accepted");
    assert_eq!(report.minimum_version.as_deref(), Some("1.0.0"));
    assert_eq!(report.recommended_version.as_deref(), Some("2.0.0"));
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
struct ProductionConsumption {
    field_accesses: BTreeSet<String>,
    enum_variants: BTreeSet<(String, String)>,
}

impl ProductionConsumption {
    fn record_member(&mut self, member: &syn::Member) {
        if let syn::Member::Named(ident) = member {
            self.field_accesses.insert(ident.to_string());
        }
    }
}

fn production_consumption(files: &[(String, String)]) -> ProductionConsumption {
    let mut consumption = ProductionConsumption::default();
    for (file, content) in files {
        let parsed = syn::parse_file(content)
            .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
        consumption.visit_file(&parsed);
    }
    consumption
}

impl<'ast> Visit<'ast> for ProductionConsumption {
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

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if impl_item_attributes(item).is_some_and(attrs_are_test_only) {
            return;
        }
        syn::visit::visit_impl_item(self, item);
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
        syn::visit::visit_stmt(self, item);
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
        self.record_member(&item.member);
        syn::visit::visit_expr_field(self, item);
    }

    fn visit_field_pat(&mut self, item: &'ast syn::FieldPat) {
        self.record_member(&item.member);
        syn::visit::visit_field_pat(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let mut segments = path.segments.iter().rev();
        if let (Some(variant), Some(owner)) = (segments.next(), segments.next()) {
            self.enum_variants
                .insert((owner.ident.to_string(), variant.ident.to_string()));
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        collect_token_accesses(
            mac.tokens.clone(),
            &mut self.field_accesses,
            &mut self.enum_variants,
        );
        syn::visit::visit_macro(self, mac);
    }
}

fn collect_token_accesses(
    tokens: TokenStream,
    field_accesses: &mut BTreeSet<String>,
    enum_variants: &mut BTreeSet<(String, String)>,
) {
    let mut flat = Vec::new();
    flatten_tokens(tokens, &mut flat);
    for (index, window) in flat.windows(2).enumerate() {
        if let (TokenTree::Punct(dot), TokenTree::Ident(field)) = (&window[0], &window[1]) {
            if dot.as_char() == '.' {
                let call_group = matches!(
                    flat.get(index.saturating_add(2)),
                    Some(TokenTree::Group(group))
                        if group.delimiter() == Delimiter::Parenthesis
                );
                if !call_group {
                    field_accesses.insert(field.to_string());
                }
            }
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
                enum_variants.insert((owner.to_string(), variant.to_string()));
            }
        }
    }
}

fn flatten_tokens(tokens: TokenStream, out: &mut Vec<TokenTree>) {
    for token in tokens {
        match token {
            TokenTree::Group(group) => flatten_tokens(group.stream(), out),
            other => out.push(other),
        }
    }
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

/// `(struct name, field name)` pairs for every public field of every public
/// struct in a config module file.
fn config_fields(file: &str, content: &str) -> Vec<(String, String)> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
    let mut visitor = ConfigFieldVisitor::default();
    visitor.visit_file(&parsed);
    visitor.fields
}

#[derive(Default)]
struct ConfigFieldVisitor {
    current_struct: Option<String>,
    fields: Vec<(String, String)>,
}

impl<'ast> Visit<'ast> for ConfigFieldVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.ident == "tests" || attrs_are_test_only(&item.attrs) {
            return;
        }
        self.current_struct = None;
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        if matches!(item.vis, syn::Visibility::Public(_)) {
            let previous = self.current_struct.take();
            self.current_struct = Some(item.ident.to_string());
            syn::visit::visit_item_struct(self, item);
            self.current_struct = previous;
        } else {
            syn::visit::visit_item_struct(self, item);
        }
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if matches!(field.vis, syn::Visibility::Public(_)) && !attrs_are_test_only(&field.attrs) {
            if let (Some(struct_name), Some(field_name)) =
                (&self.current_struct, field.ident.as_ref())
            {
                self.fields
                    .push((struct_name.clone(), field_name.to_string()));
            }
        }
        syn::visit::visit_field(self, field);
    }
}

/// `(enum name, variant name)` pairs for every variant of every public enum
/// in a config module file.
fn config_enum_variants(file: &str, content: &str) -> Vec<(String, String)> {
    let parsed = syn::parse_file(content)
        .unwrap_or_else(|error| panic!("failed to parse {file} as Rust syntax: {error}"));
    let mut visitor = ConfigEnumVisitor::default();
    visitor.visit_file(&parsed);
    visitor.variants
}

#[derive(Default)]
struct ConfigEnumVisitor {
    variants: Vec<(String, String)>,
}

impl<'ast> Visit<'ast> for ConfigEnumVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.ident == "tests" || attrs_are_test_only(&item.attrs) {
            return;
        }
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if attrs_are_test_only(&item.attrs) {
            return;
        }
        if matches!(item.vis, syn::Visibility::Public(_)) {
            let enum_name = item.ident.to_string();
            for variant in &item.variants {
                if attrs_are_test_only(&variant.attrs) {
                    continue;
                }
                self.variants
                    .push((enum_name.clone(), variant.ident.to_string()));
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
