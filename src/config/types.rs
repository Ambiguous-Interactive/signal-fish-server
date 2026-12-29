//! Root configuration types.

use super::coordination::CoordinationConfig;
use super::defaults::default_port;
use super::logging::LoggingConfig;
use super::metrics::MetricsConfig;
use super::protocol::ProtocolConfig;
use super::relay::RelayTypeConfig;
use super::security::SecurityConfig;
use super::server::{RateLimitConfig, ServerConfig};
use super::session::SessionConfig;
use super::turn::TurnConfig;
use super::websocket::WebSocketConfig;
use serde::{Deserialize, Serialize};

/// Root configuration struct for Signal Fish.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Config {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    #[serde(default)]
    pub protocol: ProtocolConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub coordination: CoordinationConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub relay_types: RelayTypeConfig,
    #[serde(default)]
    pub session: SessionConfig,
    #[serde(default)]
    pub turn: TurnConfig,
    #[serde(default)]
    pub websocket: WebSocketConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: default_port(),
            server: ServerConfig::default(),
            rate_limit: RateLimitConfig::default(),
            protocol: ProtocolConfig::default(),
            logging: LoggingConfig::default(),
            security: SecurityConfig::default(),
            coordination: CoordinationConfig::default(),
            metrics: MetricsConfig::default(),
            relay_types: RelayTypeConfig::default(),
            session: SessionConfig::default(),
            turn: TurnConfig::default(),
            websocket: WebSocketConfig::default(),
        }
    }
}

/// Marker substituted for every *set* secret value by
/// [`Config::redacted_for_display`].
pub const REDACTED_SECRET: &str = "<redacted>";

impl Config {
    /// Clone of this configuration safe for display (`--print-config`): every
    /// **set** secret value is replaced with [`REDACTED_SECRET`], while unset
    /// secrets (`None` or empty string) are left as-is so operators can still
    /// tell "configured" apart from "missing".
    ///
    /// Redacted fields (keep in sync with `redaction_covers_every_secret_field`
    /// in this module's tests when adding credential-like config):
    /// - `security.metrics_auth_token`
    /// - `security.origin_gate.secret` and `security.origin_gate.previous_secret`
    /// - `session.ice_servers[*].credential` (static TURN credentials)
    /// - `turn.static_auth_secret`
    ///
    /// TLS *paths* (`security.transport.tls.*_path`) are file locations, not
    /// secrets, and stay visible.
    #[must_use]
    pub fn redacted_for_display(&self) -> Self {
        let mut redacted = self.clone();
        redact_optional(&mut redacted.security.metrics_auth_token);
        redact_optional(&mut redacted.security.origin_gate.secret);
        redact_optional(&mut redacted.security.origin_gate.previous_secret);
        for ice_server in &mut redacted.session.ice_servers {
            redact_optional(&mut ice_server.credential);
        }
        redact(&mut redacted.turn.static_auth_secret);
        redacted
    }
}

/// Replace a set (non-empty) secret with [`REDACTED_SECRET`]; leave empty
/// values alone so "unset" stays distinguishable from "set".
fn redact(value: &mut String) {
    if !value.is_empty() {
        REDACTED_SECRET.clone_into(value);
    }
}

/// Optional-field variant of [`redact`]: `None` and `Some("")` are unset and
/// stay as-is.
fn redact_optional(value: &mut Option<String>) {
    if let Some(inner) = value {
        redact(inner);
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "types_tests.rs"]
mod tests;
