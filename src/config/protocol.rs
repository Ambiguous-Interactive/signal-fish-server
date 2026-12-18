//! Protocol configuration types including SDK compatibility and player name validation.

use super::defaults::{
    default_allow_leading_trailing_whitespace, default_allow_spaces_in_player_names,
    default_allow_unicode_player_names, default_allowed_player_name_symbols,
    default_enable_compact_game_data, default_enable_game_data_codecs,
    default_enable_message_pack_game_data, default_max_game_name_length,
    default_max_player_name_length, default_max_players_limit, default_max_protocol_version,
    default_min_protocol_version, default_room_code_length, default_sdk_enforce,
};
use crate::protocol::GameDataEncoding;
use crate::protocol_core::{validate_protocol_version_bounds, ProtocolBoundsDecision};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub use crate::protocol_core::{SERVER_MAX_PROTOCOL_VERSION, SERVER_MIN_PROTOCOL_VERSION};

/// Protocol configuration.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProtocolConfig {
    /// Maximum length in bytes for game names. Must be `> 0`: a zero cap
    /// rejects every game name, so no room can ever be created (startup
    /// validation rejects it).
    #[serde(default = "default_max_game_name_length")]
    pub max_game_name_length: usize,
    /// Length in ASCII bytes of generated room codes. Startup and direct server
    /// construction also require room request and reply envelope space within
    /// the configured inbound and outbound frame caps.
    #[serde(default = "default_room_code_length")]
    pub room_code_length: usize,
    /// Maximum length in bytes for player names. Must be `> 0`: a zero cap
    /// rejects every player name, so no client can ever join (startup
    /// validation rejects it).
    #[serde(default = "default_max_player_name_length")]
    pub max_player_name_length: usize,
    /// Maximum number of players allowed in a room. Must be `> 0`: a zero
    /// ceiling rejects every requested room capacity (startup validation
    /// rejects it).
    #[serde(default = "default_max_players_limit")]
    pub max_players_limit: u8,
    /// Allow MessagePack (binary) payloads for game data transport.
    #[serde(default = "default_enable_message_pack_game_data")]
    pub enable_message_pack_game_data: bool,
    /// Allow rkyv (opaque binary) payloads for game data transport (#627).
    ///
    /// Opt-in: the default (off) keeps `ProtocolInfo.game_data_formats`
    /// byte-identical to deployments that predate rkyv negotiation. rkyv
    /// payloads relay as opaque bytes; the server cannot convert them to
    /// JSON, so cross-format delivery reports `unsupported_format`.
    #[serde(default)]
    pub enable_rkyv_game_data: bool,
    /// Allow Protocol Buffers (opaque binary) payloads for game data
    /// transport (#627). Same opt-in, opaque-relay semantics as rkyv.
    #[serde(default)]
    pub enable_protobuf_game_data: bool,
    /// Offer the `compact_game_data` capability to protocol-v3 clients that
    /// request it (#2049).
    ///
    /// On by default. A client that does not request the capability keeps
    /// its existing game-data frames. Off never echoes the capability, so
    /// every client keeps its existing frames.
    #[serde(default = "default_enable_compact_game_data")]
    pub enable_compact_game_data: bool,
    /// Offer the `game_data_codecs` capability to compact clients that
    /// request it (#2057).
    ///
    /// On by default (#2051). A client that does not request the capability
    /// keeps its existing frames. Off never echoes the capability, refuses
    /// every codec frame, and changes no wire byte. It needs
    /// `enable_compact_game_data`: when a loaded config does not set this
    /// switch, it takes the compact switch's value.
    #[serde(default = "default_enable_game_data_codecs")]
    pub enable_game_data_codecs: bool,
    /// Lowest protocol version this deployment accepts (the v2 floor; default 2).
    #[serde(default = "default_min_protocol_version")]
    pub min_protocol_version: u16,
    /// Highest protocol version this deployment will negotiate (default 3).
    #[serde(default = "default_max_protocol_version")]
    pub max_protocol_version: u16,
    /// SDK compatibility manifest
    #[serde(default)]
    pub sdk_compatibility: SdkCompatibilityConfig,
    /// Player name validation rules
    #[serde(default)]
    pub player_name_validation: PlayerNameValidationConfig,
}

