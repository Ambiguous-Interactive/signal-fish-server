//! Production session membership and host readiness.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::session_capability::{SessionCapabilities, Topology, Transport};

/// A syntactically usable direct host endpoint carried by a v3
/// [`crate::protocol::SessionPlanPayload`].
///
/// This type deliberately models only the connect target. It does not claim
/// that the self-declared address is reachable from another room member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectEndpoint {
    pub host: String,
    pub port: u16,
}

/// Per-member input to session selection: identity + negotiated capabilities +
/// join time (for deterministic host election).
///
/// `Debug` is required by the proptest strategies in `session_policy_tests.rs`
/// (generated values must be printable in failure reports).
#[derive(Debug, Clone)]
pub(crate) struct SessionMember {
    pub player_id: Uuid,
    pub player_name: String,
    pub is_authority: bool,
    pub joined_at: jiff::Timestamp,
    pub direct_endpoint: Option<DirectEndpoint>,
    pub capabilities: SessionCapabilities,
}

impl SessionMember {
    /// Whether this member negotiated everything required to run a session on
    /// the given (topology, transport) pair: protocol v3 plus both axes.
    ///
    /// The capability predicate shared by plan selection (`all_support`) and
    /// per-recipient peer-list filtering (`SessionPlanDecision::plan_for`).
    /// Host validity and election wrap this with [`Self::can_host`], which adds
    /// Direct endpoint readiness.
    pub(crate) fn supports_session(&self, topology: Topology, transport: Transport) -> bool {
        crate::session_capability::supports_session(self.capabilities, topology, transport)
    }

    /// Whether this member can anchor the selected host transport. Direct
    /// requires a usable endpoint in addition to negotiated capabilities;
    /// WebRTC carries its own connection establishment through signaling.
    pub(crate) fn can_host(&self, topology: Topology, transport: Transport) -> bool {
        self.supports_session(topology, transport)
            && (transport != Transport::Direct || self.direct_endpoint.is_some())
    }
}

/// Glare-avoidance offerer designation (the deterministic mesh rule).
///
/// For a pair of peers, exactly one side must send the offer. The local peer
/// initiates iff its id sorts before the remote peer's id (UUID compare). This
/// is stateless and antisymmetric: `local_initiates(a, b) != local_initiates(b, a)`
/// for any `a != b`, and `local_initiates(x, x) == false`.
pub(crate) fn local_initiates(local: uuid::Uuid, remote: uuid::Uuid) -> bool {
    local < remote
}

/// Offer direction for one peer edge in a recipient's session plan.
/// Both members must support the pair. Mesh offers follow UUID order; a Host
/// client offers to the host, which answers. Relay and self edges have no peer.
/// The caller supplies members from the same publication snapshot and resolves
/// the saved host separately. Endpoint and ICE projection are separate steps.
pub(crate) fn peer_initiate(
    recipient: &SessionMember,
    peer: &SessionMember,
    topology: Topology,
    transport: Transport,
    host: Option<Uuid>,
) -> Option<bool> {
    if recipient.player_id == peer.player_id
        || !recipient.supports_session(topology, transport)
        || !peer.supports_session(topology, transport)
    {
        return None;
    }
    match topology {
        Topology::Relay => None,
        Topology::Mesh => Some(local_initiates(recipient.player_id, peer.player_id)),
        Topology::Host => match host {
            Some(host) if recipient.player_id == host => Some(false),
            Some(host) if peer.player_id == host => Some(true),
            _ => None,
        },
    }
}

/// Whether *every* member supports v3 and the given (topology, transport) pair.
///
/// An empty room never supports an upgrade (there is nothing to connect).
pub(crate) fn all_support(
    members: &[SessionMember],
    topology: Topology,
    transport: Transport,
) -> bool {
    crate::session_capability::all_support(
        members,
        |member| member.capabilities,
        topology,
        transport,
    )
}

/// Whether a capability-compatible rung has every piece needed to execute it.
/// Only `host + direct` has an additional requirement: at least one capable
/// member must have provided a syntactically usable connect endpoint.
pub(crate) fn rung_is_executable(
    members: &[SessionMember],
    topology: Topology,
    transport: Transport,
) -> bool {
    transport != Transport::Direct
        || members
            .iter()
            .any(|member| member.can_host(topology, transport))
}

