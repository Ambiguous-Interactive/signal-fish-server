use crate::config::ProtocolConfig;
use std::collections::HashMap;

use super::types::{ConnectionInfo, DirectEndpoint, PlayerId, PlayerInfo};

impl DirectEndpoint {
    /// Validate and project legacy direct metadata into the authoritative v3
    /// endpoint shape. Non-direct metadata and unusable addresses are ignored.
    #[must_use]
    pub fn from_connection_info(connection_info: &ConnectionInfo) -> Option<Self> {
        Self::validated_parts(connection_info).map(|(host, port)| Self {
            host: host.to_owned(),
            port,
        })
    }

    pub(crate) fn validated_parts(connection_info: &ConnectionInfo) -> Option<(&str, u16)> {
        let ConnectionInfo::Direct { host, port } = connection_info else {
            return None;
        };

        if *port == 0 || !direct_host_is_usable(host) {
            return None;
        }

        Some((host, *port))
    }
}

/// Accept an individual IP destination or a conservative DNS
/// hostname. Resolution and reachability remain client responsibilities.
fn direct_host_is_usable(host: &str) -> bool {
    use std::net::IpAddr;

    if host.is_empty() || host.len() > 253 || host.trim() != host {
        return false;
    }

    let hostname = host.strip_suffix('.').unwrap_or(host);
    if let Ok(address) = hostname.parse::<IpAddr>() {
        // A trailing root dot is DNS syntax, not IP-literal syntax. Reject the
        // ambiguous form instead of letting an unspecified IP masquerade as a
        // syntactically valid absolute DNS name.
        let unusable = match address {
            IpAddr::V4(address) => is_unusable_ipv4_address(address),
            IpAddr::V6(address) => {
                address.is_unspecified()
                    || address.is_multicast()
                    || address
                        .to_ipv4_mapped()
                        .is_some_and(is_unusable_ipv4_address)
            }
        };
        return hostname == host && !unusable;
    }

    !is_unusable_ipv4_alias(hostname)
        && !hostname.is_empty()
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn is_unusable_ipv4_address(address: std::net::Ipv4Addr) -> bool {
    address.is_unspecified() || address.is_multicast() || address.is_broadcast()
}

/// Whether a decimal, octal or hexadecimal IPv4 spelling names an unusable
/// address. The URL parser decides what is a number. Each component of such a
/// spelling starts with a digit, so most DNS names skip the parser. The parser
/// reads a bare `0x` label as zero, but the server keeps it as a DNS name.
fn is_unusable_ipv4_alias(hostname: &str) -> bool {
    hostname.split('.').all(|component| {
        component.starts_with(|first: char| first.is_ascii_digit())
            && !component.eq_ignore_ascii_case("0x")
    }) && matches!(url::Host::parse(hostname), Ok(url::Host::Ipv4(address))
        if is_unusable_ipv4_address(address))
}

pub fn validate_game_name_with_config(name: &str, config: &ProtocolConfig) -> Result<(), String> {
    if name.is_empty() {
        return Err("Game name cannot be empty".to_string());
    }
    // Length is measured in UTF-8 bytes, not characters, so multi-byte
    // alphabets consume the budget faster than a character count suggests.
    if name.len() > config.max_game_name_length {
        return Err(format!(
            "Game name too long (max {} bytes)",
            config.max_game_name_length
        ));
    }
    if name.trim().is_empty() {
        return Err("Game name cannot be blank".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == ' ')
    {
        return Err("Game name contains invalid characters".to_string());
    }
    Ok(())
}

pub fn validate_room_code_with_config(code: &str, config: &ProtocolConfig) -> Result<(), String> {
    if code.is_empty() {
        return Err("Room code cannot be empty".to_string());
    }
    if code.len() != config.room_code_length {
        return Err(format!(
            "Room code must be exactly {} characters",
            config.room_code_length
        ));
    }
    if !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Room code must be alphanumeric".to_string());
    }
    Ok(())
}

pub fn validate_player_name_with_config(name: &str, config: &ProtocolConfig) -> Result<(), String> {
    if name.is_empty() {
        return Err("Player name cannot be empty".to_string());
    }
    // Length is measured in UTF-8 bytes, not characters — the same unit
    // `PlayerNameRulesPayload::max_length` advertises to clients.
    if name.len() > config.max_player_name_length {
        return Err(format!(
            "Player name too long (max {} bytes)",
            config.max_player_name_length
        ));
    }

    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Player name cannot be blank".to_string());
    }

    let rules = &config.player_name_validation;
    if !rules.allow_leading_trailing_whitespace && trimmed.len() != name.len() {
        return Err("Player name cannot have leading or trailing whitespace".to_string());
    }

    for ch in name.chars() {
        if ch == ' ' {
            if rules.allow_spaces {
                continue;
            }
            return Err("Player name cannot contain spaces".to_string());
        }

        if ch.is_whitespace() {
            return Err("Player name cannot contain whitespace characters".to_string());
        }

        let is_alphanumeric = if rules.allow_unicode_alphanumeric {
            ch.is_alphanumeric()
        } else {
            ch.is_ascii_alphanumeric()
        };

        if is_alphanumeric || rules.is_allowed_symbol(ch) {
            continue;
        }

        return Err("Player name contains invalid characters".to_string());
    }

    Ok(())
}

