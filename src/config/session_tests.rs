use super::*;

fn stun(url: &str) -> IceServer {
    IceServer {
        urls: vec![url.to_string()],
        username: None,
        credential: None,
    }
}

#[test]
fn defaults_are_mesh_first_with_p2p_enabled() {
    let cfg = SessionConfig::default();
    assert_eq!(cfg.default_topology, Topology::Mesh);
    assert!(cfg.game_topology_mappings.is_empty());
    assert!(cfg.enable_webrtc);
    assert!(cfg.enable_direct);
    assert!(cfg.ice_servers.is_empty());
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_accepts_well_formed_ice_servers() {
    let cfg = SessionConfig {
        ice_servers: vec![stun("stun:stun.l.google.com:19302")],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_rejects_ice_server_without_urls() {
    let cfg = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec![],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validate_rejects_ice_server_with_only_blank_urls() {
    let cfg = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec!["".to_string(), "   ".to_string()],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validate_rejects_blank_url_mixed_with_valid_url() {
    // A valid URL must not "rescue" a blank sibling: the blank entry is still
    // propagated verbatim to clients and would break `RTCIceServer` parsing.
    let cfg = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec![
                "stun:stun.l.google.com:19302".to_string(),
                "   ".to_string(),
            ],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    };
    let err = cfg
        .validate()
        .expect_err("a blank URL alongside a valid one is rejected");
    assert!(
        err.to_string().contains("ice_servers[0].urls[1]"),
        "error must point at the offending URL index: {err}"
    );
}

#[test]
fn validate_reports_empty_urls_list_distinctly() {
    let cfg = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec![],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    };
    let err = cfg.validate().expect_err("an empty urls list is rejected");
    assert!(
        err.to_string().contains("must list at least one URL"),
        "error must use the distinct empty-list message, not the blank-URL one: {err}"
    );
}

#[test]
fn validate_rejects_non_ascii_and_control_whitespace_urls() {
    // The non-blank check relies on `str::trim()`, which also strips tabs,
    // newlines, NBSP (U+00A0), and the ideographic space (U+3000). Pin that so
    // a future switch to manual ASCII-space stripping cannot let them through.
    for blank in ["\t", "\n", "\u{00A0}", "\u{3000}"] {
        let cfg = SessionConfig {
            ice_servers: vec![IceServer {
                urls: vec![blank.to_string()],
                username: None,
                credential: None,
            }],
            ..SessionConfig::default()
        };
        assert!(
            cfg.validate().is_err(),
            "whitespace-only URL {blank:?} must be rejected"
        );
    }
}

#[test]
fn validate_flags_the_blank_server_among_several() {
    // First server valid, second carries a blank URL: validation must still
    // fail and point at the second server's offending entry.
    let cfg = SessionConfig {
        ice_servers: vec![
            stun("stun:stun.l.google.com:19302"),
            IceServer {
                urls: vec!["turn:turn.example.com".to_string(), String::new()],
                username: Some("u".to_string()),
                credential: Some("c".to_string()),
            },
        ],
        ..SessionConfig::default()
    };
    let err = cfg
        .validate()
        .expect_err("a blank URL in a later server is rejected");
    assert!(
        err.to_string().contains("ice_servers[1].urls[1]"),
        "error must point at the second server's blank URL: {err}"
    );
}

#[test]
fn validate_accepts_multiple_nonblank_urls() {
    let cfg = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec![
                "stun:stun.l.google.com:19302".to_string(),
                "turn:turn.example.com:3478".to_string(),
            ],
            username: Some("user".to_string()),
            credential: Some("pass".to_string()),
        }],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_warns_but_succeeds_when_topology_requires_disabled_p2p() {
    // Non-relay desired topology while both transports are off: the ladder
    // downgrades to relay, so this is a warning, not an error.
    let mut mappings = HashMap::new();
    mappings.insert("FastFPS".to_string(), Topology::Mesh);
    let cfg = SessionConfig {
        default_topology: Topology::Host,
        game_topology_mappings: mappings,
        enable_webrtc: false,
        enable_direct: false,
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_ok_when_relay_only_and_p2p_disabled() {
    let cfg = SessionConfig {
        default_topology: Topology::Relay,
        game_topology_mappings: HashMap::new(),
        enable_webrtc: false,
        enable_direct: false,
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_warns_but_succeeds_when_ice_pregather_is_dead_without_webrtc() {
    // The pre-gather gate requires the WebRTC transport, so this
    // combination can never emit an ICE list. Warn-only: the ladder still
    // degrades safely (relay floor).
    let cfg = SessionConfig {
        enable_webrtc: false,
        enable_ice_pregather: true,
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_warns_but_succeeds_on_credential_less_static_turn_entry() {
    // Legal config (a TURN server may be reachable through some other
    // provisioning), but typical coturn deployments always reject the
    // anonymous handshake, so validation warns instead of failing startup.
    let server = stun("turn:turn.example.com:3478?transport=udp");
    assert!(server.username.is_none() && server.credential.is_none());
    let cfg = SessionConfig {
        ice_servers: vec![server],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());

    // Both credential halves present: no warning condition.
    let mut credentialed = stun("turn:turn.example.com:3478?transport=udp");
    credentialed.username = Some("user".to_string());
    credentialed.credential = Some("secret".to_string());
    let cfg = SessionConfig {
        ice_servers: vec![credentialed],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());

    // STUN entries never need credentials.
    let cfg = SessionConfig {
        ice_servers: vec![stun("stun:stun.example.com:19302")],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_warns_but_succeeds_on_case_colliding_topology_mapping_keys() {
    // Lookups are exact-match (case-sensitive), so at most one of these
    // keys can ever match a game; the other is dead config.
    let mut mappings = HashMap::new();
    mappings.insert("FastFPS".to_string(), Topology::Mesh);
    mappings.insert("fastfps".to_string(), Topology::Host);
    let cfg = SessionConfig {
        game_topology_mappings: mappings,
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn round_trips_through_json_with_defaults() {
    let json = "{}";
    let cfg: SessionConfig = serde_json::from_str(json).expect("empty object uses defaults");
    assert_eq!(cfg.default_topology, Topology::Mesh);
    assert!(cfg.enable_webrtc);
    assert!(cfg.enable_direct);
    assert!(cfg.enable_ice_pregather);
}

#[test]
fn enable_ice_pregather_defaults_on_and_round_trips() {
    // `Default` and the serde default agree (the config-drift invariant every
    // other session toggle follows).
    assert!(SessionConfig::default().enable_ice_pregather);

    let parsed: SessionConfig =
        serde_json::from_str(r#"{ "enable_ice_pregather": false }"#).expect("valid override");
    assert!(!parsed.enable_ice_pregather);

    // Round-trip preserves the explicit override.
    let serialized = serde_json::to_string(&parsed).expect("serialize");
    let reparsed: SessionConfig = serde_json::from_str(&serialized).expect("re-parse");
    assert!(!reparsed.enable_ice_pregather);
}

#[test]
fn parses_full_session_block() {
    let json = r#"{
            "default_topology": "mesh",
            "game_topology_mappings": { "BoardGame": "host" },
            "enable_webrtc": true,
            "enable_direct": false,
            "enable_ice_pregather": true,
            "ice_servers": [ { "urls": ["stun:stun.l.google.com:19302"] } ]
        }"#;
    let cfg: SessionConfig = serde_json::from_str(json).expect("valid session block");
    assert_eq!(cfg.default_topology, Topology::Mesh);
    assert_eq!(
        cfg.game_topology_mappings.get("BoardGame"),
        Some(&Topology::Host)
    );
    assert!(cfg.enable_webrtc);
    assert!(!cfg.enable_direct);
    assert!(cfg.enable_ice_pregather);
    assert_eq!(cfg.ice_servers.len(), 1);
    assert!(cfg.validate().is_ok());
}

// -----------------------------------------------------------------------
// ICE URL scheme validation (the check formerly deferred to P4).
// -----------------------------------------------------------------------

#[test]
fn validate_accepts_every_ice_scheme_case_insensitively() {
    // URI schemes are case-insensitive (RFC 3986 §3.1), so uppercase and
    // mixed-case spellings of the four ICE schemes must all pass.
    for url in [
        "stun:stun.l.google.com:19302",
        "stuns:stun.example.com:5349",
        "turn:turn.example.com:3478",
        "turns:turn.example.com:5349",
        "STUN:stun.l.google.com:19302",
        "STUNS:stun.example.com:5349",
        "TURN:turn.example.com:3478",
        "TURNS:turn.example.com:5349",
        "Turn:turn.example.com:3478",
    ] {
        let cfg = SessionConfig {
            ice_servers: vec![stun(url)],
            ..SessionConfig::default()
        };
        assert!(
            cfg.validate().is_ok(),
            "scheme of {url:?} must be accepted case-insensitively"
        );
    }
}

#[test]
fn validate_accepts_turn_url_with_transport_query_and_ipv6_literal() {
    for url in [
        "turn:turn.example.com:3478?transport=udp",
        "turn:[2001:db8::1]:3478",
    ] {
        let cfg = SessionConfig {
            ice_servers: vec![stun(url)],
            ..SessionConfig::default()
        };
        assert!(cfg.validate().is_ok(), "{url:?} must be accepted");
    }
}

#[test]
fn validate_rejects_non_ice_schemes_with_indexed_message() {
    // Anything that is not stun:/stuns:/turn:/turns: is propagated verbatim
    // to clients and would break `RTCIceServer` construction: hard error.
    for url in ["http://example.com", "relay:foo", "no-colon-at-all"] {
        let cfg = SessionConfig {
            ice_servers: vec![stun(url)],
            ..SessionConfig::default()
        };
        let err = cfg
            .validate()
            .expect_err(&format!("{url:?} must be rejected"));
        assert!(
            err.to_string().contains("ice_servers[0].urls[0]"),
            "error must point at the offending URL index: {err}"
        );
    }
}

#[test]
fn validate_rejects_scheme_with_empty_remainder() {
    // A bare scheme (`stun:`) has nothing after the colon to connect to.
    for url in ["stun:", "stuns:", "turn:", "turns:", "TURN:"] {
        let cfg = SessionConfig {
            ice_servers: vec![stun(url)],
            ..SessionConfig::default()
        };
        assert!(
            cfg.validate().is_err(),
            "bare scheme {url:?} must be rejected"
        );
    }
}

#[test]
fn validate_rejects_scheme_with_whitespace_only_remainder() {
    for url in ["stun: ", "stuns:\t", "turn: \n", "turns:\u{00A0}"] {
        let cfg = SessionConfig {
            ice_servers: vec![stun(url)],
            ..SessionConfig::default()
        };
        let err = cfg
            .validate()
            .expect_err(&format!("{url:?} must be rejected"));
        assert!(
            err.to_string().contains("ice_servers[0].urls[0]"),
            "error must point at the offending URL index: {err}"
        );
    }
}

#[test]
fn validate_rejects_whitespace_inside_scheme() {
    // `stun :host` splits to the scheme "stun " (with a trailing space),
    // which is not a legal scheme token — rejected, never trimmed.
    let cfg = SessionConfig {
        ice_servers: vec![stun("stun :host")],
        ..SessionConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn validate_flags_bad_scheme_in_later_server_with_indexed_message() {
    let cfg = SessionConfig {
        ice_servers: vec![
            stun("stun:stun.l.google.com:19302"),
            IceServer {
                urls: vec![
                    "turn:turn.example.com:3478".to_string(),
                    "ftp://files.example.com".to_string(),
                ],
                username: Some("u".to_string()),
                credential: Some("c".to_string()),
            },
        ],
        ..SessionConfig::default()
    };
    let err = cfg
        .validate()
        .expect_err("a non-ICE scheme in a later server is rejected");
    assert!(
        err.to_string().contains("ice_servers[1].urls[1]"),
        "error must point at the offending URL index: {err}"
    );
}

#[test]
fn validate_warns_but_succeeds_on_duplicate_urls() {
    // Exact-duplicate URLs (within one server's list, or across servers in
    // the same block) are a misconfiguration, not a fatal error: clients
    // tolerate repeated `RTCIceServer` entries, so this only warns (the same
    // warn-but-succeed stance as the disabled-P2P topology warning). The
    // warning is emitted via `tracing::warn!`; asserting Ok pins the
    // non-fatal contract.
    let duplicated_within_one_server = SessionConfig {
        ice_servers: vec![IceServer {
            urls: vec![
                "stun:stun.l.google.com:19302".to_string(),
                "stun:stun.l.google.com:19302".to_string(),
            ],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    };
    assert!(duplicated_within_one_server.validate().is_ok());

    let duplicated_across_servers = SessionConfig {
        ice_servers: vec![
            stun("turn:turn.example.com:3478"),
            stun("turn:turn.example.com:3478"),
        ],
        ..SessionConfig::default()
    };
    assert!(duplicated_across_servers.validate().is_ok());
}
