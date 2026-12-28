//! Session topology / transport selection configuration (Protocol v3).
//!
//! Drives the server's `choose_session_plan` selection: the preferred
//! topology per game, whether WebRTC / Direct upgrades are permitted, and the
//! ICE servers advertised to clients when a WebRTC plan is chosen. Every upgrade
//! gracefully degrades to the relay floor, so even a fully-disabled deployment
//! keeps working exactly like v2.

use super::defaults::{
    default_enable_direct, default_enable_ice_pregather, default_enable_webrtc,
    default_session_topology,
};
use super::ice_url;
use crate::protocol::{IceServer, Topology};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Session topology/transport policy.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SessionConfig {
    /// Preferred topology for games not in [`game_topology_mappings`](Self::game_topology_mappings).
    #[serde(default = "default_session_topology")]
    pub default_topology: Topology,
    /// Per-game topology overrides (e.g. `{"FastFPS": "mesh", "BoardGame": "host"}`).
    #[serde(default)]
    pub game_topology_mappings: HashMap<String, Topology>,
    /// Permit the WebRTC transport for `mesh` / `host` upgrades.
    #[serde(default = "default_enable_webrtc")]
    pub enable_webrtc: bool,
    /// Permit the Direct (LAN / routable) transport for `host` upgrades.
    #[serde(default = "default_enable_direct")]
    pub enable_direct: bool,
    /// Surface the composed ICE list (static [`ice_servers`](Self::ice_servers),
    /// then `[turn]`-derived STUN + freshly minted TURN credentials) on
    /// `RoomJoined` / `Reconnected` so v3 WebRTC-capable clients can pre-gather
    /// ICE candidates during the lobby wait (the deferred "RoomJoined ICE
    /// pre-gather" refinement). Gated so it never fires for v2 clients,
    /// relay-only clients, relay-desired games, or finalized rooms; the
    /// `SessionPlan` ICE list always supersedes it. Disabling is the kill switch
    /// when join-time TURN credential issuance is unwanted (capacity/exposure).
    #[serde(default = "default_enable_ice_pregather")]
    pub enable_ice_pregather: bool,
    /// ICE (STUN/TURN) servers advertised in a WebRTC `SessionPlan` and in the
    /// `RoomJoined` / `Reconnected` ICE pre-gather list.
    ///
    /// Empty by default to honor the zero-dependency ethos (P4 wires in
    /// STUN/TURN and ephemeral credentials).
    #[serde(default)]
    pub ice_servers: Vec<IceServer>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            default_topology: default_session_topology(),
            game_topology_mappings: HashMap::new(),
            enable_webrtc: default_enable_webrtc(),
            enable_direct: default_enable_direct(),
            enable_ice_pregather: default_enable_ice_pregather(),
            ice_servers: Vec::new(),
        }
    }
}

