//! End-to-end protocol v3 (P1) negotiation tests through the real WebSocket
//! stack: a client advertising `protocol_version: 3` is negotiated to v3 and
//! sees `ProtocolInfo.protocol_version == Some(3)`, while a client omitting the
//! fields is recorded as v2 / relay-only. Also exercises the `/v3/ws` alias
//! default.

mod test_helpers;
mod websocket_test_helpers;

use futures_util::{SinkExt, StreamExt};
use signal_fish_server::config::AppRegistrationEntry;
use signal_fish_server::protocol::{
    ClientMessage, ErrorCode, RoomOperationRequest, ServerMessage, Topology, Transport,
    PROTOCOL_INFO_TRANSPORT_WEBSOCKET, ROOM_OPERATION_IDS_CAPABILITY,
};
use signal_fish_server::server::{EnhancedGameServer, ServerConfig};
use signal_fish_server::websocket::{create_router, websocket_route_v3};
use std::sync::Arc;
use test_helpers::{test_protocol_config, test_server_config, RunningTestServer};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use websocket_test_helpers::{next_server_message_within, WsStream};

const APP_ID: &str = "v3-test-app";
const SERVER_MESSAGE_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(5);

fn app_entry() -> AppRegistrationEntry {
    AppRegistrationEntry {
        app_id: APP_ID.to_string(),
        app_name: "V3 Test App".to_string(),
        max_rooms: Some(10),
        max_players_per_room: Some(8),
        rate_limit_per_minute: Some(600),
        max_relay_bytes: None,
        require_connect_token: None,
    }
}

async fn start_allowlist_server() -> RunningTestServer {
    start_server_with_app_policy_and_stats(true, 0).await
}

async fn start_open_policy_server() -> RunningTestServer {
    start_server_with_app_policy_and_stats(false, 0).await
}

async fn start_server_with_app_policy_and_stats(
    app_id_allowlist_enabled: bool,
    delivery_stats_interval_secs: u64,
) -> RunningTestServer {
    let mut server_config: ServerConfig = test_server_config();
    server_config.app_id_allowlist_enabled = app_id_allowlist_enabled;
    server_config.websocket_config.delivery_stats_interval_secs = delivery_stats_interval_secs;

    let mut protocol_config = test_protocol_config();
    protocol_config.sdk_compatibility.enforce = false;

    let game_server = EnhancedGameServer::new(
        server_config,
        protocol_config,
        signal_fish_server::config::RelayTypeConfig::default(),
        signal_fish_server::config::SessionConfig::default(),
        signal_fish_server::config::TurnConfig::default(),
        signal_fish_server::database::DatabaseConfig::InMemory,
        signal_fish_server::config::MetricsConfig::default(),
        signal_fish_server::config::CoordinationConfig::default(),
        signal_fish_server::config::TransportSecurityConfig::default(),
        app_id_allowlist_enabled
            .then(app_entry)
            .into_iter()
            .collect(),
    )
    .await
    .expect("server builds");

    start_server(game_server).await
}

async fn start_v3_only_server(app_id_allowlist_enabled: bool) -> RunningTestServer {
    start_server_with_bounds(app_id_allowlist_enabled, 3, 3).await
}

async fn start_server_with_bounds(
    app_id_allowlist_enabled: bool,
    minimum: u16,
    maximum: u16,
) -> RunningTestServer {
    let mut server_config: ServerConfig = test_server_config();
    server_config.app_id_allowlist_enabled = app_id_allowlist_enabled;

    let mut protocol_config = test_protocol_config();
    protocol_config.sdk_compatibility.enforce = false;
    protocol_config.min_protocol_version = minimum;
    protocol_config.max_protocol_version = maximum;

    let game_server = EnhancedGameServer::new(
        server_config,
        protocol_config,
        signal_fish_server::config::RelayTypeConfig::default(),
        signal_fish_server::config::SessionConfig::default(),
        signal_fish_server::config::TurnConfig::default(),
        signal_fish_server::database::DatabaseConfig::InMemory,
        signal_fish_server::config::MetricsConfig::default(),
        signal_fish_server::config::CoordinationConfig::default(),
        signal_fish_server::config::TransportSecurityConfig::default(),
        app_id_allowlist_enabled
            .then(app_entry)
            .into_iter()
            .collect(),
    )
    .await
    .expect("server builds");

    start_server(game_server).await
}

