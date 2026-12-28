use super::*;

fn probe_headers(values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(
            WEBSOCKET_PROBE_ATTEMPT_ID_HEADER,
            HeaderValue::from_str(value).expect("test header value"),
        );
    }
    headers
}

#[test]
fn only_one_valid_probe_attempt_id_is_kept() {
    let longest = "a".repeat(PROBE_ATTEMPT_ID_MAX_LEN);
    for valid in [
        "0123456789abcdef0123456789abcdef",
        "Probe-1",
        longest.as_str(),
    ] {
        assert_eq!(probe_attempt_id(&probe_headers(&[valid])), Some(valid));
    }
    let too_long = "a".repeat(PROBE_ATTEMPT_ID_MAX_LEN + 1);
    for invalid in [
        "",
        "x access_request_notification_failed",
        "probe_1",
        "probe.1",
        "probe\"1",
        too_long.as_str(),
    ] {
        assert_eq!(
            probe_attempt_id(&probe_headers(&[invalid])),
            None,
            "{invalid:?}"
        );
    }
    assert_eq!(probe_attempt_id(&HeaderMap::new()), None);
    assert_eq!(
        probe_attempt_id(&probe_headers(&["probe-1", "probe-2"])),
        None
    );
}

/// Run `body` with a subscriber that formats every event into a buffer,
/// and return the formatted text.
fn captured_logs(body: impl FnOnce()) -> String {
    #[derive(Clone, Default)]
    struct Buffer(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, body);
    let bytes = buffer
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn upgrade_log_lines_carry_the_probe_attempt_id() {
    let server = EnhancedGameServer::new(
        crate::server::ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct probe log test server");
    let addr = "127.0.0.1:3536".parse().expect("test address parses");

    let logs = captured_logs(|| {
        for (probe, outcome, status) in [
            (
                Some("accepted-probe"),
                UpgradeOutcome::Accepted,
                StatusCode::SWITCHING_PROTOCOLS,
            ),
            (
                Some("rejected-probe"),
                UpgradeOutcome::RejectedDraining,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (None, UpgradeOutcome::RejectedOrigin, StatusCode::FORBIDDEN),
        ] {
            let _ = finish_upgrade_response(
                &server,
                addr,
                "00000000-0000-4000-8000-000000000004",
                probe,
                outcome,
                status.into_response(),
            );
        }
    });

    let line = |needle: &str| {
        logs.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} line in:\n{logs}"))
            .to_owned()
    };
    assert!(line("WebSocket upgrade accepted").contains("probe_attempt_id=\"accepted-probe\""));
    assert!(line("outcome=\"rejected_draining\"").contains("probe_attempt_id=\"rejected-probe\""));
    assert!(!line("outcome=\"rejected_origin\"").contains("probe_attempt_id"));
}

#[test]
fn negotiation_failures_split_by_fault_owner() {
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        assert_eq!(
            negotiation_outcome_for(status),
            UpgradeOutcome::RejectedServerFault,
            "{status} is a server fault, not a client-fault negotiation rejection"
        );
    }
    for status in [StatusCode::BAD_REQUEST, StatusCode::UNAUTHORIZED] {
        assert_eq!(
            negotiation_outcome_for(status),
            UpgradeOutcome::RejectedTokenBindingNegotiation,
            "{status} accuses the client's offer"
        );
    }
}

/// A server-fault rejection must land in its own outcome lane (header +
/// counter), never in the client-fault negotiation lane: per-peer
/// rejection windows treat that lane as an attack signal.
#[tokio::test]
async fn server_fault_rejections_land_in_their_own_outcome_lane() {
    let server = EnhancedGameServer::new(
        crate::server::ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct server-fault lane test server");

    let response = finish_upgrade_response(
        &server,
        "127.0.0.1:3536".parse().expect("test address parses"),
        "00000000-0000-4000-8000-000000000003",
        None,
        UpgradeOutcome::RejectedServerFault,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid token binding configuration",
        )
            .into_response(),
    );

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response
            .headers()
            .get(WEBSOCKET_UPGRADE_OUTCOME_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some("rejected_server_fault")
    );

    let upgrades = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_upgrades;
    // `attempts` stays 0 here: only the handler entry point increments it;
    // this test drives `finish_upgrade_response` directly.
    assert_eq!(
        upgrades,
        crate::metrics::WebSocketUpgradeMetrics {
            rejected_server_fault: 1,
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn every_handled_upgrade_response_advertises_the_configured_outbound_limit() {
    let config = crate::server::ServerConfig {
        max_message_size: 12_345,
        max_signal_bytes: 12_345,
        // Pairing-legal: the relay envelope headroom above the inbound
        // cap (constructor guard), and a metadata cap whose roster
        // aggregate stays under the outbound cap (issue #524 guard).
        max_outbound_message_size: 12_345 + crate::config::defaults::RELAY_ENVELOPE_HEADROOM_BYTES,
        max_connection_info_bytes: 64,
        ..crate::server::ServerConfig::default()
    };
    let server = EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct header test server");

    let response = finish_upgrade_response(
        &server,
        "127.0.0.1:3536".parse().expect("test address parses"),
        "00000000-0000-4000-8000-000000000001",
        None,
        UpgradeOutcome::RejectedDraining,
        StatusCode::SERVICE_UNAVAILABLE.into_response(),
    );

    assert_eq!(
        response
            .headers()
            .get(WEBSOCKET_MAX_OUTBOUND_MESSAGE_SIZE_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some("12601"),
        "the header must advertise the configured outbound cap"
    );
}

#[test]
fn reserved_token_binding_versions_only_fail_closed_when_binding_is_enabled() {
    let disabled = crate::config::TokenBindingConfig::default();
    assert!(!disabled.enabled);
    assert!(!rejects_unsupported_token_binding_offer(
        &disabled,
        TokenBindingProtocolOffer::Unsupported
    ));

    let enabled = crate::config::TokenBindingConfig {
        enabled: true,
        ..disabled
    };
    assert!(rejects_unsupported_token_binding_offer(
        &enabled,
        TokenBindingProtocolOffer::Unsupported
    ));
    assert!(!rejects_unsupported_token_binding_offer(
        &enabled,
        TokenBindingProtocolOffer::Supported
    ));
}

/// Throttling only shapes logging: every rejected upgrade keeps the exact
/// status code and header set, whether it is the source's first warning,
/// a suppressed repeat, or a boundary summary.
#[tokio::test]
async fn throttled_rejection_logging_keeps_responses_byte_for_byte_compatible() {
    let server = EnhancedGameServer::new(
        crate::server::ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct rejection-response test server");

    let addr = "127.0.0.1:3536".parse().expect("test address parses");
    let request_id = "00000000-0000-4000-8000-000000000002";
    let outcomes = [
        (UpgradeOutcome::RejectedOrigin, StatusCode::FORBIDDEN),
        // A suppressed repeat from the same peer...
        (UpgradeOutcome::RejectedOrigin, StatusCode::FORBIDDEN),
        // ...and a distinct outcome lane that keeps its own first warning.
        (
            UpgradeOutcome::RejectedTokenBindingOffer,
            StatusCode::BAD_REQUEST,
        ),
    ];

    for (outcome, expected_status) in outcomes {
        let response = finish_upgrade_response(
            &server,
            addr,
            request_id,
            None,
            outcome,
            (expected_status, "rejected").into_response(),
        );

        assert_eq!(response.status(), expected_status);
        let headers = response.headers();
        assert_eq!(
            headers.get(WEBSOCKET_REQUEST_ID_HEADER),
            Some(&HeaderValue::from_static(request_id))
        );
        assert_eq!(
            headers.get(WEBSOCKET_UPGRADE_OUTCOME_HEADER),
            Some(&HeaderValue::from_static(outcome.header_value()))
        );
        assert_eq!(
            headers
                .get(WEBSOCKET_MAX_OUTBOUND_MESSAGE_SIZE_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(
                server
                    .config()
                    .max_outbound_message_size
                    .to_string()
                    .as_str()
            )
        );
    }
}
