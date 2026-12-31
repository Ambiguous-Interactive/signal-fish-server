//! Sticky-session admission over the stored production plan and connection profile.

use uuid::Uuid;

use crate::session_capability::{ProtocolCapabilities, Topology, Transport};
use crate::session_member::SessionMember;

/// Whether this profile can receive ICE before the room finalizes.
/// Configuration lookup and the current room state are supplied by the caller.
pub(crate) fn ice_pregather_eligible<P: ProtocolCapabilities>(
    enable_pregather: bool,
    enable_webrtc: bool,
    desired: Topology,
    finalized: bool,
    recipient: &P,
) -> bool {
    enable_pregather
        && enable_webrtc
        && desired != Topology::Relay
        && !finalized
        && recipient.protocol_version() >= 3
        && recipient.negotiated_transport(Transport::WebRtc)
        && (recipient.negotiated_topology(desired)
            || (desired == Topology::Mesh && recipient.negotiated_topology(Topology::Host)))
}

/// The sticky per-room session decision recorded when a room finalizes to a
/// non-relay plan. Relay-floor rooms record nothing; a later reconnect derives
/// its explicit Relay/Relay refresh from that absence rather than sticky state.
///
/// This is what the room is *actually running*: membership and Direct endpoint
/// refreshes consult it rather than re-running
/// `choose_session_plan` over the current member list, because the live
/// membership can drift from the finalize-time membership (departures open
/// seats; reconnects can re-seat an incumbent with downgraded capabilities)
/// and a recompute could contradict the session every member already
/// configured. New seat-fills cannot drift the membership: the admission gate
/// (`joiner_supports_sticky_plan`, issue #421) rejects joiners that cannot
/// run the stored pair.
///
/// Topology and transport are immutable for the session lifetime; only `host`
/// is rewritten by execution-aware host re-election.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveSessionPlan {
    pub topology: Topology,
    pub transport: Transport,
    pub host: Option<Uuid>,
}

impl ActiveSessionPlan {
    /// Whether a host-topology session has no usable stored host because it is
    /// absent, lacks the negotiated capabilities, or has no usable Direct
    /// endpoint. Membership refreshes and Direct host endpoint updates resolve
    /// this state before publishing a new authoritative plan.
    pub(crate) fn host_invalid<'a>(
        &self,
        members: impl IntoIterator<Item = &'a SessionMember>,
    ) -> bool {
        self.topology == Topology::Host
            && !self.host.is_some_and(|host| {
                members
                    .into_iter()
                    .any(|member| member.player_id == host && self.supported_by(member))
            })
    }

    /// Whether `member` negotiated everything required to participate in — and
    /// in particular to *host* — this stored session: protocol v3 plus the
    /// sticky (topology, transport) pair, and a usable endpoint for Direct.
    pub(crate) fn supported_by(&self, member: &SessionMember) -> bool {
        member.can_host(self.topology, self.transport)
    }
}

/// Resolve a finalized session over one member snapshot.
/// AsRef and IntoIterator must expose the same members in the same order.
/// Production supplies a shared slice, which preserves both views.
pub(crate) fn finalize_session_plan<'a>(
    authority: Option<Uuid>,
    members: impl AsRef<[SessionMember]> + IntoIterator<Item = &'a SessionMember>,
    desired: Topology,
    enable_direct: bool,
    enable_webrtc: bool,
) -> ActiveSessionPlan {
    let (topology, transport) = crate::session_member::select_session_pair(
        members.as_ref(),
        desired,
        enable_direct,
        enable_webrtc,
    );
    let host = if topology == Topology::Host {
        crate::session_member::elect_eligible_host(authority, members, topology, transport)
    } else {
        None
    };
    ActiveSessionPlan {
        topology,
        transport,
        host,
    }
}

/// Deterministic sticky plan update after a membership or endpoint change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MembershipPlan {
    pub plan: ActiveSessionPlan,
    /// None keeps state; Some(Some(plan)) replaces it; Some(None) removes it.
    pub active_plan_update: Option<Option<ActiveSessionPlan>>,
    pub is_replan: bool,
}

/// Both passes must enumerate the same snapshot. Production passes a shared slice,
/// whose clone copies the reference and preserves member order and fields.
pub(crate) fn resolve_membership_plan<'a>(
    stored: Option<ActiveSessionPlan>,
    authority: Option<Uuid>,
    members: impl IntoIterator<Item = &'a SessionMember> + Clone,
) -> MembershipPlan {
    let relay = ActiveSessionPlan {
        topology: Topology::Relay,
        transport: Transport::Relay,
        host: None,
    };
    let Some(stored) = stored else {
        return MembershipPlan {
            plan: relay,
            active_plan_update: None,
            is_replan: false,
        };
    };
    if !stored.host_invalid(members.clone()) {
        return MembershipPlan {
            plan: stored,
            active_plan_update: None,
            is_replan: false,
        };
    }
    let host = crate::session_member::elect_eligible_host(
        authority,
        members,
        stored.topology,
        stored.transport,
    );
    if let Some(host) = host {
        let updated = ActiveSessionPlan {
            host: Some(host),
            ..stored
        };
        MembershipPlan {
            plan: updated,
            active_plan_update: Some(Some(updated)),
            is_replan: true,
        }
    } else {
        MembershipPlan {
            plan: relay,
            active_plan_update: Some(None),
            is_replan: false,
        }
    }
}

/// Whether a joiner's negotiated capabilities satisfy a stored sticky session
/// — the seat-fill admission predicate (issue #421).
///
/// A finalized non-relay session runs one (topology, transport) pair every
/// finalize-time member negotiated (`all_support`). Admitting a joiner that
/// cannot run that pair would silently split the room's data path: the
/// joiner's WebSocket-relayed `GameData` reaches everyone, but the capable
/// members' peer-to-peer traffic never reaches it (`SessionPlanDecision::plan_for`
/// filters both sides), so it would play on permanently divergent state. The
/// admission gate therefore applies the same membership predicate selection
/// used at finalize: protocol v3 plus both axes. Direct endpoints are NOT part
/// of this predicate (only an elected host needs one), matching
/// `SessionMember::supports_session`.
///
/// Relay-floored rooms store no sticky plan (`emit_session_plan` removes the
/// entry), so they never reach this check: the universal floor admits anyone.
pub(crate) fn joiner_supports_sticky_plan<P: ProtocolCapabilities>(
    protocol: &P,
    stored: &ActiveSessionPlan,
) -> bool {
    protocol.protocol_version() >= 3
        && protocol.negotiated_topology(stored.topology)
        && protocol.negotiated_transport(stored.transport)
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "session_admission_tests.rs"]
mod tests;