/// The session-upgrade ladder (ADR-0001 §1), richest rung first.
///
/// Each entry is a legal `(topology, transport)` pair the room may settle on, in
/// strict preference order. The session selector selects the first rung that
/// fits the room's `desired` ceiling, has its transport enabled, and is supported
/// by every member. Holding the ladder in one constant makes it the single source
/// of truth shared by the selector, its doc comment, the CHANGELOG, and the
/// selection tests — `ladder_is_the_documented_adr_waterfall` fails on any drift.
pub(crate) const UPGRADE_LADDER: [(Topology, Transport); 3] = [
    (Topology::Mesh, Transport::WebRtc),
    (Topology::Host, Transport::WebRtc),
    (Topology::Host, Transport::Direct),
];

/// The universal floor: server WebSocket relay, always available (ADR-0001 §3).
///
/// Selected only when no [`UPGRADE_LADDER`] rung fits. Each v3 member receives an
/// explicit no-peer `SessionPlan` for this pair; v2 members remain plan-free.
pub(crate) const RELAY_FLOOR: (Topology, Transport) = (Topology::Relay, Transport::Relay);

/// Richness rank of a topology ceiling: `Relay < Host < Mesh` (ADR-0001 §1).
///
/// `desired` is a *ceiling*, so a room may settle on any topology whose rank is
/// `<=` the desired rank (a mesh-preferring room can fall back to host). Written
/// as an explicit match — not the wire enum's declaration order — so reordering
/// [`Topology`] variants can never silently reshape selection.
const fn topology_rank(topology: Topology) -> u8 {
    match topology {
        Topology::Relay => 0,
        Topology::Host => 1,
        Topology::Mesh => 2,
    }
}

/// Whether the switches permit the data-path transport. `Relay` is the mandatory
/// floor (always permitted); `Direct` and `WebRtc` are opt-in upgrade gates.
const fn transport_enabled(enable_direct: bool, enable_webrtc: bool, transport: Transport) -> bool {
    match transport {
        Transport::Relay => true,
        Transport::Direct => enable_direct,
        Transport::WebRtc => enable_webrtc,
    }
}

/// Select the richest executable pair within the configured ceiling.
pub(crate) fn select_session_pair(
    members: &[SessionMember],
    desired: Topology,
    enable_direct: bool,
    enable_webrtc: bool,
) -> (Topology, Transport) {
    UPGRADE_LADDER
        .into_iter()
        .find(|&(topology, transport)| {
            topology_rank(topology) <= topology_rank(desired)
                && transport_enabled(enable_direct, enable_webrtc, transport)
                && all_support(members, topology, transport)
                && rung_is_executable(members, topology, transport)
        })
        .unwrap_or(RELAY_FLOOR)
}

/// Elect the host for a `host`-topology room.
///
/// Prefers the explicitly designated `authority` *if that id is present in
/// `members`*; otherwise the earliest joiner (ties broken by the smaller
/// `player_id` for determinism); `None` for an empty room.
#[must_use]
pub(crate) fn elect_host<'a>(
    authority: Option<Uuid>,
    members: impl IntoIterator<Item = &'a SessionMember>,
) -> Option<Uuid> {
    let mut earliest: Option<(jiff::Timestamp, Uuid)> = None;
    for member in members {
        if Some(member.player_id) == authority {
            return Some(member.player_id);
        }
        if earliest.is_none_or(|candidate| (member.joined_at, member.player_id) < candidate) {
            earliest = Some((member.joined_at, member.player_id));
        }
    }
    earliest.map(|(_, player_id)| player_id)
}

/// Elect only members that can run the selected pair and expose any required
/// Direct endpoint. Authority preference never bypasses these requirements.
#[must_use]
pub(crate) fn elect_eligible_host<'a>(
    authority: Option<Uuid>,
    members: impl IntoIterator<Item = &'a SessionMember>,
    topology: Topology,
    transport: Transport,
) -> Option<Uuid> {
    elect_host(
        authority,
        members
            .into_iter()
            .filter(move |member| member.can_host(topology, transport)),
    )
}

/// Whether a Direct host endpoint can change the selected pair: `Host + Direct`
/// is enabled, within the ceiling and supported by every member, and no other
/// upgrade fits. Finalization reads the players' endpoints only in this case.
pub(crate) fn direct_endpoint_decides(
    members: &[SessionMember],
    desired: Topology,
    enable_direct: bool,
    enable_webrtc: bool,
) -> bool {
    enable_direct
        && desired != Topology::Relay
        && all_support(members, Topology::Host, Transport::Direct)
        && select_session_pair(members, desired, false, enable_webrtc) == RELAY_FLOOR
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "session_member_tests.rs"]
mod tests;
