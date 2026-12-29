use super::*;

#[test]
fn default_protocol_version_bounds() {
    let cfg = ProtocolConfig::default();
    assert_eq!(cfg.min_protocol_version, 2);
    assert_eq!(cfg.max_protocol_version, 3);
    assert_eq!(cfg.min_protocol_version, SERVER_MIN_PROTOCOL_VERSION);
    assert_eq!(cfg.max_protocol_version, SERVER_MAX_PROTOCOL_VERSION);
    assert!(cfg.validate().is_ok());
}

#[test]
fn negotiate_caps_at_server_max_without_raising_client_max() {
    let cfg = ProtocolConfig::default(); // [2, 3]

    // v3 client + v3 server => 3
    assert_eq!(cfg.negotiate_protocol_version(Some(3)), 3);
    // a stale future-version client is clamped down to the ceiling (3)
    assert_eq!(cfg.negotiate_protocol_version(Some(4)), 3);
    // client beyond server max => clamped to max
    assert_eq!(cfg.negotiate_protocol_version(Some(9)), 3);
    // v2 client (None) => floor
    assert_eq!(cfg.negotiate_protocol_version(None), 2);
    // client below floor remains below it so the handshake can reject it
    assert_eq!(cfg.negotiate_protocol_version(Some(1)), 1);
    // exact floor
    assert_eq!(cfg.negotiate_protocol_version(Some(2)), 2);
}

/// Issue #136 (F6): the DEFAULT configuration must accept clients that
/// send no platform or an unregistered one (custom engines, the Rust
/// reference client). SDK platform/version enforcement is opt-in — a
/// deployment that flips `enforce` on regains the strict behavior.
#[test]
fn default_config_accepts_unregistered_and_missing_platforms() {
    let cfg = SdkCompatibilityConfig::default();
    assert!(
        cfg.evaluate(None, None).is_ok(),
        "platform: None must pass under the default (non-enforcing) config"
    );
    assert!(
        cfg.evaluate(Some("rust"), Some("0.7.0")).is_ok(),
        "an unregistered platform must pass under the default config"
    );

    let strict = SdkCompatibilityConfig {
        enforce: true,
        ..SdkCompatibilityConfig::default()
    };
    assert!(
        strict.evaluate(Some("rust"), Some("0.7.0")).is_err(),
        "opting in to enforcement restores the strict rejection"
    );
}

#[test]
fn supported_game_data_formats_follow_runtime_negotiation_policy() {
    let enabled = ProtocolConfig {
        enable_message_pack_game_data: true,
        ..ProtocolConfig::default()
    };
    assert_eq!(
        enabled.supported_game_data_formats(),
        vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
        "default advertised formats are exactly the negotiable client formats"
    );

    let disabled = ProtocolConfig {
        enable_message_pack_game_data: false,
        ..ProtocolConfig::default()
    };
    assert_eq!(
        disabled.supported_game_data_formats(),
        vec![GameDataEncoding::Json],
        "JSON remains the floor when MessagePack negotiation is disabled"
    );

    for cfg in [enabled, disabled] {
        assert!(
            !cfg.supported_game_data_formats()
                .contains(&GameDataEncoding::Rkyv),
            "Rkyv stays unadvertised while its opt-in knob is off (default)"
        );
    }
}

