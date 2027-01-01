#[cfg(feature = "tls")]
use crate::security::VerifiedClientCertificate;
use crate::security::{ClientCertificateFingerprint, OriginPolicy};
use crate::server::EnhancedGameServer;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::sync::Arc;

use super::connection::spawn_socket_supervisor;
use super::token_binding::{
    client_token_binding_offer, negotiate_token_binding, TokenBindingProtocolOffer,
};

/// Correlation identifier returned on every application-handled WebSocket
/// upgrade response, including successful `101` responses and deliberate HTTP
/// rejections. Reverse proxies pass this response header through by default, so
/// one client observation can be joined to both proxy and server logs.
pub const WEBSOCKET_REQUEST_ID_HEADER: &str = "x-signal-fish-request-id";

/// Machine-readable application outcome returned beside
/// [`WEBSOCKET_REQUEST_ID_HEADER`]. A response without these headers does not
/// prove that it completed this handler: it may have failed earlier (including
/// during framework extraction) or an intermediary may have stripped the
/// response headers. Correlate it with listener and reverse-proxy evidence.
pub const WEBSOCKET_UPGRADE_OUTCOME_HEADER: &str = "x-signal-fish-upgrade-outcome";

/// Maximum aggregate server-to-client WebSocket application payload, in
/// bytes, for this deployment. Native clients can discover the limit from the
/// HTTP upgrade response; protocol-v3 clients also receive it in
/// `ProtocolInfo` for browser compatibility.
pub const WEBSOCKET_MAX_OUTBOUND_MESSAGE_SIZE_HEADER: &str =
    "x-signal-fish-max-outbound-message-size";

/// Request header that an upgrade probe sends with a fresh ID for each
/// attempt (`scripts/probe-websocket-upgrades.sh`). The upgrade log records a
/// valid ID as `probe_attempt_id`, so one probe failure can be joined to the
/// server log line (#1994).
pub const WEBSOCKET_PROBE_ATTEMPT_ID_HEADER: &str = "x-signal-fish-probe-attempt-id";

/// The longest probe attempt ID that the upgrade log records.
const PROBE_ATTEMPT_ID_MAX_LEN: usize = 64;

/// Initial capacity and per-read limit of each connection's WebSocket read
/// buffer.
///
/// tungstenite allocates this much for each connection at the upgrade, and it
/// zero-fills up to this much before every read attempt, including one that
/// finds no data. Most client frames are small: in the captured browser play
/// of the #2014 cells, 93% are under 400 B, and the rest are over 4 KiB. For
/// a larger frame, tungstenite grows the buffer to fit it and reads it in more
/// than one call, each a copy from the TLS layer's own buffer. Starting at
/// 512 B holds every one of those small frames and halves the idle read
/// buffer against 1 KiB (#636).
const CONNECTION_READ_BUFFER_BYTES: usize = 512;