async fn start_server(game_server: Arc<EnhancedGameServer>) -> RunningTestServer {
    // Mirror main.rs wiring: enhanced router nested under /v2, plus a top-level
    // /v3/ws alias sharing the same connection handler.
    let enhanced_router = create_router("http://localhost:3000").with_state(game_server.clone());
    let combined_router = axum::Router::new()
        .nest("/v2", enhanced_router)
        .route("/v3/ws", websocket_route_v3("http://localhost:3000"))
        .fallback(|| async { "Use /v2/ws or /v3/ws" })
        .with_state(game_server.clone());

    RunningTestServer::spawn(game_server, combined_router).await
}

async fn connect(addr: std::net::SocketAddr, path: &str) -> WsStream {
    let url = format!("ws://{addr}{path}");
    let (ws, _) = tokio::time::timeout(tokio::time::Duration::from_secs(10), connect_async(&url))
        .await
        .expect("connect timeout")
        .expect("connect");
    ws
}

async fn next_server_message(ws: &mut WsStream) -> ServerMessage {
    next_server_message_within(ws, SERVER_MESSAGE_TIMEOUT, "next server message").await
}

/// Authenticate and return the `ProtocolInfo` payload (skips the preceding
/// `Authenticated` message).
async fn authenticate(ws: &mut WsStream, auth: ClientMessage) -> ServerMessage {
    let json = serde_json::to_string(&auth).unwrap();
    ws.send(Message::Text(json.into())).await.unwrap();

    // First the Authenticated success, then ProtocolInfo.
    let first = next_server_message(ws).await;
    assert!(
        matches!(first, ServerMessage::Authenticated { .. }),
        "expected Authenticated first, got {first:?}"
    );
    next_server_message(ws).await
}

#[tokio::test]
async fn v3_client_negotiates_v3_and_protocol_info_reports_it() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(3),
        supported_transports: Some(vec![Transport::Relay, Transport::WebRtc]),
        supported_topologies: Some(vec![Topology::Relay, Topology::Mesh]),
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(info.protocol_version, Some(3));
            assert_eq!(info.min_protocol_version, Some(2));
            assert_eq!(
                info.max_protocol_version,
                Some(3),
                "default deployment ceiling is v3"
            );
            assert_eq!(
                info.transports,
                Some(vec![PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()])
            );
            assert_eq!(
                info.max_outbound_message_size,
                Some(test_server_config().max_outbound_message_size)
            );
            assert_eq!(
                info.implementation_version,
                Some(env!("CARGO_PKG_VERSION").to_string()),
                "authenticated v3 clients learn the exact server release (issue #631)"
            );
            assert!(
                !info
                    .capabilities
                    .iter()
                    .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY),
                "v3 alone must not enable an unrequested wire extension"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

