use super::*;
use crate::config::{AppRegistrationEntry, RelayTypeConfig};
use std::collections::HashMap;

/// Truth table for the TURN-without-TLS startup warning: it fires exactly
/// when the server brokers WebRTC (`turn.enabled`) without an effective
/// built-in TLS listener. Configuration alone must not hide the warning
/// when the binary was compiled without the `tls` feature.
#[test]
fn signaling_tls_warning_fires_only_for_turn_without_tls() {
    let cases = [
        (false, false, false, false),
        (false, true, false, false),
        (true, false, false, true),
        (true, true, false, true),
        (true, true, true, false),
    ];
    for (turn_enabled, tls_enabled, tls_feature_compiled, expected) in cases {
        let mut config = Config::default();
        config.turn.enabled = turn_enabled;
        config.security.transport.tls.enabled = tls_enabled;
        assert_eq!(
            turn_enabled && !built_in_tls_active(&config, tls_feature_compiled),
            expected,
            "turn.enabled={turn_enabled}, tls.enabled={tls_enabled}, \
             tls_feature_compiled={tls_feature_compiled}"
        );
    }
}

/// Truth table for the optional-token-binding-without-TLS startup
/// warning: it fires exactly when binding is enabled but optional while no
/// effective built-in TLS listener exists — the only combination where
/// proofs degrade to replay ordering without authentication.
#[test]
fn unauthenticated_token_binding_warning_fires_only_for_optional_binding_without_tls() {
    let cases = [
        // (binding_enabled, binding_required, tls_enabled, tls_feature_compiled, expected)
        (false, false, false, false, false),
        (false, true, false, true, false),
        (true, true, false, false, false),
        (true, true, true, true, false),
        (true, false, false, false, true),
        (true, false, false, true, true),
        (true, false, true, true, false),
    ];
    for (binding_enabled, binding_required, tls_enabled, tls_feature_compiled, expected) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = binding_enabled;
        config.security.transport.token_binding.required = binding_required;
        config.security.transport.tls.enabled = tls_enabled;
        assert_eq!(
            should_warn_unauthenticated_token_binding_with(&config, tls_feature_compiled),
            expected,
            "binding.enabled={binding_enabled}, binding.required={binding_required}, \
             tls.enabled={tls_enabled}, tls_feature_compiled={tls_feature_compiled}"
        );
    }
}

/// Truth table for the all-liveness-disabled startup warning: it fires
/// exactly when all three independent dead-peer reaping mechanisms are
/// disabled together; each knob alone must stay warning-free.
#[test]
fn all_liveness_disabled_warning_fires_only_for_the_full_combination() {
    // (ping_timeout, idle_timeout_secs, server_ping_interval_secs, expected)
    let cases = [
        (30, 300, 10, false),
        (0, 300, 10, false),
        (30, 0, 10, false),
        (30, 300, 0, false),
        (0, 0, 10, false),
        (0, 300, 0, false),
        (30, 0, 0, false),
        (0, 0, 0, true),
    ];
    for (ping_timeout, idle_timeout_secs, server_ping_interval_secs, expected) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.ping_timeout = ping_timeout;
        config.websocket.idle_timeout_secs = idle_timeout_secs;
        config.websocket.server_ping_interval_secs = server_ping_interval_secs;
        assert_eq!(
            should_warn_all_liveness_disabled(&config),
            expected,
            "ping_timeout={ping_timeout}, idle_timeout_secs={idle_timeout_secs}, \
             server_ping_interval_secs={server_ping_interval_secs}"
        );
    }
}

/// Truth table for the security-posture startup warnings (#515): each
/// disabled gate contributes exactly one line naming it, and the secure
/// posture produces none.
#[test]
fn security_posture_warnings_name_exactly_the_disabled_gates() {
    // (allowlist_enforced, metrics_auth_required, expected gate names)
    let cases = [
        (true, true, Vec::new()),
        (false, true, vec!["App-ID allowlist"]),
        (true, false, vec!["Metrics endpoints"]),
        (false, false, vec!["App-ID allowlist", "Metrics endpoints"]),
    ];
    for (allowlist_enforced, metrics_auth_required, expected_gates) in cases {
        let mut config = Config::default();
        config.security.enforce_app_id_allowlist = allowlist_enforced;
        config.security.require_metrics_auth = metrics_auth_required;

        let warnings = security_posture_warnings(&config);
        assert_eq!(
            warnings.len(),
            expected_gates.len(),
            "allowlist_enforced={allowlist_enforced}, \
             metrics_auth_required={metrics_auth_required}: {warnings:?}"
        );
        for (warning, gate) in warnings.iter().zip(&expected_gates) {
            assert!(
                warning.contains(gate),
                "warning must name the disabled gate ({gate}): {warning}"
            );
        }
    }
}

#[cfg(not(feature = "tls"))]
#[test]
fn tls_enabled_is_rejected_when_the_binary_lacks_tls_support() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.tls.enabled = true;

    let error = validate_config_security(&config)
        .expect_err("a non-TLS binary must never accept an HTTPS configuration");
    assert!(error
        .to_string()
        .contains("compiled with the `tls` Cargo feature"));
}

#[cfg(not(feature = "tls"))]
#[test]
fn client_fingerprint_binding_is_rejected_without_tls_support() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.token_binding.enabled = true;
    config.security.transport.token_binding.required = true;
    config
        .security
        .transport
        .token_binding
        .require_client_fingerprint = true;

    let error = validate_config_security(&config)
        .expect_err("a binary without TLS cannot derive authenticated certificate identity");
    assert!(error.to_string().contains("requires active built-in TLS"));
}

#[test]
fn required_token_binding_cannot_be_disabled() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.token_binding.required = true;

    let error =
        validate_config_security(&config).expect_err("required token binding must not be disabled");
    assert!(error
        .to_string()
        .contains("requires security.transport.token_binding.enabled=true"));
}

#[test]
fn enabled_token_binding_rejects_reserved_non_v2_subprotocols() {
    for subprotocol in [
        "signalfish.tokenbinding.v1",
        "Signalfish.TokenBinding.V2",
        "signalfish.tokenbinding.v3",
    ] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.subprotocol = subprotocol.to_string();

        let error = validate_config_security(&config)
            .expect_err("reserved protocol versions must match the v2 wire contract");
        assert!(error.to_string().contains("reserved protocol namespace"));
        assert!(error.to_string().contains("signalfish.tokenbinding.v2"));
    }
}

#[test]
fn enabled_token_binding_rejects_whitespace_padded_subprotocols() {
    for subprotocol in [
        " example.game.token-binding",
        "example.game.token-binding ",
        " signalfish.tokenbinding.v2 ",
    ] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.subprotocol = subprotocol.to_string();

        let error = validate_config_security(&config)
            .expect_err("a padded subprotocol can never match a client offer");
        assert!(
            error.to_string().contains("leading or trailing whitespace"),
            "unexpected error for {subprotocol:?}: {error}"
        );
    }
}

#[test]
fn enabled_token_binding_rejects_invalid_subprotocol_tokens() {
    for subprotocol in [
        "game,binding",
        "game binding",
        "game\tbinding",
        "game\nbinding",
        "game\rbinding",
        "game\0binding",
        "game\u{7f}binding",
        "game.绑定",
        "game(binding)",
        "game<binding>",
        "game@binding",
        "game;binding",
        "game:binding",
        "game\\binding",
        "game\"binding",
        "game/binding",
        "game[binding]",
        "game?binding",
        "game=binding",
        "game{binding}",
    ] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.subprotocol = subprotocol.to_string();

        let error = validate_config_security(&config)
            .expect_err("WebSocket subprotocols must be HTTP tokens");
        assert!(
            error.to_string().contains("must be a valid HTTP token"),
            "unexpected error for {subprotocol:?}: {error}"
        );
        assert!(
            !error.to_string().contains(subprotocol),
            "invalid token must not be echoed into diagnostics: {subprotocol:?}"
        );
    }
}

