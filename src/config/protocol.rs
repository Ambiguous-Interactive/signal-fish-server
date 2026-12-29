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
    /// never gets a codec frame. Off never echoes the capability, refuses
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "protocol_tests.rs"]
mod protocol_version_tests;