/// Per-encoding game-data size ceilings are disclosed to v3 clients only
/// (issue #634): present in canonical encoding order when the deployment
/// configures `security.max_game_data_bytes`, absent on negotiated v2
/// connections (frozen v2 wire shape), and absent on v3 when every capped
/// encoding is disabled (an inert cap is not advertised).
#[tokio::test]
async fn game_data_size_ceilings_are_disclosed_to_v3_clients_only() {
    use signal_fish_server::config::GameDataBytesLimits;
    use signal_fish_server::protocol::{GameDataEncoding, GameDataLimitPayload};

    fn auth(protocol_version: Option<u16>) -> ClientMessage {
        ClientMessage::Authenticate {
            app_id: APP_ID.to_string(),
            connect_token: None,
            sdk_version: None,
            platform: None,
            game_data_format: None,
            protocol_version,
            supported_transports: None,
            supported_topologies: None,
            requested_capabilities: None,
            game_data_codecs: None,
        }
    }

    async fn protocol_info_after_auth(
        addr: std::net::SocketAddr,
        path: &str,
        auth: ClientMessage,
    ) -> signal_fish_server::protocol::ProtocolInfoPayload {
        let mut ws = connect(addr, path).await;
        match authenticate(&mut ws, auth).await {
            ServerMessage::ProtocolInfo(info) => *info,
            other => panic!("expected ProtocolInfo, got {other:?}"),
        }
    }

    async fn start_server_with(
        server_config: ServerConfig,
        protocol_config: signal_fish_server::config::ProtocolConfig,
    ) -> RunningTestServer {
        let game_server = EnhancedGameServer::new(
            server_config,
            protocol_config,
            signal_fish_server::config::RelayTypeConfig::default(),
            signal_fish_server::config::SessionConfig::default(),
            signal_fish_server::config::TurnConfig::default(),
            signal_fish_server::database::DatabaseConfig::InMemory,
            signal_fish_server::config::MetricsConfig::default(),
            signal_fish_server::config::CoordinationConfig::default(),
            signal_fish_server::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("server builds");
        start_server(game_server).await
    }

    // Server with caps on both opt-in encodings, both knobs enabled.
    let mut capped_config = test_server_config();
    capped_config.max_game_data_bytes = Some(GameDataBytesLimits {
        rkyv: Some(1024),
        protobuf: Some(2048),
        ..Default::default()
    });
    let mut capped_protocol = test_protocol_config();
    capped_protocol.enable_rkyv_game_data = true;
    capped_protocol.enable_protobuf_game_data = true;
    let capped_server = start_server_with(capped_config, capped_protocol).await;
    let addr = capped_server.addr();

    // v3 client: caps disclosed in canonical order.
    let info = protocol_info_after_auth(addr, "/v3/ws", auth(Some(3))).await;
    assert_eq!(
        info.game_data_limits,
        Some(vec![
            GameDataLimitPayload {
                encoding: GameDataEncoding::Rkyv,
                max_bytes: 1024
            },
            GameDataLimitPayload {
                encoding: GameDataEncoding::Protobuf,
                max_bytes: 2048
            },
        ]),
        "v3 clients learn the deployment's per-encoding ceilings in canonical order"
    );

    // Same caps, negotiated v2 client: the frozen v2 wire shape carries no
    // disclosure.
    let v2_info = protocol_info_after_auth(addr, "/v2/ws", auth(None)).await;
    assert_eq!(
        v2_info.game_data_limits, None,
        "negotiated v2 connections keep the frozen wire shape"
    );
    capped_server.shutdown().await;

    // Server with a cap only on a disabled encoding: the inert cap is not
    // advertised, and the whole field stays absent.
    let mut inert_config = test_server_config();
    inert_config.max_game_data_bytes = Some(GameDataBytesLimits {
        rkyv: Some(1024),
        ..Default::default()
    });
    let inert_server = start_server_with(inert_config, test_protocol_config()).await;
    let inert_info = protocol_info_after_auth(inert_server.addr(), "/v3/ws", auth(Some(3))).await;
    inert_server.shutdown().await;
    assert_eq!(
        inert_info.game_data_limits, None,
        "a cap on a disabled encoding must not be advertised"
    );
}

#[tokio::test]
async fn delivery_advisories_wait_for_handshake_complete_protocol_info() {
    for app_id_allowlist_enabled in [true, false] {
        let running_server =
            start_server_with_app_policy_and_stats(app_id_allowlist_enabled, 1).await;
        let addr = running_server.addr();
        let mut ws = connect(addr, "/v3/ws").await;

        let early_message =
            tokio::time::timeout(tokio::time::Duration::from_millis(1_200), ws.next()).await;
        assert!(
            early_message.is_err(),
            "app_id_allowlist_enabled={app_id_allowlist_enabled}: delivery advisory arrived before optional Authenticate"
        );

        match authenticate(&mut ws, version_only_auth(Some(3))).await {
            ServerMessage::ProtocolInfo(info) => assert_eq!(info.protocol_version, Some(3)),
            other => panic!("expected ProtocolInfo, got {other:?}"),
        }

        assert!(
            matches!(
                next_server_message(&mut ws).await,
                ServerMessage::RelayStats { .. }
            ),
            "app_id_allowlist_enabled={app_id_allowlist_enabled}: expected RelayStats after ProtocolInfo"
        );
        match next_server_message(&mut ws).await {
            ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
            other => panic!(
                "app_id_allowlist_enabled={app_id_allowlist_enabled}: expected trailing counter snapshot, got {other:?}"
            ),
        }
        running_server.shutdown().await;
    }
}

#[tokio::test]
async fn open_policy_endpoint_default_starts_advisories_after_first_application_baseline() {
    let running_server = start_server_with_app_policy_and_stats(false, 1).await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v3/ws").await;
    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
    ))
    .await
    .unwrap();

    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::Pong
    ));
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::RelayStats { .. }
    ));
    match next_server_message(&mut ws).await {
        ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
        other => panic!("expected trailing counter snapshot, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn open_policy_binary_rejection_starts_endpoint_default_advisories() {
    let running_server = start_server_with_app_policy_and_stats(false, 1).await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v3/ws").await;
    ws.send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();

    match next_server_message(&mut ws).await {
        ServerMessage::Error { error_code, .. } => {
            assert_eq!(
                error_code,
                Some(signal_fish_server::protocol::ErrorCode::InvalidInput)
            );
        }
        other => panic!("expected binary-format rejection, got {other:?}"),
    }
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::RelayStats { .. }
    ));
    match next_server_message(&mut ws).await {
        ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
        other => panic!("expected trailing counter snapshot, got {other:?}"),
    }
    running_server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Protocol v3: the [2, 3] clamp matrix end-to-end (matches the config-level
// matrix in tests/protocol_v3_negotiation.rs::v3_negotiation_clamp_matrix).
// ---------------------------------------------------------------------------

/// Build an Authenticate message advertising only `protocol_version`.
fn version_only_auth(protocol_version: Option<u16>) -> ClientMessage {
    ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    }
}