// Regression #895: each Latin-1 code point exercises an admitted ASCII
// byte or a rejected control/separator/non-ASCII character in an alias.
#[test]
fn token_binding_subprotocol_admission_covers_every_byte_class() {
    const TOKEN_CHARACTERS: &str =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!#$%&'*+-.^_`|~";
    for byte in u8::MIN..=u8::MAX {
        let character = char::from(byte);
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.subprotocol = format!("game{character}binding");

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            TOKEN_CHARACTERS.contains(character),
            "wrong subprotocol admission for byte class {byte:#04x}: {result:?}"
        );
    }
}

#[test]
fn token_binding_subprotocol_alias_and_disabled_legacy_value_remain_compatible() {
    for (enabled, subprotocol) in [
        (true, "signalfish.tokenbinding.v2"),
        (true, "example.game.token-binding"),
        (true, "AZaz09!#$%&'*+-.^_`|~"),
        (false, "signalfish.tokenbinding.v1"),
        (false, "game,binding\n绑定"),
    ] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.token_binding.enabled = enabled;
        config.security.transport.token_binding.subprotocol = subprotocol.to_string();
        assert!(
            validate_config_security(&config).is_ok(),
            "enabled={enabled}, subprotocol={subprotocol}"
        );
    }
}

#[cfg(feature = "tls")]
#[test]
fn client_fingerprint_binding_accepts_optional_or_required_mtls() {
    for client_auth in [ClientAuthMode::Optional, ClientAuthMode::Require] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.transport.tls.enabled = true;
        config.security.transport.tls.certificate_path =
            Some("tests/fixtures/tls/cert.pem".to_string());
        config.security.transport.tls.private_key_path =
            Some("tests/fixtures/tls/key.pem".to_string());
        config.security.transport.tls.client_ca_cert_path =
            Some("tests/fixtures/tls/cert.pem".to_string());
        config.security.transport.tls.client_auth = client_auth;
        config.security.transport.token_binding.enabled = true;
        config.security.transport.token_binding.required = true;
        config
            .security
            .transport
            .token_binding
            .require_client_fingerprint = true;

        let result = validate_config_security(&config);
        assert!(
            result.is_ok(),
            "{client_auth:?} mTLS must support verified fingerprint binding: {result:?}"
        );
    }
}

#[cfg(feature = "tls")]
#[test]
fn client_fingerprint_binding_rejects_disabled_client_auth() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.tls.enabled = true;
    config.security.transport.tls.certificate_path =
        Some("tests/fixtures/tls/cert.pem".to_string());
    config.security.transport.tls.private_key_path = Some("tests/fixtures/tls/key.pem".to_string());
    config.security.transport.token_binding.enabled = true;
    config.security.transport.token_binding.required = true;
    config
        .security
        .transport
        .token_binding
        .require_client_fingerprint = true;

    let error = validate_config_security(&config)
        .expect_err("client-auth none cannot produce a peer certificate");
    assert!(error.to_string().contains("client_auth"));
}

#[test]
fn client_fingerprint_binding_requires_token_binding() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config
        .security
        .transport
        .token_binding
        .require_client_fingerprint = true;

    let error = validate_config_security(&config)
        .expect_err("fingerprint binding has no effect while token binding is disabled");
    assert!(error.to_string().contains("token_binding.enabled=true"));
}

#[test]
fn padded_metrics_auth_token_is_rejected_instead_of_admitted_but_unusable() {
    // Admission decides presence and strength on the trimmed token while
    // the metrics endpoint compares the raw string; a padded token would
    // be admitted and then strand every metrics request behind 401.
    let mut config = Config::default();
    config.security.require_metrics_auth = true;
    config.security.metrics_auth_token = Some("  abcdef0123456789abcdef0123456789  ".to_string());

    let error = validate_config_security(&config).expect_err(
        "Bearer clients cannot reliably present a padded token, so admission would strand \
         every metrics request behind 401",
    );
    assert!(
        error
            .to_string()
            .contains("must not carry leading or trailing whitespace"),
        "unexpected error: {error}"
    );

    config.security.metrics_auth_token = Some("abcdef0123456789abcdef0123456789".to_string());
    assert!(
        validate_config_security(&config).is_ok(),
        "the unpadded token is the real credential and must be admitted"
    );
}

fn origin_gate_config(secret: Option<&str>) -> Config {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.origin_gate.enabled = true;
    config.security.origin_gate.secret = secret.map(str::to_owned);
    config
}

#[test]
fn a_disabled_origin_gate_needs_no_secret() {
    let mut config = origin_gate_config(None);
    config.security.origin_gate.enabled = false;
    assert!(validate_config_security(&config).is_ok());
}

#[test]
fn a_client_ip_source_needs_the_enabled_gate() {
    let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
    config.security.origin_gate.client_ip_source =
        Some(crate::config::ClientIpSource::CloudfrontViewerAddress);
    assert!(validate_config_security(&config).is_ok());
    config.security.origin_gate.enabled = false;
    let error = validate_config_security(&config)
        .expect_err("a source without the gate must fail startup")
        .to_string();
    assert!(error.contains("client_ip_source"), "{error}");
}

#[test]
fn origin_gate_allowed_paths_must_be_request_paths() {
    let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
    config.security.origin_gate.allowed_paths = vec![
        "/v2/health".to_owned(),
        "/v2/ws".to_owned(),
        "/v3/ws".to_owned(),
    ];
    assert!(validate_config_security(&config).is_ok());
    for good in ["/", "/v2/ws", "/a%2Fb", "/a~b_c.d-e", "/a:b@c!$&'()*+,;="] {
        config.security.origin_gate.allowed_paths = vec![good.to_owned()];
        assert!(validate_config_security(&config).is_ok(), "{good:?}");
    }
    for bad in [
        "v2/ws",
        "",
        "/v2/ws?x=1",
        "/v2/ws#x",
        "/v2 ws",
        "/v2/\u{e9}",
        "/v2\\ws",
        "/v2/%",
        "/v2/%4",
        "/v2/%zz",
        "/v2/\"ws\"",
    ] {
        config.security.origin_gate.allowed_paths = vec![bad.to_owned()];
        let error = validate_config_security(&config)
            .expect_err("an unusable allowed path must fail startup")
            .to_string();
        assert!(error.contains("allowed_paths"), "{bad:?}: {error}");
    }
}

#[test]
fn an_empty_previous_origin_secret_means_none() {
    let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
    config.security.origin_gate.previous_secret = Some(String::new());
    assert!(validate_config_security(&config).is_ok());
}

#[test]
fn an_enabled_origin_gate_accepts_a_clean_secret() {
    let mut config = origin_gate_config(Some("abcdef0123456789abcdef0123456789"));
    config.security.origin_gate.previous_secret =
        Some("0123456789abcdef0123456789abcdef".to_owned());
    assert!(validate_config_security(&config).is_ok());
}

#[test]
fn an_enabled_origin_gate_refuses_an_unusable_secret_or_header() {
    let clean = "abcdef0123456789abcdef0123456789";
    let cases: [(&str, Config); 7] = [
        ("must be set", origin_gate_config(None)),
        ("must not be empty", origin_gate_config(Some("  "))),
        (
            "must not carry leading or trailing whitespace",
            origin_gate_config(Some(" abcdef0123456789abcdef0123456789")),
        ),
        (
            "visible ASCII",
            origin_gate_config(Some("abcdef0123456789\u{e9}bcdef0123456789")),
        ),
        (
            "visible ASCII",
            origin_gate_config(Some("abcdef0123456789\tabcdef0123456789")),
        ),
        ("valid HTTP header name", {
            let mut config = origin_gate_config(Some(clean));
            config.security.origin_gate.header = "x origin".to_owned();
            config
        }),
        ("previous_secret must not carry", {
            let mut config = origin_gate_config(Some(clean));
            config.security.origin_gate.previous_secret = Some(format!("{clean}\n"));
            config
        }),
    ];
    for (expected, config) in cases {
        let error = validate_config_security(&config)
            .expect_err("an unusable origin gate must fail startup")
            .to_string();
        assert!(
            error.contains(expected),
            "expected {expected:?} in: {error}"
        );
    }
}

#[cfg(feature = "tls")]
fn base_tls_config() -> Config {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.tls.enabled = true;
    config.security.transport.tls.certificate_path =
        Some("tests/fixtures/tls/cert.pem".to_string());
    config.security.transport.tls.private_key_path = Some("tests/fixtures/tls/key.pem".to_string());
    config
}

