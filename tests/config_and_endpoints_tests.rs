//! Configuration loading and HTTP endpoint integration tests.
//!
//! Covers:
//! - Config loading from JSON (`SIGNAL_FISH_CONFIG_JSON`)
//! - Environment variable overrides (`SIGNAL_FISH__*`)
//! - Health endpoint (`/health`)
//! - Metrics endpoint (`/metrics`)

mod test_helpers;
mod websocket_test_helpers;

use axum::body::{to_bytes, Body};
use axum::http::{request, HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::Router;
use regex::Regex;
use signal_fish_server::config::{
    validate_config_security, AppRegistrationEntry, ClientAuthMode, Config, DashboardHistoryField,
    LogFormat, ProtocolConfig, TokenBindingConfig, TransportSecurityConfig,
};
use signal_fish_server::security::token_binding::TokenBindingScheme;
use signal_fish_server::websocket::{
    client_config_route, create_router, create_router_with_origin_policy, create_standalone_router,
    websocket_handler, websocket_handler_v3, websocket_route_v3,
    websocket_route_v3_with_origin_policy, WEBSOCKET_REQUEST_ID_HEADER,
    WEBSOCKET_UPGRADE_OUTCOME_HEADER,
};
use std::{
    fs,
    path::{Path, PathBuf},
};
use test_helpers::{
    create_test_server, create_test_server_with_transport_security, test_server_config,
    RunningTestServer,
};
use tower::ServiceExt as _;

struct TestRouter(Router);

struct TestGet<'a> {
    router: &'a Router,
    request: request::Builder,
}

struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: bytes::Bytes,
}

impl TestRouter {
    fn get(&self, path: &str) -> TestGet<'_> {
        TestGet {
            router: &self.0,
            request: Request::get(path),
        }
    }
}

impl TestGet<'_> {
    fn add_header(self, name: HeaderName, value: HeaderValue) -> Self {
        Self {
            request: self.request.header(name, value),
            ..self
        }
    }

    async fn send(self) -> TestResponse {
        let request = self.request.body(Body::empty()).expect("HTTP test request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let (parts, body) = response.into_parts();
        TestResponse {
            status: parts.status,
            headers: parts.headers,
            body: to_bytes(body, 8 * 1024 * 1024)
                .await
                .expect("HTTP test body"),
        }
    }
}

impl TestResponse {
    fn assert_status(&self, expected: StatusCode) -> &Self {
        assert_eq!(
            self.status,
            expected,
            "HTTP response: {}",
            String::from_utf8_lossy(&self.body)
        );
        self
    }

    fn assert_status_ok(&self) -> &Self {
        self.assert_status(StatusCode::OK)
    }

    fn assert_header(&self, name: HeaderName, expected: &str) -> &Self {
        assert_eq!(
            self.headers.get(&name).expect("response header"),
            expected,
            "header {name}"
        );
        self
    }

    fn contains_header(&self, name: HeaderName) -> bool {
        self.headers.contains_key(name)
    }

    fn assert_text(&self, expected: &str) {
        assert_eq!(self.text(), expected);
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).expect("UTF-8 response")
    }

    fn status_code(&self) -> StatusCode {
        self.status
    }

    fn as_bytes(&self) -> &[u8] {
        &self.body
    }

    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).expect("JSON response")
    }
}

