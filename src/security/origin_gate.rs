//! The origin-header gate (#1975).
//!
//! A CDN such as CloudFront adds a secret header to every request that it
//! forwards to the origin. With the gate on, the server refuses every HTTP
//! request, the WebSocket upgrade included, with 403 unless that header
//! carries the current or the previous secret. This is the check that the
//! origin nginx makes today, so the server can run without nginx in front.
//!
//! The gate runs before routing. A refused request reaches no handler, so it
//! never upgrades, never counts against a connection limit, and never reads a
//! body.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;

use crate::config::OriginGateConfig;

/// A built origin-header gate.
pub struct OriginGate {
    header: HeaderName,
    secrets: Vec<String>,
    exempt_loopback: bool,
}

impl std::fmt::Debug for OriginGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginGate")
            .field("header", &self.header)
            .field("secrets", &self.secrets.len())
            .field("exempt_loopback", &self.exempt_loopback)
            .finish()
    }
}

/// Why a gate configuration cannot be built.
#[derive(Debug, thiserror::Error)]
pub enum OriginGateError {
    /// The header name is not a valid HTTP header name.
    #[error("security.origin_gate.header is not a valid HTTP header name")]
    InvalidHeader,
    /// The gate is on, but no secret is set.
    #[error("security.origin_gate.secret must be set when the origin gate is enabled")]
    MissingSecret,
}

impl OriginGate {
    /// Build the gate from its configuration. Returns `None` when the gate is
    /// off. Startup validation (`validate_config_security`) checks the
    /// secrets in more detail before this runs.
    pub fn from_config(config: &OriginGateConfig) -> Result<Option<Self>, OriginGateError> {
        if !config.enabled {
            return Ok(None);
        }
        let header = HeaderName::from_bytes(config.header.as_bytes())
            .map_err(|_| OriginGateError::InvalidHeader)?;
        let secret = config
            .secret
            .as_deref()
            .filter(|secret| !secret.is_empty())
            .ok_or(OriginGateError::MissingSecret)?;
        let mut secrets = vec![secret.to_owned()];
        if let Some(previous) = config
            .previous_secret
            .as_deref()
            .filter(|previous| !previous.is_empty())
        {
            secrets.push(previous.to_owned());
        }
        Ok(Some(Self {
            header,
            secrets,
            exempt_loopback: config.exempt_loopback,
        }))
    }

    /// True when a request with these headers, from `peer`, may pass.
    ///
    /// The request must carry the header exactly once, and its value must
    /// equal one of the secrets. Every secret is compared in constant time,
    /// also after a match, so the time does not show which secret matched.
    #[must_use]
    pub fn admits(&self, headers: &HeaderMap, peer: Option<SocketAddr>) -> bool {
        // A dual-stack listener reports an IPv4 peer as `::ffff:a.b.c.d`, so
        // compare the canonical address.
        if self.exempt_loopback && peer.is_some_and(|peer| peer.ip().to_canonical().is_loopback()) {
            return true;
        }
        let mut values = headers.get_all(&self.header).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        let Ok(value) = value.to_str() else {
            return false;
        };
        self.secrets.iter().fold(false, |matched, secret| {
            super::constant_time_eq(value, secret) | matched
        })
    }
}

/// Put the gate in front of every route of `router` when `config` turns it on.
///
/// The gate wraps every layer already on the router, the CORS layer included,
/// so a refused request reaches no handler and gets no CORS headers. Add the
/// gate last.
pub fn apply(router: Router, config: &OriginGateConfig) -> Result<Router, OriginGateError> {
    Ok(match OriginGate::from_config(config)? {
        Some(gate) => router.layer(axum::middleware::from_fn_with_state(
            Arc::new(gate),
            enforce,
        )),
        None => router,
    })
}