#[cfg(feature = "tls")]
#[test]
fn padded_tls_paths_are_rejected_so_admission_checks_the_loaded_file() {
    // Validation checked the trimmed path while the TLS loader reads the
    // configured path verbatim; a padded path would pass admission and
    // then fail startup against a file admission never verified.
    let mut config = base_tls_config();
    config.security.transport.tls.certificate_path =
        Some(" tests/fixtures/tls/cert.pem ".to_string());
    let error = validate_config_security(&config)
        .expect_err("a padded certificate path would dodge the existence check");
    assert!(
        error
            .to_string()
            .contains("must not carry leading or trailing whitespace"),
        "unexpected error: {error}"
    );

    let mut config = base_tls_config();
    config.security.transport.tls.private_key_path =
        Some(" tests/fixtures/tls/key.pem ".to_string());
    let error = validate_config_security(&config)
        .expect_err("a padded private-key path would dodge the existence check");
    assert!(
        error
            .to_string()
            .contains("must not carry leading or trailing whitespace"),
        "unexpected error: {error}"
    );

    let mut config = base_tls_config();
    config.security.transport.tls.client_auth = ClientAuthMode::Optional;
    config.security.transport.tls.client_ca_cert_path =
        Some(" tests/fixtures/tls/cert.pem ".to_string());
    let error = validate_config_security(&config)
        .expect_err("a padded CA path would dodge the existence check");
    assert!(
        error
            .to_string()
            .contains("must not carry leading or trailing whitespace"),
        "unexpected error: {error}"
    );
}

#[test]
fn core_runtimes_need_unix_and_their_cargo_feature() {
    for (compiled, unix) in [(false, false), (false, true), (true, false), (true, true)] {
        assert_eq!(core_runtimes_error(false, compiled, unix), None);
    }
    assert_eq!(core_runtimes_error(true, true, true), None);
    let not_compiled = core_runtimes_error(true, false, true).expect("no feature");
    assert!(not_compiled.contains("`core-runtimes`"), "{not_compiled}");
    let not_unix = core_runtimes_error(true, true, false).expect("not Unix");
    assert!(not_unix.contains("requires a Unix system"), "{not_unix}");

    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.server.core_runtimes = true;
    let result = validate_config_security(&config).map_err(|error| error.to_string());
    let expected = core_runtimes_error(true, cfg!(feature = "core-runtimes"), cfg!(unix));
    assert_eq!(result.err().as_deref(), expected);
}

#[test]
fn aws_lc_rs_needs_its_cargo_feature_and_ring_never_does() {
    // #2041: the predicate itself, in both build modes.
    assert_eq!(crypto_provider_error(TlsCryptoProvider::Ring, false), None);
    assert_eq!(crypto_provider_error(TlsCryptoProvider::Ring, true), None);
    assert_eq!(
        crypto_provider_error(TlsCryptoProvider::AwsLcRs, true),
        None
    );
    let error = crypto_provider_error(TlsCryptoProvider::AwsLcRs, false)
        .expect("aws-lc-rs without its feature must be refused");
    assert!(error.contains("`tls-aws-lc-rs` Cargo feature"), "{error}");
}

#[cfg(feature = "tls")]
#[test]
fn startup_refuses_aws_lc_rs_only_when_the_binary_lacks_it() {
    let mut config = base_tls_config();
    config.security.transport.tls.crypto_provider = TlsCryptoProvider::AwsLcRs;
    let result = validate_config_security(&config);
    if cfg!(feature = "tls-aws-lc-rs") {
        assert!(result.is_ok(), "aws-lc-rs is compiled in: {result:?}");
    } else {
        let error = result.expect_err("aws-lc-rs is not compiled in");
        assert!(
            error.to_string().contains("`tls-aws-lc-rs` Cargo feature"),
            "unexpected error: {error}"
        );
    }
}

#[cfg(feature = "tls")]
#[test]
fn client_ca_bundle_is_rejected_when_client_auth_is_none() {
    // client_auth none never loads the CA bundle, so a configured path is
    // dead security config: the operator believes a trust anchor is pinned.
    let mut config = base_tls_config();
    config.security.transport.tls.client_ca_cert_path =
        Some("tests/fixtures/tls/cert.pem".to_string());

    let error = validate_config_security(&config)
        .expect_err("a CA bundle under client_auth none would never be loaded or enforced");
    assert!(
        error
            .to_string()
            .contains("client_ca_cert_path is configured but client_auth is none"),
        "unexpected error: {error}"
    );

    config.security.transport.tls.client_ca_cert_path = None;
    assert!(
        validate_config_security(&config).is_ok(),
        "client_auth none without a CA path stays valid"
    );
}

#[test]
fn relay_labels_must_stay_blank_free_log_safe_and_bounded() {
    // Relay labels are echoed verbatim into room/peer protocol metadata;
    // an absurd label could push every room-state payload past the
    // outbound frame cap and disconnect recipients, so they are admitted
    // under the same log-safe grammar as app IDs.
    let oversized = "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1);
    let cases: &[(&str, RelayTypeConfig, &str)] = &[
        (
            "blank default label",
            RelayTypeConfig {
                default_relay_type: "   ".to_string(),
                ..RelayTypeConfig::default()
            },
            "must not be blank",
        ),
        (
            "control-character default label",
            RelayTypeConfig {
                default_relay_type: "matchbox\n".to_string(),
                ..RelayTypeConfig::default()
            },
            "control characters or exceeds",
        ),
        (
            "oversized default label",
            RelayTypeConfig {
                default_relay_type: oversized.clone(),
                ..RelayTypeConfig::default()
            },
            "control characters or exceeds",
        ),
        (
            "control-character mapping label",
            RelayTypeConfig {
                game_relay_mappings: HashMap::from([(
                    "Chess".to_string(),
                    "unity\nnetcode".to_string(),
                )]),
                ..RelayTypeConfig::default()
            },
            "control characters or exceeds",
        ),
        (
            "control-character game key",
            RelayTypeConfig {
                game_relay_mappings: HashMap::from([(
                    "Chess\n".to_string(),
                    "unity_netcode".to_string(),
                )]),
                ..RelayTypeConfig::default()
            },
            "game key with control characters or exceeding",
        ),
        (
            "blank game key",
            RelayTypeConfig {
                game_relay_mappings: HashMap::from([(
                    "   ".to_string(),
                    "unity_netcode".to_string(),
                )]),
                ..RelayTypeConfig::default()
            },
            "blank game key",
        ),
    ];
    for (description, relay, expected_fragment) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.relay_types = relay.clone();

        let Err(error) = validate_config_security(&config) else {
            panic!("{description}: must be rejected at admission");
        };
        assert!(
            error.to_string().contains(expected_fragment),
            "{description}: expected {expected_fragment:?}, got {error}"
        );
    }

    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.relay_types = RelayTypeConfig {
        default_relay_type: "matchbox".to_string(),
        game_relay_mappings: HashMap::from([("Chess".to_string(), "unity_netcode".to_string())]),
    };
    assert!(
        validate_config_security(&config).is_ok(),
        "log-safe relay labels must be admitted"
    );
}

#[test]
fn client_fingerprint_binding_requires_mandatory_subprotocol() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.token_binding.enabled = true;
    config
        .security
        .transport
        .token_binding
        .require_client_fingerprint = true;

    let error = validate_config_security(&config)
        .expect_err("a client must not opt out of configured fingerprint binding");
    assert!(error.to_string().contains("token_binding.required=true"));
    assert!(error.to_string().contains("omitting the subprotocol"));
}

/// The warning predicate must not be affected by unrelated security knobs.
#[test]
fn signaling_tls_warning_ignores_unrelated_settings() {
    let mut config = Config::default();
    config.turn.enabled = true;
    config.security.enforce_app_id_allowlist = false;
    config.security.require_metrics_auth = false;
    config.security.transport.token_binding.enabled = true;
    assert!(should_warn_missing_signaling_tls(&config));
}