impl Default for ProtocolConfig {
    fn default() -> Self {
        Self {
            max_game_name_length: default_max_game_name_length(),
            room_code_length: default_room_code_length(),
            max_player_name_length: default_max_player_name_length(),
            max_players_limit: default_max_players_limit(),
            enable_message_pack_game_data: default_enable_message_pack_game_data(),
            enable_rkyv_game_data: false,
            enable_protobuf_game_data: false,
            enable_compact_game_data: default_enable_compact_game_data(),
            enable_game_data_codecs: default_enable_game_data_codecs(),
            min_protocol_version: default_min_protocol_version(),
            max_protocol_version: default_max_protocol_version(),
            sdk_compatibility: SdkCompatibilityConfig::default(),
            player_name_validation: PlayerNameValidationConfig::default(),
        }
    }
}

impl ProtocolConfig {
    /// Return the ordered list of game data encodings that this server will advertise
    /// to clients during the authentication handshake.
    ///
    /// JSON is always first (the universal floor), then MessagePack, then the
    /// #627 opt-in opaque binary encodings in wire-token order. The default
    /// configuration advertises exactly `[json, message_pack]`, byte-identical
    /// to the pre-#627 contract.
    pub fn supported_game_data_formats(&self) -> Vec<GameDataEncoding> {
        let mut formats = vec![GameDataEncoding::Json];
        if self.enable_message_pack_game_data {
            formats.push(GameDataEncoding::MessagePack);
        }
        if self.enable_rkyv_game_data {
            formats.push(GameDataEncoding::Rkyv);
        }
        if self.enable_protobuf_game_data {
            formats.push(GameDataEncoding::Protobuf);
        }
        formats
    }

    /// Negotiate the protocol version for a connection.
    ///
    /// The result never exceeds either the client's maximum or this deployment's
    /// ceiling. A client that omits its highest supported version (`None`) is
    /// treated as supporting the deployment floor. Callers must reject a result
    /// below [`Self::min_protocol_version`] rather than silently upgrading the
    /// client to a protocol it did not advertise.
    pub fn negotiate_protocol_version(&self, client_max: Option<u16>) -> u16 {
        crate::protocol_core::negotiate_protocol_version(
            client_max,
            self.min_protocol_version,
            self.max_protocol_version,
        )
    }

    /// Validate protocol version bounds.
    ///
    /// Invariants: the floor must be at least [`SERVER_MIN_PROTOCOL_VERSION`]
    /// (v2 is the oldest supported wire contract), the range must be non-empty
    /// (`max >= min`), and the ceiling must not exceed what this build implements
    /// ([`SERVER_MAX_PROTOCOL_VERSION`]).
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.room_code_length == 0 {
            anyhow::bail!("protocol.room_code_length must be greater than 0");
        }
        match validate_protocol_version_bounds(self.min_protocol_version, self.max_protocol_version)
        {
            ProtocolBoundsDecision::Valid => Ok(()),
            ProtocolBoundsDecision::BelowFloor => anyhow::bail!(
                "protocol.min_protocol_version ({}) must be >= {SERVER_MIN_PROTOCOL_VERSION}",
                self.min_protocol_version
            ),
            ProtocolBoundsDecision::Reversed => anyhow::bail!(
                "protocol.max_protocol_version ({}) must be >= protocol.min_protocol_version ({})",
                self.max_protocol_version,
                self.min_protocol_version
            ),
            ProtocolBoundsDecision::AboveCeiling => anyhow::bail!(
                "protocol.max_protocol_version ({}) must be <= {SERVER_MAX_PROTOCOL_VERSION} \
                 (the highest version this server build implements)",
                self.max_protocol_version
            ),
        }
    }

    /// Validate that automatic room-code generation can only produce codes
    /// accepted by the client join validator.
    ///
    /// The optional server prefix is trimmed and uppercased by the generator.
    /// Restricting it to ASCII alphanumeric characters keeps byte length equal
    /// to character length and matches the exact wire validator. At least one
    /// random character must remain so a prefix cannot collapse every room in
    /// the deployment onto one code.
    pub fn validate_room_code_generation(
        &self,
        room_code_prefix: Option<&str>,
    ) -> anyhow::Result<()> {
        self.validate()?;

        let Some(prefix) = room_code_prefix else {
            return Ok(());
        };
        let prefix = prefix.trim();
        if prefix.is_empty() {
            anyhow::bail!("server.room_code_prefix must not be blank when configured");
        }
        if !prefix
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
        {
            anyhow::bail!(
                "server.room_code_prefix must contain only ASCII alphanumeric characters"
            );
        }
        if prefix.len() >= self.room_code_length {
            anyhow::bail!(
                "server.room_code_prefix must be shorter than protocol.room_code_length ({})",
                self.room_code_length
            );
        }

        Ok(())
    }
}