/// Issue #627: rkyv and protobuf are negotiable encodings, gated behind
/// opt-in knobs (default off keeps every existing deployment's
/// `ProtocolInfo.game_data_formats` byte-identical across the upgrade).
#[test]
fn rkyv_and_protobuf_advertise_only_behind_opt_in_knobs_in_canonical_order() {
    let default_cfg = ProtocolConfig::default();
    assert!(
        !default_cfg.enable_rkyv_game_data,
        "rkyv negotiation defaults off"
    );
    assert!(
        !default_cfg.enable_protobuf_game_data,
        "protobuf negotiation defaults off"
    );
    assert_eq!(
        default_cfg.supported_game_data_formats(),
        vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
        "default advertisement is byte-identical to the pre-#627 contract"
    );

    let all_on = ProtocolConfig {
        enable_rkyv_game_data: true,
        enable_protobuf_game_data: true,
        ..ProtocolConfig::default()
    };
    assert_eq!(
        all_on.supported_game_data_formats(),
        vec![
            GameDataEncoding::Json,
            GameDataEncoding::MessagePack,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ],
        "opt-in encodings append in canonical wire-token order after the defaults"
    );

    let individually = [
        (
            ProtocolConfig {
                enable_rkyv_game_data: true,
                ..ProtocolConfig::default()
            },
            vec![
                GameDataEncoding::Json,
                GameDataEncoding::MessagePack,
                GameDataEncoding::Rkyv,
            ],
        ),
        (
            ProtocolConfig {
                enable_protobuf_game_data: true,
                ..ProtocolConfig::default()
            },
            vec![
                GameDataEncoding::Json,
                GameDataEncoding::MessagePack,
                GameDataEncoding::Protobuf,
            ],
        ),
    ];
    for (cfg, expected) in individually {
        assert_eq!(
            cfg.supported_game_data_formats(),
            expected,
            "each knob gates exactly its own encoding"
        );
    }
}

/// The opaque binary encodings are relay-only by design: the server never
/// decodes them, so every knob combination keeps JSON as the negotiable
/// floor and never lets an opt-in encoding displace the defaults.
#[test]
fn message_pack_disable_keeps_opt_in_encodings_after_json() {
    let cfg = ProtocolConfig {
        enable_message_pack_game_data: false,
        enable_rkyv_game_data: true,
        enable_protobuf_game_data: true,
        ..ProtocolConfig::default()
    };
    assert_eq!(
        cfg.supported_game_data_formats(),
        vec![
            GameDataEncoding::Json,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ],
        "JSON stays first; disabled MessagePack drops out without reordering"
    );
}

#[test]
fn negotiate_with_server_max_two_clamps_v3_client() {
    let cfg = ProtocolConfig {
        min_protocol_version: 2,
        max_protocol_version: 2,
        ..ProtocolConfig::default()
    };
    // v3 client + server max=2 => clamped to 2
    assert_eq!(cfg.negotiate_protocol_version(Some(3)), 2);
    assert_eq!(cfg.negotiate_protocol_version(None), 2);
    assert!(cfg.validate().is_ok());
}

#[test]
fn custom_valid_range_accepted() {
    let cfg = ProtocolConfig {
        min_protocol_version: 3,
        max_protocol_version: 3,
        ..ProtocolConfig::default()
    };
    assert!(cfg.validate().is_ok());
    assert_eq!(cfg.negotiate_protocol_version(None), 3);
    assert_eq!(
        cfg.negotiate_protocol_version(Some(2)),
        2,
        "negotiation must never raise a client above its declared maximum"
    );
}

/// Check both full-u16 axes against the three implemented deployment ranges.
#[test]
#[cfg_attr(miri, ignore)]
fn protocol_bounds_validation_exhausts_each_u16_axis_against_legal_ranges() {
    let mut cfg = ProtocolConfig::default();
    for version in 0..=u16::MAX {
        for boundary in [0, 1, 2, 3, 4, u16::MAX] {
            for (minimum, maximum) in [(version, boundary), (boundary, version)] {
                cfg.min_protocol_version = minimum;
                cfg.max_protocol_version = maximum;
                assert_eq!(
                    cfg.validate().is_ok(),
                    matches!((minimum, maximum), (2, 2) | (2, 3) | (3, 3)),
                    "range={minimum}..={maximum}"
                );
            }
        }
    }
}