#[test]
fn metrics_auth_rejects_whitespace_only_token() {
    let mut config = Config::default();
    config.security.require_metrics_auth = true;
    config.security.metrics_auth_token = Some(" \t\n".to_string());

    let err = validate_config_security(&config)
        .expect_err("whitespace-only metrics token is not configured credentials");
    assert!(
        err.to_string()
            .contains("Metrics authentication is enabled but no credentials are configured"),
        "error must explain the missing metrics credentials: {err}"
    );
}

/// A zero `max_message_size` is contradictory dead config (every frame
/// rejected, zero transport cap derived on the upgrade) and must fail
/// startup with a diagnostic that names THIS knob — not a downstream
/// consequence like the signal-cap comparison.
#[test]
fn zero_max_message_size_is_rejected_with_a_direct_diagnostic() {
    let mut config = Config::default();
    // Quiet the unrelated metrics-credentials check so the failure below
    // can only come from the knob under test.
    config.security.require_metrics_auth = false;
    config.security.max_message_size = 0;

    let err = validate_config_security(&config)
        .expect_err("max_message_size = 0 must be rejected at startup");
    assert!(
        err.to_string()
            .contains("security.max_message_size must be greater than 0"),
        "error must name security.max_message_size directly: {err}"
    );
}

/// The peer-metadata cap shares the Signal cap's admission shape (#524):
/// dead-config and roster-aggregate rejections must fire at startup with
/// diagnostics that name the contradictory pairing.
#[test]
fn connection_info_cap_rejects_dead_and_roster_busting_configurations() {
    // Dead config: a cap the inbound frame limit rejects first.
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.max_message_size = 4096;
    config.security.max_signal_bytes = 4096;
    config.security.max_connection_info_bytes = 4097;
    let err = validate_config_security(&config)
        .expect_err("a connection-info cap above the frame cap can never take effect");
    assert!(
        err.to_string().contains(
            "security.max_connection_info_bytes (4097) must not exceed \
             security.max_message_size",
        ),
        "error must name the dead cap: {err}"
    );

    // Roster-aggregate config: a full roster of cap-sized entries would
    // produce a GameStarting payload past the outbound cap, closing
    // every recipient. (The dead-config rule above already binds the
    // entry cap under the frame cap, so this rule only bites when the
    // operator also lowers the outbound cap.)
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.max_outbound_message_size = 2 * 1024 * 1024;
    config.security.max_connection_info_bytes = 65_536;
    let err = validate_config_security(&config)
        .expect_err("65536-byte entries x the 128-player ceiling must exceed a 2 MiB outbound cap");
    assert!(
        err.to_string()
            .contains("can produce a roster payload of 8388608 bytes"),
        "error must state the aggregate it rejects: {err}"
    );
}

/// Per-encoding game-data size ceilings (issue #634): dead caps (zero,
/// above the frame cap, an empty block) fail startup validation; a
/// well-formed block passes and keeps every unlisted encoding on the
/// frame cap.
#[test]
fn game_data_byte_caps_reject_dead_configurations() {
    struct Case {
        name: &'static str,
        limits: crate::config::GameDataBytesLimits,
        expected: &'static str,
    }

    let cases = [
        Case {
            name: "zero rkyv cap",
            limits: crate::config::GameDataBytesLimits {
                rkyv: Some(0),
                ..Default::default()
            },
            expected: "security.max_game_data_bytes.rkyv must be greater than 0",
        },
        Case {
            name: "zero protobuf cap",
            limits: crate::config::GameDataBytesLimits {
                protobuf: Some(0),
                ..Default::default()
            },
            expected: "security.max_game_data_bytes.protobuf must be greater than 0",
        },
        Case {
            name: "cap above the frame cap can never take effect",
            limits: crate::config::GameDataBytesLimits {
                rkyv: Some(4097),
                ..Default::default()
            },
            expected: "security.max_game_data_bytes.rkyv (4097) must not exceed \
                       security.max_message_size (4096)",
        },
        Case {
            name: "block without any configured cap",
            limits: crate::config::GameDataBytesLimits::default(),
            expected: "security.max_game_data_bytes configures no encoding cap",
        },
    ];

    for case in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_message_size = 4096;
        config.security.max_signal_bytes = 4096;
        config.security.max_connection_info_bytes = 4096;
        config.security.max_game_data_bytes = Some(case.limits);

        let error = match validate_config_security(&config) {
            Ok(()) => panic!("{} must fail startup validation", case.name),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(case.expected),
            "{}: expected `{}`, got `{error}`",
            case.name,
            case.expected
        );
    }

    // The healthy shape: caps under the frame cap validate cleanly.
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.max_message_size = 4096;
    config.security.max_signal_bytes = 4096;
    config.security.max_connection_info_bytes = 4096;
    config.security.max_game_data_bytes = Some(crate::config::GameDataBytesLimits {
        json: Some(4096),
        rkyv: Some(16),
        protobuf: Some(16),
        ..Default::default()
    });
    validate_config_security(&config)
        .expect("caps at or under the frame cap are valid configuration");
}

/// The relay byte budget shares the other rate budgets' admission shape
/// (#519): zero is rejected on the production config path.
#[test]
fn zero_relay_byte_budget_is_rejected_on_the_config_path() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.rate_limit.max_relay_bytes = 0;

    let err = validate_config_security(&config)
        .expect_err("a zero relay budget rejects every game-data frame");
    assert!(
        err.to_string()
            .contains("rate_limit.max_relay_bytes must be greater than 0"),
        "error must name the zero relay budget: {err}"
    );
}

/// The per-room aggregate ceiling shares the sender budget's admission
/// shape (#530): zero is rejected on the production config path.
#[test]
fn zero_room_relay_byte_ceiling_is_rejected_on_the_config_path() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.rate_limit.max_room_relay_bytes = 0;

    let err = validate_config_security(&config)
        .expect_err("a zero room ceiling rejects every game-data frame in every room");
    assert!(
        err.to_string()
            .contains("rate_limit.max_room_relay_bytes must be greater than 0"),
        "error must name the zero room ceiling: {err}"
    );
}

/// A per-app relay budget override shares the global budget's admission
/// shape (#530): zero is rejected on the production config path.
#[test]
fn zero_per_app_relay_budget_override_is_rejected_on_the_config_path() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.allowed_apps = vec![AppRegistrationEntry {
        app_id: "trial-tier".to_string(),
        app_name: "Trial Tier".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: Some(0),
        require_connect_token: None,
    }];

    let err = validate_config_security(&config)
        .expect_err("a zero per-app relay override rejects every game-data frame for the app");
    assert!(
        err.to_string()
            .contains("security.allowed_apps[0].max_relay_bytes must be greater than 0"),
        "error must name the zero per-app override with its index: {err}"
    );
}

#[test]
fn allowed_apps_reject_blank_required_fields_with_indexed_errors() {
    let cases: [(&str, fn(&mut AppRegistrationEntry)); 2] = [
        ("app_id", |app| app.app_id = " ".to_string()),
        ("app_name", |app| app.app_name = "\n".to_string()),
    ];

    for (field, mutate) in cases {
        let mut app = AppRegistrationEntry {
            app_id: "game".to_string(),
            app_name: "Game".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        };
        mutate(&mut app);

        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.allowed_apps = vec![
            AppRegistrationEntry {
                app_id: "valid".to_string(),
                app_name: "Valid".to_string(),
                max_rooms: None,
                max_players_per_room: None,
                rate_limit_per_minute: None,
                max_relay_bytes: None,
                require_connect_token: None,
            },
            app,
        ];

        let err =
            validate_config_security(&config).expect_err("blank allowed app fields are rejected");
        let expected = format!("security.allowed_apps[1].{field}");
        assert!(
            err.to_string().contains(&expected),
            "error must point at the blank field {expected}: {err}"
        );
    }
}

#[test]
fn allowed_apps_reject_duplicate_public_ids_before_policy_construction() {
    let entry = AppRegistrationEntry {
        app_id: "duplicate".to_string(),
        app_name: "First".to_string(),
        max_rooms: Some(1),
        max_players_per_room: Some(2),
        rate_limit_per_minute: Some(3),
        max_relay_bytes: None,
        require_connect_token: None,
    };
    let mut conflicting = entry.clone();
    conflicting.app_name = "Conflicting".to_string();
    conflicting.max_rooms = Some(99);

    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.allowed_apps = vec![entry, conflicting];

    let error = validate_config_security(&config)
        .expect_err("duplicate public app IDs must not use last-entry-wins semantics");
    assert!(error.to_string().contains("allowed_apps[1].app_id"));
    assert!(error.to_string().contains("duplicates an earlier entry"));
}

