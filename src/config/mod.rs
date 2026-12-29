//! Configuration module for Signal Fish.
//!
//! This module provides comprehensive configuration management with support for:
//! - JSON configuration files
//! - Environment variable overrides
//! - Stdin input
//! - Sensible defaults
//!
//! # Module Structure
//!
//! - [`crate::config::types`]: Root `Config` struct
//! - [`crate::config::server`]: Server behavior configuration (rooms, players, timeouts)
//! - [`crate::config::protocol`]: Protocol settings (SDK compatibility, player names)
//! - [`crate::config::security`]: Security, app-ID allowlist, and metrics authentication settings
//! - [`crate::config::relay`]: Relay type configuration
//! - [`crate::config::session`]: Session topology / transport selection (protocol v3)
//! - [`crate::config::turn`]: TURN / STUN ICE-server configuration (protocol v3)
//! - [`crate::config::logging`]: Logging configuration
//! - [`crate::config::coordination`]: Process-local coordination settings and future-backend seams
//! - [`crate::config::metrics`]: Metrics configuration
//! - [`crate::config::websocket`]: WebSocket connection settings
//! - [`crate::config::loader`]: Configuration loading functions
//! - [`crate::config::validation`]: Configuration validation functions
//! - [`crate::config::defaults`]: Default value functions

// Submodules
pub mod coordination;
pub mod defaults;
mod ice_url;
pub mod loader;
pub mod logging;
pub mod metrics;
pub mod protocol;
pub mod relay;
pub mod security;
pub mod server;
pub mod session;
pub mod turn;
pub mod types;
pub mod validation;
pub mod websocket;

// Re-exports for convenience
pub use coordination::CoordinationConfig;

pub use defaults::DashboardHistoryField;

pub use loader::load;

pub use logging::{LogFormat, LogLevel, LoggingConfig};

pub use metrics::MetricsConfig;

pub use protocol::{
    PlayerNameValidationConfig, ProtocolConfig, SdkCompatibilityConfig, SdkCompatibilityError,
    SdkCompatibilityReport, SERVER_MAX_PROTOCOL_VERSION, SERVER_MIN_PROTOCOL_VERSION,
};

pub use relay::RelayTypeConfig;

pub use security::{
    AppRegistrationEntry, ClientAuthMode, ClientIpSource, ConnectTokenConfig, GameDataBytesLimits,
    OriginGateConfig, SecurityConfig, TlsCryptoProvider, TlsServerConfig, TokenBindingConfig,
    TransportSecurityConfig,
};

pub use server::{RateLimitConfig, ServerConfig};

pub use session::SessionConfig;

pub use turn::TurnConfig;

pub use types::{Config, REDACTED_SECRET};

pub use validation::{
    is_production_mode, security_posture_warnings, should_warn_all_liveness_disabled,
    should_warn_missing_signaling_tls, should_warn_unauthenticated_token_binding,
    validate_config_security,
};

pub use websocket::WebSocketConfig;

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "mod_tests.rs"]
mod tests;