#[tokio::test]
async fn v3_client_negotiates_v3_on_default_server() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    match authenticate(&mut ws, version_only_auth(Some(3))).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(info.protocol_version, Some(3), "client asks 3 => gets 3");
            assert_eq!(info.min_protocol_version, Some(2));
            assert_eq!(info.max_protocol_version, Some(3));
            assert_eq!(
                info.transports,
                Some(vec![PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()])
            );
            assert!(
                !info
                    .capabilities
                    .iter()
                    .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY),
                "an explicit v3 version still requires an explicit capability request"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn future_v4_client_is_clamped_to_v3() {
    // A stale v3-era (or future) client that still advertises 4/5 negotiates
    // down to the build ceiling (3) — v4+ is not a negotiated version.
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    for asked in [Some(4), Some(5)] {
        match authenticate(&mut ws, version_only_auth(asked)).await {
            ServerMessage::ProtocolInfo(info) => {
                assert_eq!(
                    info.protocol_version,
                    Some(3),
                    "client asks {asked:?} => clamped down to the build ceiling (3)"
                );
                assert_eq!(
                    info.transports,
                    Some(vec![PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()])
                );
            }
            other => panic!("expected ProtocolInfo, got {other:?}"),
        }
        ws = connect(addr, "/v2/ws").await;
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v2_client_stays_v2_on_default_server() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    match authenticate(&mut ws, version_only_auth(Some(2))).await {
        ServerMessage::ProtocolInfo(info) => {
            // A v2-negotiated client gets the FROZEN v2 ProtocolInfo: the v3
            // version-negotiation fields are additive (gated on negotiated >= 3)
            // and so are all absent. `None` here is exactly "not upgraded" —
            // a v3 client would instead see `protocol_version = Some(3)`.
            assert_eq!(
                info.protocol_version, None,
                "v3 is opt-in: a v2 client is never upgraded (no version echo)"
            );
            assert_eq!(info.min_protocol_version, None);
            assert_eq!(info.max_protocol_version, None);
            assert_eq!(info.transports, None);
            assert_eq!(info.max_outbound_message_size, None);
            assert_eq!(
                info.implementation_version, None,
                "the frozen v2 ProtocolInfo stays byte-identical: no implementation_version"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v3_only_server_rejects_explicit_v2_instead_of_silently_upgrading() {
    let running_server = start_v3_only_server(true).await;
    let mut ws = connect(running_server.addr(), "/v3/ws").await;

    let json = serde_json::to_string(&version_only_auth(Some(2))).unwrap();
    ws.send(Message::Text(json.into())).await.unwrap();

    match next_server_message(&mut ws).await {
        ServerMessage::AuthenticationError { error, error_code } => {
            assert_eq!(error_code, ErrorCode::UnsupportedProtocolVersion);
            assert!(error.contains("below the server minimum 3"), "{error}");
        }
        other => panic!("expected protocol AuthenticationError, got {other:?}"),
    }
    running_server.shutdown().await;
}

/// A refused pending handshake must still accept a valid route-default retry.
#[tokio::test]
async fn pending_v3_handshake_can_retry_after_below_floor_refusal() {
    let running_server = start_v3_only_server(true).await;
    let mut ws = connect(running_server.addr(), "/v3/ws").await;
    ws.send(Message::Text(
        serde_json::to_string(&version_only_auth(Some(2)))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::AuthenticationError {
            error_code: ErrorCode::UnsupportedProtocolVersion,
            ..
        }
    ));
    match authenticate(&mut ws, version_only_auth(None)).await {
        ServerMessage::ProtocolInfo(info) => assert_eq!(info.protocol_version, Some(3)),
        other => panic!("pending handshake must accept the route default after refusal: {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn open_policy_v3_only_server_rejects_v2_endpoint_default() {
    let running_server = start_v3_only_server(false).await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;

    match next_server_message(&mut ws).await {
        ServerMessage::AuthenticationError { error, error_code } => {
            assert_eq!(error_code, ErrorCode::UnsupportedProtocolVersion);
            assert!(error.contains("below the server minimum 3"), "{error}");
        }
        other => panic!("expected protocol AuthenticationError, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn allowlist_disabled_v3_only_server_closes_after_explicit_v2_authenticate() {
    let running_server = start_v3_only_server(false).await;
    let mut ws = connect(running_server.addr(), "/v3/ws").await;

    let json = serde_json::to_string(&version_only_auth(Some(2))).unwrap();
    ws.send(Message::Text(json.into())).await.unwrap();

    match next_server_message(&mut ws).await {
        ServerMessage::AuthenticationError { error, error_code } => {
            assert_eq!(error_code, ErrorCode::UnsupportedProtocolVersion);
            assert!(error.contains("below the server minimum 3"), "{error}");
        }
        other => panic!("expected protocol AuthenticationError, got {other:?}"),
    }

    let closed = tokio::time::timeout(SERVER_MESSAGE_TIMEOUT, ws.next())
        .await
        .expect("server must close the provisionally handshake-complete socket");
    assert!(
        matches!(closed, None | Some(Ok(Message::Close(_)))),
        "unsupported allowlist-disabled negotiation must close without application processing: {closed:?}"
    );
    running_server.shutdown().await;
}

#[tokio::test]
async fn v3_client_is_clamped_to_v2_when_deployment_caps_at_v2() {
    // Deployment clamps `protocol.max_protocol_version` back to 2 (pure v2): a
    // v3 client is negotiated down to 2 and told so via ProtocolInfo.
    let mut server_config: ServerConfig = test_server_config();
    server_config.app_id_allowlist_enabled = true;

    let mut protocol_config = test_protocol_config();
    protocol_config.sdk_compatibility.enforce = false;
    protocol_config.max_protocol_version = 2;

    let game_server = EnhancedGameServer::new(
        server_config,
        protocol_config,
        signal_fish_server::config::RelayTypeConfig::default(),
        signal_fish_server::config::SessionConfig::default(),
        signal_fish_server::config::TurnConfig::default(),
        signal_fish_server::database::DatabaseConfig::InMemory,
        signal_fish_server::config::MetricsConfig::default(),
        signal_fish_server::config::CoordinationConfig::default(),
        signal_fish_server::config::TransportSecurityConfig::default(),
        vec![app_entry()],
    )
    .await
    .expect("server builds");
    let running_server = start_server(game_server).await;
    let addr = running_server.addr();

    let mut ws = connect(addr, "/v2/ws").await;
    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(3),
        supported_transports: Some(vec![Transport::WebRtc, Transport::Direct]),
        supported_topologies: Some(vec![Topology::Mesh, Topology::Host]),
        requested_capabilities: Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]),
        game_data_codecs: None,
    };
    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            // Clamped down to 2 (< 3), so the client is served the frozen v2
            // ProtocolInfo with no version fields — observably distinct from an
            // un-clamped v3 client, which would see `protocol_version = Some(3)`.
            assert_eq!(
                info.protocol_version, None,
                "config-clamped server negotiates a v3 client down to 2 (frozen v2 ProtocolInfo)"
            );
            assert_eq!(info.max_protocol_version, None);
            assert_eq!(info.transports, None);
            assert!(
                !info
                    .capabilities
                    .iter()
                    .any(|value| value == ROOM_OPERATION_IDS_CAPABILITY),
                "the negotiated version must gate extensions even when the client requests v3"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    let operation = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(1),
        operation: Box::new(RoomOperationRequest::LeaveRoom),
    };
    ws.send(Message::Text(
        serde_json::to_string(&operation).unwrap().into(),
    ))
    .await
    .expect("send unnegotiated operation");
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::Error {
            error_code: Some(ErrorCode::UnsupportedProtocolVersion),
            ..
        }
    ));
    running_server.shutdown().await;
}

#[tokio::test]
async fn v2_client_omitting_fields_is_recorded_as_v2() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(info.protocol_version, None);
            assert_eq!(info.min_protocol_version, None);
            assert_eq!(info.max_protocol_version, None);
            assert_eq!(info.transports, None);
            let value = serde_json::to_value(&info).expect("serializes");
            assert!(
                value.get("protocol_version").is_none()
                    && value.get("min_protocol_version").is_none()
                    && value.get("max_protocol_version").is_none()
                    && value.get("transports").is_none(),
                "negotiated v2 ProtocolInfo must not serialize v3-only keys: {value}"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v3_ws_alias_defaults_to_v3_when_client_omits_version() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    // Connect to the /v3/ws alias and omit protocol_version entirely.
    let mut ws = connect(addr, "/v3/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(
                info.protocol_version,
                Some(3),
                "/v3/ws path should default the omitted version to 3"
            );
            assert_eq!(
                info.transports,
                Some(vec![PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()])
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v3_ws_alias_respects_explicit_client_version_over_path_default() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    // Connect to /v3/ws but explicitly advertise v2: the explicit client value
    // must take precedence over the path default (3).
    let mut ws = connect(addr, "/v3/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(2),
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(
                info.protocol_version, None,
                "explicit protocol_version:2 must beat the /v3/ws path default"
            );
            assert_eq!(info.min_protocol_version, None);
            assert_eq!(info.max_protocol_version, None);
            assert_eq!(info.transports, None);
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v2_ws_alias_defaults_to_v2_when_client_omits_version() {
    let running_server = start_allowlist_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v2/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(info.protocol_version, None);
            assert_eq!(info.transports, None);
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn allowlist_disabled_v3_ws_authenticate_still_negotiates_v3_webrtc() {
    let running_server = start_open_policy_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v3/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: Some(vec![Transport::Relay, Transport::WebRtc]),
        supported_topologies: Some(vec![Topology::Relay, Topology::Mesh]),
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(
                info.protocol_version,
                Some(3),
                "allowlist-disabled /v3/ws Authenticate must still apply the path default"
            );
            assert_eq!(
                info.transports,
                Some(vec![PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()])
            );
            assert!(
                !info
                    .capabilities
                    .iter()
                    .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY),
                "open-policy authentication still requires an explicit capability request"
            );
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn open_policy_v3_ws_respects_explicit_v2_without_version_fields() {
    let running_server = start_open_policy_server().await;
    let addr = running_server.addr();
    let mut ws = connect(addr, "/v3/ws").await;

    let auth = ClientMessage::Authenticate {
        app_id: APP_ID.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(2),
        supported_transports: Some(vec![Transport::Relay, Transport::WebRtc]),
        supported_topologies: Some(vec![Topology::Relay, Topology::Mesh]),
        requested_capabilities: None,
        game_data_codecs: None,
    };

    match authenticate(&mut ws, auth).await {
        ServerMessage::ProtocolInfo(info) => {
            assert_eq!(info.protocol_version, None);
            assert_eq!(info.min_protocol_version, None);
            assert_eq!(info.max_protocol_version, None);
            assert_eq!(info.transports, None);
        }
        other => panic!("expected ProtocolInfo, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn v2_downgrade_does_not_enable_room_operation_envelopes() {
    let running_server = start_allowlist_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;
    let mut auth = version_only_auth(Some(2));
    let ClientMessage::Authenticate {
        requested_capabilities,
        ..
    } = &mut auth
    else {
        unreachable!("version_only_auth returns Authenticate")
    };
    *requested_capabilities = Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]);

    let info = authenticate(&mut ws, auth).await;
    let ServerMessage::ProtocolInfo(info) = info else {
        panic!("expected ProtocolInfo, got {info:?}");
    };
    assert!(
        !info
            .capabilities
            .iter()
            .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY),
        "a v2 connection cannot negotiate the additive operation envelope"
    );

    let message = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(1),
        operation: Box::new(RoomOperationRequest::LeaveRoom),
    };
    ws.send(Message::Text(
        serde_json::to_string(&message)
            .expect("serialize RoomOperation")
            .into(),
    ))
    .await
    .expect("send RoomOperation");
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::Error {
            error_code: Some(ErrorCode::UnsupportedProtocolVersion),
            ..
        }
    ));
    running_server.shutdown().await;
}

/// A negotiated-v3 connection that simply never requested
/// `room_operation_ids` has a valid session version; only the capability
/// constraint is unmet, so the precise answer is `INVALID_INPUT` naming the
/// capability. `UNSUPPORTED_PROTOCOL_VERSION` ("upgrade the client") would be
/// wrong retry guidance. A pre-v3 connection instead keeps
/// `UNSUPPORTED_PROTOCOL_VERSION`
/// (see [`v2_downgrade_does_not_enable_room_operation_envelopes`]).
#[tokio::test]
async fn room_operation_without_negotiated_capability_answers_invalid_input() {
    let running_server = start_allowlist_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;

    let info = authenticate(&mut ws, version_only_auth(Some(3))).await;
    let ServerMessage::ProtocolInfo(info) = info else {
        panic!("expected ProtocolInfo, got {info:?}");
    };
    assert_eq!(info.protocol_version, Some(3));
    assert!(
        !info
            .capabilities
            .iter()
            .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY),
        "the handshake must not grant room_operation_ids unprompted"
    );

    let message = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(2),
        operation: Box::new(RoomOperationRequest::LeaveRoom),
    };
    ws.send(Message::Text(
        serde_json::to_string(&message)
            .expect("serialize RoomOperation")
            .into(),
    ))
    .await
    .expect("send RoomOperation");
    match next_server_message(&mut ws).await {
        ServerMessage::Error {
            message,
            error_code,
            ..
        } => {
            assert_eq!(error_code, Some(ErrorCode::InvalidInput));
            assert!(
                message.contains("room_operation_ids"),
                "error must name the missing capability, got {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
    running_server.shutdown().await;
}

#[tokio::test]
async fn malformed_room_operation_error_is_explicitly_uncorrelated() {
    let running_server = start_allowlist_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;
    let mut auth = version_only_auth(Some(3));
    let ClientMessage::Authenticate {
        requested_capabilities,
        ..
    } = &mut auth
    else {
        unreachable!("version_only_auth returns Authenticate")
    };
    *requested_capabilities = Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]);
    let info = authenticate(&mut ws, auth).await;
    let ServerMessage::ProtocolInfo(info) = info else {
        panic!("expected ProtocolInfo, got {info:?}");
    };
    assert!(info
        .capabilities
        .iter()
        .any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY));

    ws.send(Message::Text(
        r#"{"type":"RoomOperation","data":{"operation_id":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","operation":{"type":"UnknownOperation"}}}"#
            .into(),
    ))
    .await
    .expect("send malformed inner operation");
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::Error {
            error_code: Some(ErrorCode::InvalidInput),
            ..
        }
    ));
    running_server.shutdown().await;
}