/// Allowlist IDs are echoed into logs and metrics labels; a control
/// character or oversized byte string would poison that surface, so the
/// shared validator refuses such an entry before policy construction.
#[test]
fn allowed_apps_reject_log_unsafe_ids_with_indexed_errors() {
    let cases: [(&str, fn(&mut AppRegistrationEntry)); 2] = [
        ("contains control characters", |app| {
            app.app_id = "game\n".to_string();
        }),
        ("exceeds", |app| {
            app.app_id = "a".repeat(crate::auth::MAX_APP_ID_LENGTH + 1);
        }),
    ];

    for (expected, mutate) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.allowed_apps = vec![AppRegistrationEntry {
            app_id: "game".to_string(),
            app_name: "Game".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        }];
        let mut unsafe_app = AppRegistrationEntry {
            app_id: "probe".to_string(),
            app_name: "Probe".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        };
        mutate(&mut unsafe_app);
        config.security.allowed_apps.push(unsafe_app);

        let err = validate_config_security(&config)
            .expect_err("log-unsafe allowlist IDs are rejected at startup");
        let message = err.to_string();
        assert!(
            message.contains("security.allowed_apps[1].app_id") && message.contains(expected),
            "error must name the log-unsafe ID at index 1 ({expected}): {err}"
        );
    }
}

#[test]
fn room_code_frame_limits_keep_exact_envelope_boundaries() {
    let empty_join = serde_json::json!({"type":"JoinRoom","data":{
        "game_name":"g","room_code":"","player_name":"p"
    }});
    let parsed: crate::protocol::ClientMessage =
        serde_json::from_value(empty_join.clone()).unwrap();
    assert!(matches!(
        parsed,
        crate::protocol::ClientMessage::JoinRoom { .. }
    ));
    assert_eq!(empty_join.to_string().len(), MIN_JOIN_ROOM_ENVELOPE_BYTES);
    let relay_types = RelayTypeConfig::default();
    let defaults = super::super::ProtocolConfig::default();
    let outbound_envelope = serde_json::to_vec(&reserved_room_joined_envelope(
        3,
        &relay_types.default_relay_type,
        true,
        defaults.max_players_limit,
        defaults.enable_compact_game_data,
        defaults.enable_game_data_codecs,
    ))
    .unwrap()
    .len();
    for (name, inbound, outbound, length, accepted) in [
        (
            "inbound exact",
            100,
            1000,
            100 - MIN_JOIN_ROOM_ENVELOPE_BYTES,
            true,
        ),
        (
            "inbound one over",
            100,
            1000,
            101 - MIN_JOIN_ROOM_ENVELOPE_BYTES,
            false,
        ),
        ("outbound exact", 1000, outbound_envelope + 10, 10, true),
        ("outbound one over", 1000, outbound_envelope + 10, 11, false),
        ("inbound smaller than envelope", 1, 1000, 1, false),
        ("outbound smaller than envelope", 1000, 1, 1, false),
        (
            "impossible allocation",
            usize::MAX,
            usize::MAX,
            usize::MAX,
            false,
        ),
    ] {
        let protocol = super::super::ProtocolConfig {
            room_code_length: length,
            ..Default::default()
        };
        let result =
            validate_room_code_frame_limits(&protocol, inbound, outbound, &relay_types, true);
        assert_eq!(result.is_ok(), accepted, "{name}: {result:?}");
    }
}

#[test]
fn room_code_frame_limits_reserve_authority_disabled_and_capacity_widths() {
    let relay = RelayTypeConfig::default();
    /*
       Compact game data and codecs are on by default (#2049, #2051), so
       each v3 envelope also reserves the widest sender index and codec
       profile (59 bytes).
    */
    for (capacity, envelope) in [
        (1, 624),
        (9, 624),
        (10, 625),
        (99, 625),
        (100, 626),
        (255, 626),
    ] {
        let protocol = super::super::ProtocolConfig {
            min_protocol_version: 3,
            max_players_limit: capacity,
            room_code_length: 10,
            ..Default::default()
        };
        assert!(
            validate_room_code_frame_limits(&protocol, 1000, envelope + 9, &relay, true).is_err(),
            "authority-disabled capacity {capacity} cannot fit below its envelope"
        );
        assert!(
            validate_room_code_frame_limits(&protocol, 1000, envelope + 10, &relay, true).is_ok(),
            "authority-disabled capacity {capacity} fits at its envelope"
        );
    }
}

#[test]
fn room_code_frame_limits_cover_each_version_and_reconnection_policy() {
    let relay = RelayTypeConfig::default();
    /*
       Compact game data and codecs are on by default (#2049, #2051): each
       v3 envelope also reserves the widest sender index and codec
       profile. V2 never carries them.
    */
    for (version, reconnect, envelope) in [
        (2, false, 486),
        (2, true, 486),
        (3, false, 566),
        (3, true, 626),
    ] {
        let protocol = super::super::ProtocolConfig {
            min_protocol_version: version,
            max_protocol_version: version,
            room_code_length: 10,
            ..Default::default()
        };
        let message = serde_json::to_value(reserved_room_joined_envelope(
            version,
            &relay.default_relay_type,
            reconnect,
            protocol.max_players_limit,
            protocol.enable_compact_game_data,
            protocol.enable_game_data_codecs,
        ))
        .unwrap();
        let data = &message["data"];
        let player = &data["current_players"][0];
        assert_eq!(player.get("connected_at").is_some(), version == 2);
        assert_eq!(player.get("sender_index").is_some(), version == 3);
        assert_eq!(player.get("game_data_codecs").is_some(), version == 3);
        assert_eq!(player.get("game_data_format").is_some(), version == 3);
        assert_eq!(player.get("epoch").is_some(), version == 3);
        assert_eq!(player.get("seq").is_some(), version == 3);
        assert_eq!(
            data.get("reconnection_token").is_some(),
            version == 3 && reconnect
        );
        assert_eq!(data["relay_type"], "matchbox");
        assert_eq!(data["supports_authority"], false);
        assert_eq!(data["is_authority"], false);
        assert_eq!(player["is_authority"], false);
        assert_eq!(data["max_players"], 128);
        assert_eq!(data["lobby_state"], "finalized");
        assert_eq!(
            message.to_string().len(),
            envelope,
            "v{version}, reconnect={reconnect}"
        );
        assert!(
            validate_room_code_frame_limits(&protocol, 1000, envelope + 10, &relay, reconnect)
                .is_ok()
        );
        assert!(
            validate_room_code_frame_limits(&protocol, 1000, envelope + 9, &relay, reconnect)
                .is_err()
        );
    }

    /*
       Mixed deployments must reserve both wire shapes. Without a v3
       token or compact frames, the v2 timestamp makes its mandatory
       envelope larger. With compact frames and codecs on (the default),
       the v3 sender index and codec profile make the v3 envelope larger.
       Compact off turns the codec switch off too, as the loader does.
    */
    let protocol = super::super::ProtocolConfig {
        room_code_length: 10,
        enable_compact_game_data: false,
        enable_game_data_codecs: false,
        ..Default::default()
    };
    assert!(validate_room_code_frame_limits(&protocol, 1000, 491, &relay, false).is_err());
    assert!(validate_room_code_frame_limits(&protocol, 1000, 496, &relay, false).is_ok());
    let protocol = super::super::ProtocolConfig {
        room_code_length: 10,
        ..Default::default()
    };
    assert!(validate_room_code_frame_limits(&protocol, 1000, 575, &relay, false).is_err());
    assert!(validate_room_code_frame_limits(&protocol, 1000, 576, &relay, false).is_ok());
}