/// Axum middleware: refuse a request that the gate does not admit with 403.
pub async fn enforce(
    State(gate): State<Arc<OriginGate>>,
    request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    if gate.admits(request.headers(), peer) {
        return next.run(request).await;
    }
    tracing::debug!(
        peer = ?peer,
        path = request.uri().path(),
        "origin gate refused a request"
    );
    (StatusCode::FORBIDDEN, "Forbidden").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const CURRENT: &str = "current-origin-secret-0123456789";
    const PREVIOUS: &str = "previous-origin-secret-012345678";

    fn config(previous: Option<&str>, exempt_loopback: bool) -> OriginGateConfig {
        OriginGateConfig {
            enabled: true,
            secret: Some(CURRENT.to_owned()),
            previous_secret: previous.map(str::to_owned),
            exempt_loopback,
            ..OriginGateConfig::default()
        }
    }

    fn gate(previous: Option<&str>, exempt_loopback: bool) -> OriginGate {
        match OriginGate::from_config(&config(previous, exempt_loopback)) {
            Ok(Some(gate)) => gate,
            other => panic!("the test gate must build: {other:?}"),
        }
    }

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                "x-signal-fish-origin",
                HeaderValue::from_str(value).expect("test header value"),
            );
        }
        headers
    }

    fn remote() -> Option<SocketAddr> {
        Some(SocketAddr::from(([203, 0, 113, 7], 443)))
    }

    fn loopback() -> Option<SocketAddr> {
        Some(SocketAddr::from(([127, 0, 0, 1], 50_000)))
    }

    #[test]
    fn a_disabled_gate_builds_nothing() {
        let config = OriginGateConfig::default();
        assert!(matches!(OriginGate::from_config(&config), Ok(None)));
    }

    #[test]
    fn an_enabled_gate_needs_a_secret() {
        let config = OriginGateConfig {
            enabled: true,
            ..OriginGateConfig::default()
        };
        assert!(matches!(
            OriginGate::from_config(&config),
            Err(OriginGateError::MissingSecret)
        ));
    }

    #[test]
    fn the_current_and_the_previous_secret_pass() {
        let gate = gate(Some(PREVIOUS), false);
        assert!(gate.admits(&headers(&[CURRENT]), remote()));
        assert!(gate.admits(&headers(&[PREVIOUS]), remote()));
    }

    #[test]
    fn a_missing_wrong_or_repeated_header_is_refused() {
        let gate = gate(Some(PREVIOUS), false);
        assert!(!gate.admits(&HeaderMap::new(), remote()));
        assert!(!gate.admits(&headers(&["wrong-origin-secret-0123456789ab"]), remote()));
        assert!(!gate.admits(&headers(&[""]), remote()));
        assert!(!gate.admits(&headers(&[CURRENT, CURRENT]), remote()));
        assert!(!gate.admits(&headers(&["other", CURRENT]), remote()));
    }

    #[test]
    fn without_a_previous_secret_only_the_current_one_passes() {
        let gate = gate(None, false);
        assert!(gate.admits(&headers(&[CURRENT]), remote()));
        assert!(!gate.admits(&headers(&[PREVIOUS]), remote()));
    }

    #[test]
    fn the_header_name_is_case_insensitive() {
        let gate = gate(None, false);
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-signal-fish-origin"),
            HeaderValue::from_static(CURRENT),
        );
        let config = OriginGateConfig {
            header: "X-Signal-Fish-Origin".to_owned(),
            ..config(None, false)
        };
        let mixed_case = OriginGate::from_config(&config)
            .ok()
            .flatten()
            .expect("a mixed-case header name builds");
        assert!(gate.admits(&headers, remote()));
        assert!(mixed_case.admits(&headers, remote()));
    }

    #[test]
    fn loopback_passes_without_the_header_only_when_exempt() {
        let ipv6 = Some(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 50_000)));
        let mapped = Some(SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
            50_000,
        )));
        let mapped_remote = Some(SocketAddr::from((
            std::net::Ipv4Addr::new(203, 0, 113, 7).to_ipv6_mapped(),
            443,
        )));
        assert!(!gate(None, false).admits(&HeaderMap::new(), loopback()));
        assert!(!gate(None, false).admits(&HeaderMap::new(), mapped));
        assert!(gate(None, true).admits(&HeaderMap::new(), loopback()));
        assert!(gate(None, true).admits(&HeaderMap::new(), ipv6));
        assert!(gate(None, true).admits(&HeaderMap::new(), mapped));
        assert!(!gate(None, true).admits(&HeaderMap::new(), mapped_remote));
        assert!(!gate(None, true).admits(&HeaderMap::new(), remote()));
        assert!(!gate(None, true).admits(&HeaderMap::new(), None));
    }

    #[test]
    fn debug_never_shows_a_secret() {
        let shown = format!(
            "{:?} {:?}",
            gate(Some(PREVIOUS), false),
            config(Some(PREVIOUS), false)
        );
        assert!(!shown.contains(CURRENT), "{shown}");
        assert!(!shown.contains(PREVIOUS), "{shown}");
    }
}