/// Return whether player names share one case-insensitive, canonically
/// equivalent identity.
///
/// Uniqueness must compare what players *see*, not raw bytes: the same visible
/// name can have byte-distinct spellings, and comparing raw (or
/// lowercased-raw) bytes let an impersonator join a room under a visually
/// identical name while it was "taken". Canonical normalization before and
/// after full Unicode case folding collapses those spellings while handling
/// both ordinary case differences and fold-only equivalents such as `ß`/`ss`
/// and the Greek sigma forms. This deliberately does not apply compatibility
/// normalization, so unrelated compatibility characters remain distinct
/// identities.
///
/// Reachability note: under the default charset rules the live gap is
/// Hangul — precomposed syllables are alphanumeric while their decomposed
/// jamo sequences are too (e.g. U+AC01 vs U+1100 U+1161 U+11A8). Latin NFD
/// spellings (`cafe` + combining acute) are already rejected by the charset
/// validator because combining marks are not `char::is_alphanumeric`, but an
/// operator who allowlists such marks via `allowed_symbols` /
/// `additional_allowed_characters` reopens that spelling surface, so the
/// comparison must stay composition-aware for every configuration.
pub fn validate_player_name_uniqueness(
    name: &str,
    existing_players: &HashMap<PlayerId, PlayerInfo>,
) -> Result<(), String> {
    let mut name_key = None;
    let ascii_name = name.is_ascii();
    for player in existing_players.values() {
        let same_name = if ascii_name && player.name.is_ascii() {
            name.eq_ignore_ascii_case(&player.name)
        } else {
            let name_key = name_key.get_or_insert_with(|| canonical_player_name_key(name));
            canonical_player_name_key(&player.name) == *name_key
        };
        if same_name {
            return Err("Player name already exists in this room".to_string());
        }
    }
    Ok(())
}

fn canonical_player_name_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    // Unicode canonical caseless matching (D145): canonical decomposition,
    // full default/non-Turkic case folding, then canonical decomposition
    // again because folding can introduce a new decomposed sequence.
    let decomposed: String = name.nfd().collect();
    let folded = icu_casemap::CaseMapper::new().fold_string(&decomposed);
    folded.chars().nfd().collect()
}

pub fn validate_max_players_with_config(
    max_players: u8,
    config: &ProtocolConfig,
) -> Result<(), String> {
    if max_players < 1 {
        return Err("Max players must be at least 1".to_string());
    }
    if max_players > config.max_players_limit {
        return Err(format!(
            "Max players cannot exceed {}",
            config.max_players_limit
        ));
    }
    Ok(())
}

// Legacy validation functions using default constants for backward compatibility
#[allow(dead_code)]
pub fn validate_game_name(name: &str) -> Result<(), &'static str> {
    // Delegate to config-aware validator using default protocol config
    let cfg = crate::config::ProtocolConfig::default();
    match validate_game_name_with_config(name, &cfg) {
        Ok(()) => Ok(()),
        Err(_) => Err("Invalid game name"),
    }
}

#[allow(dead_code)]
pub fn validate_room_code(code: &str) -> Result<(), &'static str> {
    let cfg = crate::config::ProtocolConfig::default();
    match validate_room_code_with_config(code, &cfg) {
        Ok(()) => Ok(()),
        Err(_) => Err("Invalid room code"),
    }
}

#[allow(dead_code)]
pub fn validate_player_name(name: &str) -> Result<(), &'static str> {
    let cfg = crate::config::ProtocolConfig::default();
    match validate_player_name_with_config(name, &cfg) {
        Ok(()) => Ok(()),
        Err(_) => Err("Invalid player name"),
    }
}

#[allow(dead_code)]
pub fn validate_max_players(max_players: u8) -> Result<(), &'static str> {
    let cfg = crate::config::ProtocolConfig::default();
    match validate_max_players_with_config(max_players, &cfg) {
        Ok(()) => Ok(()),
        Err(_) => Err("Invalid max players"),
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "validation_tests.rs"]
mod tests;