#[test]
fn compact_room_joined_reservation_counts_the_widest_sender_index() {
    /*
       A compact v3 recipient's roster carries `sender_index` (#2049).
       The reservation must count its widest value when the switch is on,
       and keep the old size when it is off.
    */
    let relay = RelayTypeConfig::default();
    // Codecs off: this test measures the compact switch alone.
    let base = super::super::ProtocolConfig {
        room_code_length: 6,
        min_protocol_version: 3,
        enable_game_data_codecs: false,
        ..Default::default()
    };
    let envelope = serde_json::to_vec(&reserved_room_joined_envelope(
        3,
        &relay.default_relay_type,
        true,
        base.max_players_limit,
        false,
        false,
    ))
    .unwrap()
    .len();
    let index_width = r#","sender_index":4294967295"#.len();
    for (compact, cap, accepted) in [
        (false, envelope + 6, true),
        (false, envelope + 5, false),
        (true, envelope + 6, false),
        (true, envelope + index_width + 5, false),
        (true, envelope + index_width + 6, true),
    ] {
        let protocol = super::super::ProtocolConfig {
            enable_compact_game_data: compact,
            ..base.clone()
        };
        assert_eq!(
            validate_room_code_frame_limits(&protocol, 1000, cap, &relay, true).is_ok(),
            accepted,
            "compact={compact} cap={cap}"
        );
    }
}

#[test]
fn room_code_frame_limits_measure_configured_labels_as_escaped_json() {
    let protocol = super::super::ProtocolConfig {
        room_code_length: 10,
        min_protocol_version: 3,
        ..Default::default()
    };
    /*
       This 8-byte label expands to 12 JSON bytes: quotes and backslashes
       each need escaping. It is legal under the relay-label policy.
    */
    let escaped_label = "a\"b\\c\"d\\";
    assert_eq!(escaped_label.len(), 8);
    let mut relay = RelayTypeConfig::default();
    relay
        .game_relay_mappings
        .insert("g".to_string(), escaped_label.to_string());
    validate_relay_labels(&relay).unwrap();
    // The default compact and codec switches (#2049, #2051) add the
    // 26-byte sender index and the 59-byte codec profile.
    assert!(validate_room_code_frame_limits(&protocol, 1000, 636, &relay, true).is_err());
    assert!(validate_room_code_frame_limits(&protocol, 1000, 640, &relay, true).is_ok());
    relay.default_relay_type = escaped_label.to_string();
    relay.game_relay_mappings.clear();
    assert!(validate_room_code_frame_limits(&protocol, 1000, 639, &relay, true).is_err());
    assert!(validate_room_code_frame_limits(&protocol, 1000, 640, &relay, true).is_ok());
}

#[test]
fn loaded_config_rejects_generated_code_that_exceeds_outbound_envelope() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.max_message_size = 500;
    config.security.max_outbound_message_size = 756;
    config.security.max_signal_bytes = 1;
    config.security.max_connection_info_bytes = 1;
    config.protocol.max_players_limit = 2;
    config.server.default_max_players = 2;
    config.protocol.room_code_length = 338;
    let error = validate_config_security(&config).expect_err("reply envelope cannot fit");
    assert!(
        error.to_string().contains("protocol.room_code_length"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("security.max_outbound_message_size"),
        "{error}"
    );
}

#[test]
fn room_code_generation_config_rejects_unjoinable_codes() {
    struct Case {
        name: &'static str,
        length: usize,
        prefix: Option<&'static str>,
        expected: &'static str,
    }

    let cases = [
        Case {
            name: "code exceeds inbound frame",
            length: 65_537,
            prefix: None,
            expected: "protocol.room_code_length",
        },
        Case {
            name: "no space for inbound envelope",
            length: 65_536,
            prefix: Some("EU"),
            expected: "protocol.room_code_length",
        },
        Case {
            name: "impossible allocation",
            length: usize::MAX,
            prefix: None,
            expected: "protocol.room_code_length",
        },
        Case {
            name: "zero total length",
            length: 0,
            prefix: None,
            expected: "protocol.room_code_length must be greater than 0",
        },
        Case {
            name: "blank configured prefix",
            length: 6,
            prefix: Some(" \t"),
            expected: "server.room_code_prefix must not be blank",
        },
        Case {
            name: "punctuation in prefix",
            length: 6,
            prefix: Some("EU-"),
            expected: "server.room_code_prefix must contain only ASCII alphanumeric",
        },
        Case {
            name: "non-ASCII prefix",
            length: 6,
            prefix: Some("ÉU"),
            expected: "server.room_code_prefix must contain only ASCII alphanumeric",
        },
        Case {
            name: "prefix consumes entire code",
            length: 6,
            prefix: Some("ABCDEF"),
            expected: "server.room_code_prefix must be shorter than protocol.room_code_length",
        },
        Case {
            name: "prefix exceeds code",
            length: 6,
            prefix: Some("ABCDEFG"),
            expected: "server.room_code_prefix must be shorter than protocol.room_code_length",
        },
    ];

    for case in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.protocol.room_code_length = case.length;
        config.server.room_code_prefix = case.prefix.map(ToString::to_string);

        let error = match validate_config_security(&config) {
            Ok(()) => panic!("{} must fail startup validation", case.name),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(case.expected),
            "{}: expected `{}`, got `{error}`",
            case.name,
            case.expected
        );
    }
}

/// Startup requires a positive room-maintenance cadence.
#[test]
fn zero_room_cleanup_interval_is_rejected() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.server.room_cleanup_interval = 0;

    let err =
        validate_config_security(&config).expect_err("zero room_cleanup_interval must be rejected");
    assert!(
        err.to_string().contains("server.room_cleanup_interval"),
        "error must name the offending field: {err}"
    );
}

/// Startup requires a positive rate-limit accounting window.
#[test]
fn zero_rate_limit_time_window_is_rejected() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.rate_limit.time_window = 0;

    let err = validate_config_security(&config)
        .expect_err("zero rate_limit.time_window must be rejected");
    assert!(
        err.to_string().contains("rate_limit.time_window"),
        "error must name the offending field: {err}"
    );
}

/// A zero `server.reconnection_window` is rejected (#431): every token is
/// issued already expired and every reconnect-eligibility deadline is
/// already past, so reconnection is silently dead while
/// `enable_reconnection` reads true. Deliberate disable has a dedicated
/// switch (`server.enable_reconnection=false`), so zero has no meaning.
#[test]
fn zero_reconnection_window_is_rejected() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.server.reconnection_window = 0;

    let err =
        validate_config_security(&config).expect_err("zero reconnection_window must be rejected");
    let err = err.to_string();
    assert!(
        err.contains("server.reconnection_window"),
        "error must name the offending field: {err}"
    );
    assert!(
        err.contains("enable_reconnection"),
        "error must point at the dedicated off switch: {err}"
    );
}