/// Player name validation configuration.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PlayerNameValidationConfig {
    /// Allow non-ASCII letters/digits (Unicode alphanumerics)
    #[serde(default = "default_allow_unicode_player_names")]
    pub allow_unicode_alphanumeric: bool,
    /// Permit spaces between words (internal spaces only by default)
    #[serde(default = "default_allow_spaces_in_player_names")]
    pub allow_spaces: bool,
    /// Permit leading or trailing whitespace (still trimmed when checking emptiness)
    #[serde(default = "default_allow_leading_trailing_whitespace")]
    pub allow_leading_trailing_whitespace: bool,
    /// Symbol characters that are always allowed in addition to alphanumeric chars
    #[serde(default = "default_allowed_player_name_symbols")]
    pub allowed_symbols: Vec<char>,
    /// Optional string of additional characters that should be accepted
    #[serde(default)]
    pub additional_allowed_characters: Option<String>,
}

impl Default for PlayerNameValidationConfig {
    fn default() -> Self {
        Self {
            allow_unicode_alphanumeric: default_allow_unicode_player_names(),
            allow_spaces: default_allow_spaces_in_player_names(),
            allow_leading_trailing_whitespace: default_allow_leading_trailing_whitespace(),
            allowed_symbols: default_allowed_player_name_symbols(),
            additional_allowed_characters: None,
        }
    }
}

impl PlayerNameValidationConfig {
    pub fn is_allowed_symbol(&self, ch: char) -> bool {
        if self.allowed_symbols.contains(&ch) {
            return true;
        }
        if let Some(extra) = &self.additional_allowed_characters {
            return extra.chars().any(|extra_ch| extra_ch == ch);
        }
        false
    }
}

/// SDK compatibility manifest with per-platform requirements.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SdkCompatibilityConfig {
    /// Enforce platform/version requirements when true.
    #[serde(default = "default_sdk_enforce")]
    pub enforce: bool,
    /// Minimum supported SDK versions per platform (semver).
    #[serde(default)]
    pub minimum_versions: HashMap<String, String>,
    /// Recommended SDK versions per platform (semver).
    #[serde(default)]
    pub recommended_versions: HashMap<String, String>,
    /// Feature capabilities available per platform (`_default` applies globally).
    #[serde(default)]
    pub capabilities: HashMap<String, Vec<String>>,
    /// Optional platform-specific notes exposed to clients.
    #[serde(default)]
    pub notes: HashMap<String, String>,
}

impl Default for SdkCompatibilityConfig {
    fn default() -> Self {
        let mut minimum_versions = HashMap::new();
        minimum_versions.insert("unity".to_string(), "1.10.0".to_string());
        minimum_versions.insert("godot".to_string(), "0.9.0".to_string());
        minimum_versions.insert("godot-rust".to_string(), "0.9.0".to_string());
        minimum_versions.insert("test".to_string(), "1.0.0".to_string());

        let mut recommended_versions = HashMap::new();
        recommended_versions.insert("unity".to_string(), "1.12.0".to_string());
        recommended_versions.insert("godot-rust".to_string(), "0.9.2".to_string());

        let mut capabilities = HashMap::new();
        capabilities.insert(
            "_default".to_string(),
            vec![
                "reconnection".to_string(),
                "spectator-mode".to_string(),
                "rate-limits-v2".to_string(),
            ],
        );
        capabilities.insert(
            "unity".to_string(),
            vec![
                "relay-matchbox".to_string(),
                "relay-mirror".to_string(),
                "relay-fishnet".to_string(),
            ],
        );

        let mut notes = HashMap::new();
        notes.insert(
            "unity".to_string(),
            "Upgrade to 1.12.x for deterministic reconnect handling and spectator patches."
                .to_string(),
        );

        Self {
            enforce: default_sdk_enforce(),
            minimum_versions,
            recommended_versions,
            capabilities,
            notes,
        }
    }
}

