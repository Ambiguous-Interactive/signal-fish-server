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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_defaults() {
        let config = Config::default();

        assert_eq!(config.port, 3536);
        assert_eq!(config.server.default_max_players, 8);
        assert_eq!(config.server.ping_timeout, 30);
        assert_eq!(config.server.room_cleanup_interval, 60);
        assert_eq!(config.server.max_rooms_per_game, 5_000);
        assert_eq!(config.server.empty_room_timeout, 300);
        assert_eq!(config.server.inactive_room_timeout, 3600);

        assert_eq!(config.rate_limit.max_room_creations, 5);
        assert_eq!(config.rate_limit.time_window, 60);
        assert_eq!(config.rate_limit.max_join_attempts, 20);
        assert_eq!(config.rate_limit.max_signals, 600);
        assert_eq!(config.rate_limit.max_signal_errors, 60);

        assert_eq!(config.protocol.max_game_name_length, 64);
        assert_eq!(config.protocol.room_code_length, 6);
        assert_eq!(config.protocol.max_player_name_length, 32);
        assert_eq!(config.protocol.max_players_limit, 128);
        assert_eq!(config.security.max_outbound_message_size, 8 * 1024 * 1024);

        assert_eq!(config.logging.dir, "logs");
        assert_eq!(config.logging.filename, "server.log");
        assert_eq!(config.logging.rotation, "daily");
    }

    /// Default coherence: the compiled per-IP connection budget must admit a
    /// fully seated room roster from one NAT with churn headroom, including
    /// the documented 16-player LAN-party use case. A room seats players plus
    /// auto-derived spectators (2× the player ceiling when unset), and every
    /// seat — including reconnect churn before the old slot is released — is
    /// one per-IP registration. The previous default (24) equaled exactly one
    /// default roster (8 players + 16 spectators) with zero slack.
    #[test]
    fn default_per_ip_budget_admits_a_full_nat_roster_with_churn_slack() {
        let budget = defaults::default_max_connections_per_ip();
        let default_roster = 3 * usize::from(defaults::default_max_players());
        assert!(
            budget > default_roster,
            "per-IP budget {budget} must exceed one default roster {default_roster}"
        );
        let documented_nat_roster = 3 * 16; // 16 players + 32 auto spectators
        assert!(
            budget >= documented_nat_roster + 8,
            "per-IP budget {budget} must cover the documented 16-player NAT roster \
             ({documented_nat_roster}) with churn slack"
        );
    }

    #[test]
    fn test_config_serialization() {
        let config = Config::default();
        let json = serde_json::to_string_pretty(&config).unwrap();
        let deserialized: Config = serde_json::from_str(&json).unwrap();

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
    fn test_log_level_display() {
        assert_eq!(LogLevel::Trace.to_string(), "trace");
        assert_eq!(LogLevel::Debug.to_string(), "debug");
        assert_eq!(LogLevel::Info.to_string(), "info");
        assert_eq!(LogLevel::Warn.to_string(), "warn");
        assert_eq!(LogLevel::Error.to_string(), "error");
    }

    #[test]
    fn test_log_level_as_str() {
        assert_eq!(LogLevel::Trace.as_str(), "trace");
        assert_eq!(LogLevel::Debug.as_str(), "debug");
        assert_eq!(LogLevel::Info.as_str(), "info");
        assert_eq!(LogLevel::Warn.as_str(), "warn");
        assert_eq!(LogLevel::Error.as_str(), "error");
    }

    #[test]
    fn test_player_name_validation_config() {
        let config = PlayerNameValidationConfig::default();

        // Default allowed symbols
        assert!(config.is_allowed_symbol('-'));
        assert!(config.is_allowed_symbol('_'));
        assert!(!config.is_allowed_symbol('@'));
        assert!(!config.is_allowed_symbol('!'));

        // With additional characters
        let config_with_extra = PlayerNameValidationConfig {
            additional_allowed_characters: Some("@#".to_string()),
            ..Default::default()
        };
        assert!(config_with_extra.is_allowed_symbol('@'));
        assert!(config_with_extra.is_allowed_symbol('#'));
        assert!(!config_with_extra.is_allowed_symbol('!'));
    }

    #[test]
    fn test_sdk_compatibility_evaluate() {
        // Enforcement is opt-in (issue #136, F6: the default must not reject
        // unregistered platforms); this test exercises the ENFORCING mode.
        let config = SdkCompatibilityConfig {
            enforce: true,
            ..SdkCompatibilityConfig::default()
        };

        // Valid Unity SDK
        let result = config.evaluate(Some("Unity"), Some("1.11.0"));
        assert!(result.is_ok());
        let report = result.unwrap();
        assert_eq!(report.platform, Some("Unity".to_string()));
        assert!(report.capabilities.contains(&"reconnection".to_string()));

        // Version too low
        let result = config.evaluate(Some("unity"), Some("1.5.0"));
        assert!(matches!(
            result,
            Err(SdkCompatibilityError::VersionTooLow { .. })
        ));

        // Unknown platform (when enforce is true)
        let result = config.evaluate(Some("unknown-platform"), Some("1.0.0"));
        assert!(matches!(
            result,
            Err(SdkCompatibilityError::PlatformUnknown { .. })
        ));
    }
}