/// Zero-valued total-rejection caps fail startup with a diagnostic that
/// names the offending knob and states the consequence (#430). Each cap
/// below shares one failure shape: a configured `0` silently rejects
/// EVERY registration, room creation, join, or signal while reading like
/// the conventional "unlimited" value, and the only symptom is
/// per-connection rejection logs. They must be rejected as loudly as the
/// sibling size caps above.
#[test]
fn zero_total_rejection_caps_are_rejected_with_direct_diagnostics() {
    fn app_entry(mutate: impl FnOnce(&mut AppRegistrationEntry)) -> AppRegistrationEntry {
        let mut app = AppRegistrationEntry {
            app_id: "game".to_string(),
            app_name: "Game".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        };
        mutate(&mut app);
        app
    }

    let cases: &[(&str, &str, fn(&mut Config))] = &[
        (
            "security.max_connections_per_ip",
            "IpLimitExceeded",
            |config| config.security.max_connections_per_ip = 0,
        ),
        ("security.max_connections", "CapacityExceeded", |config| {
            config.security.max_connections = 0
        }),
        (
            "rate_limit.max_room_creations",
            "per-game room cap",
            |config| config.rate_limit.max_room_creations = 0,
        ),
        ("rate_limit.max_join_attempts", "spectator-join", |config| {
            config.rate_limit.max_join_attempts = 0
        }),
        (
            "rate_limit.max_signals",
            "connection candidates",
            |config| config.rate_limit.max_signals = 0,
        ),
        (
            "rate_limit.max_inbound_error_replies",
            "closes every connection on its first rejected frame",
            |config| config.rate_limit.max_inbound_error_replies = 0,
        ),
        (
            "server.max_rooms_per_game",
            "rejects every room creation",
            |config| config.server.max_rooms_per_game = 0,
        ),
        (
            "server.max_rooms",
            "zero server-wide cap rejects every room creation",
            |config| config.server.max_rooms = 0,
        ),
        (
            "protocol.max_game_name_length",
            "no room can ever be created",
            |config| config.protocol.max_game_name_length = 0,
        ),
        (
            "protocol.max_player_name_length",
            "no client can ever join",
            |config| config.protocol.max_player_name_length = 0,
        ),
        (
            "protocol.max_players_limit",
            "requested room capacity",
            |config| config.protocol.max_players_limit = 0,
        ),
        (
            "security.allowed_apps[0].max_rooms",
            "room creation for this app",
            |config| config.security.allowed_apps = vec![app_entry(|app| app.max_rooms = Some(0))],
        ),
        (
            "security.allowed_apps[0].max_players_per_room",
            "every join for this app",
            |config| {
                config.security.allowed_apps =
                    vec![app_entry(|app| app.max_players_per_room = Some(0))]
            },
        ),
        (
            "security.allowed_apps[0].rate_limit_per_minute",
            "every Authenticate for this app",
            |config| {
                config.security.allowed_apps =
                    vec![app_entry(|app| app.rate_limit_per_minute = Some(0))]
            },
        ),
    ];

    for (field, consequence, set_zero) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        set_zero(&mut config);

        let err = validate_config_security(&config)
            .expect_err("a zero cap that rejects all traffic must fail startup");
        let err = err.to_string();
        assert!(
            err.contains(field),
            "error must name {field} directly: {err}"
        );
        assert!(
            err.contains(consequence),
            "error for {field} must state its consequence ({consequence}): {err}"
        );
    }
}

/// #2057: codec frames are compact frames, so the codec switch without
/// the compact switch fails startup, and with it passes.
#[test]
fn game_data_codecs_need_compact_game_data() {
    for (compact, codecs, valid) in [
        (false, false, true),
        (true, false, true),
        (true, true, true),
        (false, true, false),
    ] {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.protocol.enable_compact_game_data = compact;
        config.protocol.enable_game_data_codecs = codecs;
        match validate_config_security(&config) {
            Ok(()) => assert!(valid, "compact={compact} codecs={codecs} must fail"),
            Err(error) => {
                assert!(!valid, "compact={compact} codecs={codecs}: {error}");
                assert!(
                    error.to_string().contains(
                        "protocol.enable_game_data_codecs needs protocol.enable_compact_game_data"
                    ),
                    "{error}"
                );
            }
        }
    }
}

/// A zero `websocket.batch_interval_ms` is rejected ONLY when batching is
/// enabled (the value is the flush `interval` period, which panics on zero).
#[test]
fn zero_batch_interval_is_rejected_when_batching_enabled() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.websocket.enable_batching = true;
    config.websocket.batch_interval_ms = 0;

    let err = validate_config_security(&config)
        .expect_err("zero batch_interval_ms with batching on must be rejected");
    assert!(
        err.to_string().contains("websocket.batch_interval_ms"),
        "error must name the offending field: {err}"
    );
}

/// Timeout inversion (BUG-2): the slow-consumer grace period must be
/// strictly less than the activity-reaper deadline. Data-driven over the
/// boundary. `ping_timeout` default is 30 s (30000 ms). This asserts the
/// check's NECESSARY floor — it rejects `slow >= ping` (the provable
/// inversion region derived by `formal/tla/SenderPacingReaper.tla`)
/// and accepts `slow < ping`. Passing the floor is not a safety
/// certificate: a thin margin can still invert under load, which is an
/// operator sizing concern (see `validate_config_security`).
#[test]
fn slow_consumer_timeout_must_be_below_ping_deadline() {
    // (slow_consumer_timeout_ms, ping_timeout_secs, expect_ok)
    let cases = [
        (5_000_u64, 30_u64, true), // default: well below
        (29_999, 30, true),        // just below the 30000 ms deadline
        (30_000, 30, false),       // equal: reaper could win → rejected
        (60_000, 30, false),       // above: the classic inversion → rejected
        (60_000, 0, true),         // ping_timeout 0 disables the reaper: no inversion
        (10_000, 5, false),        // 10000 ms >= 5000 ms deadline → rejected
    ];

    for (slow_ms, ping_s, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.websocket.slow_consumer_timeout_ms = slow_ms;
        config.server.ping_timeout = ping_s;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "slow_consumer_timeout_ms={slow_ms}, ping_timeout={ping_s}s"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("slow_consumer_timeout_ms") && err.contains("ping_timeout"),
                "rejection must name both offending fields: {err}"
            );
        }
    }
}

/// The heartbeat throttle must stay below the inactive-room deadline, or the
/// throttled room-activity refresh can let GC reap an occupied room (BUG-1
/// via misconfiguration). Data-driven over the boundary.
#[test]
fn heartbeat_throttle_must_be_below_inactive_room_timeout() {
    // (heartbeat_throttle_secs, inactive_room_timeout_secs, expect_ok)
    let cases = [
        (30_u64, 3600_u64, true), // defaults: well below
        (3599, 3600, true),       // just below
        (3600, 3600, false),      // equal: refresh can lag the reaper → rejected
        (7200, 3600, false),      // above: the misconfig bugbot flagged → rejected
        (0, 3600, true),          // 0 disables throttling (refresh every heartbeat) → safe
    ];

    for (throttle, inactive, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.heartbeat_throttle_secs = throttle;
        config.server.inactive_room_timeout = inactive;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "heartbeat_throttle_secs={throttle}, inactive_room_timeout={inactive}"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("heartbeat_throttle_secs") && err.contains("inactive_room_timeout"),
                "rejection must name both offending fields: {err}"
            );
        }
    }
}

/// With batching DISABLED the flush interval is never constructed, so a zero
/// `batch_interval_ms` is harmless and must not block startup.
#[test]
fn zero_batch_interval_is_allowed_when_batching_disabled() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.websocket.enable_batching = false;
    config.websocket.batch_interval_ms = 0;

    assert!(
        validate_config_security(&config).is_ok(),
        "zero batch_interval_ms is harmless when batching is disabled"
    );
}

/// The coalescing-window ceiling holds through the full config admission
/// path, not only the `WebSocketConfig` unit seam: an oversized
/// `batch_interval_ms` would overflow the `Latest` front's
/// `front_enqueued_at + batch_interval` deadline in the batched receiver
/// (park-until-queue-progress), so it must be rejected at startup while
/// batching is enabled and stay inert when disabled.
#[test]
fn oversized_batch_interval_follows_batching_gate_through_config_admission() {
    // (enable_batching, batch_interval_ms, max_sojourn_ms, expect_ok)
    let cases = [
        (true, 60_000_u64, 120_000_u64, true), // at the ceiling
        (true, 60_001, 120_002, false),        // one past the ceiling
        (true, u64::MAX, u64::MAX, false),     // absurd value → deadline overflow region
        (false, u64::MAX, u64::MAX, true),     // value unread when batching is disabled
    ];

    for (enable_batching, batch_interval_ms, max_sojourn_ms, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.websocket.enable_batching = enable_batching;
        config.websocket.batch_interval_ms = batch_interval_ms;
        config.websocket.max_sojourn_ms = max_sojourn_ms;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "enable_batching={enable_batching}, batch_interval_ms={batch_interval_ms}"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("batch_interval_ms must not exceed"),
                "rejection must name the ceiling: {err}"
            );
        }
    }
}