impl SdkCompatibilityConfig {
    /// Evaluate SDK compatibility for the provided platform/version tuple.
    pub fn evaluate(
        &self,
        platform: Option<&str>,
        version: Option<&str>,
    ) -> Result<SdkCompatibilityReport, SdkCompatibilityError> {
        let normalized_platform = platform.map(str::to_ascii_lowercase);

        if normalized_platform.is_none() && self.enforce && !self.minimum_versions.is_empty() {
            return Err(SdkCompatibilityError::PlatformMissing);
        }

        let (platform_key, platform_display) = match normalized_platform {
            Some(ref key) => (Some(key.clone()), platform.map(ToString::to_string)),
            None => (None, None),
        };

        if let Some(ref key) = platform_key {
            if !self.minimum_versions.contains_key(key)
                && !self.recommended_versions.contains_key(key)
                && !self.capabilities.contains_key(key)
                && !self.notes.contains_key(key)
                && self.enforce
                && !self.minimum_versions.is_empty()
            {
                return Err(SdkCompatibilityError::PlatformUnknown {
                    platform: platform_display.unwrap_or_else(|| key.clone()),
                });
            }

            if let Some(minimum) = self.minimum_versions.get(key) {
                let version_str = version.ok_or_else(|| SdkCompatibilityError::VersionMissing {
                    platform: platform_display.clone().unwrap_or_else(|| key.clone()),
                })?;

                let parsed_version = semver::Version::parse(version_str).map_err(|err| {
                    SdkCompatibilityError::VersionInvalid {
                        platform: platform_display.clone().unwrap_or_else(|| key.clone()),
                        version: version_str.to_string(),
                        source: err,
                    }
                })?;

                let parsed_minimum = semver::Version::parse(minimum).map_err(|err| {
                    SdkCompatibilityError::VersionInvalid {
                        platform: platform_display.clone().unwrap_or_else(|| key.clone()),
                        version: minimum.clone(),
                        source: err,
                    }
                })?;

                if parsed_version < parsed_minimum {
                    return Err(SdkCompatibilityError::VersionTooLow {
                        platform: platform_display.clone().unwrap_or_else(|| key.clone()),
                        version: version_str.to_string(),
                        minimum: minimum.clone(),
                    });
                }
            } else if self.enforce && !self.minimum_versions.is_empty() {
                return Err(SdkCompatibilityError::PlatformUnknown {
                    platform: platform_display.unwrap_or_else(|| key.clone()),
                });
            }
        }

        let mut capabilities = Vec::new();
        if let Some(default_caps) = self.capabilities.get("_default") {
            capabilities.extend(default_caps.iter().cloned());
        }
        if let Some(ref key) = platform_key {
            if let Some(platform_caps) = self.capabilities.get(key) {
                for cap in platform_caps {
                    if !capabilities.iter().any(|existing| existing == cap) {
                        capabilities.push(cap.clone());
                    }
                }
            }
        }

        let notes = platform_key
            .as_ref()
            .and_then(|key| self.notes.get(key))
            .cloned()
            .or_else(|| self.notes.get("_default").cloned());

        let minimum_version = platform_key
            .as_ref()
            .and_then(|key| self.minimum_versions.get(key).cloned());
        let recommended_version = platform_key
            .as_ref()
            .and_then(|key| self.recommended_versions.get(key).cloned());

        Ok(SdkCompatibilityReport {
            platform: platform_display,
            sdk_version: version.map(ToString::to_string),
            minimum_version,
            recommended_version,
            capabilities,
            notes,
        })
    }
}

/// SDK compatibility report.
#[derive(Debug, Clone)]
pub struct SdkCompatibilityReport {
    pub platform: Option<String>,
    pub sdk_version: Option<String>,
    pub minimum_version: Option<String>,
    pub recommended_version: Option<String>,
    pub capabilities: Vec<String>,
    pub notes: Option<String>,
}

