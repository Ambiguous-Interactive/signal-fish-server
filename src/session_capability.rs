//! Session capability decisions and transport-status updates shared with source-linked proofs.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Data-path transport a client can use for game traffic.
///
/// `Relay` is the universal floor (WebSocket fan-out through the server) and is
/// always available. `Direct` is a LAN / routable IP:port path and `WebRtc` is a
/// peer-to-peer WebRTC data channel; both are opt-in upgrades negotiated in
/// `Authenticate`. Protocol v3 wire tokens: `relay`, `direct`, `webrtc`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// Server WebSocket fan-out — the mandatory floor every client supports.
    Relay,
    /// Direct IP:port connection (LAN / routable host).
    Direct,
    /// Peer-to-peer WebRTC data channel.
    ///
    /// `rename_all = "snake_case"` would emit `web_rtc`; the wire contract requires the
    /// token `webrtc`, so the variant is renamed explicitly.
    #[serde(rename = "webrtc")]
    WebRtc,
}

/// Session topology negotiated for a room.
///
/// `Relay` keeps the v2 server-relay hub. `Host` is a star topology around a
/// single authoritative peer, and `Mesh` is everyone-to-everyone. Protocol v3
/// wire tokens: `relay`, `host`, `mesh`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    /// Server relay hub (v2 behavior, always available).
    Relay,
    /// Star topology around a single host/authority.
    Host,
    /// Full mesh: every peer connects to every other peer.
    Mesh,
}

/// Protocol capabilities negotiated for a single connection during `Authenticate`.
///
/// The default is a pure v2 client: protocol version 2, relay-only transport and
/// relay-only topology. v3 negotiation overwrites this when the connection manager stores the profile.
#[derive(Debug, Clone)]
pub(crate) struct NegotiatedProtocol {
    pub version: u16,
    pub transports: Vec<Transport>,
    /// Session topologies the client supports; consumed by the P3 session-plan
    /// selection path (`session_policy::choose_session_plan`).
    pub topologies: Vec<Topology>,
}

impl Default for NegotiatedProtocol {
    fn default() -> Self {
        Self {
            version: crate::protocol_core::SERVER_MIN_PROTOCOL_VERSION,
            transports: vec![Transport::Relay],
            topologies: vec![Topology::Relay],
        }
    }
}

/// Capability queries shared by the full negotiation snapshot and the compact
/// connection-stored form (#636).
pub(crate) trait ProtocolCapabilities {
    fn protocol_version(&self) -> u16;
    fn negotiated_transport(&self, transport: Transport) -> bool;
    fn negotiated_topology(&self, topology: Topology) -> bool;
}

impl ProtocolCapabilities for NegotiatedProtocol {
    fn protocol_version(&self) -> u16 {
        self.version
    }

    fn negotiated_transport(&self, transport: Transport) -> bool {
        self.transports.contains(&transport)
    }

    fn negotiated_topology(&self, topology: Topology) -> bool {
        self.topologies.contains(&topology)
    }
}

/// Resolve the negotiated transport/topology capability sets for a connection.
///
/// Relay is the universal floor, so it is always present in both sets. A
/// connection negotiated below v3 is **relay-only** regardless of what it
/// advertised — peer-to-peer transports/topologies are a v3+ upgrade and must
/// never be recorded for a v2 peer. For v3+, the client's advertised sets are
/// used with `Relay` forced in (if the client omitted it) and duplicates
/// removed while preserving the client's stated preference order.
pub(crate) fn negotiate_capabilities(
    negotiated_version: u16,
    supported_transports: Option<Vec<Transport>>,
    supported_topologies: Option<Vec<Topology>>,
) -> (Vec<Transport>, Vec<Topology>) {
    if negotiated_version < 3 {
        return (vec![Transport::Relay], vec![Topology::Relay]);
    }

    let mut transports = supported_transports.unwrap_or_else(|| vec![Transport::Relay]);
    if !transports.contains(&Transport::Relay) {
        transports.push(Transport::Relay);
    }
    dedup_preserving_order(&mut transports);

    let mut topologies = supported_topologies.unwrap_or_else(|| vec![Topology::Relay]);
    if !topologies.contains(&Topology::Relay) {
        topologies.push(Topology::Relay);
    }
    dedup_preserving_order(&mut topologies);

    (transports, topologies)
}

/// Remove duplicate entries while preserving the first occurrence of each.
///
/// Unlike [`Vec::dedup`], which only collapses *consecutive* duplicates, this
/// drops every later repeat regardless of position. The lists it operates on
/// (negotiated transports/topologies) have at most three variants, so the
/// quadratic scan is trivially cheap and keeps the relative ordering the client
/// advertised (which conveys preference for the P3 selection logic).
pub(crate) fn dedup_preserving_order<T: PartialEq>(items: &mut Vec<T>) {
    let mut unique = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    *items = unique;
}