/// The probe attempt ID of a request, when it carries exactly one valid one:
/// 1 to 64 ASCII letters, digits or hyphens. Any other value is not logged,
/// so a client cannot write free text into the log.
fn probe_attempt_id(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(WEBSOCKET_PROBE_ATTEMPT_ID_HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    let value = value.to_str().ok()?;
    let valid = (1..=PROBE_ATTEMPT_ID_MAX_LEN).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    valid.then_some(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpgradeOutcome {
    Accepted,
    RejectedOrigin,
    RejectedDraining,
    RejectedTokenBindingOffer,
    RejectedTokenBindingNegotiation,
    /// Server-fault rejection (HTTP 5xx): the upgrade was refused because of a
    /// server-side condition, not client input. Kept distinct from the
    /// client-fault negotiation lane so a config regression or CSPRNG failure
    /// cannot masquerade as (or inflate) a client-attack signal in per-peer
    /// rejection windows and dashboards.
    RejectedServerFault,
}

impl UpgradeOutcome {
    const fn header_value(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::RejectedOrigin => "rejected_origin",
            Self::RejectedDraining => "rejected_draining",
            Self::RejectedTokenBindingOffer => "rejected_token_binding_offer",
            Self::RejectedTokenBindingNegotiation => "rejected_token_binding_negotiation",
            Self::RejectedServerFault => "rejected_server_fault",
        }
    }

    const fn metric(self) -> crate::metrics::WebSocketUpgradeOutcome {
        match self {
            Self::Accepted => crate::metrics::WebSocketUpgradeOutcome::Accepted,
            Self::RejectedOrigin => crate::metrics::WebSocketUpgradeOutcome::RejectedOrigin,
            Self::RejectedDraining => crate::metrics::WebSocketUpgradeOutcome::RejectedDraining,
            Self::RejectedTokenBindingOffer => {
                crate::metrics::WebSocketUpgradeOutcome::RejectedTokenBindingOffer
            }
            Self::RejectedTokenBindingNegotiation => {
                crate::metrics::WebSocketUpgradeOutcome::RejectedTokenBindingNegotiation
            }
            Self::RejectedServerFault => {
                crate::metrics::WebSocketUpgradeOutcome::RejectedServerFault
            }
        }
    }
}

/// WebSocket handler for the `/v2/ws` endpoint.
///
/// Clients that omit `Authenticate.protocol_version` on this path are treated as
/// pure v2 (the negotiation floor).
pub async fn websocket_handler(
    ws: WebSocketUpgrade,
    connect_info: ConnectInfo<SocketAddr>,
    state: State<Arc<EnhancedGameServer>>,
    headers: HeaderMap,
    fingerprint: Option<Extension<ClientCertificateFingerprint>>,
    origin_policy: Extension<OriginPolicy>,
) -> Response {
    websocket_handler_with_default(
        ws,
        connect_info,
        state,
        headers,
        fingerprint,
        #[cfg(feature = "tls")]
        None,
        origin_policy,
        2,
    )
    .await
}

/// WebSocket handler for the `/v3/ws` alias.
///
/// Shares the exact same connection loop as `/v2/ws`; the only difference is the
/// fallback protocol version used when the client omits `protocol_version`. The
/// server still clamps the result into the configured `[min, max]` range, so this
/// alias never forces a version the deployment does not support.
pub async fn websocket_handler_v3(
    ws: WebSocketUpgrade,
    connect_info: ConnectInfo<SocketAddr>,
    state: State<Arc<EnhancedGameServer>>,
    headers: HeaderMap,
    fingerprint: Option<Extension<ClientCertificateFingerprint>>,
    origin_policy: Extension<OriginPolicy>,
) -> Response {
    websocket_handler_with_default(
        ws,
        connect_info,
        state,
        headers,
        fingerprint,
        #[cfg(feature = "tls")]
        None,
        origin_policy,
        3,
    )
    .await
}

/// Listener-integrated v2 handler that consumes rustls-authenticated peer
/// certificate metadata. Kept crate-private so the public handler signature
/// remains source-compatible for library callers.
#[cfg(feature = "tls")]
pub(crate) async fn websocket_handler_with_verified_certificate(
    ws: WebSocketUpgrade,
    connect_info: ConnectInfo<SocketAddr>,
    state: State<Arc<EnhancedGameServer>>,
    headers: HeaderMap,
    fingerprint: Option<Extension<ClientCertificateFingerprint>>,
    verified_certificate: Option<Extension<VerifiedClientCertificate>>,
    origin_policy: Extension<OriginPolicy>,
) -> Response {
    websocket_handler_with_default(
        ws,
        connect_info,
        state,
        headers,
        fingerprint,
        verified_certificate,
        origin_policy,
        2,
    )
    .await
}

/// Listener-integrated v3 handler; see
/// [`websocket_handler_with_verified_certificate`].
#[cfg(feature = "tls")]
pub(crate) async fn websocket_handler_v3_with_verified_certificate(
    ws: WebSocketUpgrade,
    connect_info: ConnectInfo<SocketAddr>,
    state: State<Arc<EnhancedGameServer>>,
    headers: HeaderMap,
    fingerprint: Option<Extension<ClientCertificateFingerprint>>,
    verified_certificate: Option<Extension<VerifiedClientCertificate>>,
    origin_policy: Extension<OriginPolicy>,
) -> Response {
    websocket_handler_with_default(
        ws,
        connect_info,
        state,
        headers,
        fingerprint,
        verified_certificate,
        origin_policy,
        3,
    )
    .await
}

async fn websocket_handler_with_default(
    ws: WebSocketUpgrade,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(server): State<Arc<EnhancedGameServer>>,
    headers: HeaderMap,
    fingerprint: Option<Extension<ClientCertificateFingerprint>>,
    #[cfg(feature = "tls")] verified_certificate: Option<Extension<VerifiedClientCertificate>>,
    Extension(origin_policy): Extension<OriginPolicy>,
    default_protocol_version: u16,
) -> Response {
    let request_id = uuid::Uuid::new_v4();
    let probe_attempt_id = probe_attempt_id(&headers).map(str::to_owned);
    let probe_attempt_id_ref = probe_attempt_id.as_deref();
    server.metrics().increment_websocket_upgrade_attempts();

    if !origin_policy.allows_upgrade(&headers) {
        return finish_upgrade_response(
            &server,
            addr,
            request_id,
            probe_attempt_id_ref,
            UpgradeOutcome::RejectedOrigin,
            (StatusCode::FORBIDDEN, "WebSocket Origin is not allowed").into_response(),
        );
    }

    let reject_draining = || {
        finish_upgrade_response(
            &server,
            addr,
            request_id,
            probe_attempt_id_ref,
            UpgradeOutcome::RejectedDraining,
            (StatusCode::SERVICE_UNAVAILABLE, "server is draining").into_response(),
        )
    };
    if server.is_draining() {
        return reject_draining();
    }

    let token_binding_cfg = server.token_binding_config().clone();
    let binding_offer = client_token_binding_offer(&headers, &token_binding_cfg.subprotocol);
    if rejects_unsupported_token_binding_offer(&token_binding_cfg, binding_offer) {
        return finish_upgrade_response(
            &server,
            addr,
            request_id,
            probe_attempt_id_ref,
            UpgradeOutcome::RejectedTokenBindingOffer,
            (
                StatusCode::BAD_REQUEST,
                "unsupported token binding subprotocol",
            )
                .into_response(),
        );
    }
    let client_offered_binding = binding_offer == TokenBindingProtocolOffer::Supported;
    let client_fingerprint = fingerprint.map(|Extension(fp)| fp);
    #[cfg(feature = "tls")]
    let client_fingerprint = match verified_certificate {
        Some(Extension(VerifiedClientCertificate(verified))) => verified,
        None => client_fingerprint,
    };

    let binding_session = match negotiate_token_binding(
        &token_binding_cfg,
        client_offered_binding,
        &headers,
        client_fingerprint.as_ref(),
    ) {
        // Boxed: a connection's tasks keep the handshake for the connection's
        // life, and token binding is off by default, so a connection without it
        // stores 8 bytes (#2019).
        Ok(session) => session.map(Box::new),
        Err(response) => {
            let outcome = negotiation_outcome_for(response.status());
            return finish_upgrade_response(
                &server,
                addr,
                request_id,
                probe_attempt_id_ref,
                outcome,
                response,
            );
        }
    };

    // Transport-layer frame/message cap. The application-level
    // `security.max_message_size` check in the receive loop can only run after
    // the WebSocket library has buffered an entire inbound message, so without
    // this cap the library defaults (16 MiB frames / 64 MiB messages) let an
    // pre-handshake peer force megabytes of buffering per connection before
    // the polite `MessageTooLarge` rejection executes. The 2x headroom keeps
    // the application check the authority for the polite error path
    // (slightly-oversized messages still get an explicit error frame on a
    // surviving connection); only grossly oversized frames die here.
    let transport_cap = server.config().max_message_size.saturating_mul(2);
    let ws = ws
        .read_buffer_size(CONNECTION_READ_BUFFER_BYTES)
        .max_frame_size(transport_cap)
        .max_message_size(transport_cap);

    let upgrade = if token_binding_cfg.enabled && client_offered_binding {
        ws.protocols([token_binding_cfg.subprotocol])
    } else {
        ws
    };

    // Axum can defer the upgrade task after the response leaves this
    // handler. Capture the guard now so shutdown accounts for that wait.
    let Some(socket_task) = server.try_track_socket_upgrade() else {
        return reject_draining();
    };
    let failure_server = Arc::clone(&server);
    let failure_request_id = request_id;
    let failure_probe_attempt_id = probe_attempt_id.clone();
    let socket_request_id = super::connection::SocketRequestId::from(request_id);
    let response = upgrade
        .on_failed_upgrade(move |error| {
            // The 101 + correlation headers were already sent, but the socket
            // handover failed (transport died before hyper yielded the upgraded
            // stream). Without this signal the accepted lane claims a
            // connection that never existed.
            failure_server
                .metrics()
                .increment_websocket_upgrades_failed_after_accept();
            tracing::warn!(
                request_id = %failure_request_id,
                probe_attempt_id = failure_probe_attempt_id.as_deref(),
                peer_ip = %addr.ip(),
                %error,
                "WebSocket upgrade failed after the 101 response; the accepted \
                 upgrade never became a socket"
            );
        })
        .on_upgrade(move |socket| {
            // Detached: the supervisor serves the socket to its end, and
            // axum's upgrade task ends here instead of waiting for it (#2019).
            drop(spawn_socket_supervisor(
                socket,
                socket_task,
                addr,
                binding_session,
                default_protocol_version,
                socket_request_id,
            ));
            std::future::ready(())
        });
    finish_upgrade_response(
        &server,
        addr,
        request_id,
        probe_attempt_id.as_deref(),
        UpgradeOutcome::Accepted,
        response,
    )
}

/// Classify a refused token-binding negotiation by fault owner: 5xx responses
/// are server-fault conditions (an invalid config that bypassed process
/// validation, a CSPRNG failure), everything else accuses the client's offer.
/// Misattributing a server fault to the client-fault lane would shape
/// per-peer rejection windows as if the clients were attacking.
fn negotiation_outcome_for(status: StatusCode) -> UpgradeOutcome {
    if status.is_server_error() {
        UpgradeOutcome::RejectedServerFault
    } else {
        UpgradeOutcome::RejectedTokenBindingNegotiation
    }
}

fn finish_upgrade_response(
    server: &EnhancedGameServer,
    addr: SocketAddr,
    request_id: impl std::fmt::Display,
    probe_attempt_id: Option<&str>,
    outcome: UpgradeOutcome,
    mut response: Response,
) -> Response {
    server
        .metrics()
        .record_websocket_upgrade_outcome(outcome.metric());

    let request_id = request_id.to_string();
    if let Ok(request_id) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(
            HeaderName::from_static(WEBSOCKET_REQUEST_ID_HEADER),
            request_id,
        );
    }
    response.headers_mut().insert(
        HeaderName::from_static(WEBSOCKET_UPGRADE_OUTCOME_HEADER),
        HeaderValue::from_static(outcome.header_value()),
    );
    if let Ok(max_outbound_message_size) =
        HeaderValue::from_str(&server.config().max_outbound_message_size.to_string())
    {
        response.headers_mut().insert(
            HeaderName::from_static(WEBSOCKET_MAX_OUTBOUND_MESSAGE_SIZE_HEADER),
            max_outbound_message_size,
        );
    }

    if outcome == UpgradeOutcome::Accepted {
        tracing::info!(
            request_id,
            probe_attempt_id,
            peer_ip = %addr.ip(),
            outcome = outcome.header_value(),
            http_status = response.status().as_u16(),
            "WebSocket upgrade accepted"
        );
    } else {
        server.upgrade_rejection_log().record(
            addr.ip(),
            outcome.header_value(),
            &request_id,
            probe_attempt_id,
            response.status().as_u16(),
        );
    }

    response
}

fn rejects_unsupported_token_binding_offer(
    config: &crate::config::TokenBindingConfig,
    offer: TokenBindingProtocolOffer,
) -> bool {
    config.enabled && offer == TokenBindingProtocolOffer::Unsupported
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "handler_tests.rs"]
mod tests;