/// SDK compatibility error.
#[derive(Debug, thiserror::Error)]
pub enum SdkCompatibilityError {
    #[error("SDK platform is required for compatibility validation")]
    PlatformMissing,
    #[error("SDK version is required for platform `{platform}`")]
    VersionMissing { platform: String },
    #[error("SDK platform `{platform}` is not recognized")]
    PlatformUnknown { platform: String },
    #[error("SDK version `{version}` for platform `{platform}` is invalid: {source}")]
    VersionInvalid {
        platform: String,
        version: String,
        #[source]
        source: semver::Error,
    },
    #[error(
        "SDK version `{version}` for platform `{platform}` is below the minimum supported version `{minimum}`"
    )]
    VersionTooLow {
        platform: String,
        version: String,
        minimum: String,
    },
}

#[cfg(test)]
mod protocol_version_tests {
    use super::*;

    #[test]
    fn default_protocol_version_bounds() {
        let cfg = ProtocolConfig::default();
        assert_eq!(cfg.min_protocol_version, 2);
        assert_eq!(cfg.max_protocol_version, 3);
        assert_eq!(cfg.min_protocol_version, SERVER_MIN_PROTOCOL_VERSION);
        assert_eq!(cfg.max_protocol_version, SERVER_MAX_PROTOCOL_VERSION);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn negotiate_caps_at_server_max_without_raising_client_max() {
        let cfg = ProtocolConfig::default(); // [2, 3]

        // v3 client + v3 server => 3
        assert_eq!(cfg.negotiate_protocol_version(Some(3)), 3);
        // a stale future-version client is clamped down to the ceiling (3)
        assert_eq!(cfg.negotiate_protocol_version(Some(4)), 3);
        // client beyond server max => clamped to max
        assert_eq!(cfg.negotiate_protocol_version(Some(9)), 3);
        // v2 client (None) => floor
        assert_eq!(cfg.negotiate_protocol_version(None), 2);
        // client below floor remains below it so the handshake can reject it
        assert_eq!(cfg.negotiate_protocol_version(Some(1)), 1);
        // exact floor
        assert_eq!(cfg.negotiate_protocol_version(Some(2)), 2);
    }

    /// Issue #136 (F6): the DEFAULT configuration must accept clients that
    /// send no platform or an unregistered one (custom engines, the Rust
    /// reference client). SDK platform/version enforcement is opt-in — a
    /// deployment that flips `enforce` on regains the strict behavior.
    #[test]
    fn default_config_accepts_unregistered_and_missing_platforms() {
        let cfg = SdkCompatibilityConfig::default();
        assert!(
            cfg.evaluate(None, None).is_ok(),
            "platform: None must pass under the default (non-enforcing) config"
        );
        assert!(
            cfg.evaluate(Some("rust"), Some("0.7.0")).is_ok(),
            "an unregistered platform must pass under the default config"
        );

        let strict = SdkCompatibilityConfig {
            enforce: true,
            ..SdkCompatibilityConfig::default()
        };
        assert!(
            strict.evaluate(Some("rust"), Some("0.7.0")).is_err(),
            "opting in to enforcement restores the strict rejection"
        );
    }

    #[test]
    fn supported_game_data_formats_follow_runtime_negotiation_policy() {
        let enabled = ProtocolConfig {
            enable_message_pack_game_data: true,
            ..ProtocolConfig::default()
        };
        assert_eq!(
            enabled.supported_game_data_formats(),
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
            "default advertised formats are exactly the negotiable client formats"
        );

        let disabled = ProtocolConfig {
            enable_message_pack_game_data: false,
            ..ProtocolConfig::default()
        };
        assert_eq!(
            disabled.supported_game_data_formats(),
            vec![GameDataEncoding::Json],
            "JSON remains the floor when MessagePack negotiation is disabled"
        );

        for cfg in [enabled, disabled] {
            assert!(
                !cfg.supported_game_data_formats()
                    .contains(&GameDataEncoding::Rkyv),
                "Rkyv stays unadvertised while its opt-in knob is off (default)"
            );
        }
    }

    /// Issue #627: rkyv and protobuf are negotiable encodings, gated behind
    /// opt-in knobs (default off keeps every existing deployment's
    /// `ProtocolInfo.game_data_formats` byte-identical across the upgrade).
    #[test]
    fn rkyv_and_protobuf_advertise_only_behind_opt_in_knobs_in_canonical_order() {
        let default_cfg = ProtocolConfig::default();
        assert!(
            !default_cfg.enable_rkyv_game_data,
            "rkyv negotiation defaults off"
        );
        assert!(
            !default_cfg.enable_protobuf_game_data,
            "protobuf negotiation defaults off"
        );
        assert_eq!(
            default_cfg.supported_game_data_formats(),
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
            "default advertisement is byte-identical to the pre-#627 contract"
        );

        let all_on = ProtocolConfig {
            enable_rkyv_game_data: true,
            enable_protobuf_game_data: true,
            ..ProtocolConfig::default()
        };
        assert_eq!(
            all_on.supported_game_data_formats(),
            vec![
                GameDataEncoding::Json,
                GameDataEncoding::MessagePack,
                GameDataEncoding::Rkyv,
                GameDataEncoding::Protobuf,
            ],
            "opt-in encodings append in canonical wire-token order after the defaults"
        );

        let individually = [
            (
                ProtocolConfig {
                    enable_rkyv_game_data: true,
                    ..ProtocolConfig::default()
                },
                vec![
                    GameDataEncoding::Json,
                    GameDataEncoding::MessagePack,
                    GameDataEncoding::Rkyv,
                ],
            ),
            (
                ProtocolConfig {
                    enable_protobuf_game_data: true,
                    ..ProtocolConfig::default()
                },
                vec![
                    GameDataEncoding::Json,
                    GameDataEncoding::MessagePack,
                    GameDataEncoding::Protobuf,
                ],
            ),
        ];
        for (cfg, expected) in individually {
            assert_eq!(
                cfg.supported_game_data_formats(),
                expected,
                "each knob gates exactly its own encoding"
            );
        }
    }

    /// The opaque binary encodings are relay-only by design: the server never
    /// decodes them, so every knob combination keeps JSON as the negotiable
    /// floor and never lets an opt-in encoding displace the defaults.
    #[test]
    fn message_pack_disable_keeps_opt_in_encodings_after_json() {
        let cfg = ProtocolConfig {
            enable_message_pack_game_data: false,
            enable_rkyv_game_data: true,
            enable_protobuf_game_data: true,
            ..ProtocolConfig::default()
        };
        assert_eq!(
            cfg.supported_game_data_formats(),
            vec![
                GameDataEncoding::Json,
                GameDataEncoding::Rkyv,
                GameDataEncoding::Protobuf,
            ],
            "JSON stays first; disabled MessagePack drops out without reordering"
        );
    }

    #[test]
    fn negotiate_with_server_max_two_clamps_v3_client() {
        let cfg = ProtocolConfig {
            min_protocol_version: 2,
            max_protocol_version: 2,
            ..ProtocolConfig::default()
        };
        // v3 client + server max=2 => clamped to 2
        assert_eq!(cfg.negotiate_protocol_version(Some(3)), 2);
        assert_eq!(cfg.negotiate_protocol_version(None), 2);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn custom_valid_range_accepted() {
        let cfg = ProtocolConfig {
            min_protocol_version: 3,
            max_protocol_version: 3,
            ..ProtocolConfig::default()
        };
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.negotiate_protocol_version(None), 3);
        assert_eq!(
            cfg.negotiate_protocol_version(Some(2)),
            2,
            "negotiation must never raise a client above its declared maximum"
        );
    }

    /// Check both full-u16 axes against the three implemented deployment ranges.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn protocol_bounds_validation_exhausts_each_u16_axis_against_legal_ranges() {
        let mut cfg = ProtocolConfig::default();
        for version in 0..=u16::MAX {
            for boundary in [0, 1, 2, 3, 4, u16::MAX] {
                for (minimum, maximum) in [(version, boundary), (boundary, version)] {
                    cfg.min_protocol_version = minimum;
                    cfg.max_protocol_version = maximum;
                    assert_eq!(
                        cfg.validate().is_ok(),
                        matches!((minimum, maximum), (2, 2) | (2, 3) | (3, 3)),
                        "range={minimum}..={maximum}"
                    );
                }
            }
        }
    }