/// The inbound and outbound message caps must keep the relay envelope
/// headroom (#396 sweep). `max_message_size` above `max_outbound_message_size`
/// is a total-rejection configuration of exactly the class that previously
/// shipped silently (see the zero-cap cases): every relayed game-data frame
/// would be admitted at ingress and then fail-closed at the recipient with
/// `1009 outbound_message_too_large`. Equality is part of the same failure
/// class, not an exception: the relayed frame grows by the relay envelope
/// (sender id, delivery stamps), so an admitted near-max frame overflows the
/// matching outbound cap. Data-driven over the boundary.
#[test]
fn max_message_size_must_not_exceed_max_outbound_message_size() {
    let (inbound_default, outbound_default) = {
        let config = Config::default();
        (
            config.security.max_message_size,
            config.security.max_outbound_message_size,
        )
    };
    assert!(
        outbound_default - inbound_default > crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES,
        "defaults must stay a sane pairing"
    );

    let headroom = crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES;
    let inbound = 1_048_576;

    // (inbound, outbound, expect_ok)
    let cases = [
        (inbound_default, outbound_default, true),
        // The old "equality stays legal" pin was wrong: the relayed frame
        // is strictly larger than the admitted frame, so a matching
        // outbound cap closes the recipient with `1009`.
        (inbound, inbound, false),
        // One byte below the required headroom still overflows.
        (inbound, inbound + headroom - 1, false),
        // Exactly the headroom covers the fixed relay envelope.
        (inbound, inbound + headroom, true),
        // Genuine inversion: ingress admits what egress cannot re-emit.
        (2_097_152, 1_048_576, false),
    ];

    for (inbound, outbound, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.security.max_message_size = inbound;
        config.security.max_outbound_message_size = outbound;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "max_message_size={inbound}, max_outbound_message_size={outbound}"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("security.max_message_size")
                    && err.contains("security.max_outbound_message_size"),
                "rejection must name both offending fields: {err}"
            );
            assert!(
                err.contains("1009 outbound_message_too_large"),
                "rejection must state its consequence: {err}"
            );
        }
    }
}

/// The default room capacity must be admissible through the same ceiling
/// that admission enforces per request: rooms created without an explicit
/// `max_players` use `server.default_max_players`
/// (`room_service` `max_players.unwrap_or(default)`), and
/// `validate_max_players_with_config` rejects anything above
/// `protocol.max_players_limit` — or a zero default — with
/// `InvalidMaxPlayers`. A mispairing or zero passes startup and then
/// rejects every default-capacity room at request time — the deferred
/// total-rejection shape this validator exists to prevent. Data-driven
/// over the boundary.
#[test]
fn default_max_players_must_be_admissible_under_the_protocol_limit() {
    // (default_max_players, max_players_limit, expect_ok)
    let cases = [
        (8_u8, 100_u8, true), // defaults
        (100, 100, true),     // exactly at the ceiling: still admissible
        (101, 100, false),    // one past: every default-capacity room rejected
        (200, 100, false),    // classic mispairing
        (8, 8, true),         // tight but consistent pairing
        (0, 100, false),      // zero default: every default-capacity room rejected
    ];

    for (default_max_players, max_players_limit, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.default_max_players = default_max_players;
        config.protocol.max_players_limit = max_players_limit;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "default_max_players={default_max_players}, \
             max_players_limit={max_players_limit}"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("server.default_max_players"),
                "rejection must name the offending field: {err}"
            );
            assert!(
                err.contains("InvalidMaxPlayers"),
                "rejection must state its consequence: {err}"
            );
            if default_max_players > 0 {
                // Pairing rejections must name both knobs; the zero-floor
                // rejection names only the zeroed default.
                assert!(
                    err.contains("protocol.max_players_limit"),
                    "pairing rejection must name both offending fields: {err}"
                );
            }
        }
    }
}

/// A zero `server.inactive_room_timeout` is rejected: an occupied room is
/// reaped whenever `idle_for > inactive_room_timeout`, so a zero deadline
/// deletes live rooms in every quiet gap between activity refreshes. The
/// BUG-1 inversion check alone cannot catch this: its
/// `heartbeat_throttle_secs == 0` arm (throttle disabled — every heartbeat
/// refreshes) is exempt precisely because refreshes are immediate, yet with
/// a zero deadline even immediate refreshes leave a reapable gap. The
/// direct check keeps the diagnostic precise and independent of the
/// throttle pairing. Data-driven across both throttle arms.
#[test]
fn zero_inactive_room_timeout_is_rejected_including_the_throttle_disabled_arm() {
    // (heartbeat_throttle_secs, inactive_room_timeout_secs, expect_ok)
    let cases = [
        (30_u64, 3600_u64, true), // defaults
        (0, 3600, true),          // throttle disabled, healthy deadline
        (3600, 3600, false),      // BUG-1 inversion (throttle >= deadline)
        (30, 0, false),           // zero deadline, throttled refreshes
        (0, 0, false),            // the previously-exempt bypass arm
    ];

    for (throttle, inactive, expect_ok) in cases {
        let mut config = Config::default();
        config.security.require_metrics_auth = false;
        config.server.heartbeat_throttle_secs = throttle;
        config.server.inactive_room_timeout = inactive;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expect_ok,
            "heartbeat_throttle_secs={throttle}, inactive_room_timeout={inactive}"
        );
        if !expect_ok {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("server.inactive_room_timeout"),
                "rejection must name the inactive-room deadline: {err}"
            );
        }
    }
}

#[test]
fn extreme_event_buffer_size_is_rejected_before_server_startup() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.server.event_buffer_size = usize::MAX;

    let error = validate_config_security(&config)
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(error.contains("server.event_buffer_size must not exceed"));
}
/// The optional tenant connect-token block (issue #517) must carry a
/// parseable verification key: a present-but-garbage key is a startup
/// error, never a silently keyless server.
#[test]
fn connect_token_requires_a_parseable_verification_key() {
    use base64::Engine as _;
    // A genuinely-curve-valid key through the dependency itself so the
    // positive case cannot rot against `VerifyingKey` strictness.
    use ed25519_dalek::SigningKey;
    let signing = SigningKey::from_bytes(&[7_u8; 32]);
    let valid = base64::engine::general_purpose::STANDARD.encode(signing.verifying_key());

    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.connect_token = Some(crate::config::ConnectTokenConfig {
        public_key: valid,
        public_key_path: None,
        required: false,
    });
    assert!(
        validate_config_security(&config).is_ok(),
        "a valid key validates"
    );

    let mut identity = [0_u8; 32];
    identity[0] = 1;
    for bad in [
        base64::engine::general_purpose::STANDARD.encode(identity),
        String::new(),
        base64::engine::general_purpose::STANDARD.encode([9_u8; 31]),
        "not-a-key".to_string(),
    ] {
        config.security.connect_token = Some(crate::config::ConnectTokenConfig {
            public_key: bad.clone(),
            public_key_path: None,
            required: false,
        });
        let error = validate_config_security(&config)
            .expect_err("an invalid or weak key must fail validation");
        assert!(
            error.to_string().contains("security.connect_token"),
            "error must name the config seam: {error}"
        );
    }
}

/// Per-app tenant-credential enforcement (issue #574) with no
/// verification key configured is dead config: every handshake for the
/// flagged app would be refused with no remedy. The SIGHUP reload runs
/// this same gate, so a reload that would strip the key while an entry
/// still requires tokens is rejected wholesale and the running
/// deployment keeps both its key and its registry.
#[test]
fn require_connect_token_entry_without_a_key_is_dead_config() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.allowed_apps = vec![crate::config::AppRegistrationEntry {
        app_id: "gated".to_string(),
        app_name: "Gated".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: Some(true),
    }];

    let error = validate_config_security(&config)
        .expect_err("a required entry with no key must fail validation");
    assert!(
        error.to_string().contains("require_connect_token"),
        "error must name the per-app flag: {error}"
    );

    // The same registry validates once a parseable key exists...
    use base64::Engine as _;
    use ed25519_dalek::SigningKey;
    let signing = SigningKey::from_bytes(&[11_u8; 32]);
    config.security.connect_token = Some(crate::config::ConnectTokenConfig {
        public_key: base64::engine::general_purpose::STANDARD.encode(signing.verifying_key()),
        public_key_path: None,
        required: false,
    });
    assert!(
        validate_config_security(&config).is_ok(),
        "a configured key satisfies the per-app requirement"
    );

    // ...and per-app entries that do not enforce need no key at all.
    config.security.connect_token = None;
    config.security.allowed_apps[0].require_connect_token = Some(false);
    assert!(
        validate_config_security(&config).is_ok(),
        "an opt-out entry is valid without a key"
    );
    config.security.allowed_apps[0].require_connect_token = None;
    assert!(
        validate_config_security(&config).is_ok(),
        "an inheriting entry is valid without a key"
    );
}
