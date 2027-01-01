use super::*;
use jiff::Timestamp;
use serde_json::json;

#[test]
fn effective_limits_fill_every_supported_format_with_the_frame_cap() {
    let supported = [GameDataEncoding::Json, GameDataEncoding::MessagePack];
    let limit = |encoding, max_bytes| GameDataLimitPayload {
        encoding,
        max_bytes,
    };
    assert_eq!(
        GameDataLimitPayload::effective_for(None, 65_536, &supported),
        vec![
            limit(GameDataEncoding::Json, 65_536),
            limit(GameDataEncoding::MessagePack, 65_536),
        ],
    );
    let configured = crate::config::GameDataBytesLimits {
        message_pack: Some(2_048),
        rkyv: Some(1_024),
        ..Default::default()
    };
    // The configured cap wins for its format, the frame cap fills the
    // rest, and a cap on an unsupported format is not listed.
    assert_eq!(
        GameDataLimitPayload::effective_for(Some(&configured), 32_768, &supported),
        vec![
            limit(GameDataEncoding::Json, 32_768),
            limit(GameDataEncoding::MessagePack, 2_048),
        ],
    );
    // A cap above the frame cap (config validation refuses it) is
    // clamped to the frame cap.
    let oversized = crate::config::GameDataBytesLimits {
        json: Some(131_072),
        ..Default::default()
    };
    assert_eq!(
        GameDataLimitPayload::effective_for(Some(&oversized), 65_536, &supported),
        vec![
            limit(GameDataEncoding::Json, 65_536),
            limit(GameDataEncoding::MessagePack, 65_536),
        ],
    );
    // Canonical order, whatever the order of the supported list.
    let reversed = [GameDataEncoding::Protobuf, GameDataEncoding::Json];
    assert_eq!(
        GameDataLimitPayload::effective_for(None, 100, &reversed),
        vec![
            limit(GameDataEncoding::Json, 100),
            limit(GameDataEncoding::Protobuf, 100),
        ],
    );
}

#[test]
fn direct_endpoint_accepts_only_usable_direct_targets() {
    fn dns_hostname_with_length(length: usize) -> String {
        assert!((1..=255).contains(&length));

        let mut remaining = length;
        let mut labels = Vec::new();
        while remaining > 63 {
            labels.push("a".repeat(63));
            remaining -= 64; // account for this label and its following dot
        }
        labels.push("a".repeat(remaining));

        let hostname = labels.join(".");
        assert_eq!(hostname.len(), length);
        hostname
    }

    let cases = [
        ("IPv4", "192.0.2.10", 7777, true),
        ("IPv6", "2001:db8::1", 7777, true),
        ("IPv4 with DNS root dot", "192.0.2.10.", 7777, false),
        ("IPv6 with DNS root dot", "2001:db8::1.", 7777, false),
        ("DNS hostname", "host.example.test", 7777, true),
        ("absolute DNS hostname", "host.example.test.", 7777, true),
        ("localhost", "localhost", 7777, true),
        ("zero port", "192.0.2.10", 0, false),
        ("empty host", "", 7777, false),
        ("surrounding whitespace", " 192.0.2.10", 7777, false),
        ("URL instead of host", "https://example.test", 7777, false),
        ("empty DNS label", "host..example.test", 7777, false),
        ("leading label hyphen", "-host.example.test", 7777, false),
        ("unspecified IPv4", "0.0.0.0", 7777, false),
        (
            "unspecified IPv4 with DNS root dot",
            "0.0.0.0.",
            7777,
            false,
        ),
        ("unspecified IPv6", "::", 7777, false),
        ("decimal zero alias", "00", 7777, false),
        ("hexadecimal zero alias", "0x0", 7777, false),
        ("uppercase hexadecimal zero alias", "0X000", 7777, false),
        ("mixed numeric zero alias", "0x0.00.0.0X0", 7777, false),
        ("absolute numeric zero alias", "0.0x0.", 7777, false),
        ("mapped IPv4 zero", "::ffff:0.0.0.0", 7777, false),
        ("mapped IPv6 zero", "::ffff:0:0", 7777, false),
        ("mapped nonzero IPv4", "::ffff:192.0.2.10", 7777, true),
        ("nonzero numeric IPv4 alias", "127.1", 7777, true),
        ("nonzero hexadecimal IPv4 alias", "0x7f000001", 7777, true),
        ("numeric DNS labels", "0.0.0.0.0", 7777, true),
        ("DNS label without hex digits", "0x", 7777, true),
        ("numeric DNS suffix", "host.0", 7777, true),
    ];

    for (name, host, port, expected) in cases {
        let info = ConnectionInfo::Direct {
            host: host.to_string(),
            port,
        };
        assert_eq!(
            DirectEndpoint::from_connection_info(&info).is_some(),
            expected,
            "{name}: host={host:?}, port={port}"
        );
    }

    for host in ["a".repeat(254), format!("{}.test", "a".repeat(64))] {
        assert!(
            DirectEndpoint::from_connection_info(&ConnectionInfo::Direct { host, port: 7777 })
                .is_none(),
            "overlong host components must be rejected"
        );
    }

    for (length, expected) in [(253, true), (254, false), (255, false)] {
        let host = dns_hostname_with_length(length);
        assert_eq!(
            DirectEndpoint::from_connection_info(&ConnectionInfo::Direct { host, port: 7777 })
                .is_some(),
            expected,
            "DNS hostname length {length} must respect the 253-byte boundary"
        );
    }

    let non_direct = ConnectionInfo::Custom {
        data: serde_json::Value::Null,
    };
    assert!(DirectEndpoint::from_connection_info(&non_direct).is_none());
}