    /// Keep exact diagnostics and reject room-code errors before protocol bounds.
    #[test]
    fn protocol_bounds_validation_preserves_error_text_and_priority() {
        let mut cfg = ProtocolConfig::default();
        for (minimum, maximum, expected) in [
            (0, 0, "protocol.min_protocol_version (0) must be >= 2"),
            (1, 4, "protocol.min_protocol_version (1) must be >= 2"),
            (3, 2, "protocol.max_protocol_version (2) must be >= protocol.min_protocol_version (3)"),
            (5, 4, "protocol.max_protocol_version (4) must be >= protocol.min_protocol_version (5)"),
            (2, 4, "protocol.max_protocol_version (4) must be <= 3 (the highest version this server build implements)"),
            (4, 4, "protocol.max_protocol_version (4) must be <= 3 (the highest version this server build implements)"),
        ] {
            cfg.min_protocol_version = minimum;
            cfg.max_protocol_version = maximum;
            assert_eq!(cfg.validate().unwrap_err().to_string(), expected);
            cfg.room_code_length = 0;
            assert_eq!(
                cfg.validate().unwrap_err().to_string(),
                "protocol.room_code_length must be greater than 0"
            );
            cfg.room_code_length = 6;
        }
    }

    /// Check every explicit u16 client ceiling and both handshake states under each valid deployment.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn protocol_bounds_validated_deployments_preserve_negotiation_and_handshake_safety() {
        use crate::protocol_core::{decide_handshake_version, HandshakeVersionDecision};