fn repo_path(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in
        fs::read_dir(dir).unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
    {
        let path = entry
            .unwrap_or_else(|err| panic!("failed to read entry in {}: {err}", dir.display()))
            .path();
        if path.is_dir() {
            collect_markdown_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

#[derive(Clone, Copy)]
struct ConfigReferenceRow {
    env: &'static str,
    path: &'static str,
    default: Option<&'static str>,
}

const CONFIG_REFERENCE_ROWS: &[ConfigReferenceRow] = &[
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PORT",
        path: "port",
        default: Some("3536"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__DEFAULT_MAX_PLAYERS",
        path: "server.default_max_players",
        default: Some("8"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__PING_TIMEOUT",
        path: "server.ping_timeout",
        default: Some("30"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__ROOM_CLEANUP_INTERVAL",
        path: "server.room_cleanup_interval",
        default: Some("60"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__DRAIN_GRACE_SECS",
        path: "server.drain_grace_secs",
        default: Some("30"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__MAX_ROOMS_PER_GAME",
        path: "server.max_rooms_per_game",
        default: Some("5000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__MAX_ROOMS",
        path: "server.max_rooms",
        default: Some("10000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__EMPTY_ROOM_TIMEOUT",
        path: "server.empty_room_timeout",
        default: Some("300"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__INACTIVE_ROOM_TIMEOUT",
        path: "server.inactive_room_timeout",
        default: Some("3600"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__RECONNECTION_WINDOW",
        path: "server.reconnection_window",
        default: Some("300"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__EVENT_BUFFER_SIZE",
        path: "server.event_buffer_size",
        default: Some("100"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__ENABLE_RECONNECTION",
        path: "server.enable_reconnection",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__HEARTBEAT_THROTTLE_SECS",
        path: "server.heartbeat_throttle_secs",
        default: Some("30"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__REGION_ID",
        path: "server.region_id",
        default: Some("default"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__ROOM_CODE_PREFIX",
        path: "server.room_code_prefix",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__DEFAULT_MAX_SPECTATORS",
        path: "server.default_max_spectators",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__CORE_RUNTIMES",
        path: "server.core_runtimes",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SERVER__CORE_RUNTIMES_MIN_CONNECTIONS",
        path: "server.core_runtimes_min_connections",
        default: Some("3"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_ROOM_CREATIONS",
        path: "rate_limit.max_room_creations",
        default: Some("5"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__TIME_WINDOW",
        path: "rate_limit.time_window",
        default: Some("60"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_JOIN_ATTEMPTS",
        path: "rate_limit.max_join_attempts",
        default: Some("20"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_SIGNALS",
        path: "rate_limit.max_signals",
        default: Some("600"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_SIGNAL_ERRORS",
        path: "rate_limit.max_signal_errors",
        default: Some("60"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_INBOUND_ERROR_REPLIES",
        path: "rate_limit.max_inbound_error_replies",
        default: Some("3000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_RELAY_BYTES",
        path: "rate_limit.max_relay_bytes",
        default: Some("268435456"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RATE_LIMIT__MAX_ROOM_RELAY_BYTES",
        path: "rate_limit.max_room_relay_bytes",
        default: Some("1073741824"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__MAX_GAME_NAME_LENGTH",
        path: "protocol.max_game_name_length",
        default: Some("64"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ROOM_CODE_LENGTH",
        path: "protocol.room_code_length",
        default: Some("6"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__MAX_PLAYER_NAME_LENGTH",
        path: "protocol.max_player_name_length",
        default: Some("32"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__MAX_PLAYERS_LIMIT",
        path: "protocol.max_players_limit",
        default: Some("128"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ENABLE_MESSAGE_PACK_GAME_DATA",
        path: "protocol.enable_message_pack_game_data",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ENABLE_RKYV_GAME_DATA",
        path: "protocol.enable_rkyv_game_data",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ENABLE_PROTOBUF_GAME_DATA",
        path: "protocol.enable_protobuf_game_data",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA",
        path: "protocol.enable_compact_game_data",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS",
        path: "protocol.enable_game_data_codecs",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__MIN_PROTOCOL_VERSION",
        path: "protocol.min_protocol_version",
        default: Some("2"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__MAX_PROTOCOL_VERSION",
        path: "protocol.max_protocol_version",
        default: Some("3"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__ENFORCE",
        path: "protocol.sdk_compatibility.enforce",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__MINIMUM_VERSIONS",
        path: "protocol.sdk_compatibility.minimum_versions",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__RECOMMENDED_VERSIONS",
        path: "protocol.sdk_compatibility.recommended_versions",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__CAPABILITIES",
        path: "protocol.sdk_compatibility.capabilities",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__NOTES",
        path: "protocol.sdk_compatibility.notes",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOW_UNICODE_ALPHANUMERIC",
        path: "protocol.player_name_validation.allow_unicode_alphanumeric",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOW_SPACES",
        path: "protocol.player_name_validation.allow_spaces",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOW_LEADING_TRAILING_WHITESPACE",
        path: "protocol.player_name_validation.allow_leading_trailing_whitespace",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ALLOWED_SYMBOLS",
        path: "protocol.player_name_validation.allowed_symbols",
        default: Some(r#"["-","_"]"#),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__PROTOCOL__PLAYER_NAME_VALIDATION__ADDITIONAL_ALLOWED_CHARACTERS",
        path: "protocol.player_name_validation.additional_allowed_characters",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__DIR",
        path: "logging.dir",
        default: Some("logs"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__FILENAME",
        path: "logging.filename",
        default: Some("server.log"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__ROTATION",
        path: "logging.rotation",
        default: Some("daily"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__LEVEL",
        path: "logging.level",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__ENABLE_FILE_LOGGING",
        path: "logging.enable_file_logging",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__LOGGING__FORMAT",
        path: "logging.format",
        default: Some("json"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__CORS_ORIGINS",
        path: "security.cors_origins",
        default: Some("http://localhost:3000,http://localhost:5173"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST",
        path: "security.enforce_app_id_allowlist",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH",
        path: "security.require_metrics_auth",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN",
        path: "security.metrics_auth_token",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_MESSAGE_SIZE",
        path: "security.max_message_size",
        default: Some("65536"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_OUTBOUND_MESSAGE_SIZE",
        path: "security.max_outbound_message_size",
        default: Some("8388608"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_SIGNAL_BYTES",
        path: "security.max_signal_bytes",
        default: Some("16384"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_CONNECTION_INFO_BYTES",
        path: "security.max_connection_info_bytes",
        default: Some("8192"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_GAME_DATA_BYTES",
        path: "security.max_game_data_bytes",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_CONNECTIONS_PER_IP",
        path: "security.max_connections_per_ip",
        default: Some("64"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__MAX_CONNECTIONS",
        path: "security.max_connections",
        default: Some("20000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__ENABLED",
        path: "security.transport.tls.enabled",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__CERTIFICATE_PATH",
        path: "security.transport.tls.certificate_path",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__PRIVATE_KEY_PATH",
        path: "security.transport.tls.private_key_path",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__CLIENT_CA_CERT_PATH",
        path: "security.transport.tls.client_ca_cert_path",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__CLIENT_AUTH",
        path: "security.transport.tls.client_auth",
        default: Some("none"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__CRYPTO_PROVIDER",
        path: "security.transport.tls.crypto_provider",
        default: Some("ring"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TLS__LEAN_BUFFERS",
        path: "security.transport.tls.lean_buffers",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TOKEN_BINDING__ENABLED",
        path: "security.transport.token_binding.enabled",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TOKEN_BINDING__REQUIRED",
        path: "security.transport.token_binding.required",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TOKEN_BINDING__REQUIRE_CLIENT_FINGERPRINT",
        path: "security.transport.token_binding.require_client_fingerprint",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TOKEN_BINDING__SUBPROTOCOL",
        path: "security.transport.token_binding.subprotocol",
        default: Some("signalfish.tokenbinding.v2"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__TRANSPORT__TOKEN_BINDING__SCHEME",
        path: "security.transport.token_binding.scheme",
        default: Some("server_nonce_hkdf_sha256"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ALLOWED_APPS",
        path: "security.allowed_apps",
        default: Some("[]"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__APP_AUTH_PATH",
        path: "security.app_auth_path",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__CONNECT_TOKEN",
        path: "security.connect_token",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__SECURITY_HEADERS",
        path: "security.security_headers",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__ENABLED",
        path: "security.origin_gate.enabled",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__HEADER",
        path: "security.origin_gate.header",
        default: Some("x-signal-fish-origin"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__SECRET",
        path: "security.origin_gate.secret",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__PREVIOUS_SECRET",
        path: "security.origin_gate.previous_secret",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__EXEMPT_LOOPBACK",
        path: "security.origin_gate.exempt_loopback",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__ALLOWED_PATHS",
        path: "security.origin_gate.allowed_paths",
        default: Some("[]"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SECURITY__ORIGIN_GATE__CLIENT_IP_SOURCE",
        path: "security.origin_gate.client_ip_source",
        default: Some("null"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__COORDINATION__MEMBERSHIP_SNAPSHOT_INTERVAL_SECS",
        path: "coordination.membership_snapshot_interval_secs",
        default: Some("30"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_REFRESH_INTERVAL_SECS",
        path: "metrics.dashboard_cache_refresh_interval_secs",
        default: Some("5"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_TTL_SECS",
        path: "metrics.dashboard_cache_ttl_secs",
        default: Some("30"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_HISTORY_WINDOW_SECS",
        path: "metrics.dashboard_cache_history_window_secs",
        default: Some("300"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__METRICS__DASHBOARD_CACHE_HISTORY_FIELDS",
        path: "metrics.dashboard_cache_history_fields",
        default: Some(
            r#"["active_rooms","rooms_by_game","player_percentiles","game_percentiles"]"#,
        ),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RELAY_TYPES__DEFAULT_RELAY_TYPE",
        path: "relay_types.default_relay_type",
        default: Some("matchbox"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__RELAY_TYPES__GAME_RELAY_MAPPINGS",
        path: "relay_types.game_relay_mappings",
        default: Some("{}"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__DEFAULT_TOPOLOGY",
        path: "session.default_topology",
        default: Some("mesh"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__GAME_TOPOLOGY_MAPPINGS",
        path: "session.game_topology_mappings",
        default: Some("{}"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__ENABLE_WEBRTC",
        path: "session.enable_webrtc",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__ENABLE_DIRECT",
        path: "session.enable_direct",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__ENABLE_ICE_PREGATHER",
        path: "session.enable_ice_pregather",
        default: Some("true"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__SESSION__ICE_SERVERS",
        path: "session.ice_servers",
        default: Some("[]"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__TURN__ENABLED",
        path: "turn.enabled",
        default: Some("false"),
    },
    ConfigReferenceRow {
        // Empty string by default; not asserted against Config::default() here
        // (an empty default cell is awkward in the table), but its presence and
        // path are still validated.
        env: "SIGNAL_FISH__TURN__STATIC_AUTH_SECRET",
        path: "turn.static_auth_secret",
        default: None,
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__TURN__URLS",
        path: "turn.urls",
        default: Some("[]"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__TURN__STUN_URLS",
        path: "turn.stun_urls",
        default: Some("[\"stun:stun.l.google.com:19302\"]"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__TURN__CREDENTIAL_TTL_SECS",
        path: "turn.credential_ttl_secs",
        default: Some("3600"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__ENABLE_BATCHING",
        path: "websocket.enable_batching",
        default: Some("false"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__BATCH_SIZE",
        path: "websocket.batch_size",
        default: Some("10"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__BATCH_INTERVAL_MS",
        path: "websocket.batch_interval_ms",
        default: Some("16"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__AUTH_TIMEOUT_SECS",
        path: "websocket.auth_timeout_secs",
        default: Some("10"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__HTTP_HEADER_READ_TIMEOUT_SECS",
        path: "websocket.http_header_read_timeout_secs",
        default: Some("10"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__IDLE_TIMEOUT_SECS",
        path: "websocket.idle_timeout_secs",
        default: Some("300"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__SERVER_PING_INTERVAL_SECS",
        path: "websocket.server_ping_interval_secs",
        default: Some("10"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__PONG_TIMEOUT_SECS",
        path: "websocket.pong_timeout_secs",
        default: Some("5"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__SOCKET_SEND_BUFFER_BYTES",
        path: "websocket.socket_send_buffer_bytes",
        default: Some("65536"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__SEND_QUEUE_CAPACITY",
        path: "websocket.send_queue_capacity",
        default: Some("1024"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__CONTROL_QUEUE_CAPACITY",
        path: "websocket.control_queue_capacity",
        default: Some("128"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__SLOW_CONSUMER_TIMEOUT_MS",
        path: "websocket.slow_consumer_timeout_ms",
        default: Some("5000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__MAX_SOJOURN_MS",
        path: "websocket.max_sojourn_ms",
        default: Some("15000"),
    },
    ConfigReferenceRow {
        env: "SIGNAL_FISH__WEBSOCKET__DELIVERY_STATS_INTERVAL_SECS",
        path: "websocket.delivery_stats_interval_secs",
        default: Some("0"),
    },
];

#[derive(Debug, PartialEq, Eq)]
struct ParsedConfigRow {
    env: String,
    path: String,
    default: String,
}

fn strip_markdown_code(value: &str) -> String {
    value.trim().trim_matches('`').trim().to_string()
}

fn parse_config_reference_rows(content: &str) -> Vec<ParsedConfigRow> {
    content
        .lines()
        .filter_map(|line| {
            let cells = line
                .split('|')
                .skip(1)
                .map(strip_markdown_code)
                .collect::<Vec<_>>();
            if cells.len() < 3 || !cells[0].starts_with("SIGNAL_FISH__") {
                return None;
            }
            Some(ParsedConfigRow {
                env: cells[0].clone(),
                path: cells[1].clone(),
                default: cells[2].clone(),
            })
        })
        .collect()
}

fn config_value_at_path<'a>(
    root: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    path.split('.')
        .try_fold(root, |value, segment| value.get(segment))
}

fn render_doc_default(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::Array(_)
        | serde_json::Value::Object(_) => value.to_string(),
    }
}

fn assert_config_reference_rows(
    path: &Path,
    required_rows: &[ConfigReferenceRow],
    require_all_rows: bool,
) {
    let content = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    let parsed_rows = parse_config_reference_rows(&content);
    let mut violations = Vec::new();

    for expected in required_rows {
        match parsed_rows.iter().find(|row| row.env == expected.env) {
            Some(actual) if actual.path != expected.path => violations.push(format!(
                "{} documents {} as `{}`, expected `{}`",
                path.display(),
                expected.env,
                actual.path,
                expected.path
            )),
            Some(actual) => {
                if let Some(default) = expected.default {
                    if actual.default != default {
                        violations.push(format!(
                            "{} documents {} default as `{}`, expected `{}`",
                            path.display(),
                            expected.env,
                            actual.default,
                            default
                        ));
                    }
                }
            }
            None => violations.push(format!(
                "{} is missing required config reference row for `{}` ({})",
                path.display(),
                expected.env,
                expected.path
            )),
        }
    }

    if require_all_rows {
        for actual in parsed_rows {
            if !required_rows.iter().any(|row| row.env == actual.env) {
                violations.push(format!(
                    "{} documents unexpected config env var `{}`",
                    path.display(),
                    actual.env
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "config reference table drift found:\n{}",
        violations.join("\n")
    );
}

fn json_fence_blocks(content: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut in_json_block = false;
    let mut start_line = 0;
    let mut block = String::new();

    for (line_index, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_json_block {
                blocks.push((start_line, std::mem::take(&mut block)));
                in_json_block = false;
            } else if trimmed
                .trim_start_matches('`')
                .trim_start()
                .starts_with("json")
            {
                in_json_block = true;
                start_line = line_index + 1;
            }
            continue;
        }

        if in_json_block {
            block.push_str(line);
            block.push('\n');
        }
    }

    blocks
}

fn collect_config_enum_token_violations(
    label: &str,
    value: &serde_json::Value,
    violations: &mut Vec<String>,
) {
    for (pointer, allowed) in [
        ("/logging/format", &["json", "text"][..]),
        (
            "/security/transport/tls/client_auth",
            &["none", "optional", "require"][..],
        ),
        (
            "/security/transport/tls/crypto_provider",
            &["ring", "aws-lc-rs"][..],
        ),
        (
            "/security/transport/token_binding/scheme",
            &["server_nonce_hkdf_sha256"][..],
        ),
    ] {
        let Some(value) = value.pointer(pointer) else {
            continue;
        };
        let Some(token) = value.as_str() else {
            violations.push(format!("{label} has non-string `{pointer}` value: {value}"));
            continue;
        };
        if !allowed.contains(&token) {
            violations.push(format!(
                "{label} documents non-canonical `{pointer}` value `{token}`; expected one of: {}",
                allowed.join(", ")
            ));
        }
    }

    if let Some(fields) = value.pointer("/metrics/dashboard_cache_history_fields") {
        let Some(fields) = fields.as_array() else {
            violations.push(format!(
                "{label} has non-array `/metrics/dashboard_cache_history_fields` value: {fields}"
            ));
            return;
        };
        let allowed = [
            "active_rooms",
            "rooms_by_game",
            "player_percentiles",
            "game_percentiles",
            "active_connections",
            "rooms_created",
        ];
        for field in fields {
            let Some(token) = field.as_str() else {
                violations.push(format!(
                    "{label} has non-string dashboard history field value: {field}"
                ));
                continue;
            };
            if !allowed.contains(&token) {
                violations.push(format!(
                    "{label} documents non-canonical dashboard history field `{token}`; expected one of: {}",
                    allowed.join(", ")
                ));
            }
        }
    }
}

// ===========================================================================
// Config loading tests
// ===========================================================================

#[test]
fn test_config_default_values() {
    let config = Config::default();

    assert_eq!(config.port, 3536);
    assert_eq!(config.server.default_max_players, 8);
    assert_eq!(config.server.ping_timeout, 30);
    assert_eq!(config.websocket.server_ping_interval_secs, 10);
    assert_eq!(config.websocket.pong_timeout_secs, 5);
    assert_eq!(config.server.room_cleanup_interval, 60);
    assert_eq!(config.server.drain_grace_secs, 30);
    assert_eq!(config.server.max_rooms_per_game, 5_000);
    assert_eq!(config.server.max_rooms, 10_000);
    assert_eq!(config.server.empty_room_timeout, 300);
    assert_eq!(config.server.inactive_room_timeout, 3600);
    assert_eq!(config.protocol.room_code_length, 6);
    assert_eq!(config.protocol.max_game_name_length, 64);
    assert_eq!(config.protocol.max_player_name_length, 32);
    assert_eq!(config.protocol.max_players_limit, 128);
    assert_eq!(config.security.max_connections, 20_000);
    assert_eq!(config.security.max_connections_per_ip, 64);
    assert!(config.security.enforce_app_id_allowlist);
    assert!(config.security.require_metrics_auth);
}

/// The defaults admit the largest measured room (128 players, #2014), and the
/// limit still refuses a larger one (#2024).
#[tokio::test]
async fn default_player_limit_admits_a_128_player_room_and_refuses_129() {
    use signal_fish_server::protocol::{ErrorCode, ServerMessage};

    let server = test_helpers::create_test_server_with_config(
        test_helpers::test_server_config(),
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;
    for (seed, max_players, admitted) in [(1, 128, true), (2, 129, false)] {
        let player = uuid::Uuid::from_u128(seed);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
        server.connect_client(player, sender).await;
        server
            .handle_join_room(
                &player,
                "large-room".into(),
                None,
                "Host".into(),
                Some(max_players),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let reply = receiver.try_recv().expect("the join must get a reply");
        match reply.as_ref() {
            ServerMessage::RoomJoined(joined) => {
                assert!(admitted, "a {max_players}-player room must be refused");
                assert_eq!(joined.max_players, max_players);
            }
            ServerMessage::RoomJoinFailed { error_code, .. } => {
                assert!(!admitted, "a {max_players}-player room must be admitted");
                assert_eq!(*error_code, Some(ErrorCode::InvalidMaxPlayers));
            }
            other => panic!("unexpected reply for {max_players} players: {other:?}"),
        }
    }
}

#[test]
fn test_config_roundtrip_serialization() {
    let config = Config::default();
    let json = serde_json::to_string_pretty(&config).expect("serialization should succeed");
    let deserialized: Config = serde_json::from_str(&json).expect("deserialization should succeed");

    assert_eq!(config.port, deserialized.port);
    assert_eq!(
        config.server.default_max_players,
        deserialized.server.default_max_players
    );
    assert_eq!(
        config.rate_limit.max_room_creations,
        deserialized.rate_limit.max_room_creations
    );
    assert_eq!(
        config.protocol.max_game_name_length,
        deserialized.protocol.max_game_name_length
    );
}

#[test]
fn legacy_auth_maintenance_block_is_tolerated_but_not_serialized() {
    let config: Config = serde_json::from_str(
        r#"{
            "auth": {
                "rate_limit_cache_cleanup_interval_secs": 1,
                "rate_limit_cache_retention_secs": 2,
                "rate_limit_cache_alert_rows": 3
            }
        }"#,
    )
    .expect("legacy unknown auth keys remain tolerated during migration");

    let serialized = serde_json::to_value(config).expect("config serializes");
    assert!(
        serialized.get("auth").is_none(),
        "removed no-op auth maintenance settings must not be advertised"
    );
}

#[test]
fn test_config_from_json_string() {
    let json = r#"{
        "port": 9999,
        "server": {
            "default_max_players": 16,
            "region_id": "us-east-1"
        },
        "protocol": {
            "room_code_length": 8
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert_eq!(config.port, 9999);
    assert_eq!(config.server.default_max_players, 16);
    assert_eq!(config.server.region_id, "us-east-1");
    assert_eq!(config.protocol.room_code_length, 8);
    // Non-specified fields should remain at defaults
    assert_eq!(config.server.ping_timeout, 30);
}

#[test]
fn test_config_partial_json_uses_defaults_for_missing_fields() {
    let json = r#"{ "port": 4000 }"#;
    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert_eq!(config.port, 4000);
    // All other fields should be defaults
    assert_eq!(config.server.default_max_players, 8);
    assert_eq!(config.protocol.room_code_length, 6);
    assert_eq!(config.logging.dir, "logs");
}

#[test]
fn test_config_security_canonical_app_id_allowlist_round_trip() {
    let json = r#"{
        "security": {
            "enforce_app_id_allowlist": true,
            "allowed_apps": [
                {
                    "app_id": "my-game",
                    "app_name": "My Game",
                    "max_rooms": 100,
                    "max_players_per_room": 4,
                    "rate_limit_per_minute": 30
                }
            ]
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert!(config.security.enforce_app_id_allowlist);
    assert_eq!(config.security.allowed_apps.len(), 1);

    let app = &config.security.allowed_apps[0];
    assert_eq!(app.app_id, "my-game");
    assert_eq!(app.app_name, "My Game");
    assert_eq!(app.max_rooms, Some(100));
    assert_eq!(app.max_players_per_room, Some(4));
    assert_eq!(app.rate_limit_per_minute, Some(30));

    let serialized = serde_json::to_value(config).expect("config serializes");
    let security = serialized
        .get("security")
        .and_then(serde_json::Value::as_object)
        .expect("serialized config has security object");
    assert!(security.contains_key("enforce_app_id_allowlist"));
    assert!(security.contains_key("allowed_apps"));
    assert!(!security.contains_key("require_websocket_auth"));
    assert!(!security.contains_key("authorized_apps"));
    assert!(
        !serialized.to_string().contains("app_secret"),
        "canonical config must not advertise an unused client secret"
    );
}

/// The security subtree is strict-admission (#510): unknown keys — including
/// the legacy `app_secret` — are a hard error at the serde layer. The
/// legacy-secret discard contract lives one layer up in the loader intake,
/// which strips `app_secret` before deserialization (pinned in
/// `src/config/loader.rs`).
#[test]
fn test_config_security_app_entries_reject_unknown_keys() {
    let json = r#"{
        "security": {
            "enforce_app_id_allowlist": true,
            "allowed_apps": [{
                "app_id": "legacy-game",
                "app_secret": "must-not-be-retained",
                "app_name": "Legacy Game"
            }]
        }
    }"#;

    let error = serde_json::from_str::<Config>(json)
        .expect_err("unknown keys in a security app entry must be rejected");
    let error = error.to_string();
    assert!(
        error.contains("unknown field") && error.contains("app_secret"),
        "error must name the unknown key instead of silently dropping it: {error}"
    );
}

#[test]
fn test_config_security_rejects_mixed_canonical_and_legacy_app_access_keys() {
    let json = r#"{
        "security": {
            "enforce_app_id_allowlist": false,
            "require_websocket_auth": true
        }
    }"#;

    let error = serde_json::from_str::<Config>(json)
        .expect_err("mixed canonical and legacy keys must be rejected");
    assert!(error.to_string().contains("duplicate field"));
}

#[test]
fn test_config_security_rejects_mixed_canonical_and_legacy_app_lists() {
    let json = r#"{
        "security": {
            "allowed_apps": [],
            "authorized_apps": []
        }
    }"#;

    let error = serde_json::from_str::<Config>(json)
        .expect_err("mixed canonical and legacy app-list keys must be rejected");
    assert!(error.to_string().contains("duplicate field"));
}

#[test]
fn test_config_rate_limit_section() {
    let json = r#"{
        "rate_limit": {
            "max_room_creations": 20,
            "time_window": 120,
            "max_join_attempts": 50,
            "max_signals": 700,
            "max_signal_errors": 70
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert_eq!(config.rate_limit.max_room_creations, 20);
    assert_eq!(config.rate_limit.time_window, 120);
    assert_eq!(config.rate_limit.max_join_attempts, 50);
    assert_eq!(config.rate_limit.max_signals, 700);
    assert_eq!(config.rate_limit.max_signal_errors, 70);
}

#[test]
fn test_config_example_includes_all_rate_limit_fields() {
    let path = repo_path("config.example.json");
    let content = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    let value: serde_json::Value =
        serde_json::from_str(&content).expect("config.example.json must be valid JSON");
    let rate_limit = value
        .get("rate_limit")
        .and_then(serde_json::Value::as_object)
        .expect("config.example.json must include a rate_limit object");

    for key in [
        "max_room_creations",
        "time_window",
        "max_join_attempts",
        "max_signals",
        "max_signal_errors",
        "max_inbound_error_replies",
    ] {
        assert!(
            rate_limit.contains_key(key),
            "config.example.json rate_limit must document `{key}`"
        );
    }

    let config: Config =
        serde_json::from_str(&content).expect("config.example.json must parse as Config");
    // The example is the copy-paste starting point: it must pass the same
    // startup security validation the binary runs, including every knob the
    // example itself documents (a cap above max_message_size here would boot
    // nowhere).
    validate_config_security(&config)
        .expect("config.example.json must pass startup security validation");
    assert_eq!(config.rate_limit.max_signals, 600);
    assert_eq!(config.rate_limit.max_signal_errors, 60);
    assert_eq!(config.rate_limit.max_inbound_error_replies, 3000);
    assert_eq!(config.logging.format, LogFormat::Json);
    assert_eq!(
        value.pointer("/logging/format"),
        Some(&serde_json::json!("json")),
        "config.example.json must use the canonical lowercase logging format token"
    );

    // Protocol v3 session block (P3): the example must document every field.
    let session = value
        .get("session")
        .and_then(serde_json::Value::as_object)
        .expect("config.example.json must include a session object");
    for key in [
        "default_topology",
        "game_topology_mappings",
        "enable_webrtc",
        "enable_direct",
        "enable_ice_pregather",
        "ice_servers",
    ] {
        assert!(
            session.contains_key(key),
            "config.example.json session must document `{key}`"
        );
    }
    assert_eq!(
        config.session.default_topology,
        signal_fish_server::protocol::Topology::Mesh,
        "session.default_topology must default to mesh-first"
    );
    assert!(config.session.enable_webrtc);
    assert!(config.session.enable_direct);
    assert!(config.session.enable_ice_pregather);
    assert_eq!(
        value.pointer("/session/default_topology"),
        Some(&serde_json::json!("mesh")),
        "config.example.json must use the canonical lowercase topology token"
    );
    // The example config must pass session validation.
    config
        .session
        .validate()
        .expect("config.example.json session block must validate");

    // Protocol v3 TURN block (P4): the example must document every field.
    let turn = value
        .get("turn")
        .and_then(serde_json::Value::as_object)
        .expect("config.example.json must include a turn object");
    for key in [
        "enabled",
        "static_auth_secret",
        "urls",
        "stun_urls",
        "credential_ttl_secs",
    ] {
        assert!(
            turn.contains_key(key),
            "config.example.json turn must document `{key}`"
        );
    }
    assert_eq!(
        value.pointer("/turn/enabled"),
        Some(&serde_json::json!(false)),
        "config.example.json must ship with TURN disabled (relay-floor posture)"
    );
    // The example config must pass TURN validation.
    config
        .turn
        .validate()
        .expect("config.example.json turn block must validate");

    let websocket = value
        .get("websocket")
        .and_then(serde_json::Value::as_object)
        .expect("config.example.json must include a websocket object");
    for key in [
        "send_queue_capacity",
        "control_queue_capacity",
        "slow_consumer_timeout_ms",
        "max_sojourn_ms",
        "socket_send_buffer_bytes",
    ] {
        assert!(
            websocket.contains_key(key),
            "config.example.json websocket must document `{key}`"
        );
    }
    assert_eq!(config.websocket.control_queue_capacity, 128);
    assert_eq!(config.websocket.max_sojourn_ms, 15_000);
    assert_eq!(config.websocket.socket_send_buffer_bytes, 65_536);
    config
        .websocket
        .validate()
        .expect("config.example.json websocket block must validate");
}

#[test]
fn test_config_enum_tokens_are_canonical_and_backward_compatible() {
    assert_eq!(
        serde_json::to_string(&LogFormat::Json).unwrap(),
        r#""json""#
    );
    assert_eq!(
        serde_json::to_string(&LogFormat::Text).unwrap(),
        r#""text""#
    );
    assert_eq!(
        serde_json::from_str::<LogFormat>(r#""json""#).unwrap(),
        LogFormat::Json
    );
    assert_eq!(
        serde_json::from_str::<LogFormat>(r#""Json""#).unwrap(),
        LogFormat::Json
    );
    assert_eq!(
        serde_json::from_str::<LogFormat>(r#"" text ""#).unwrap(),
        LogFormat::Text
    );
    assert!(
        serde_json::from_str::<LogFormat>(r#""yaml""#).is_err(),
        "unknown logging formats must fail with a diagnostic instead of falling back silently"
    );

    assert_eq!(
        serde_json::to_string(&ClientAuthMode::None).unwrap(),
        r#""none""#
    );
    assert_eq!(
        serde_json::to_string(&ClientAuthMode::Optional).unwrap(),
        r#""optional""#
    );
    assert_eq!(
        serde_json::to_string(&ClientAuthMode::Require).unwrap(),
        r#""require""#
    );
    assert_eq!(
        serde_json::from_str::<ClientAuthMode>(r#""require""#).unwrap(),
        ClientAuthMode::Require
    );
    assert_eq!(
        serde_json::from_str::<ClientAuthMode>(r#""Require""#).unwrap(),
        ClientAuthMode::Require
    );
    assert_eq!(
        serde_json::from_str::<ClientAuthMode>(r#"" optional ""#).unwrap(),
        ClientAuthMode::Optional
    );
    assert!(
        serde_json::from_str::<ClientAuthMode>(r#""mutual_tls""#).is_err(),
        "unknown TLS client auth modes must not deserialize"
    );
    assert!(
        serde_json::from_str::<ClientAuthMode>(r#""re-quire""#).is_err(),
        "punctuated TLS client auth tokens must not be normalized into valid tokens"
    );

    assert_eq!(
        serde_json::to_string(&TokenBindingScheme::ServerNonceHkdfSha256).unwrap(),
        r#""server_nonce_hkdf_sha256""#
    );
    assert_eq!(
        serde_json::from_str::<TokenBindingScheme>(r#""server_nonce_hkdf_sha256""#).unwrap(),
        TokenBindingScheme::ServerNonceHkdfSha256
    );
    assert_eq!(
        serde_json::from_str::<TokenBindingScheme>(r#""ServerNonceHkdfSha256""#).unwrap(),
        TokenBindingScheme::ServerNonceHkdfSha256
    );
    assert_eq!(
        serde_json::from_str::<TokenBindingScheme>(r#""sec_websocket_key_sha256""#).unwrap(),
        TokenBindingScheme::SecWebsocketKeySha256,
        "legacy scheme syntax remains parseable for an actionable validation error"
    );
    assert!(
        serde_json::from_str::<TokenBindingScheme>(r#""unknown_scheme""#).is_err(),
        "unknown token binding schemes must not deserialize"
    );
    assert!(
        serde_json::from_str::<TokenBindingScheme>(r#""server-nonce-hkdf-sha256""#).is_err(),
        "punctuated token binding scheme tokens must not be normalized into valid tokens"
    );

    for (field, canonical, legacy) in [
        (
            DashboardHistoryField::ActiveRooms,
            "active_rooms",
            "ActiveRooms",
        ),
        (
            DashboardHistoryField::RoomsByGame,
            "rooms_by_game",
            "RoomsByGame",
        ),
        (
            DashboardHistoryField::PlayerPercentiles,
            "player_percentiles",
            "PlayerPercentiles",
        ),
        (
            DashboardHistoryField::GamePercentiles,
            "game_percentiles",
            "GamePercentiles",
        ),
        (
            DashboardHistoryField::ActiveConnections,
            "active_connections",
            "ActiveConnections",
        ),
        (
            DashboardHistoryField::RoomsCreated,
            "rooms_created",
            "RoomsCreated",
        ),
    ] {
        assert_eq!(
            serde_json::to_string(&field).unwrap(),
            format!(r#""{canonical}""#)
        );
        assert_eq!(
            serde_json::from_str::<DashboardHistoryField>(&format!(r#""{canonical}""#)).unwrap(),
            field
        );
        assert_eq!(
            serde_json::from_str::<DashboardHistoryField>(&format!(r#""{legacy}""#)).unwrap(),
            field
        );
    }
    assert!(
        serde_json::from_str::<DashboardHistoryField>(r#""latency_p99""#).is_err(),
        "unknown dashboard history fields must not deserialize"
    );
    assert!(
        serde_json::from_str::<DashboardHistoryField>(r#""active-rooms""#).is_err(),
        "hyphenated dashboard history fields must not be normalized into valid tokens"
    );
    assert!(
        serde_json::from_str::<DashboardHistoryField>(r#"" Active Rooms ""#).is_err(),
        "space-separated dashboard history fields must not be normalized into valid tokens"
    );
}

#[test]
fn test_config_reference_expected_defaults_match_code() {
    let config = serde_json::to_value(Config::default()).expect("default config serializes");
    let mut violations = Vec::new();

    for row in CONFIG_REFERENCE_ROWS {
        let Some(expected_default) = row.default else {
            continue;
        };
        let Some(value) = config_value_at_path(&config, row.path) else {
            violations.push(format!(
                "{} points to missing Config::default() path `{}`",
                row.env, row.path
            ));
            continue;
        };
        let actual_default = render_doc_default(value);
        if actual_default != expected_default {
            violations.push(format!(
                "{} ({}) expected default `{}` but Config::default() serializes `{}`",
                row.env, row.path, expected_default, actual_default
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "config reference defaults drifted from Config::default():\n{}",
        violations.join("\n")
    );
}

#[test]
fn test_configuration_reference_table_is_complete_and_current() {
    assert_config_reference_rows(
        &repo_path("docs/configuration.md"),
        CONFIG_REFERENCE_ROWS,
        true,
    );
}

fn is_documented_env_var_allowed(env_var: &str) -> bool {
    let allowed_single_underscore_vars = [
        "SIGNAL_FISH_CONFIG_JSON",
        "SIGNAL_FISH_CONFIG_STDIN",
        "SIGNAL_FISH_CONFIG_PATH",
        "SIGNAL_FISH_PRODUCTION",
        "SIGNAL_FISH_HOOK_PROFILE",
        // GitHub Actions repository variable for the operated monitor target,
        // not a server configuration field override.
        "SIGNAL_FISH_PUBLIC_WS_URL",
        "SIGNAL_FISH_WARM_CARGO_CHECK",
        // Devcontainer lifecycle opt-out consumed by post-start.sh, not a
        // server configuration field override.
        "SIGNAL_FISH_SKIP_AGENT_REFRESH",
        // Devcontainer lifecycle opt-in consumed by post-start.sh, not a
        // server configuration field override.
        "SIGNAL_FISH_AGENT_AUTOUPDATE",
        // Managed scratch output and cleanup opt-out are development tooling,
        // not server configuration field overrides.
        "SIGNAL_FISH_SCRATCH_DIR",
        "SIGNAL_FISH_SKIP_STORAGE_CLEANUP",
    ];
    env_var.starts_with("SIGNAL_FISH__") || allowed_single_underscore_vars.contains(&env_var)
}

#[test]
fn test_documented_storage_env_vars_do_not_allow_stale_server_names() {
    for (env_var, allowed) in [
        ("SIGNAL_FISH_SCRATCH_DIR", true),
        ("SIGNAL_FISH_SKIP_STORAGE_CLEANUP", true),
        ("SIGNAL_FISH__PORT", true),
        ("SIGNAL_FISH_PORT", false),
        ("SIGNAL_FISH_SERVER_PING_TIMEOUT", false),
        ("SIGNAL_FISH_SCRATCH_DIR_EXTRA", false),
        ("SIGNAL_FISH_SKIP_STORAGE_CLEANUP_EXTRA", false),
    ] {
        assert_eq!(is_documented_env_var_allowed(env_var), allowed, "{env_var}");
    }
}

#[test]
fn test_docs_use_canonical_config_tokens_and_env_prefixes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("README.md")];
    collect_markdown_files(&root.join("docs"), &mut files);
    let env_var_regex = Regex::new(r"\bSIGNAL_FISH_[A-Z0-9_]*\b").expect("valid env regex");

    let mut violations = Vec::new();
    for file in files {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        for found in env_var_regex.find_iter(&content) {
            let env_var = found.as_str();
            if is_documented_env_var_allowed(env_var) {
                continue;
            }
            violations.push(format!(
                "{} contains stale single-underscore field override `{env_var}`; use `SIGNAL_FISH__...`",
                file.display()
            ));
        }

        for (start_line, block) in json_fence_blocks(&content) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&block) else {
                continue;
            };
            collect_config_enum_token_violations(
                &format!("{}:{start_line}", file.display()),
                &value,
                &mut violations,
            );
        }
    }

    let example = repo_path("config.example.json");
    let content = fs::read_to_string(&example)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", example.display()));
    let value = serde_json::from_str::<serde_json::Value>(&content)
        .expect("config.example.json must parse as JSON");
    collect_config_enum_token_violations(&example.display().to_string(), &value, &mut violations);

    assert!(
        violations.is_empty(),
        "stale config documentation found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn test_websocket_module_does_not_reexport_binary_wire_internals() {
    let mod_rs = fs::read_to_string(repo_path("src/websocket/mod.rs"))
        .expect("src/websocket/mod.rs must be readable");
    let sending_rs = fs::read_to_string(repo_path("src/websocket/sending.rs"))
        .expect("src/websocket/sending.rs must be readable");
    let public_frame_regex =
        Regex::new(r"(?m)^\s*pub(?:\([^)]*\))?\s+struct\s+BinaryGameDataFrame\b")
            .expect("valid public frame regex");
    let public_encoder_regex =
        Regex::new(r"(?m)^\s*pub(?:\s+|\(crate\)\s+)fn\s+encode_binary_game_data\b")
            .expect("valid public encoder regex");

    assert!(
        !mod_rs.contains("BinaryGameDataFrame"),
        "BinaryGameDataFrame must stay private to websocket::sending"
    );
    assert!(
        !mod_rs.contains("encode_binary_game_data"),
        "encode_binary_game_data must stay private to websocket::sending"
    );
    assert!(
        !mod_rs.contains("pub mod sending"),
        "websocket::sending must not be exported as a public module"
    );
    assert!(
        !mod_rs.contains("pub use sending::"),
        "websocket::sending internals must not be re-exported"
    );
    assert!(
        !public_frame_regex.is_match(&sending_rs),
        "BinaryGameDataFrame must stay private to websocket::sending"
    );
    assert!(
        !public_encoder_regex.is_match(&sending_rs),
        "encode_binary_game_data must not become public crate API"
    );
}

#[test]
fn test_config_region_id_and_room_code_prefix() {
    let json = r#"{
        "server": {
            "region_id": "eu-west-2",
            "room_code_prefix": "EU"
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert_eq!(config.server.region_id, "eu-west-2");
    assert_eq!(config.server.room_code_prefix, Some("EU".to_string()));
}

#[test]
fn test_config_heartbeat_throttle() {
    let json = r#"{
        "server": {
            "heartbeat_throttle_secs": 15
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert_eq!(config.server.heartbeat_throttle_secs, 15);
}

#[test]
fn test_config_websocket_section() {
    let json = r#"{
        "websocket": {
            "enable_batching": true,
            "batch_size": 64,
            "batch_interval_ms": 50,
            "auth_timeout_secs": 15,
            "socket_send_buffer_bytes": 65536,
            "control_queue_capacity": 32,
            "max_sojourn_ms": 1000
        }
    }"#;

    let config: Config = serde_json::from_str(json).expect("parse should succeed");

    assert!(config.websocket.enable_batching);
    assert_eq!(config.websocket.batch_size, 64);
    assert_eq!(config.websocket.batch_interval_ms, 50);
    assert_eq!(config.websocket.auth_timeout_secs, 15);
    assert_eq!(config.websocket.socket_send_buffer_bytes, 65_536);
    assert_eq!(config.websocket.control_queue_capacity, 32);
    assert_eq!(config.websocket.max_sojourn_ms, 1000);
}

// ===========================================================================
// Health endpoint tests
// ===========================================================================

#[tokio::test]
async fn test_health_endpoint_returns_ok() {
    let server = create_test_server().await;
    let app = create_router("*").with_state(server);

    let test_server = TestRouter(app);
    let response = test_server.get("/health").send().await;

    response.assert_status_ok();
    response.assert_text("OK");
}

/// The versioned router must actually mount the readiness probe (issue
/// #521): the verdict answers 200 until the drain commits and 503 after,
/// while `/health` stays liveness-only (200 through the drain). `create_router`
/// returns the nestable inner router (main.rs nests it under `/v2`), so the
/// probe path here is `/readyz` on that router.
#[tokio::test]
async fn readyz_is_mounted_on_the_versioned_router_and_flips_at_drain() {
    let server = create_test_server().await;
    let app = create_router("*").with_state(server.clone());

    let test_server = TestRouter(app);

    let ready = test_server.get("/readyz").send().await;
    ready.assert_status_ok();

    server.begin_shutdown_drain();

    let draining = test_server.get("/readyz").send().await;
    draining.assert_status(axum::http::StatusCode::SERVICE_UNAVAILABLE);

    let live = test_server.get("/health").send().await;
    live.assert_status_ok();

    // The verdict varies over time, so it must not be cacheable: an
    // intermediary serving a stale 200 across the flip would route new
    // connections to a dying instance.
    draining.assert_header(axum::http::header::CACHE_CONTROL, "no-store");
}

#[tokio::test]
async fn client_config_is_browser_readable_before_v2_or_v3_websocket_setup() {
    const INBOUND_CAP: usize = 12_345;
    let mut config = test_server_config();
    // Pairing-legal caps: the outbound cap keeps the relay envelope headroom
    // above the inbound cap (constructor guard), and the metadata cap keeps
    // its roster aggregate under the outbound cap (issue #524 guard).
    config.max_message_size = INBOUND_CAP;
    config.max_signal_bytes = INBOUND_CAP;
    config.max_outbound_message_size =
        INBOUND_CAP + signal_fish_server::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES;
    config.max_connection_info_bytes = 64;
    let server =
        test_helpers::create_test_server_with_config(config, ProtocolConfig::default()).await;
    let enhanced_router = create_router("https://game.example").with_state(server.clone());
    let app = axum::Router::new()
        .nest("/v2", enhanced_router)
        .route("/v3/client-config", client_config_route())
        .with_state(server)
        .layer(
            signal_fish_server::security::OriginPolicy::parse("https://game.example")
                .expect("origin policy parses")
                .cors_layer(),
        );
    let test_server = TestRouter(app);

    for path in ["/v2/client-config", "/v3/client-config"] {
        let response = test_server
            .get(path)
            .add_header(
                axum::http::header::ORIGIN,
                axum::http::HeaderValue::from_static("https://game.example"),
            )
            .send()
            .await;
        response
            .assert_status_ok()
            .assert_header(axum::http::header::CACHE_CONTROL, "no-store")
            .assert_header(
                axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
                "https://game.example",
            );
        assert_eq!(
            response.json::<serde_json::Value>(),
            serde_json::json!({"max_outbound_message_size":
                INBOUND_CAP + signal_fish_server::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES}),
            "{path} must expose the same version-neutral pre-connect limit"
        );
    }
}

// ===========================================================================
// Metrics endpoint tests
// ===========================================================================

#[tokio::test]
async fn test_metrics_endpoint_no_auth_required() {
    // Create server with metrics auth disabled
    let mut config = test_server_config();
    config.require_metrics_auth = false;

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server
        .get("/metrics?includeSnapshot=true")
        .send()
        .await;
    response.assert_status_ok();

    // Should return JSON with expected structure
    let json: serde_json::Value = response.json();
    assert!(
        json.get("timeRange").is_none(),
        "timeRange was removed (issue #407): every reported metric is a \
         lifetime-cumulative total, so an echoed window string could only mislead"
    );
    assert!(
        json.get("serverMetrics").is_some(),
        "metrics should contain serverMetrics"
    );

    let dashboard = json["serverMetrics"]["rateLimiting"]
        .as_object()
        .expect("dashboard rate-limiting object");
    let mut dashboard_keys: Vec<_> = dashboard.keys().map(String::as_str).collect();
    dashboard_keys.sort_unstable();
    assert_eq!(
        dashboard_keys,
        [
            "auth_rejections",
            "inbound_error_reply_rejections",
            "join_attempt_rejections",
            "relay_bandwidth_rejections",
            "relay_room_bandwidth_rejections",
            "room_creation_rejections",
            "signal_error_rejections",
            "signal_rejections",
            "total_rejections",
        ]
    );

    let snapshot = json["metricsSnapshot"]["rate_limiting"]
        .as_object()
        .expect("raw rate-limiting snapshot");
    let mut snapshot_keys: Vec<_> = snapshot.keys().map(String::as_str).collect();
    snapshot_keys.sort_unstable();
    assert_eq!(
        snapshot_keys,
        [
            "auth_rejections",
            "inbound_error_reply_rejections",
            "join_attempt_rejections",
            "rate_limit_rejections",
            "relay_bandwidth_rejections",
            "relay_room_bandwidth_rejections",
            "room_creation_rejections",
            "signal_error_rejections",
            "signal_rejections",
        ]
    );

    let metrics_snapshot = json["metricsSnapshot"]
        .as_object()
        .expect("raw metrics snapshot");
    assert!(
        !metrics_snapshot.contains_key("relay_health"),
        "the removed relay server must not leave an always-zero relay_health snapshot"
    );

    let distributed_lock = metrics_snapshot["distributed_lock"]
        .as_object()
        .expect("raw distributed-lock snapshot");
    let mut distributed_lock_keys: Vec<_> = distributed_lock.keys().map(String::as_str).collect();
    distributed_lock_keys.sort_unstable();
    assert_eq!(
        distributed_lock_keys,
        [
            "cleanup_removed",
            "cleanup_runs",
            "release_failures",
            "renewal_failures"
        ],
        "the JSON snapshot must expose only wired distributed-lock metrics"
    );

    let cross_instance = metrics_snapshot["cross_instance"]
        .as_object()
        .expect("raw cross-instance snapshot");
    let mut cross_instance_keys: Vec<_> = cross_instance.keys().map(String::as_str).collect();
    cross_instance_keys.sort_unstable();
    assert_eq!(
        cross_instance_keys,
        [
            "cross_instance_messages",
            "remote_membership_forced_broadcasts",
            "remote_membership_known_broadcasts",
            "remote_membership_skipped_broadcasts",
            "remote_membership_updates_published",
            "remote_membership_updates_received",
        ],
        "the JSON snapshot must omit nonexistent membership-cache metrics while retaining the reserved coordination seam"
    );
}

#[tokio::test]
async fn test_metrics_endpoint_requires_auth_when_configured() {
    // Create server with metrics auth enabled
    let mut config = test_server_config();
    config.require_metrics_auth = true;
    config.metrics_auth_token = Some("test-metrics-token".to_string());

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    // Without auth header, should fail
    let response = test_server.get("/metrics").send().await;
    response.assert_status(axum::http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_metrics_endpoint_accepts_valid_bearer_token() {
    let mut config = test_server_config();
    config.require_metrics_auth = true;
    config.metrics_auth_token = Some("valid-token".to_string());

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server
        .get("/metrics")
        .add_header(
            axum::http::header::AUTHORIZATION,
            "Bearer valid-token"
                .parse::<axum::http::HeaderValue>()
                .unwrap(),
        )
        .send()
        .await;

    response.assert_status_ok();
}

#[tokio::test]
async fn test_metrics_endpoint_rejects_invalid_bearer_token() {
    let mut config = test_server_config();
    config.require_metrics_auth = true;
    config.metrics_auth_token = Some("correct-token".to_string());

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server
        .get("/metrics")
        .add_header(
            axum::http::header::AUTHORIZATION,
            "Bearer wrong-token"
                .parse::<axum::http::HeaderValue>()
                .unwrap(),
        )
        .send()
        .await;

    response.assert_status(axum::http::StatusCode::UNAUTHORIZED);
}

// ===========================================================================
// Metrics sessions endpoint tests (issues #708, #763)
// ===========================================================================

#[tokio::test]
async fn test_metrics_room_lookup_finds_rooms_beyond_session_cap_and_tracks_lifecycle() {
    use uuid::Uuid;

    let mut config = test_server_config();
    config.require_metrics_auth = true;
    config.metrics_auth_token = Some("lookup-token".to_string());
    let server =
        test_helpers::create_test_server_with_config(config, ProtocolConfig::default()).await;
    let application_id = Uuid::new_v4();
    let database = server.database();
    let mut rooms = Vec::new();
    for index in 0..512 {
        let room = database
            .create_room(
                "lookup_game".to_string(),
                Some(format!("{index:06}")),
                2,
                true,
                Uuid::new_v4(),
                "auto".to_string(),
                "region-a".to_string(),
                Some(application_id),
            )
            .await
            .unwrap();
        rooms.push(room);
    }
    let pending = database
        .create_pending_room_classified(
            "lookup_game".to_string(),
            Some("LOOKUP".to_string()),
            2,
            true,
            Uuid::new_v4(),
            "auto".to_string(),
            "region-b".to_string(),
            Some(application_id),
            None,
        )
        .await
        .unwrap();
    let test_server = TestRouter(create_router("*").with_state(server.clone()));
    let path = format!(
        "/metrics/rooms/lookup?applicationId={application_id}&gameName=lookup_game&roomCode=lookup"
    );
    for token in [None, Some("Bearer wrong-token")] {
        let mut request = test_server.get(&path);
        if let Some(token) = token {
            request = request.add_header(
                axum::http::header::AUTHORIZATION,
                token.parse::<axum::http::HeaderValue>().unwrap(),
            );
        }
        request
            .send()
            .await
            .assert_status(axum::http::StatusCode::UNAUTHORIZED);
    }
    let token = "Bearer lookup-token"
        .parse::<axum::http::HeaderValue>()
        .unwrap();
    let hidden = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    hidden.assert_status_ok();
    assert_eq!(
        hidden.json::<serde_json::Value>(),
        serde_json::json!({"available": true, "room": null})
    );
    database.publish_room(&pending.id).await.unwrap();
    let listed = test_server
        .get("/metrics/sessions")
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await
        .json::<serde_json::Value>();
    assert_eq!(listed["activeCount"], 513);
    assert_eq!(listed["activeOmitted"], 1);
    assert_eq!(listed["activeTruncated"], true);
    rooms.push(pending.clone());
    let omitted = rooms
        .iter()
        .find(|room| {
            !listed["active"]
                .as_array()
                .unwrap()
                .iter()
                .any(|record| record["roomId"] == room.id.to_string())
        })
        .unwrap();
    let omitted_lookup = test_server
        .get(&format!(
            "/metrics/rooms/lookup?applicationId={application_id}&gameName=lookup_game&roomCode={}",
            omitted.code
        ))
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    omitted_lookup.assert_status_ok();
    assert_eq!(
        omitted_lookup.json::<serde_json::Value>()["room"]["roomId"],
        omitted.id.to_string()
    );
    let found = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    found.assert_status_ok();
    let expected = serde_json::json!({
        "available": true,
        "room": {"roomId": pending.id, "applicationId": application_id, "gameName": "lookup_game", "roomCode": "LOOKUP", "regionId": "region-b"}
    });
    assert_eq!(found.json::<serde_json::Value>(), expected);
    assert!(found.as_bytes().len() < 1024);
    for (game, code, app) in [
        ("other_game", "LOOKUP", application_id),
        ("lookup_game", "ABSENT", application_id),
        ("lookup_game", "LOOKUP", Uuid::new_v4()),
    ] {
        let response = test_server
            .get(&format!(
                "/metrics/rooms/lookup?applicationId={app}&gameName={game}&roomCode={code}"
            ))
            .add_header(axum::http::header::AUTHORIZATION, token.clone())
            .send()
            .await;
        response.assert_status_ok();
        assert_eq!(
            response.json::<serde_json::Value>(),
            serde_json::json!({"available": true, "room": null})
        );
    }
    database.delete_room(&pending.id).await.unwrap();
    let removed = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    removed.assert_status_ok();
    assert_eq!(
        removed.json::<serde_json::Value>(),
        serde_json::json!({"available": true, "room": null})
    );
    let replacement = database
        .create_room(
            "lookup_game".to_string(),
            Some("LOOKUP".to_string()),
            2,
            true,
            Uuid::new_v4(),
            "auto".to_string(),
            "region-c".to_string(),
            Some(application_id),
        )
        .await
        .unwrap();
    let reused = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    let reused = reused.json::<serde_json::Value>();
    assert_eq!(reused["room"]["roomId"], replacement.id.to_string());
    assert_eq!(reused["room"]["regionId"], "region-c");
    database
        .clear_room_application_id(&replacement.id)
        .await
        .unwrap();
    let unowned = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    unowned.assert_status_ok();
    assert_eq!(
        unowned.json::<serde_json::Value>(),
        serde_json::json!({"available": true, "room": null})
    );
    let creator = replacement.players.keys().next().unwrap();
    database
        .abandon_room(&replacement.id, creator)
        .await
        .unwrap();
    database
        .set_room_application_id(&replacement.id, application_id)
        .await
        .unwrap();
    let abandoned = test_server
        .get(&path)
        .add_header(axum::http::header::AUTHORIZATION, token.clone())
        .send()
        .await;
    abandoned.assert_status_ok();
    assert_eq!(
        abandoned.json::<serde_json::Value>(),
        serde_json::json!({"available": true, "room": null})
    );
    database.delete_room(&replacement.id).await.unwrap();
    let mut empty_region_response = expected;
    empty_region_response["room"]["regionId"] = serde_json::json!("");
    let response_overhead = serde_json::to_vec(&empty_region_response).unwrap().len();
    for response_bytes in [4096, 4097] {
        let room = database
            .create_room(
                "lookup_game".to_string(),
                Some("LOOKUP".to_string()),
                2,
                true,
                Uuid::new_v4(),
                "auto".to_string(),
                "x".repeat(response_bytes - response_overhead),
                Some(application_id),
            )
            .await
            .unwrap();
        let response = test_server
            .get(&path)
            .add_header(axum::http::header::AUTHORIZATION, token.clone())
            .send()
            .await;
        if response_bytes == 4096 {
            response.assert_status_ok();
            assert_eq!(response.as_bytes().len(), 4096);
            assert_eq!(
                response.json::<serde_json::Value>()["room"]["roomId"],
                room.id.to_string()
            );
        } else {
            response.assert_status(axum::http::StatusCode::SERVICE_UNAVAILABLE);
            let value = response.json::<serde_json::Value>();
            assert_eq!(value["available"], false);
            assert!(value.get("room").is_none());
            assert!(response.as_bytes().len() < 4096);
        }
        database.delete_room(&room.id).await.unwrap();
    }
    for query in [
        "",
        "applicationId=invalid&gameName=game&roomCode=LOOKUP",
        "gameName=game&roomCode=LOOKUP",
        "applicationId={app}&gameName=&roomCode=LOOKUP",
        "applicationId={app}&gameName=bad%21&roomCode=LOOKUP",
        "applicationId={app}&gameName=game&roomCode=SHORT",
        "applicationId={app}&gameName=game&roomCode=BAD%21%21%21",
        "applicationId={app}&gameName=game&roomCode=LOOKUP&unknown=1",
        "applicationId={app}&gameName=game&roomCode=",
        "applicationId={app}&gameName=game&roomCode=%C3%A9%C3%A9%C3%A9",
    ] {
        let query = query.replace("{app}", &application_id.to_string());
        test_server
            .get(&format!("/metrics/rooms/lookup?{query}"))
            .add_header(axum::http::header::AUTHORIZATION, token.clone())
            .send()
            .await
            .assert_status(axum::http::StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn test_metrics_sessions_endpoint_returns_bounded_session_shape() {
    let mut config = test_server_config();
    config.require_metrics_auth = false;

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server.get("/metrics/sessions").send().await;
    response.assert_status_ok();

    let json: serde_json::Value = response.json();
    assert_eq!(json["available"], serde_json::json!(true));
    assert_eq!(json["activeCount"], 0);
    assert_eq!(json["completedCount"], 0);
    assert!(
        json["completedCap"].as_u64().unwrap_or(0) > 0,
        "the completed ring advertises its capacity"
    );
    assert_eq!(json["completedDroppedTotal"], 0);
    assert_eq!(json["active"], serde_json::json!([]));
    assert_eq!(json["completed"], serde_json::json!([]));
}

#[tokio::test]
async fn test_metrics_sessions_endpoint_requires_auth_when_configured() {
    let mut config = test_server_config();
    config.require_metrics_auth = true;
    config.metrics_auth_token = Some("test-metrics-token".to_string());

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server.get("/metrics/sessions").send().await;
    response.assert_status(axum::http::StatusCode::UNAUTHORIZED);

    let authorized = test_server
        .get("/metrics/sessions")
        .add_header(
            axum::http::header::AUTHORIZATION,
            "Bearer test-metrics-token"
                .parse::<axum::http::HeaderValue>()
                .unwrap(),
        )
        .send()
        .await;
    authorized.assert_status_ok();
}

/// The per-session traffic and protocol fields (issue #766) must be wired to
/// the production seams: two real joins attribute their negotiated protocol
/// versions, one relayed JSON game-data frame attributes its sender-side
/// message count, payload bytes, and encoding — and the query filters plumb
/// through (`applicationId`, malformed values fail the request).
#[tokio::test]
async fn test_metrics_sessions_endpoint_reports_traffic_protocol_and_applies_filters() {
    use signal_fish_server::protocol::ClientMessage;
    use std::sync::Arc;
    use uuid::Uuid;

    let mut config = test_server_config();
    config.require_metrics_auth = false;

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let (tx1, mut rx1) = tokio::sync::mpsc::channel(64);
    let (tx2, _rx2) = tokio::sync::mpsc::channel(64);
    let player1_id = server
        .register_client(tx1, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let player2_id = server
        .register_client(tx2, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    server
        .handle_join_room(
            &player1_id,
            "traffic_game".to_string(),
            Some("TRF123".to_string()),
            "TrafficPlayer1".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &player2_id,
            "traffic_game".to_string(),
            Some("TRF123".to_string()),
            "TrafficPlayer2".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    // The room exists once the creator sees its RoomJoined.
    while !matches!(
        rx1.try_recv(),
        Ok(ref message) if matches!(message.as_ref(), signal_fish_server::protocol::ServerMessage::RoomJoined(_))
    ) {
        tokio::task::yield_now().await;
    }

    // One admitted JSON game-data frame.
    let data = serde_json::json!({"action": "move", "x": 10, "y": 20});
    server
        .handle_client_message(
            &player1_id,
            ClientMessage::GameData {
                class: None,
                key: None,
                data: data.clone(),
            },
        )
        .await;

    let app = create_router("*").with_state(Arc::clone(&server));
    let test_server = TestRouter(app);

    let response = test_server.get("/metrics/sessions").send().await;
    response.assert_status_ok();
    let json: serde_json::Value = response.json();
    assert_eq!(json["activeCount"], 1);
    let record = &json["active"][0];
    assert_eq!(record["roomCode"], "TRF123");
    assert_eq!(
        record["gameDataMessages"], 1,
        "the admitted frame must attribute exactly once"
    );
    assert_eq!(
        record["relayBytes"],
        serde_json::to_vec(&data).unwrap().len() as u64,
        "sender-side bytes follow the canonical-JSON budget measure"
    );
    assert_eq!(
        record["gameDataEncodings"],
        serde_json::json!(["json"]),
        "the text lane attributes the json encoding"
    );
    let versions = record["protocolVersions"].as_array().expect("version set");
    assert!(
        !versions.is_empty(),
        "both joins attribute their negotiated protocol version"
    );
    assert!(
        versions.iter().all(|version| version.as_u64().is_some()),
        "versions are wire u16 values"
    );
    assert_eq!(
        record["seq"],
        serde_json::Value::Null,
        "active records carry no cursor sequence yet"
    );

    // A different application's slice is empty; the unowned room does not
    // leak into it.
    let other_app = Uuid::new_v4();
    let filtered = test_server
        .get(&format!("/metrics/sessions?applicationId={other_app}"))
        .send()
        .await;
    filtered.assert_status_ok();
    let filtered_json: serde_json::Value = filtered.json();
    assert_eq!(filtered_json["activeCount"], 0);
    assert_eq!(filtered_json["active"], serde_json::json!([]));

    // Malformed filter values fail the request instead of silently matching
    // nothing.
    let malformed = test_server
        .get("/metrics/sessions?applicationId=not-a-uuid")
        .send()
        .await;
    malformed.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

// ===========================================================================
// Prometheus metrics endpoint tests
// ===========================================================================

#[tokio::test]
async fn test_prometheus_metrics_endpoint_returns_text() {
    let mut config = test_server_config();
    config.require_metrics_auth = false;

    let server = test_helpers::create_test_server_with_config(
        config,
        signal_fish_server::config::ProtocolConfig::default(),
    )
    .await;

    let app = create_router("*").with_state(server);
    let test_server = TestRouter(app);

    let response = test_server.get("/metrics/prom").send().await;
    response.assert_status_ok();

    // Prometheus format should contain standard HELP and TYPE annotations
    let body = response.text();
    assert!(body.contains("# HELP"), "Should contain HELP comment lines");
    assert!(body.contains("# TYPE"), "Should contain TYPE annotations");
}

// ===========================================================================
// Router structure tests
// ===========================================================================

#[tokio::test]
async fn test_websocket_route_exists() {
    let server = create_test_server().await;
    let app = create_router("*").with_state(server);

    let test_server = TestRouter(app);

    // GET /ws without WebSocket upgrade should not return 404
    // (It will return 400 or similar since there's no upgrade header, but NOT 404)
    let response = test_server.get("/ws").send().await;
    let status = response.status_code();
    assert_ne!(
        status,
        axum::http::StatusCode::NOT_FOUND,
        "/ws route should exist"
    );
}

#[tokio::test]
async fn test_production_style_router_has_top_level_v3_only() {
    let server = create_test_server().await;
    let enhanced_router = create_router("*").with_state(server.clone());
    let app = axum::Router::new()
        .nest("/v2", enhanced_router)
        .route("/v3/ws", websocket_route_v3("*"))
        .with_state(server);

    let test_server = TestRouter(app);

    let v2_response = test_server.get("/v2/ws").send().await;
    assert_ne!(
        v2_response.status_code(),
        axum::http::StatusCode::NOT_FOUND,
        "/v2/ws route should exist"
    );

    let v3_response = test_server.get("/v3/ws").send().await;
    assert_ne!(
        v3_response.status_code(),
        axum::http::StatusCode::NOT_FOUND,
        "/v3/ws route should exist at the top level"
    );

    let nested_v3_response = test_server.get("/v2/v3/ws").send().await;
    nested_v3_response.assert_status(axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_standalone_router_exposes_v3_alias() {
    let server = create_test_server().await;
    let app = create_standalone_router("*").with_state(server);

    let test_server = TestRouter(app);
    let response = test_server.get("/v3/ws").send().await;
    assert_ne!(
        response.status_code(),
        axum::http::StatusCode::NOT_FOUND,
        "standalone router should expose /v3/ws"
    );
}

#[tokio::test]
async fn test_unknown_route_returns_404() {
    let server = create_test_server().await;
    let app = create_router("*").with_state(server);

    let test_server = TestRouter(app);
    let response = test_server.get("/nonexistent").send().await;
    response.assert_status(axum::http::StatusCode::NOT_FOUND);
}

// ===========================================================================
// CORS configuration tests
// ===========================================================================

#[tokio::test]
async fn test_permissive_cors_with_wildcard() {
    let server = create_test_server().await;
    let app = create_router("*").with_state(server);

    let test_server = TestRouter(app);
    let response = test_server.get("/health").send().await;
    response.assert_status_ok();
}

#[tokio::test]
async fn test_specific_cors_origins() {
    let server = create_test_server().await;
    let app = create_router("http://localhost:3000,http://example.com").with_state(server);

    let test_server = TestRouter(app);
    let allowed = test_server
        .get("/health")
        .add_header(
            axum::http::header::ORIGIN,
            axum::http::HeaderValue::from_static("http://example.com"),
        )
        .send()
        .await;
    allowed.assert_status_ok().assert_header(
        axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
        "http://example.com",
    );

    let disallowed = test_server
        .get("/health")
        .add_header(
            axum::http::header::ORIGIN,
            axum::http::HeaderValue::from_static("https://evil.example"),
        )
        .send()
        .await;
    disallowed.assert_status_ok();
    assert!(
        !disallowed.contains_header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "the HTTP CORS response must use the same explicit allowlist"
    );
}

async fn start_origin_policy_test_server(configured_origins: &str) -> RunningTestServer {
    use axum::Router;
    use signal_fish_server::security::OriginPolicy;

    let server = create_test_server().await;
    let policy = OriginPolicy::parse(configured_origins).expect("parse test Origin policy");
    let app = Router::new()
        .nest("/v2", create_router_with_origin_policy(policy.clone()))
        .route(
            "/v3/ws",
            websocket_route_v3_with_origin_policy(policy.clone()),
        )
        .with_state(server.clone());
    start_router_test_server(server, app).await
}

async fn start_router_test_server(
    server: std::sync::Arc<signal_fish_server::server::EnhancedGameServer>,
    app: axum::Router,
) -> RunningTestServer {
    RunningTestServer::spawn(server, app).await
}

async fn connect_with_origin(
    addr: std::net::SocketAddr,
    path: &str,
    origin: Option<&'static str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::Error,
> {
    connect_with_origin_and_response(addr, path, origin)
        .await
        .map(|(socket, _response)| socket)
}

async fn connect_with_origin_and_response(
    addr: std::net::SocketAddr,
    path: &str,
    origin: Option<&'static str>,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = format!("ws://{addr}{path}")
        .into_client_request()
        .expect("build WebSocket request");
    if let Some(origin) = origin {
        request.headers_mut().insert(
            axum::http::header::ORIGIN,
            axum::http::HeaderValue::from_static(origin),
        );
    }
    tokio_tungstenite::connect_async(request).await
}

async fn connect_with_subprotocol(
    addr: std::net::SocketAddr,
    path: &str,
    subprotocol: &'static str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = format!("ws://{addr}{path}")
        .into_client_request()
        .expect("build WebSocket request");
    request.headers_mut().insert(
        axum::http::header::SEC_WEBSOCKET_PROTOCOL,
        axum::http::HeaderValue::from_static(subprotocol),
    );
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _response)| socket)
}

async fn create_token_binding_test_server(
    required: bool,
) -> std::sync::Arc<signal_fish_server::server::EnhancedGameServer> {
    create_test_server_with_transport_security(
        test_server_config(),
        ProtocolConfig::default(),
        TransportSecurityConfig {
            // Constructor validation (shared with the loaded-config validator)
            // requires active built-in TLS for required token binding; this
            // test serves plain HTTP through its own router, so the flag only
            // satisfies the construction contract.
            tls: signal_fish_server::config::TlsServerConfig {
                enabled: true,
                ..signal_fish_server::config::TlsServerConfig::default()
            },
            token_binding: TokenBindingConfig {
                enabled: true,
                required,
                ..TokenBindingConfig::default()
            },
        },
    )
    .await
}

fn assert_upgrade_diagnostics(
    headers: &axum::http::HeaderMap,
    expected_outcome: &str,
) -> uuid::Uuid {
    let request_id = headers
        .get(WEBSOCKET_REQUEST_ID_HEADER)
        .unwrap_or_else(|| panic!("missing {WEBSOCKET_REQUEST_ID_HEADER} response header"))
        .to_str()
        .expect("request ID response header must be ASCII");
    let parsed = uuid::Uuid::parse_str(request_id)
        .unwrap_or_else(|error| panic!("invalid upgrade request ID {request_id:?}: {error}"));
    assert_eq!(
        headers
            .get(WEBSOCKET_UPGRADE_OUTCOME_HEADER)
            .unwrap_or_else(|| panic!(
                "missing {WEBSOCKET_UPGRADE_OUTCOME_HEADER} response header"
            )),
        expected_outcome,
        "upgrade outcome for request {request_id}"
    );
    parsed
}

#[tokio::test]
async fn regression_319_websocket_upgrades_enforce_explicit_origin_policy() {
    use tokio_tungstenite::tungstenite::Error;

    let running = start_origin_policy_test_server("https://allowed.example").await;
    let addr = running.addr();
    for path in ["/v2/ws", "/v3/ws"] {
        let error = connect_with_origin(addr, path, Some("https://evil.example"))
            .await
            .expect_err("disallowed browser Origin must not receive a WebSocket upgrade");
        let Error::Http(response) = error else {
            panic!("{path}: expected an HTTP rejection, got {error}");
        };
        assert_eq!(
            response.status(),
            axum::http::StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_upgrade_diagnostics(response.headers(), "rejected_origin");

        for origin in [Some("https://allowed.example"), None] {
            let mut socket = connect_with_origin(addr, path, origin)
                .await
                .unwrap_or_else(|error| panic!("{path}, origin={origin:?}: {error}"));
            socket
                .close(None)
                .await
                .unwrap_or_else(|error| panic!("{path}: close test WebSocket: {error}"));
        }
    }
    running.shutdown().await;
}

/// Regression: issue #367 — simultaneous clients must both complete the HTTP
/// upgrade, and each response must carry enough application evidence to
/// distinguish an accepted Signal Fish request from a proxy/TLS failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regression_367_simultaneous_v2_upgrades_are_accepted_and_correlatable() {
    use std::collections::HashSet;

    const BURSTS: usize = 20;
    let server = create_test_server().await;
    let app = create_router("*").with_state(server.clone());
    let running = start_router_test_server(server.clone(), app).await;
    let addr = running.addr();
    let mut request_ids = HashSet::with_capacity(BURSTS * 2);

    for burst in 1..=BURSTS {
        let (left, right) = tokio::join!(
            connect_with_origin_and_response(addr, "/ws", None),
            connect_with_origin_and_response(addr, "/ws", None),
        );
        let (mut left_socket, left_response) =
            left.unwrap_or_else(|error| panic!("burst {burst}, left upgrade failed: {error}"));
        let (mut right_socket, right_response) =
            right.unwrap_or_else(|error| panic!("burst {burst}, right upgrade failed: {error}"));

        for (peer, response) in [("left", &left_response), ("right", &right_response)] {
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SWITCHING_PROTOCOLS,
                "burst {burst}, {peer} status"
            );
            let request_id = assert_upgrade_diagnostics(response.headers(), "accepted");
            assert!(
                request_ids.insert(request_id),
                "burst {burst}, {peer} reused request ID {request_id}"
            );
        }

        let (left_close, right_close) =
            tokio::join!(left_socket.close(None), right_socket.close(None),);
        left_close.unwrap_or_else(|error| panic!("burst {burst}, close left socket: {error}"));
        right_close.unwrap_or_else(|error| panic!("burst {burst}, close right socket: {error}"));
    }

    let upgrades = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_upgrades;
    assert_eq!(
        upgrades.attempts,
        u64::try_from(BURSTS * 2).expect("burst count fits u64")
    );
    assert_eq!(upgrades.accepted, upgrades.attempts);
    assert_eq!(
        upgrades,
        signal_fish_server::metrics::WebSocketUpgradeMetrics {
            attempts: upgrades.attempts,
            accepted: upgrades.attempts,
            ..Default::default()
        },
        "every application-handled upgrade attempt must have one exact outcome"
    );

    running.shutdown().await;
}

#[tokio::test]
async fn draining_upgrade_rejection_is_correlatable_and_accounted() {
    use tokio_tungstenite::tungstenite::Error;

    let server = create_test_server().await;
    let app = create_router("*").with_state(server.clone());
    let running = start_router_test_server(server.clone(), app).await;
    server.begin_shutdown_drain();

    let error = connect_with_origin(running.addr(), "/ws", None)
        .await
        .expect_err("draining server must reject a new WebSocket upgrade");
    let Error::Http(response) = error else {
        panic!("expected draining HTTP rejection, got {error}");
    };
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_upgrade_diagnostics(response.headers(), "rejected_draining");

    let upgrades = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_upgrades;
    assert_eq!(
        upgrades,
        signal_fish_server::metrics::WebSocketUpgradeMetrics {
            attempts: 1,
            rejected_draining: 1,
            ..Default::default()
        }
    );
    running.shutdown().await;
}

#[tokio::test]
async fn unsupported_token_binding_offer_rejection_is_correlatable_and_accounted() {
    use tokio_tungstenite::tungstenite::Error;

    let server = create_token_binding_test_server(false).await;
    let app = create_router("*").with_state(server.clone());
    let running = start_router_test_server(server.clone(), app).await;

    let error =
        connect_with_subprotocol(running.addr(), "/ws", "signalfish.tokenbinding.unsupported")
            .await
            .expect_err("a reserved unsupported token-binding offer must be rejected");
    let Error::Http(response) = error else {
        panic!("expected token-binding offer HTTP rejection, got {error}");
    };
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_upgrade_diagnostics(response.headers(), "rejected_token_binding_offer");

    assert_eq!(
        server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_upgrades,
        signal_fish_server::metrics::WebSocketUpgradeMetrics {
            attempts: 1,
            rejected_token_binding_offer: 1,
            ..Default::default()
        }
    );
    running.shutdown().await;
}

/// The required-binding negotiation rejection needs `token_binding.required`,
/// and construction fail-closes without the compiled `tls` feature
/// (`validate_token_binding`), so this pin exists only in TLS builds. The
/// non-TLS rejection contract is pinned by
/// `validate_config_rejects_tls_for_a_binary_without_tls_support`.
#[cfg(feature = "tls")]
#[tokio::test]
async fn token_binding_negotiation_rejection_is_correlatable_and_accounted() {
    use tokio_tungstenite::tungstenite::Error;

    let server = create_token_binding_test_server(true).await;
    let app = create_router("*").with_state(server.clone());
    let running = start_router_test_server(server.clone(), app).await;

    let error = connect_with_origin(running.addr(), "/ws", None)
        .await
        .expect_err("required token binding must reject a client that omits the subprotocol");
    let Error::Http(response) = error else {
        panic!("expected token-binding negotiation HTTP rejection, got {error}");
    };
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_upgrade_diagnostics(response.headers(), "rejected_token_binding_negotiation");

    assert_eq!(
        server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_upgrades,
        signal_fish_server::metrics::WebSocketUpgradeMetrics {
            attempts: 1,
            rejected_token_binding_negotiation: 1,
            ..Default::default()
        }
    );
    running.shutdown().await;
}

/// Pins the combined token-binding admissibility table: every contradictory
/// combination is rejected at startup, so the runtime negotiation's HTTP 5xx
/// arms stay unreachable through validated configs (their remaining
/// server-fault trigger is a CSPRNG failure; invalid configs constructed
/// directly by library embedders bypass this validator by design and are
/// classified into `rejected_server_fault` at the handler, see the
/// `handler.rs` unit pins). Notably `enabled=false, require_client_fingerprint=true`
/// had no dedicated pin before this table.
#[tokio::test]
async fn contradictory_disabled_token_binding_is_rejected_before_any_upgrade() {
    // Directly-constructed library configs bypass `validate_config_security`
    // only for listener-owned checks; `EnhancedGameServer::new` runs the same
    // shared token-binding rule, so exercising the config-level validator
    // covers both construction paths.
    for (enabled, required, fingerprint, expected_ok) in [
        (true, false, false, true),
        (false, false, false, true),
        // require_client_fingerprint needs required=true (and that in turn
        // needs enabled=true plus active TLS).
        (true, false, true, false),
        // required needs enabled=true.
        (false, true, false, false),
        // A disabled binding tolerates no required/fingerprint demand: these
        // were only implicitly rejected before this table.
        (false, false, true, false),
        (false, true, true, false),
    ] {
        let mut config = open_metrics_config();
        let binding = &mut config.security.transport.token_binding;
        binding.enabled = enabled;
        binding.required = required;
        binding.require_client_fingerprint = fingerprint;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expected_ok,
            "enabled={enabled}, required={required}, fingerprint={fingerprint}: \
             expected {}, got {result:?}",
            if expected_ok { "Ok" } else { "Err" },
        );
    }
}

#[tokio::test]
async fn wildcard_origin_policy_preserves_development_websocket_access() {
    let running = start_origin_policy_test_server("*").await;
    let addr = running.addr();
    for path in ["/v2/ws", "/v3/ws"] {
        let mut socket = connect_with_origin(addr, path, Some("https://any.example"))
            .await
            .unwrap_or_else(|error| panic!("{path}: wildcard policy rejected Origin: {error}"));
        socket
            .close(None)
            .await
            .unwrap_or_else(|error| panic!("{path}: close test WebSocket: {error}"));
    }
    running.shutdown().await;
}

#[tokio::test]
async fn standalone_router_enforces_origin_policy_on_both_websocket_aliases() {
    use tokio_tungstenite::tungstenite::Error;

    let server = create_test_server().await;
    let app = create_standalone_router("https://allowed.example").with_state(server.clone());
    let running = start_router_test_server(server, app).await;
    let addr = running.addr();

    for path in ["/ws", "/v3/ws"] {
        let error = connect_with_origin(addr, path, Some("https://evil.example"))
            .await
            .expect_err("standalone router must reject a disallowed browser Origin");
        let Error::Http(response) = error else {
            panic!("{path}: expected an HTTP rejection, got {error}");
        };
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);

        for origin in [Some("https://allowed.example"), None] {
            let mut socket = connect_with_origin(addr, path, origin)
                .await
                .unwrap_or_else(|error| panic!("{path}, origin={origin:?}: {error}"));
            socket
                .close(None)
                .await
                .unwrap_or_else(|error| panic!("{path}: close test WebSocket: {error}"));
        }
    }

    running.shutdown().await;
}

#[tokio::test]
async fn invalid_legacy_router_configuration_denies_every_upgrade_shape() {
    use axum::Router;
    use tokio_tungstenite::tungstenite::Error;

    let nested_server = create_test_server().await;
    let nested = Router::new()
        .nest("/v2", create_router("https://allowed.example/path"))
        .route("/v3/ws", websocket_route_v3("https://allowed.example/path"))
        .with_state(nested_server.clone());
    let standalone_server = create_test_server().await;
    let standalone = create_standalone_router("https://allowed.example/path")
        .with_state(standalone_server.clone());

    for (server, app, paths) in [
        (nested_server, nested, &["/v2/ws", "/v3/ws"][..]),
        (standalone_server, standalone, &["/ws", "/v3/ws"][..]),
    ] {
        let running = start_router_test_server(server, app).await;
        let addr = running.addr();
        for path in paths {
            for origin in [Some("https://allowed.example"), None] {
                let error = connect_with_origin(addr, path, origin)
                    .await
                    .expect_err("invalid legacy configuration must deny every upgrade");
                let Error::Http(response) = error else {
                    panic!("{path}, origin={origin:?}: expected HTTP rejection, got {error}");
                };
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::FORBIDDEN,
                    "{path}, origin={origin:?}"
                );
            }
        }
        running.shutdown().await;
    }
}

#[tokio::test]
async fn raw_websocket_handlers_without_origin_policy_cannot_upgrade() {
    use axum::routing::get;
    use tokio_tungstenite::tungstenite::Error;

    let server = create_test_server().await;
    let app = axum::Router::new()
        .route("/ws", get(websocket_handler))
        .route("/v3/ws", get(websocket_handler_v3))
        .with_state(server.clone());
    let running = start_router_test_server(server, app).await;
    let addr = running.addr();
    for path in ["/ws", "/v3/ws"] {
        let error = connect_with_origin(addr, path, None)
            .await
            .expect_err("a raw handler without required policy state must not upgrade");
        let Error::Http(response) = error else {
            panic!("{path}: expected an HTTP rejection, got {error}");
        };
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "{path}"
        );
    }

    running.shutdown().await;
}

// ===========================================================================
// Config validation tests
// ===========================================================================

/// A config-validation test scenario: (name, config_modifier, expected_ok).
type ValidationScenario = (&'static str, Box<dyn Fn(&mut Config)>, bool);

/// The default Config has `require_metrics_auth = true` but no
/// `metrics_auth_token`, so validation MUST fail.  This is the exact
/// scenario that caused the Docker CI startup failure.
#[test]
fn test_default_config_fails_validation() {
    let config = Config::default();

    // Preconditions: confirm the defaults that cause the failure
    assert!(
        config.security.require_metrics_auth,
        "default_require_auth() should be true"
    );
    assert!(
        config.security.metrics_auth_token.is_none(),
        "default metrics_auth_token should be None"
    );

    let result = validate_config_security(&config);
    assert!(
        result.is_err(),
        "default config should fail validation because metrics auth is required but no token is set"
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("Metrics authentication is enabled but no credentials are configured"),
        "error message should mention missing credentials, got: {err_msg}"
    );
}

/// Data-driven test covering metrics credentials and app-ID policy scenarios.
#[test]
fn test_config_validation_scenarios() {
    // (name, config_modifier, expected_ok)
    let scenarios: Vec<ValidationScenario> = vec![
        (
            "default config → fails (require_metrics_auth=true, no token)",
            Box::new(|_c: &mut Config| {
                // leave defaults untouched
            }),
            false,
        ),
        (
            "metrics auth disabled → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
            }),
            true,
        ),
        (
            "metrics auth enabled with valid long token → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = true;
                c.security.metrics_auth_token =
                    Some("a-strong-token-that-is-at-least-32-chars!!".to_string());
            }),
            true,
        ),
        (
            "metrics auth enabled with short token → passes (warning only)",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = true;
                c.security.metrics_auth_token = Some("short".to_string());
            }),
            true,
        ),
        (
            "metrics auth enabled with empty token → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = true;
                c.security.metrics_auth_token = Some(String::new());
            }),
            false,
        ),
        (
            "metrics auth enabled with whitespace-only token → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = true;
                c.security.metrics_auth_token = Some(" \t\n".to_string());
            }),
            false,
        ),
        (
            "metrics auth disabled and app-ID policy open → passes (Docker/CI scenario)",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.enforce_app_id_allowlist = false;
            }),
            true,
        ),
        (
            "blank CORS/WebSocket Origin policy → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.cors_origins = " ".to_string();
            }),
            false,
        ),
        (
            "origin URI with a path → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.cors_origins = "https://game.example/path".to_string();
            }),
            false,
        ),
        (
            "metrics auth enabled, app-ID policy open → fails without token",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = true;
                c.security.enforce_app_id_allowlist = false;
                c.security.metrics_auth_token = None;
            }),
            false,
        ),
        (
            "metrics auth disabled, app-ID allowlist enforced → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.enforce_app_id_allowlist = true;
            }),
            true,
        ),
        (
            "allowed app with whitespace-only app_id → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.allowed_apps = vec![AppRegistrationEntry {
                    app_id: " ".to_string(),
                    app_name: "Game".to_string(),
                    max_rooms: None,
                    max_players_per_room: None,
                    rate_limit_per_minute: None,
                    max_relay_bytes: None,
                    require_connect_token: None,
                }];
            }),
            false,
        ),
        (
            "max_signal_bytes of 0 → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_signal_bytes = 0;
            }),
            false,
        ),
        (
            "max_outbound_message_size of zero → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_outbound_message_size = 0;
            }),
            false,
        ),
        (
            "max_outbound_message_size at portable maximum → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_outbound_message_size =
                    signal_fish_server::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE;
            }),
            true,
        ),
        (
            "max_outbound_message_size above portable maximum → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_outbound_message_size =
                    signal_fish_server::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE + 1;
            }),
            false,
        ),
        (
            "max_signal_bytes above max_message_size → fails (dead config)",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_signal_bytes = c.security.max_message_size + 1;
            }),
            false,
        ),
        (
            "max_signal_bytes equal to max_message_size → passes (boundary)",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.max_signal_bytes = c.security.max_message_size;
            }),
            true,
        ),
        (
            "idle timeout of 0 (disabled) → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.websocket.idle_timeout_secs = 0;
            }),
            true,
        ),
        (
            "aggressive 1s idle timeout → passes (any positive value is valid)",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.websocket.idle_timeout_secs = 1;
            }),
            true,
        ),
        (
            "very large idle timeout → passes",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.websocket.idle_timeout_secs = 86_400;
            }),
            true,
        ),
    ];

    for (name, modifier, expected_ok) in &scenarios {
        let mut config = Config::default();
        modifier(&mut config);

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            *expected_ok,
            "scenario \"{name}\": expected {}, got {:?}",
            if *expected_ok { "Ok" } else { "Err" },
            result,
        );
    }
}

/// Regression test: the Docker container disables metrics auth and opens the app-ID policy.
/// This configuration MUST pass validation.
#[test]
fn test_docker_default_config_passes_validation() {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.enforce_app_id_allowlist = false;
    config.security.metrics_auth_token = None;

    let result = validate_config_security(&config);
    assert!(
        result.is_ok(),
        "Docker-style open app-ID/metrics config must pass validation, but got: {:?}",
        result.unwrap_err(),
    );
}

/// Data-driven test for TLS validation edge cases.
#[test]
fn test_validate_config_security_tls_validation() {
    let scenarios: Vec<ValidationScenario> = vec![
        (
            "TLS enabled but no cert path → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.transport.tls.enabled = true;
                c.security.transport.tls.certificate_path = None;
                c.security.transport.tls.private_key_path = Some("/tmp/key.pem".to_string());
            }),
            false,
        ),
        (
            "TLS enabled but no key path → fails",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.transport.tls.enabled = true;
                c.security.transport.tls.certificate_path = Some("/tmp/cert.pem".to_string());
                c.security.transport.tls.private_key_path = None;
            }),
            false,
        ),
        (
            "TLS disabled → passes regardless of cert/key",
            Box::new(|c: &mut Config| {
                c.security.require_metrics_auth = false;
                c.security.transport.tls.enabled = false;
                c.security.transport.tls.certificate_path = None;
                c.security.transport.tls.private_key_path = None;
            }),
            true,
        ),
    ];

    for (name, modifier, expected_ok) in &scenarios {
        let mut config = Config::default();
        modifier(&mut config);

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            *expected_ok,
            "TLS scenario \"{name}\": expected {}, got {:?}",
            if *expected_ok { "Ok" } else { "Err" },
            result,
        );
    }
}

fn open_metrics_config() -> Config {
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config
}

/// Data-driven validation of the log-file rotation policy: only the three
/// documented values (case-insensitively) are accepted. The runtime maps any
/// other value to daily rotation, so a typo such as `"hourly "` or `"wekkly"`
/// would silently rotate on the daily schedule instead of the intended one.
#[test]
fn logging_rotation_policy_is_validated_at_startup() {
    for (rotation, expected_ok) in [
        ("daily", true),
        ("hourly", true),
        ("never", true),
        ("DAILY", true),
        ("Hourly", true),
        ("NEVER", true),
        ("wekkly", false),
        ("hourly ", false),
        (" hourly", false),
        ("", false),
    ] {
        let mut config = open_metrics_config();
        config.logging.rotation = rotation.to_string();

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expected_ok,
            "rotation {rotation:?}: expected {}, got {result:?}",
            if expected_ok { "Ok" } else { "Err" },
        );
    }
}

/// The dashboard cache used to silently rewrite contradictory staleness policy
/// at runtime (`DashboardMetricsCache::new` raises a TTL below the refresh
/// interval to the refresh interval, inverting the operator's freshness
/// request); startup validation now rejects the contradiction instead. The
/// history window beyond the bounded capacity stays warn-only: it is honored
/// for its most recent representable samples.
#[test]
fn dashboard_cache_policy_is_validated_at_startup() {
    for (ttl, refresh, expected_ok) in [
        (30, 5, true),
        (5, 5, true),
        (3600, 3600, true),
        (1, 3600, false),
        (0, 1, false),
    ] {
        let mut config = open_metrics_config();
        config.metrics.dashboard_cache_ttl_secs = ttl;
        config.metrics.dashboard_cache_refresh_interval_secs = refresh;

        let result = validate_config_security(&config);
        assert_eq!(
            result.is_ok(),
            expected_ok,
            "ttl={ttl}, refresh={refresh}: expected {}, got {result:?}",
            if expected_ok { "Ok" } else { "Err" },
        );
    }

    let mut config = open_metrics_config();
    config.metrics.dashboard_cache_history_window_secs = u64::MAX;
    assert!(
        validate_config_security(&config).is_ok(),
        "a history window wider than the bounded capacity warns but must not fail startup"
    );
}

#[cfg(not(feature = "tls"))]
#[test]
fn validate_config_rejects_tls_for_a_binary_without_tls_support() {
    let workdir = tempfile::tempdir().expect("create temp workdir");
    let cert_path = workdir.path().join("cert.pem");
    let key_path = workdir.path().join("key.pem");
    fs::write(&cert_path, b"placeholder").expect("write placeholder certificate");
    fs::write(&key_path, b"placeholder").expect("write placeholder private key");
    let mut config = Config::default();
    config.security.require_metrics_auth = false;
    config.security.transport.tls.enabled = true;
    config.security.transport.tls.certificate_path = Some(cert_path.to_string_lossy().into_owned());
    config.security.transport.tls.private_key_path = Some(key_path.to_string_lossy().into_owned());
    let library_error = validate_config_security(&config)
        .expect_err("library validation must reject TLS without compiled support");
    assert!(
        library_error
            .to_string()
            .contains("compiled with the `tls` Cargo feature"),
        "library validation must explain the unavailable feature: {library_error}"
    );

    let config_path = workdir.path().join("config.json");
    fs::write(
        &config_path,
        serde_json::to_vec(&serde_json::json!({
            "security": {
                "require_metrics_auth": false,
                "transport": {
                    "tls": {
                        "enabled": true,
                        "certificate_path": cert_path,
                        "private_key_path": key_path
                    }
                }
            }
        }))
        .expect("serialize TLS config"),
    )
    .expect("write TLS config");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_signal-fish-server"))
        .arg("--validate-config")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("SIGNAL_FISH_CONFIG_PATH", &config_path)
        .current_dir(workdir.path())
        .output()
        .expect("run non-TLS server validation");

    assert!(!output.status.success(), "TLS validation must fail closed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("compiled with the `tls` Cargo feature"),
        "validation must explain that the binary cannot serve HTTPS: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Configuration validation passed"),
        "the non-TLS binary must never report a TLS configuration as valid"
    );
}

/// `--print-config` must never leak credential material: every *set* secret in
/// the printed JSON is replaced with the [`REDACTED_SECRET`] marker. This
/// drives the REAL compiled binary (`CARGO_BIN_EXE_signal-fish-server`)
/// end-to-end through `Config::redacted_for_display`, pinning the operator
/// contract the unit tests in `src/config/types.rs` only cover in-process.
///
/// [`REDACTED_SECRET`]: signal_fish_server::config::REDACTED_SECRET
#[test]
fn test_print_config_redacts_secrets_end_to_end() {
    use signal_fish_server::config::REDACTED_SECRET;

    const SENTINEL_SECRET: &str = "super-secret-turn-key-do-not-print";

    // Per-test temp config file + working directory (no stray repo
    // `config.json` can interfere), mirroring `tests/v3_multiprocess_e2e.rs`.
    let workdir = tempfile::tempdir().expect("create temp workdir");
    let config_path = workdir.path().join("config.json");
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "turn": {
                "enabled": true,
                "static_auth_secret": SENTINEL_SECRET,
                "urls": ["turn:turn.example.com:3478"]
            }
        }))
        .expect("serialize test config"),
    )
    .expect("write test config");

    for flag in ["--print-config", "--print-config-evidence"] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_signal-fish-server"));
        command
            .arg(flag)
            .current_dir(workdir.path())
            .stdin(std::process::Stdio::null());
        // Scrub every inherited SIGNAL_FISH* variable: env overrides are applied
        // last by the loader and would silently override the temp config.
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
            {
                command.env_remove(&key);
            }
        }
        command.env("SIGNAL_FISH_CONFIG_PATH", &config_path);

        let output = command
            .output()
            .expect("run signal-fish-server --print-config");
        assert!(
            output.status.success(),
            "--print-config exited with {:?}; stderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
        let printed: serde_json::Value =
            serde_json::from_str(&stdout).expect("--print-config stdout is a single JSON document");

        let printed = if flag == "--print-config-evidence" {
            use sha2::{Digest as _, Sha256};
            let hash = |value: &serde_json::Value| -> String {
                Sha256::digest(serde_json::to_vec(value).unwrap())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            };
            assert_eq!(printed["effective_sha256"], hash(&printed["effective"]));
            let mut loaded = printed["effective"].clone();
            loaded["turn"]["static_auth_secret"] = SENTINEL_SECRET.into();
            assert_eq!(printed["loaded_sha256"], hash(&loaded));
            assert_ne!(printed["loaded_sha256"], printed["effective_sha256"]);
            printed["effective"].clone()
        } else {
            printed
        };
        // The set secret is replaced by the redaction marker...
        assert_eq!(
            printed["turn"]["static_auth_secret"],
            serde_json::Value::String(REDACTED_SECRET.to_string()),
            "expected turn.static_auth_secret to print as the redaction marker"
        );
        // ...and the raw credential appears nowhere in the output.
        assert!(
            !stdout.contains(SENTINEL_SECRET),
            "raw secret leaked into --print-config output:\n{stdout}"
        );
        // Non-secret TURN fields stay visible so operators can audit the config.
        assert_eq!(
            printed["turn"]["urls"][0], "turn:turn.example.com:3478",
            "non-secret turn.urls should print unredacted"
        );
    }
}

/// The REAL compiled binary must serve the conventional top-level `/health`
/// with the real health handler — not fall into the 200-OK catch-all banner,
/// which cannot reflect backend state (issue #407). `/v2/health` stays the
/// documented probe target and must remain equivalent.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_binary_routes_top_level_health_to_the_real_handler() {
    use websocket_test_helpers::server_process::spawn_server;

    let server = spawn_server(serde_json::json!({})).await;
    let client = reqwest::Client::new();
    for path in ["/v2/health", "/health"] {
        let response = client
            .get(format!("http://127.0.0.1:{}{path}", server.port))
            .send()
            .await
            .unwrap_or_else(|error| panic!("GET {path}: {error}"));
        assert_eq!(response.status(), 200, "{path}");
        let body = response.text().await.expect("health response body");
        assert_eq!(body, "OK", "{path} must serve the real health verdict");
    }
}

/// The REAL compiled binary must mount the top-level `/readyz` readiness
/// probe (issue #521) — not fall into the 200-OK catch-all banner, whose
/// constant text would make a draining instance look ready forever. The
/// banner sets no `Cache-Control` header and has a body, so the no-store
/// header plus empty body distinguish the real handler from the fallback.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_binary_routes_top_level_readyz_to_the_real_handler() {
    use websocket_test_helpers::server_process::spawn_server;

    let server = spawn_server(serde_json::json!({})).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("http://127.0.0.1:{}/readyz", server.port))
        .send()
        .await
        .expect("GET /readyz");
    assert_eq!(
        response.status(),
        200,
        "/readyz must be routed, not the banner"
    );
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .expect("the real readyz handler sets no-store"),
        "no-store",
        "the banner response carries no cache headers; this must be the real handler"
    );
    assert!(
        response.text().await.expect("readyz body").is_empty(),
        "the readiness verdict is status-only; a text body would be the fallback banner"
    );
}

/// #1464: exercise the public startup boundary separately from pure bounds proofs.
#[tokio::test]
async fn startup_protocol_bounds_preserve_validation_and_config_identity() {
    use signal_fish_server::database::DatabaseConfig;
    use signal_fish_server::server::EnhancedGameServer;

    let values = [0, 1, 2, 3, 4, 32767, 65534, u16::MAX];
    for minimum in values {
        for maximum in values {
            let mut config = open_metrics_config();
            config.protocol.min_protocol_version = minimum;
            config.protocol.max_protocol_version = maximum;
            // Non-default fields also detect replacement of the validated object.
            config.protocol.room_code_length = 7;
            config.protocol.max_player_name_length = 41;
            let config: Config = serde_json::from_value(
                serde_json::to_value(config).expect("serialize startup input"),
            )
            .expect("deserialize startup input");
            let expected_error = if minimum < 2 {
                Some(format!(
                    "protocol.min_protocol_version ({minimum}) must be >= 2"
                ))
            } else if maximum < minimum {
                Some(format!("protocol.max_protocol_version ({maximum}) must be >= protocol.min_protocol_version ({minimum})"))
            } else if maximum > 3 {
                Some(format!("protocol.max_protocol_version ({maximum}) must be <= 3 (the highest version this server build implements)"))
            } else {
                None
            };
            let loaded = validate_config_security(&config);
            assert_eq!(
                loaded.as_ref().err().map(ToString::to_string),
                expected_error,
                "loaded bounds {minimum}..={maximum}",
            );
            let constructed = EnhancedGameServer::new(
                test_server_config(),
                config.protocol.clone(),
                config.relay_types.clone(),
                config.session.clone(),
                config.turn.clone(),
                DatabaseConfig::InMemory,
                config.metrics.clone(),
                config.coordination.clone(),
                config.security.transport.clone(),
                config.security.allowed_apps.clone(),
            )
            .await;
            assert_eq!(
                constructed.as_ref().err().map(ToString::to_string),
                expected_error,
                "constructor bounds {minimum}..={maximum}",
            );
            if let Ok(server) = constructed {
                let retained = server.protocol_config();
                assert_eq!(
                    serde_json::to_value(retained).expect("retained config"),
                    serde_json::to_value(&config.protocol).expect("supplied config"),
                    "constructor must retain the supplied protocol object",
                );
                assert_eq!(retained.negotiate_protocol_version(None), minimum);
                for client in 0..=u16::MAX {
                    assert_eq!(
                        retained.negotiate_protocol_version(Some(client)),
                        client.min(maximum),
                        "retained bounds {minimum}..={maximum}, client {client}",
                    );
                }
            }
        }
    }
}