/// A duplicate Authenticate violates the documented must-be-first handshake
/// contract, so it must answer with a machine-readable refusal instead of
/// silence: a client whose duplicate-authenticate race waits on a second
/// `Authenticated` would otherwise hang until the socket idle deadline.
/// The connection itself stays alive; only the handshake attempt is refused.
#[tokio::test]
async fn duplicate_authenticate_answers_invalid_input_and_stays_connected() {
    let running_server = start_allowlist_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;

    let info = authenticate(&mut ws, version_only_auth(Some(3))).await;
    assert!(matches!(info, ServerMessage::ProtocolInfo(_)));

    ws.send(Message::Text(
        serde_json::to_string(&version_only_auth(Some(3)))
            .expect("serialize duplicate Authenticate")
            .into(),
    ))
    .await
    .expect("send duplicate Authenticate");
    match next_server_message(&mut ws).await {
        ServerMessage::Error {
            message,
            error_code,
        } => {
            assert_eq!(error_code, Some(ErrorCode::InvalidInput));
            assert!(
                message.contains("already completed"),
                "refusal must name the completed handshake, got {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }

    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
    ))
    .await
    .expect("send Ping");
    assert!(
        matches!(next_server_message(&mut ws).await, ServerMessage::Pong),
        "the refusal must not close the connection"
    );
    running_server.shutdown().await;
}

/// The open policy's optional Authenticate has the same must-be-first
/// contract once any application message (or an earlier Authenticate) was
/// accepted, including a re-Authenticate after a reconnect identity swap on
/// the same socket: the handshake is already complete, so the retry gets the
/// same coded refusal.
#[tokio::test]
async fn open_policy_duplicate_authenticate_answers_invalid_input() {
    let running_server = start_open_policy_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;

    let info = authenticate(&mut ws, version_only_auth(Some(3))).await;
    assert!(matches!(info, ServerMessage::ProtocolInfo(_)));

    ws.send(Message::Text(
        serde_json::to_string(&version_only_auth(Some(3)))
            .expect("serialize duplicate Authenticate")
            .into(),
    ))
    .await
    .expect("send duplicate Authenticate");
    match next_server_message(&mut ws).await {
        ServerMessage::Error {
            message,
            error_code,
        } => {
            assert_eq!(error_code, Some(ErrorCode::InvalidInput));
            assert!(
                message.contains("already completed"),
                "refusal must name the completed handshake, got {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
    running_server.shutdown().await;
}

/// A late Authenticate after an application message cannot retroactively
/// establish the handshake: the answer names the ordering violation instead
/// of silently ignoring the frame.
#[tokio::test]
async fn open_policy_late_authenticate_after_application_message_answers_invalid_input() {
    let running_server = start_open_policy_server().await;
    let mut ws = connect(running_server.addr(), "/v2/ws").await;

    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
    ))
    .await
    .expect("send Ping");
    assert!(matches!(
        next_server_message(&mut ws).await,
        ServerMessage::Pong
    ));

    ws.send(Message::Text(
        serde_json::to_string(&version_only_auth(Some(3)))
            .expect("serialize late Authenticate")
            .into(),
    ))
    .await
    .expect("send late Authenticate");
    match next_server_message(&mut ws).await {
        ServerMessage::Error {
            message,
            error_code,
        } => {
            assert_eq!(error_code, Some(ErrorCode::InvalidInput));
            assert!(
                message.contains("first"),
                "refusal must name the ordering violation, got {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
    running_server.shutdown().await;
}

/// #1464: constructor identity alone does not check live caller inputs or state.
#[tokio::test]
async fn configured_bounds_reach_live_handshake() {
    async fn send_auth(ws: &mut WsStream, offer: Option<u16>) {
        ws.send(Message::Text(
            serde_json::to_string(&version_only_auth(offer))
                .expect("serialize authentication")
                .into(),
        ))
        .await
        .expect("send authentication");
    }

    async fn assert_closed(ws: &mut WsStream) {
        let next = tokio::time::timeout(SERVER_MESSAGE_TIMEOUT, ws.next())
            .await
            .expect("refused open-policy socket must close");
        assert!(
            matches!(next, None | Some(Ok(Message::Close(_)))),
            "refused socket delivered another message: {next:?}"
        );
    }

    let mut outcomes = [0usize; 4];
    for (minimum, maximum) in [(2, 2), (2, 3), (3, 3)] {
        for allowlist in [true, false] {
            let running = start_server_with_bounds(allowlist, minimum, maximum).await;
            for (path, route_default) in [("/v2/ws", 2), ("/v3/ws", 3)] {
                /*
                    Open policy refuses an inadmissible route before Authenticate,
                    even if a later explicit offer would be accepted.
                */
                if !allowlist && route_default < minimum {
                    let mut ws = connect(running.addr(), path).await;
                    assert!(matches!(
                        next_server_message(&mut ws).await,
                        ServerMessage::AuthenticationError {
                            error_code: ErrorCode::UnsupportedProtocolVersion,
                            ..
                        }
                    ));
                    assert_closed(&mut ws).await;
                    outcomes[3] += 1;
                    continue;
                }
                for offer in [
                    None,
                    Some(0),
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(u16::MAX),
                ] {
                    let context = format!("bounds {minimum}..={maximum}, allowlist={allowlist}, {path}, offer={offer:?}");
                    let mut ws = connect(running.addr(), path).await;
                    send_auth(&mut ws, offer).await;
                    let mut expected = offer.unwrap_or(route_default).min(maximum);
                    if expected < minimum {
                        let refused = next_server_message(&mut ws).await;
                        assert!(
                            matches!(
                                refused,
                                ServerMessage::AuthenticationError {
                                    error_code: ErrorCode::UnsupportedProtocolVersion,
                                    ..
                                }
                            ),
                            "{context}: expected refusal, got {refused:?}"
                        );
                        if !allowlist {
                            assert_closed(&mut ws).await;
                            outcomes[2] += 1;
                            continue;
                        }
                        /* A pending refusal must permit retry on this socket. */
                        outcomes[1] += 1;
                        send_auth(&mut ws, Some(minimum)).await;
                        expected = minimum;
                    }
                    let authenticated = next_server_message(&mut ws).await;
                    assert!(
                        matches!(authenticated, ServerMessage::Authenticated { .. }),
                        "{context}: expected authentication, got {authenticated:?}"
                    );
                    let response = next_server_message(&mut ws).await;
                    let ServerMessage::ProtocolInfo(info) = response else {
                        panic!("{context}: expected protocol info, got {response:?}");
                    };
                    assert_eq!(
                        info.protocol_version,
                        (expected == 3).then_some(3),
                        "{context}"
                    );
                    assert_eq!(
                        info.min_protocol_version,
                        (expected == 3).then_some(minimum),
                        "{context}"
                    );
                    assert_eq!(
                        info.max_protocol_version,
                        (expected == 3).then_some(maximum),
                        "{context}"
                    );
                    // Exercise the stored handshake state after its two replies.
                    ws.send(Message::Text(
                        serde_json::to_string(&ClientMessage::Ping)
                            .expect("serialize ping")
                            .into(),
                    ))
                    .await
                    .expect("send ping after handshake");
                    assert!(
                        matches!(next_server_message(&mut ws).await, ServerMessage::Pong),
                        "{context}: completed handshake must permit application traffic"
                    );
                    ws.close(None).await.expect("close accepted socket");
                    outcomes[0] += 1;
                }
            }
            running.shutdown().await;
        }
    }
    assert_eq!(
        outcomes,
        [66, 15, 11, 1],
        "accepted, retried, closed after offer, closed before offer"
    );
}