        for (minimum, maximum) in [(2, 2), (2, 3), (3, 3)] {
            let cfg = ProtocolConfig {
                min_protocol_version: minimum,
                max_protocol_version: maximum,
                ..ProtocolConfig::default()
            };
            cfg.validate().unwrap();
            assert_eq!(cfg.negotiate_protocol_version(None), minimum);
            for client in 0..=u16::MAX {
                let version = cfg.negotiate_protocol_version(Some(client));
                assert_eq!(version, client.min(maximum));
                for complete in [false, true] {
                    let decision =
                        decide_handshake_version(Some(client), 3, minimum, maximum, complete);
                    match decision {
                        HandshakeVersionDecision::Accepted(accepted) => {
                            assert_eq!(accepted, version);
                            assert!((minimum..=maximum).contains(&accepted));
                            assert!((2..=3).contains(&accepted));
                            assert!(accepted <= client);
                        }
                        HandshakeVersionDecision::Retry(rejected) => {
                            assert_eq!(rejected, client);
                            assert!(client < minimum);
                            assert!(!complete);
                        }
                        HandshakeVersionDecision::Close(rejected) => {
                            assert_eq!(rejected, client);
                            assert!(client < minimum);
                            assert!(complete);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn validate_rejects_min_below_floor() {
        let cfg = ProtocolConfig {
            min_protocol_version: 1,
            max_protocol_version: 3,
            ..ProtocolConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_max_below_min() {
        let cfg = ProtocolConfig {
            min_protocol_version: 3,
            max_protocol_version: 2,
            ..ProtocolConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_max_above_server_ceiling() {
        let cfg = ProtocolConfig {
            min_protocol_version: 2,
            max_protocol_version: SERVER_MAX_PROTOCOL_VERSION + 1,
            ..ProtocolConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    /// #2049 and #2051: the #2014 experiment rule accepted compact frames
    /// and then `zstd_stream`, so both switches are on by default. The
    /// `Default` impl and the serde field defaults must agree: a document
    /// without the fields gets the same values.
    #[test]
    fn compact_game_data_and_codecs_default_on() {
        let cfg = ProtocolConfig::default();
        assert!(cfg.enable_compact_game_data, "compact defaults on");
        assert!(cfg.enable_game_data_codecs, "codecs default on");

        let parsed: ProtocolConfig =
            serde_json::from_str("{}").expect("an empty protocol object uses defaults");
        assert!(
            parsed.enable_compact_game_data,
            "a document without the field turns compact on"
        );
        assert!(
            parsed.enable_game_data_codecs,
            "a document without the field turns codecs on"
        );

        let off: ProtocolConfig = serde_json::from_str(r#"{"enable_compact_game_data":false}"#)
            .expect("an explicit false parses");
        assert!(!off.enable_compact_game_data, "an explicit false wins");
    }
}