struct PeerConnectionCase {
    name: &'static str,
    player: PlayerInfo,
    relay_type: &'static str,
    expected_connection_info: serde_json::Value,
}

fn player_fixture(
    id: PlayerId,
    name: &str,
    is_authority: bool,
    connection_info: Option<ConnectionInfo>,
) -> PlayerInfo {
    PlayerInfo {
        id,
        name: name.to_string(),
        is_authority,
        is_ready: true,
        connected_at: Some(Timestamp::new(1_700_000_000, 0).unwrap()),
        connection_info: connection_info.map(Box::new),
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "test-region".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    }
}

#[test]
fn peer_connection_info_from_player_maps_wire_fields() {
    let cases = [
        PeerConnectionCase {
            name: "authority without connection metadata",
            player: player_fixture(
                PlayerId::from_u128(0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa),
                "Authority",
                true,
                None,
            ),
            relay_type: "matchbox",
            expected_connection_info: serde_json::Value::Null,
        },
        PeerConnectionCase {
            name: "peer with direct connection metadata",
            player: player_fixture(
                PlayerId::from_u128(0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb),
                "Peer",
                false,
                Some(ConnectionInfo::Direct {
                    host: "10.0.0.5".to_string(),
                    port: 7777,
                }),
            ),
            relay_type: "custom-relay",
            expected_connection_info: json!({
                "type": "direct",
                "host": "10.0.0.5",
                "port": 7777
            }),
        },
    ];

    for case in cases {
        let peer = PeerConnectionInfo::from_player(&case.player, case.relay_type);

        assert_eq!(
            peer.player_id, case.player.id,
            "{}: player_id must come from the room member snapshot",
            case.name
        );
        assert_eq!(
            peer.player_name, case.player.name,
            "{}: player_name must come from the room member snapshot",
            case.name
        );
        assert_eq!(
            peer.is_authority, case.player.is_authority,
            "{}: authority flag must come from the room member snapshot",
            case.name
        );
        assert_eq!(
            peer.relay_type, case.relay_type,
            "{}: relay_type must come from the finalized room",
            case.name
        );
        assert_eq!(
            serde_json::to_value(&peer.connection_info).unwrap(),
            case.expected_connection_info,
            "{}: connection_info must preserve the player's P2P metadata",
            case.name
        );
    }
}

#[test]
fn peer_connection_info_from_players_preserves_member_order() {
    let players = [
        player_fixture(
            PlayerId::from_u128(0x11111111111111111111111111111111),
            "First",
            true,
            None,
        ),
        player_fixture(
            PlayerId::from_u128(0x22222222222222222222222222222222),
            "Second",
            false,
            None,
        ),
    ];

    let peers = PeerConnectionInfo::from_players(players.iter(), "matchbox");

    assert_eq!(peers.len(), players.len());
    assert_eq!(peers[0].player_id, players[0].id);
    assert_eq!(peers[1].player_id, players[1].id);
    assert!(peers.iter().all(|peer| peer.relay_type == "matchbox"));
}