/// Result of a negotiated transport-status report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportStatusUpdate {
    Changed,
    Duplicate,
    MissingConnection,
    UnsupportedProtocolVersion,
    UnsupportedTransport,
}

/// Validate a report and update only the current membership's transport state.
/// The caller owns the connection lookup and holds its mutation guard.
pub(crate) fn update_transport_status<P: ProtocolCapabilities>(
    protocol: &P,
    membership_generation: Uuid,
    transport_status: &mut Option<(Uuid, Transport, bool)>,
    transport: Transport,
    connected: bool,
) -> TransportStatusUpdate {
    if protocol.protocol_version() < 3 {
        return TransportStatusUpdate::UnsupportedProtocolVersion;
    }
    if !protocol.negotiated_transport(transport) {
        return TransportStatusUpdate::UnsupportedTransport;
    }
    let duplicate = match *transport_status {
        Some((generation, previous_transport, previous_connected)) => {
            generation == membership_generation
                && previous_transport == transport
                && previous_connected == connected
        }
        None => false,
    };
    if duplicate {
        return TransportStatusUpdate::Duplicate;
    }
    *transport_status = Some((membership_generation, transport, connected));
    TransportStatusUpdate::Changed
}

/// Version and set membership used by live session selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionCapabilities {
    pub version: u16,
    pub relay_transport: bool,
    pub direct_transport: bool,
    pub webrtc_transport: bool,
    pub relay_topology: bool,
    pub host_topology: bool,
    pub mesh_topology: bool,
}

impl Default for SessionCapabilities {
    fn default() -> Self {
        resolve_connection_capabilities(None)
    }
}

impl From<&NegotiatedProtocol> for SessionCapabilities {
    fn from(protocol: &NegotiatedProtocol) -> Self {
        crate::session_capability::project_capabilities(
            protocol.version,
            &protocol.transports,
            &protocol.topologies,
        )
    }
}

impl SessionCapabilities {
    pub(crate) fn supports_transport(self, transport: Transport) -> bool {
        match transport {
            Transport::Relay => self.relay_transport,
            Transport::Direct => self.direct_transport,
            Transport::WebRtc => self.webrtc_transport,
        }
    }

    pub(crate) fn supports_topology(self, topology: Topology) -> bool {
        match topology {
            Topology::Relay => self.relay_topology,
            Topology::Host => self.host_topology,
            Topology::Mesh => self.mesh_topology,
        }
    }
}

/// Keep a known profile, or use the relay-only floor when lookup returns no profile.
pub(crate) fn resolve_capabilities(
    capabilities: Option<SessionCapabilities>,
    minimum: u16,
) -> SessionCapabilities {
    match capabilities {
        Some(capabilities) => capabilities,
        None => SessionCapabilities {
            version: minimum,
            relay_transport: true,
            direct_transport: false,
            webrtc_transport: false,
            relay_topology: true,
            host_topology: false,
            mesh_topology: false,
        },
    }
}

/// Resolve a live connection profile using this server's fixed relay floor.
pub(crate) fn resolve_connection_capabilities(
    capabilities: Option<SessionCapabilities>,
) -> SessionCapabilities {
    resolve_capabilities(
        capabilities,
        crate::protocol_core::SERVER_MIN_PROTOCOL_VERSION,
    )
}

/// Require protocol v3 or higher and both requested capability axes.
pub(crate) fn supports_session(
    capabilities: SessionCapabilities,
    topology: Topology,
    transport: Transport,
) -> bool {
    capabilities.version >= 3
        && capabilities.supports_topology(topology)
        && capabilities.supports_transport(transport)
}

/// Preserve the version and project axis membership, independent of order or duplicates.
pub(crate) fn project_capabilities(
    version: u16,
    transports: &[Transport],
    topologies: &[Topology],
) -> SessionCapabilities {
    SessionCapabilities {
        version,
        relay_transport: transports.contains(&Transport::Relay),
        direct_transport: transports.contains(&Transport::Direct),
        webrtc_transport: transports.contains(&Transport::WebRtc),
        relay_topology: topologies.contains(&Topology::Relay),
        host_topology: topologies.contains(&Topology::Host),
        mesh_topology: topologies.contains(&Topology::Mesh),
    }
}

/// Require a nonempty room and support from each member's capabilities.
pub(crate) fn all_support<T>(
    members: &[T],
    capabilities: impl Fn(&T) -> SessionCapabilities,
    topology: Topology,
    transport: Transport,
) -> bool {
    crate::protocol_core::nonempty_all_support(members, |member| {
        supports_session(capabilities(member), topology, transport)
    })
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "session_capability_tests.rs"]
mod tests;