impl SessionConfig {
    /// Validate session policy.
    ///
    /// Each advertised ICE server must have a usable `urls` list, because the URLs
    /// are propagated verbatim to clients: the list must be non-empty and every
    /// entry must be non-blank. A blank or whitespace-only URL — even alongside
    /// valid ones — is rejected, since it would break client-side `RTCIceServer`
    /// parsing/connection. Every entry must additionally start with one of the
    /// four ICE schemes — `stun:`, `stuns:`, `turn:`, `turns:`, matched
    /// case-insensitively (URI schemes are case-insensitive, RFC 3986 §3.1) —
    /// followed by a non-whitespace remainder; any other scheme is a hard error
    /// for the same reason. Exact-duplicate URLs (within one server's list or across
    /// the whole block) only warn: clients tolerate repeated `RTCIceServer`
    /// entries, so this mirrors the warn-but-succeed stance below. A non-`Relay`
    /// desired topology with *both* transports disabled is only warned about —
    /// the selection ladder safely downgrades such a room to the relay floor, so
    /// it is a misconfiguration, not a fatal error.
    #[must_use = "validation result must be checked; a malformed ICE server is an error"]
    pub fn validate(&self) -> anyhow::Result<()> {
        for (index, server) in self.ice_servers.iter().enumerate() {
            if server.urls.is_empty() {
                anyhow::bail!("session.ice_servers[{index}].urls must list at least one URL");
            }
            for (url_index, url) in server.urls.iter().enumerate() {
                if url.trim().is_empty() {
                    anyhow::bail!(
                        "session.ice_servers[{index}].urls[{url_index}] must not be blank"
                    );
                }
                if let Err(reason) = ice_url::check_url_scheme(url, ice_url::ICE_SCHEMES) {
                    anyhow::bail!("session.ice_servers[{index}].urls[{url_index}] {reason}");
                }
            }
        }
        ice_url::warn_on_duplicate_urls(
            "session.ice_servers",
            self.ice_servers
                .iter()
                .flat_map(|server| server.urls.iter().map(String::as_str)),
        );

        let p2p_disabled = !self.enable_webrtc && !self.enable_direct;
        if p2p_disabled {
            let mut non_relay_topologies: Vec<Topology> = Vec::new();
            if self.default_topology != Topology::Relay {
                non_relay_topologies.push(self.default_topology);
            }
            for topology in self.game_topology_mappings.values() {
                if *topology != Topology::Relay {
                    non_relay_topologies.push(*topology);
                }
            }
            if !non_relay_topologies.is_empty() {
                tracing::warn!(
                    ?non_relay_topologies,
                    "session config requests non-relay topologies but both \
                     enable_webrtc and enable_direct are false; all rooms will \
                     downgrade to the relay floor"
                );
            }
        }

        if self.enable_ice_pregather && !self.enable_webrtc {
            tracing::warn!(
                "session.enable_ice_pregather is true but session.enable_webrtc is false; \
                 the pre-gather gate requires the WebRTC transport, so no RoomJoined/\
                 Reconnected payload will ever carry an ICE list (dead config)"
            );
        }

        // A static `turn:`/`turns:` entry without credentials is legal config
        // (long-term-credential servers reject the anonymous handshake), but
        // typical coturn deployments will always reject it, so warn rather than
        // let clients discover the dead entry at gather time. The dynamic
        // `[turn]`-derived entry enforces its own secret at startup.
        for (index, server) in self.ice_servers.iter().enumerate() {
            let is_turn = server
                .urls
                .iter()
                .any(|url| ice_url::check_url_scheme(url, ice_url::TURN_SCHEMES).is_ok());
            if is_turn && (server.username.is_none() || server.credential.is_none()) {
                tracing::warn!(
                    server_index = index,
                    "session.ice_servers[{index}] carries a turn:/turns: URL without both a \
                     username and a credential; most TURN servers reject the resulting \
                     anonymous long-term-credential handshake"
                );
            }
        }

        // Mapping keys are exact-match (case-sensitive), so keys differing
        // only by case can never both match a real game: at most one wins and
        // the rest are dead config. Warn so the operator can drop or merge
        // them (the grouping below uses Unicode lowercasing — an
        // over-approximation that only widens the warning).
        let mut by_lowercase: HashMap<String, Vec<&str>> = HashMap::new();
        for key in self.game_topology_mappings.keys() {
            by_lowercase
                .entry(key.to_lowercase())
                .or_default()
                .push(key.as_str());
        }
        let mut colliding: Vec<Vec<&str>> = by_lowercase
            .into_values()
            .filter(|keys| keys.len() > 1)
            .collect();
        colliding.sort_unstable();
        if !colliding.is_empty() {
            tracing::warn!(
                ?colliding,
                "session.game_topology_mappings contains keys differing only by case; \
                 lookups are case-sensitive, so at most one of each collision group \
                 can ever match a game (the others are dead config)"
            );
        }

        Ok(())
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "session_tests.rs"]
mod tests;