fn fully_populated_player() -> PlayerInfo {
    PlayerInfo {
        id: PlayerId::from_u128(0x1234),
        name: "Player".to_string(),
        is_authority: true,
        is_ready: true,
        connected_at: Some(Timestamp::new(1_700_000_000, 123).unwrap()),
        connection_info: Some(Box::new(ConnectionInfo::Direct {
            host: "192.0.2.10".to_string(),
            port: 7_777,
        })),
        epoch: Some(3),
        seq: Some(9),
        sender_index: Some(5),
        game_data_codecs: Some(crate::protocol::compact::GameDataCodecSet::all()),
        game_data_format: Some(GameDataEncoding::MessagePack),
        region_id: "region-a".to_string(),
    }
}

fn fully_populated_spectator() -> SpectatorInfo {
    SpectatorInfo {
        id: PlayerId::from_u128(0x5678),
        name: "Spectator".to_string(),
        connected_at: Some(Timestamp::new(1_700_000_001, 456).unwrap()),
        sender_index: Some(7),
        game_data_codecs: Some(crate::protocol::compact::GameDataCodecSet::all()),
        game_data_format: Some(GameDataEncoding::MessagePack),
    }
}

#[test]
fn player_profile_helpers_clear_exact_field_sets() {
    let base = fully_populated_player();

    let mut connection = base.clone();
    connection.clear_connection_fields();
    let mut expected = base.clone();
    expected.epoch = None;
    expected.seq = None;
    expected.sender_index = None;
    expected.game_data_codecs = None;
    expected.game_data_format = None;
    assert_eq!(format!("{connection:?}"), format!("{expected:?}"));

    let mut compact = base.clone();
    compact.clear_compact_profile();
    let mut expected = base.clone();
    expected.sender_index = None;
    expected.game_data_codecs = None;
    expected.game_data_format = None;
    assert_eq!(format!("{compact:?}"), format!("{expected:?}"));

    let mut relay_stamp = base.clone();
    relay_stamp.clear_relay_stamp_fields();
    let mut expected = base.clone();
    expected.epoch = None;
    expected.seq = None;
    assert_eq!(format!("{relay_stamp:?}"), format!("{expected:?}"));

    let mut snapshot_metadata = base.clone();
    snapshot_metadata.clear_v2_only_snapshot_metadata();
    let mut expected = base.clone();
    expected.connected_at = None;
    expected.connection_info = None;
    assert_eq!(format!("{snapshot_metadata:?}"), format!("{expected:?}"));

    let mut connection_info = base.clone();
    connection_info.clear_connection_info();
    let mut expected = base;
    expected.connection_info = None;
    assert_eq!(format!("{connection_info:?}"), format!("{expected:?}"));
}

#[test]
fn spectator_profile_helpers_clear_exact_field_sets() {
    let base = fully_populated_spectator();

    let mut compact = base.clone();
    compact.clear_compact_profile();
    let mut expected = base.clone();
    expected.sender_index = None;
    expected.game_data_codecs = None;
    expected.game_data_format = None;
    assert_eq!(format!("{compact:?}"), format!("{expected:?}"));

    let mut snapshot_metadata = base;
    snapshot_metadata.clear_v2_only_snapshot_metadata();
    let mut expected = fully_populated_spectator();
    expected.connected_at = None;
    assert_eq!(format!("{snapshot_metadata:?}"), format!("{expected:?}"));
}

#[test]
fn protocol_info_v2_wire_omits_v3_only_fields_and_tolerates_old_payloads() {
    // A payload shaped like the frozen v2 wire (no v3-only keys) must
    // deserialize with every v3-only field `None` and re-serialize without
    // leaking any v3-only key, so the v2 `ProtocolInfo` bytes stay
    // byte-identical.
    let payload: ProtocolInfoPayload =
        serde_json::from_str(r#"{"capabilities":["reconnection"],"game_data_formats":["json"]}"#)
            .expect("v2-shaped payload deserializes");

    assert_eq!(payload.implementation_version, None);

    let wire = serde_json::to_string(&payload).expect("payload serializes");
    for v3_only in [
        "protocol_version",
        "min_protocol_version",
        "max_protocol_version",
        "transports",
        "max_outbound_message_size",
        "implementation_version",
    ] {
        assert!(
            !wire.contains(v3_only),
            "v2-shaped ProtocolInfo must stay byte-identical: `{v3_only}` leaked into {wire}"
        );
    }
}