/// Keep exact diagnostics and reject room-code errors before protocol bounds.
#[test]
fn protocol_bounds_validation_preserves_error_text_and_priority() {
    let mut cfg = ProtocolConfig::default();
    for (minimum, maximum, expected) in [
        (0, 0, "protocol.min_protocol_version (0) must be >= 2"),
        (1, 4, "protocol.min_protocol_version (1) must be >= 2"),
        (3, 2, "protocol.max_protocol_version (2) must be >= protocol.min_protocol_version (3)"),
        (5, 4, "protocol.max_protocol_version (4) must be >= protocol.min_protocol_version (5)"),
        (2, 4, "protocol.max_protocol_version (4) must be <= 3 (the highest version this server build implements)"),
        (4, 4, "protocol.max_protocol_version (4) must be <= 3 (the highest version this server build implements)"),
    ] {
        cfg.min_protocol_version = minimum;
        cfg.max_protocol_version = maximum;
        assert_eq!(cfg.validate().unwrap_err().to_string(), expected);
        cfg.room_code_length = 0;
        assert_eq!(
            cfg.validate().unwrap_err().to_string(),
            "protocol.room_code_length must be greater than 0"
        );
        cfg.room_code_length = 6;
    }
}

/// Check every explicit u16 client ceiling and both handshake states under each valid deployment.
#[test]
#[cfg_attr(miri, ignore)]
fn protocol_bounds_validated_deployments_preserve_negotiation_and_handshake_safety() {
    use crate::protocol_core::{decide_handshake_version, HandshakeVersionDecision};

    for (minimum, maximum) in [(2, 2), (2, 3), (3, 3)] {
        let cfg = ProtocolConfig {
            min_protocol_version: minimum,
            max_protocol_version: maximum,
            ..ProtocolConfig::default()
        };
        cfg.validate().unwrap();
        assert_eq!(cfg.negotiate_protocol_version(None), minimum);
        for client in 0..=u16::MAX {
            let version = cfg.negotiate_protocol_version(Some(client));
            assert_eq!(version, client.min(maximum));
            for complete in [false, true] {
                let decision =
                    decide_handshake_version(Some(client), 3, minimum, maximum, complete);
                match decision {
                    HandshakeVersionDecision::Accepted(accepted) => {
                        assert_eq!(accepted, version);
                        assert!((minimum..=maximum).contains(&accepted));
                        assert!((2..=3).contains(&accepted));
                        assert!(accepted <= client);
                    }
                    HandshakeVersionDecision::Retry(rejected) => {
                        assert_eq!(rejected, client);
                        assert!(client < minimum);
                        assert!(!complete);
                    }
                    HandshakeVersionDecision::Close(rejected) => {
                        assert_eq!(rejected, client);
                        assert!(client < minimum);
                        assert!(complete);
                    }
                }
            }
        }
    }
}

#[test]
fn validate_rejects_min_below_floor() {
    let cfg = ProtocolConfig {
        min_protocol_version: 1,
        max_protocol_version: 3,
        ..ProtocolConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validate_rejects_max_below_min() {
    let cfg = ProtocolConfig {
        min_protocol_version: 3,
        max_protocol_version: 2,
        ..ProtocolConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validate_rejects_max_above_server_ceiling() {
    let cfg = ProtocolConfig {
        min_protocol_version: 2,
        max_protocol_version: SERVER_MAX_PROTOCOL_VERSION + 1,
        ..ProtocolConfig::default()
    };
    assert!(cfg.validate().is_err());
}

/// #2049 and #2051: the #2014 experiment rule accepted compact frames
/// and then `zstd_stream`, so both switches are on by default. The
/// `Default` impl and the serde field defaults must agree: a document
/// without the fields gets the same values.
#[test]
fn compact_game_data_and_codecs_default_on() {
    let cfg = ProtocolConfig::default();
    assert!(cfg.enable_compact_game_data, "compact defaults on");
    assert!(cfg.enable_game_data_codecs, "codecs default on");

    let parsed: ProtocolConfig =
        serde_json::from_str("{}").expect("an empty protocol object uses defaults");
    assert!(
        parsed.enable_compact_game_data,
        "a document without the field turns compact on"
    );
    assert!(
        parsed.enable_game_data_codecs,
        "a document without the field turns codecs on"
    );

    let off: ProtocolConfig = serde_json::from_str(r#"{"enable_compact_game_data":false}"#)
        .expect("an explicit false parses");
    assert!(!off.enable_compact_game_data, "an explicit false wins");
}
