//! Shared HTTP CORS and WebSocket upgrade Origin policy.

use axum::http::header::ORIGIN;
use axum::http::{HeaderMap, HeaderValue};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use url::Url;

/// A configuration error in `security.cors_origins`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid security.cors_origins: {0}")]
pub struct OriginPolicyError(String);

/// One parsed policy shared by HTTP CORS responses and WebSocket upgrades.
///
/// Missing `Origin` is accepted deliberately for native/non-browser clients.
/// Browser WebSocket implementations send `Origin`, so configured allowlists
/// still reject cross-site browser upgrades. This is a browser-origin control,
/// not client authentication: non-browser clients can choose or omit headers.
#[derive(Clone, Debug)]
pub struct OriginPolicy {
    allow_any: bool,
    allow_originless: bool,
    allowed_origins: Arc<[HeaderValue]>,
}

impl OriginPolicy {
    /// Parse `*`, `null`, or a comma-separated list of serialized HTTP(S)
    /// origins.
    pub fn parse(configured: &str) -> Result<Self, OriginPolicyError> {
        let configured = configured.trim();
        if configured == "*" {
            return Ok(Self {
                allow_any: true,
                allow_originless: true,
                allowed_origins: Arc::from([]),
            });
        }
        if configured.is_empty() {
            return Err(OriginPolicyError("value must not be blank".to_string()));
        }

        let mut allowed_origins = Vec::new();
        for entry in configured.split(',') {
            let origin = entry.trim();
            if origin.is_empty() {
                return Err(OriginPolicyError(
                    "comma-separated entries must not be blank".to_string(),
                ));
            }
            if origin == "*" {
                return Err(OriginPolicyError(
                    "wildcard `*` must be the entire value".to_string(),
                ));
            }
            validate_serialized_origin(origin)?;
            let header = origin.parse::<HeaderValue>().map_err(|error| {
                OriginPolicyError(format!(
                    "{origin:?} is not a valid HTTP header value: {error}"
                ))
            })?;
            if !allowed_origins.contains(&header) {
                allowed_origins.push(header);
            }
        }

        Ok(Self {
            allow_any: false,
            allow_originless: true,
            allowed_origins: allowed_origins.into(),
        })
    }

    /// A fail-closed policy for compatibility constructors given invalid
    /// configuration. Unlike a valid explicit allowlist, this rejects native
    /// clients that omit `Origin` as well as browser-originated upgrades.
    pub(crate) fn deny_all_upgrades() -> Self {
        Self {
            allow_any: false,
            allow_originless: false,
            allowed_origins: Arc::from([]),
        }
    }

    /// Whether this upgrade's browser Origin is allowed.
    #[must_use]
    pub fn allows_upgrade(&self, headers: &HeaderMap) -> bool {
        if self.allow_any {
            return true;
        }

        let mut origins = headers.get_all(ORIGIN).iter();
        let Some(origin) = origins.next() else {
            // Native clients do not send Origin. This is intentional
            // compatibility, not authentication of the origin-less caller.
            return self.allow_originless;
        };
        if origins.next().is_some() {
            return false;
        }
        self.allowed_origins.contains(origin)
    }

    /// Build HTTP response CORS behavior from the same parsed allowlist used
    /// by [`Self::allows_upgrade`].
    pub fn cors_layer(&self) -> CorsLayer {
        if self.allow_any {
            CorsLayer::permissive()
        } else {
            CorsLayer::new()
                .allow_origin(self.allowed_origins.iter().cloned().collect::<Vec<_>>())
                .allow_methods(Any)
                .allow_headers(Any)
        }
    }
}

fn validate_serialized_origin(origin: &str) -> Result<(), OriginPolicyError> {
    if origin == "null" {
        return Ok(());
    }

    let url = Url::parse(origin).map_err(|error| {
        OriginPolicyError(format!("{origin:?} is not a valid origin URL: {error}"))
    })?;
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "https") || !origin.starts_with(&format!("{scheme}://")) {
        return Err(OriginPolicyError(format!(
            "{origin:?} must use a lowercase http or https scheme"
        )));
    }
    if url.host().is_none() {
        return Err(OriginPolicyError(format!(
            "{origin:?} must include a host authority"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OriginPolicyError(format!(
            "{origin:?} must not include user information"
        )));
    }
    let serialized_origin = url.origin().ascii_serialization();
    if origin != serialized_origin {
        return Err(OriginPolicyError(format!(
            "{origin:?} is not a canonical serialized browser origin; use {serialized_origin:?}"
        )));
    }
    Ok(())
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "origin_tests.rs"]
mod tests;
