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
//!
//! With `allowed_paths` set, a request that passed the header check reaches
//! only those paths; any other path gets 404, as nginx routes only its
//! `location` blocks.
//!
//! With `client_ip_source` set, a request that passed the header check gets
//! the client address from that header (#1993): the gate replaces the
//! request's `ConnectInfo<SocketAddr>`, so every handler, connection limit,
//! rate budget and log line that reads the peer address uses the client's.
//! A request admitted only as an exempt loopback peer keeps its TCP peer.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;

use crate::config::{ClientIpSource, OriginGateConfig};

/// A built origin-header gate.
pub struct OriginGate {
    header: HeaderName,
    secrets: Vec<String>,
    exempt_loopback: bool,
    allowed_paths: Vec<String>,
    client_ip_source: Option<ClientIpSource>,
}

/// What the gate does with one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// Route the request.
    Pass,
    /// 403: the gate header is missing or does not match.
    Forbidden,
    /// 404: the header matched, but the path is not in `allowed_paths`.
    NotFound,
}

impl std::fmt::Debug for OriginGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginGate")
            .field("header", &self.header)
            .field("secrets", &self.secrets.len())
            .field("exempt_loopback", &self.exempt_loopback)
            .field("allowed_paths", &self.allowed_paths)
            .field("client_ip_source", &self.client_ip_source)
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
            allowed_paths: config.allowed_paths.clone(),
            client_ip_source: config.client_ip_source,
        }))
    }

    /// True when a request with these headers, from `peer`, may pass.
    ///
    /// The request must carry the header exactly once, and its value must
    /// equal one of the secrets. Every secret is compared in constant time,
    /// also after a match, so the time does not show which secret matched.
    #[must_use]
    pub fn admits(&self, headers: &HeaderMap, peer: Option<SocketAddr>) -> bool {
        self.exempts(peer) || self.carries_secret(headers)
    }

    /// True when the gate header occurs exactly once and carries the current
    /// or the previous secret.
    #[must_use]
    pub fn carries_secret(&self, headers: &HeaderMap) -> bool {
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

    /// The decision for a request to `path`. An exempt loopback peer passes
    /// with no header and to any path. Otherwise the header is checked first
    /// (403), then the path (404), in nginx's order.
    #[must_use]
    pub fn decide(
        &self,
        headers: &HeaderMap,
        path: &str,
        peer: Option<SocketAddr>,
    ) -> GateDecision {
        if !self.admits(headers, peer) {
            GateDecision::Forbidden
        } else if self.exempts(peer)
            || self.allowed_paths.is_empty()
            || self.allowed_paths.iter().any(|allowed| allowed == path)
        {
            GateDecision::Pass
        } else {
            GateDecision::NotFound
        }
    }

    /// The client address that the configured source header gives, or `None`
    /// when no source is set or the header is missing or malformed. Call it
    /// only for a request that carried the gate secret.
    #[must_use]
    pub fn client_addr(&self, headers: &HeaderMap) -> Option<SocketAddr> {
        match self.client_ip_source? {
            ClientIpSource::CloudfrontViewerAddress => {
                let mut values = headers.get_all("cloudfront-viewer-address").iter();
                let (Some(value), None) = (values.next(), values.next()) else {
                    return None;
                };
                parse_viewer_address(value.to_str().ok()?.trim())
            }
            ClientIpSource::XForwardedFor => {
                // The proxy appends its entry last, to the last header line.
                let last = headers.get_all("x-forwarded-for").iter().next_back()?;
                let entry = last.to_str().ok()?.rsplit(',').next()?.trim();
                entry
                    .parse::<IpAddr>()
                    .map(|ip| SocketAddr::new(ip, 0))
                    .or_else(|_| entry.parse::<SocketAddr>())
                    .ok()
            }
        }
    }

    /// True for a loopback peer when `exempt_loopback` is on. A dual-stack
    /// listener reports an IPv4 peer as `::ffff:a.b.c.d`, so the canonical
    /// address is compared.
    fn exempts(&self, peer: Option<SocketAddr>) -> bool {
        self.exempt_loopback && peer.is_some_and(|peer| peer.ip().to_canonical().is_loopback())
    }
}

/// Parse `ip:port`. CloudFront writes an IPv6 viewer address without
/// brackets (`2001:db8::1:46532`), so the port is the text after the last
/// colon; a bracketed form is accepted too.
fn parse_viewer_address(value: &str) -> Option<SocketAddr> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Some(addr);
    }
    let (ip, port) = value.rsplit_once(':')?;
    let ip = ip
        .strip_prefix('[')
        .and_then(|ip| ip.strip_suffix(']'))
        .unwrap_or(ip);
    Some(SocketAddr::new(ip.parse().ok()?, port.parse().ok()?))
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

/// Axum middleware: refuse a request without a matching header with 403, and
/// a request to a path outside `allowed_paths` with 404.
pub async fn enforce(
    State(gate): State<Arc<OriginGate>>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    let decision = gate.decide(request.headers(), request.uri().path(), peer);
    let refusal = match decision {
        GateDecision::Pass => {
            // Trust the client address header only on a request that carried
            // the secret, never on one admitted only as a loopback peer.
            if gate.client_ip_source.is_some() && gate.carries_secret(request.headers()) {
                if let Some(client) = gate.client_addr(request.headers()) {
                    request.extensions_mut().insert(ConnectInfo(client));
                } else {
                    tracing::debug!(
                        peer = ?peer,
                        source = ?gate.client_ip_source,
                        "origin gate: no valid client address header; keeping the TCP peer"
                    );
                }
            }
            return next.run(request).await;
        }
        GateDecision::Forbidden => (StatusCode::FORBIDDEN, "Forbidden"),
        GateDecision::NotFound => (StatusCode::NOT_FOUND, "Not Found"),
    };
    tracing::debug!(
        peer = ?peer,
        path = request.uri().path(),
        ?decision,
        "origin gate refused a request"
    );
    refusal.into_response()
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "origin_gate_tests.rs"]
mod tests;
