//! Per-room session-plan selection, emission, and mid-session re-planning
//! (Protocol v3).
//!
//! At lobby finalization the server picks a single room-wide plan from the
//! intersection of every member's negotiated capabilities, then hands each v3
//! member a *per-recipient* [`SessionPlanPayload`] whose peer list and
//! `initiate` flags are tailored to that recipient by the deterministic offerer
//! rule. A room that resolves to the relay floor stores no sticky plan but still
//! emits an explicit Relay/Relay plan to v3 members so finalization has one
//! authoritative pairing result. Finalized-room joins and reconnects use the
//! same reset; v2 bytes remain frozen.
//!
//! A non-relay decision is also recorded as the room's sticky
//! [`ActiveSessionPlan`], the single source of truth for the session the room is
//! actually running. Membership refreshes and Direct host endpoint changes
//! consult it instead of re-running the ladder. An invalid stored host
//! ([`ActiveSessionPlan::host_invalid`]) triggers execution-aware re-election
//! or an authoritative Relay reset when no executable host remains. A usable
//! Direct host endpoint replacement publishes a fresh shared generation without
//! waiting for membership changes. Topology and
//! transport are **sticky for the session lifetime**: the ladder runs once at
//! finalize and is never re-run mid-session, even though the capability
//! intersection can only widen when members depart — a mid-game data-path
//! migration would disrupt gameplay for zero correctness gain.
//!
//! The selection core ([`choose_session_plan`], [`crate::session_member::elect_eligible_host`],
//! `SessionPlanDecision::plan_for`) is pure and unit-testable; the thin
//! [`EnhancedGameServer::emit_session_plan`] method gathers per-member
//! capabilities, runs the core, and best-effort delivers the result — gated on
//! v3 so a v2 client never observes a `SessionPlan` (the per-recipient v3 gate).
//!
//! This module also hosts the **ICE pre-gather** seam (the deferred
//! "RoomJoined ICE pre-gather" refinement): the pure [`ice_pregather_eligible`]
//! gate plus [`EnhancedGameServer::pregather_ice_servers`], which surfaces the
//! same composed ICE list ([`EnhancedGameServer::composed_ice_servers_for`] —
//! the single composition site shared with `SessionPlan` delivery) on
//! `RoomJoined` / `Reconnected` so v3 WebRTC-capable clients can gather
//! candidates during the lobby wait. The `SessionPlan` ICE list supersedes it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::config::SessionConfig;
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
use crate::coordination::FinalizedRoom;
use crate::coordination::{
    ConnectionCloseSignal, RoomEventMutationGuard, RoomMessageTransactionOutcome,
    RoomRecipientMessages, RosterChanged, StartGamePublication, StartGamePublicationBuilder,
};
use crate::protocol::{
    AddressedBinaryPeer, ConnectionInfo, DirectEndpoint, ErrorCode, GameDataEncoding, IceServer,
    LobbyState, PlayerId, PlayerInfo, Room, RoomId, RoomOperationId, RoomOperationResult,
    ServerMessage, SessionGeneration, SessionPeer, SessionPlanPayload, Topology, Transport,
};
use crate::session_capability::ProtocolCapabilities;

use super::connection_manager::ConnectionManager;
use super::roster_retry::RosterRetry;
use super::signaling::sorted_routed_player_ids;
use super::{ClientLifecycle, EnhancedGameServer};

pub(crate) use crate::session_admission::{joiner_supports_sticky_plan, ActiveSessionPlan};

/// Maximum concurrent room checks owned by one maintenance sweep.
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
pub(super) const SESSION_REPAIR_CONCURRENCY: usize = super::maintenance_workers::CONCURRENCY;
/// Stop an unadmitted room wait before it can occupy every recovery worker.
const SESSION_REPAIR_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Latest failed or unfinished room repair.
#[derive(Clone, Copy)]
pub(super) struct PendingSessionReplan {
    departed: PlayerId,
    revision: uuid::Uuid,
}

impl ActiveSessionPlan {
    /// Rehydrate a full [`SessionPlanDecision`] from this sticky decision plus
    /// the room's *current* member list. The ladder is **not** re-run — the
    /// stored topology/transport/host shape per-recipient plans for finalized
    /// membership refreshes and Direct endpoint changes.
    pub(crate) fn decision_with(self, members: Vec<SessionMember>) -> SessionPlanDecision {
        SessionPlanDecision {
            generation: SessionGeneration::new_v4(),
            topology: self.topology,
            transport: self.transport,
            host: self.host,
            members,
        }
    }
}

pub(crate) use crate::session_capability::SessionCapabilities;

#[cfg(all(test, signal_fish_repository_tests))]
pub(crate) use crate::session_member::elect_host;
pub(crate) use crate::session_member::SessionMember;
#[cfg(all(test, signal_fish_repository_tests))]
pub(crate) use crate::session_member::{RELAY_FLOOR, UPGRADE_LADDER};

impl SessionMember {
    /// Build a finalization candidate before peer names are needed.
    pub(super) fn from_finalized_player(
        player: &PlayerInfo,
        capabilities: SessionCapabilities,
        direct_enabled: bool,
    ) -> Self {
        Self::from_player(
            player,
            capabilities,
            direct_enabled
                && crate::session_capability::supports_session(
                    capabilities,
                    Topology::Host,
                    Transport::Direct,
                ),
            false,
        )
    }

    /// Copy selection fields and include validated endpoints only when the caller needs Direct.
    fn from_player(
        player: &PlayerInfo,
        capabilities: SessionCapabilities,
        include_direct_endpoint: bool,
        include_player_name: bool,
    ) -> Self {
        Self {
            player_id: player.id,
            player_name: if include_player_name {
                player.name.clone()
            } else {
                String::new()
            },
            is_authority: player.is_authority,
            joined_at: player.connected_at.unwrap_or(jiff::Timestamp::MAX),
            direct_endpoint: include_direct_endpoint
                .then(|| {
                    player
                        .connection_info
                        .as_deref()
                        .and_then(DirectEndpoint::from_connection_info)
                })
                .flatten(),
            capabilities,
        }
    }

    fn from_session_player(
        player: crate::database::SessionPlayer,
        capabilities: SessionCapabilities,
    ) -> Self {
        Self {
            player_id: player.id,
            player_name: player.name,
            is_authority: player.is_authority,
            joined_at: player.connected_at.unwrap_or(jiff::Timestamp::MAX),
            direct_endpoint: player.direct_endpoint,
            capabilities,
        }
    }

    pub(super) fn refresh_protocol(&mut self, capabilities: SessionCapabilities) {
        self.capabilities = capabilities;
    }

    /// Whether this member negotiated protocol v3 or higher.
    fn supports_v3(&self) -> bool {
        self.capabilities.version >= 3
    }

    /// Validated direct endpoint this member can expose when elected host.
    fn direct_endpoint(&self) -> Option<DirectEndpoint> {
        self.direct_endpoint.clone()
    }
}

/// The room-wide selection result (not yet specialized per recipient).
///
/// Carries the canonical member list so `SessionPlanDecision::plan_for` can
/// build each recipient's tailored peer list. The ICE servers are intentionally
/// **not** stored here: they are per-recipient (each WebRTC member receives its
/// own freshly minted TURN credentials), so the emit site builds them and passes
/// them into `SessionPlanDecision::plan_for`.
pub(crate) struct SessionPlanDecision {
    pub generation: SessionGeneration,
    pub topology: Topology,
    pub transport: Transport,
    pub host: Option<PlayerId>,
    pub members: Vec<SessionMember>,
}

/// Pure resolution of the session plan every member must observe after a
/// membership or endpoint publication. State and metrics are deferred to the
/// caller's exact-routing transaction hook.
pub(crate) struct MembershipSessionDecision {
    pub decision: SessionPlanDecision,
    /// `None`: keep stored state; `Some(Some(_))`: replace it;
    /// `Some(None)`: remove an unrecoverable host plan.
    pub active_plan_update: Option<Option<ActiveSessionPlan>>,
    pub is_replan: bool,
}

pub(crate) fn membership_session_decision(
    stored: Option<ActiveSessionPlan>,
    authority: Option<PlayerId>,
    members: Vec<SessionMember>,
) -> MembershipSessionDecision {
    let resolved =
        crate::session_admission::resolve_membership_plan(stored, authority, members.as_slice());
    MembershipSessionDecision {
        decision: resolved.plan.decision_with(members),
        active_plan_update: resolved.active_plan_update,
        is_replan: resolved.is_replan,
    }
}

/// The desired (ceiling) topology for `game_name`: the per-game override when
/// mapped, else the configured default (the session-selection `desired` lookup).
///
/// Shared by the ladder walk in [`choose_session_plan`] and the ICE pre-gather
/// gate ([`ice_pregather_eligible`]) so "what does this game want" is one rule
/// everywhere.
#[must_use]
pub(crate) fn desired_topology_for(game_name: &str, cfg: &SessionConfig) -> Topology {
    cfg.game_topology_mappings
        .get(game_name)
        .copied()
        .unwrap_or(cfg.default_topology)
}

/// Whether a joiner/reconnector should receive the ICE pre-gather list on its
/// `RoomJoined` / `Reconnected` payload (the deferred "RoomJoined ICE
/// pre-gather" refinement). Pure over plain data so the full gating matrix is
/// unit-testable without a server. Eligible iff ALL of:
///
/// - `session.enable_ice_pregather` (the operator kill switch), and
/// - `session.enable_webrtc` (with WebRTC disabled no ladder rung can ever
///   select a WebRTC plan, so pre-gathered candidates could never be used), and
/// - the game's desired topology is non-relay (a relay-desired game can never
///   select a WebRTC plan — the selection ladder caps at the desired ceiling —
///   so minting for it would hand out TURN credentials that can never be
///   used), and
/// - the room is **not** `Finalized`: a finalized room either runs a stored
///   non-relay plan — the late-join/reconnect path already delivers a fresh
///   per-recipient `SessionPlan` with fresh ICE immediately after, so
///   pre-gather would double-mint — or was floored to relay (sticky for the
///   session lifetime — WebRTC can never start, pre-gather is pointless), and
/// - the recipient negotiated protocol v3 (`version >= 3`, exactly the
///   [`EnhancedGameServer::client_supports_v3`] check: v2 wire
///   stays byte-identical), and
/// - the recipient negotiated the WebRTC transport (a relay/direct-only client
///   never runs ICE), and
/// - the recipient negotiated a WebRTC topology at or below the game's ceiling:
///   Host for a Host ceiling, or Mesh or Host for a Mesh ceiling. A host-only
///   client can use the Host/WebRTC fallback of a mesh-preferring game.
#[must_use]
pub(crate) fn ice_pregather_eligible<P: ProtocolCapabilities>(
    cfg: &SessionConfig,
    game_name: &str,
    lobby_state: &LobbyState,
    recipient: &P,
) -> bool {
    crate::session_admission::ice_pregather_eligible(
        cfg.enable_ice_pregather,
        cfg.enable_webrtc,
        desired_topology_for(game_name, cfg),
        *lobby_state == LobbyState::Finalized,
        recipient,
    )
}

/// Whether `(topology, transport)` is one of the four legal session pairs — the
/// three [`crate::session_member::UPGRADE_LADDER`] rungs plus the [`crate::session_member::RELAY_FLOOR`].
///
/// Every other combination (e.g. `Mesh + Direct`, `Host + Relay`) is illegal and
/// must never reach a client: downstream consumers — late-join WebRTC pairing, ICE
/// emission, the relay-floor short-circuit — rely on this topology/transport
/// coupling. The exhaustive `selection_only_ever_yields_a_legal_pair`
/// invariant test protects the ladder and fallback constants.
#[must_use]
#[cfg(test)]
#[cfg(signal_fish_repository_tests)]
pub(crate) fn is_valid_pair(topology: Topology, transport: Transport) -> bool {
    UPGRADE_LADDER
        .into_iter()
        .chain(std::iter::once(RELAY_FLOOR))
        .any(|rung| rung == (topology, transport))
}

/// Choose the room-wide session plan from member capabilities (ADR-0001).
///
/// `desired` (the per-game override, else the configured default) is a *ceiling*,
/// not an exact match: the room settles on the richest [`crate::session_member::UPGRADE_LADDER`] rung that
/// is **no richer than `desired`**, has its transport enabled, and is supported by
/// *every* member. A rung fails when any single member lacks its topology/transport
/// (or the transport is disabled); the walk then continues to the next rung, reaching
/// the universal [`crate::session_member::RELAY_FLOOR`] only when no rung fits. With the richest-first ladder
/// that is exactly (ADR-0001 §1):
///
/// 1. `Mesh` + WebRTC — `desired == Mesh`, webrtc enabled, all support mesh+webrtc.
/// 2. `Host` + WebRTC — `desired ∈ {Mesh, Host}`, webrtc enabled, all support host+webrtc.
/// 3. `Host` + Direct — `desired ∈ {Mesh, Host}`, direct enabled, all support
///    host+direct, and at least one electable host has a validated endpoint (LAN).
/// 4. `Relay` + Relay — the universal floor (always available).
///
/// So a `Mesh`-preferring room that cannot run mesh still falls back to a host
/// topology before the relay floor, instead of collapsing straight to relay.
///
/// `authority` is the room's explicitly designated authority player (e.g.
/// `Room::authority_player`); under `host` topology it is preferred as the host
/// when present in `members`. The `members` vector is consumed and moved into the
/// returned [`SessionPlanDecision`] (no clone).
#[must_use]
pub(crate) fn choose_session_plan(
    game_name: &str,
    authority: Option<PlayerId>,
    members: Vec<SessionMember>,
    cfg: &SessionConfig,
) -> SessionPlanDecision {
    let desired = desired_topology_for(game_name, cfg);

    let ActiveSessionPlan {
        topology,
        transport,
        host,
    } = crate::session_admission::finalize_session_plan(
        authority,
        members.as_slice(),
        desired,
        cfg.enable_direct,
        cfg.enable_webrtc,
    );

    SessionPlanDecision {
        generation: SessionGeneration::new_v4(),
        topology,
        transport,
        host,
        members,
    }
}

impl SessionPlanDecision {
    /// Whether the room resolved to the universal relay floor.
    ///
    /// Whether this decision is the relay floor. Finalization, Finalized-room
    /// joins, and reconnects serialize it as an explicit authoritative reset
    /// for v3 members. Equivalent to the
    /// transport being [`Transport::Relay`]: the floor is the only legal relay
    /// pairing ([`is_valid_pair`]).
    ///
    /// This is **not** the same gate as [`Self::uses_webrtc_signaling`]: a
    /// `Host + Direct` plan is non-relay (so it *does* receive a `SessionPlan`)
    /// yet is non-WebRTC (so it permits no `Signal`). The two gates'
    /// truth table over the four legal pairs is pinned by the
    /// `emission_gates_track_relay_topology_and_webrtc_transport` test.
    #[must_use]
    pub(crate) fn is_relay(&self) -> bool {
        self.topology == Topology::Relay
    }

    /// Whether this plan uses server-mediated WebRTC signaling.
    ///
    /// This is the gate for server-mediated `Signal` control traffic: it is true
    /// **iff** the chosen transport is [`Transport::WebRtc`]. A `Host + Direct`
    /// (LAN) plan is non-relay yet is not WebRTC. The truth table versus
    /// [`Self::is_relay`] is pinned by the
    /// `emission_gates_track_relay_topology_and_webrtc_transport` test.
    #[must_use]
    pub(crate) fn uses_webrtc_signaling(&self) -> bool {
        self.transport == Transport::WebRtc
    }

    /// Whether `member` negotiated everything required to participate in this
    /// plan's P2P pairing (v3 + this decision's (topology, transport) pair).
    /// Host election deliberately uses the stricter [`SessionMember::can_host`]
    /// predicate, because only a Direct host needs to expose an endpoint.
    ///
    /// Re-issued and late-join member lists can contain members that never
    /// negotiated the session's sticky pair. New seat-fills cannot: the
    /// admission gate (`joiner_supports_sticky_plan`, issue #421) rejects a
    /// joiner that cannot run the stored pair with
    /// `ROOM_SESSION_INCOMPATIBLE`, so a running session never splits its data
    /// path. What remains is an incumbent reconnecting with downgraded
    /// capabilities — a reconnect owns its seat and is never rejected. A
    /// WebRTC pair is doomed unless BOTH sides negotiated the transport —
    /// `handle_signal` rejects either direction and the wasted offers burn
    /// signal rate-limit budget — so `plan_for` still filters the peer
    /// list on both sides using the shared capability predicate.
    pub(crate) fn pairable(&self, member: &SessionMember) -> bool {
        member.supports_session(self.topology, self.transport)
    }

    /// Build the per-recipient [`SessionPlanPayload`] for `recipient`.
    ///
    /// `ice_servers` is the recipient's already-prepared ICE list (the operator's
    /// static `session.ice_servers` plus this recipient's freshly minted
    /// TURN-derived entries), built at the emit site because TURN credentials embed
    /// the recipient's id. It is empty for non-WebRTC plans (Host+Direct, Relay).
    ///
    /// The `fallback` is always [`Transport::Relay`] (the floor). The peer list
    /// always excludes the recipient itself, is **capability-filtered on both
    /// sides** ([`Self::pairable`]: a recipient that cannot run the session gets
    /// an empty list — truthful, it has no P2P peers and the relay floor is its
    /// data path, with `host` kept as elected, informational — and a capable
    /// recipient never sees a non-capable member listed), and is shaped by
    /// topology:
    ///
    /// - **Mesh:** every other pairable member; `initiate` follows the glare rule
    ///   ([`crate::session_member::local_initiates`]) so exactly one side of each pair offers.
    /// - **Host:** the host receives every pairable client (each
    ///   `initiate = false`); each pairable client receives only the host
    ///   (`initiate = true`). Clients never signal each other in a star topology.
    /// - **Relay:** an empty peer list for finalization, finalized membership
    ///   refreshes, and terminal host-loss resets.
    ///
    /// This is the single peer-list seam every emission path shares (finalize,
    /// host failover, endpoint refresh, finalized join, and reconnect), so the filter
    /// holds uniformly. At FINALIZE it is
    /// provably a no-op: [`choose_session_plan`] selects a non-relay pair only
    /// when [`crate::session_member::all_support`] holds, i.e. every member already satisfies the
    /// predicate.
    #[must_use]
    #[cfg(any(test, feature = "allocation-tracking"))]
    pub(crate) fn plan_for(
        &self,
        recipient: PlayerId,
        ice_servers: Vec<IceServer>,
    ) -> SessionPlanPayload {
        self.projection().plan_for_recipient(
            self.members
                .iter()
                .find(|member| member.player_id == recipient),
            ice_servers,
        )
    }

    /// Resolve the host and mesh peer capacity once for a complete publication.
    pub(super) fn projection(&self) -> SessionPlanProjection<'_> {
        SessionPlanProjection {
            decision: self,
            addressed_seats: Vec::new(),
            mesh_peer_capacity: if self.topology == Topology::Mesh {
                self.members
                    .iter()
                    .filter(|member| self.pairable(member))
                    .count()
                    .saturating_sub(1)
            } else {
                0
            },
            host: self
                .host
                .and_then(|host| self.members.iter().find(|member| member.player_id == host)),
        }
    }
}

/// Reuse the host and exact mesh peer capacity for a complete publication.
pub(super) struct SessionPlanProjection<'a> {
    decision: &'a SessionPlanDecision,
    addressed_seats: Vec<(AddressedBinaryPeer, GameDataEncoding)>,
    mesh_peer_capacity: usize,
    host: Option<&'a SessionMember>,
}

impl SessionPlanProjection<'_> {
    pub(super) fn with_addressed_seats(
        mut self,
        connections: &ConnectionManager,
        room_id: &RoomId,
    ) -> Self {
        self.addressed_seats = self
            .decision
            .members
            .iter()
            .filter_map(|member| {
                let player_id = member.player_id;
                let (format, epoch) = connections.addressed_plan_seat(&player_id, room_id)?;
                Some((AddressedBinaryPeer { player_id, epoch }, format))
            })
            .collect();
        self.addressed_seats
            .sort_unstable_by_key(|(seat, _)| seat.player_id);
        self.addressed_seats
            .dedup_by_key(|(seat, _)| seat.player_id);
        self
    }

    fn addressed_peers_for(&self, player_id: PlayerId) -> Option<Vec<AddressedBinaryPeer>> {
        let index = self
            .addressed_seats
            .binary_search_by_key(&player_id, |(seat, _)| seat.player_id)
            .ok()?;
        let format = self.addressed_seats.get(index)?.1;
        Some(
            self.addressed_seats
                .iter()
                .filter_map(|(seat, peer_format)| {
                    (seat.player_id != player_id && *peer_format == format).then_some(*seat)
                })
                .collect(),
        )
    }

    /// Build a plan for a member borrowed from this decision's roster.
    pub(super) fn plan_for_member(
        &self,
        recipient: &SessionMember,
        ice_servers: Vec<IceServer>,
    ) -> SessionPlanPayload {
        self.plan_for_recipient(Some(recipient), ice_servers)
    }

    /// Shape peer edges and preserve endpoint and ICE fields for one recipient.
    fn plan_for_recipient(
        &self,
        member: Option<&SessionMember>,
        ice_servers: Vec<IceServer>,
    ) -> SessionPlanPayload {
        let decision = self.decision;
        let peers = match member {
            None => Vec::new(),
            Some(member) if decision.pairable(member) => match decision.topology {
                Topology::Mesh => {
                    let mut peers = Vec::with_capacity(self.mesh_peer_capacity);
                    peers.extend(decision.members.iter().filter_map(|peer| {
                        crate::session_member::peer_initiate(
                            member,
                            peer,
                            decision.topology,
                            decision.transport,
                            decision.host,
                        )
                        .map(|initiate| SessionPeer {
                            player_id: peer.player_id,
                            player_name: peer.player_name.clone(),
                            is_authority: peer.is_authority,
                            initiate,
                        })
                    }));
                    peers
                }
                Topology::Host => self.host_peers_for(member),
                Topology::Relay => Vec::new(),
            },
            Some(_) => Vec::new(),
        };
        SessionPlanPayload {
            generation: decision.generation,
            topology: decision.topology,
            transport: decision.transport,
            host: decision.host,
            direct_endpoint: (decision.transport == Transport::Direct)
                .then(|| self.host.and_then(SessionMember::direct_endpoint))
                .flatten(),
            peers,
            ice_servers,
            fallback: Transport::Relay,
            addressed_binary_peers: member
                .and_then(|member| self.addressed_peers_for(member.player_id)),
        }
    }

    /// Build star edges with the already-resolved host.
    fn host_peers_for(&self, recipient: &SessionMember) -> Vec<SessionPeer> {
        let decision = self.decision;
        let Some(host) = decision.host else {
            return Vec::new();
        };
        let peer_for = |peer: &SessionMember| {
            crate::session_member::peer_initiate(
                recipient,
                peer,
                decision.topology,
                decision.transport,
                decision.host,
            )
            .map(|initiate| SessionPeer {
                player_id: peer.player_id,
                player_name: peer.player_name.clone(),
                is_authority: peer.player_id == host,
                initiate,
            })
        };
        if recipient.player_id == host {
            let mut peers = Vec::with_capacity(
                decision
                    .members
                    .iter()
                    .filter(|peer| peer.player_id != host && decision.pairable(peer))
                    .count(),
            );
            peers.extend(decision.members.iter().filter_map(peer_for));
            peers
        } else {
            self.host.and_then(peer_for).into_iter().collect()
        }
    }
}

/// The result of one session publication attempt.
#[derive(PartialEq, Eq)]
enum SessionPublication {
    Committed,
    /// The routed roster changed first. Nothing was stored or sent.
    RoutingChanged,
    Rejected,
}

/// Why one promotion attempt did not publish.
enum MeshPromotionRefusal {
    SourceClosed,
    RosterChanged,
    Refused(std::borrow::Cow<'static, str>, ErrorCode),
}

/// Why an incomplete promotion did not publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MeshPromotionError {
    /// The routed roster changed after the validation snapshot.
    RoutingChanged,
    /// A captured seat lost v3, Mesh, or WebRTC before the commit.
    Incompatible,
    /// The publication failed for a reason that a new attempt does not change.
    Failed,
}

impl EnhancedGameServer {
    /// Build the [`SessionMember`] input list for session selection from a room's
    /// player list, attaching each player's negotiated capabilities.
    ///
    /// Shared by finalize (which runs the ladder), finalized membership
    /// refreshes, Direct endpoint changes, and host failover.
    /// Membership refreshes rehydrate the stored decision over current members
    /// instead of re-running the ladder.
    ///
    /// Capability resolution is **local-node only**: [`Self::client_protocol`]
    /// returns the v2 / relay-only default for any id absent from this node's
    /// connection manager, so a member hosted on another node fails the v3 gate
    /// and downgrades the whole room to the relay floor. That is the safe failure
    /// direction (the v3 capability gate: never emit a v3 message to an
    /// unconfirmed peer; the relay floor always works) and is correct under the
    /// room-affinity model.
    /// Revisit when a single room can span nodes.
    #[cfg(any(test, feature = "allocation-tracking"))]
    pub(crate) fn session_members_from<'a>(
        &self,
        players: impl IntoIterator<Item = &'a PlayerInfo>,
    ) -> Vec<SessionMember> {
        players
            .into_iter()
            .map(|player| {
                SessionMember::from_player(
                    player,
                    self.session_capabilities(&player.id),
                    true,
                    true,
                )
            })
            .collect()
    }

    pub(super) fn session_capabilities(&self, player_id: &PlayerId) -> SessionCapabilities {
        crate::session_capability::resolve_connection_capabilities(
            self.connection_manager
                .project_protocol(player_id, |protocol| SessionCapabilities::from(protocol)),
        )
    }

    pub(super) fn session_members_from_selection(
        &self,
        players: impl IntoIterator<Item = crate::database::SessionPlayer>,
    ) -> Vec<SessionMember> {
        players
            .into_iter()
            .map(|player| {
                let protocol = self.session_capabilities(&player.id);
                SessionMember::from_session_player(player, protocol)
            })
            .collect()
    }

    /// The session state that each attempt of one start needs.
    pub(super) fn start_game_publisher(&self, room_id: RoomId) -> StartGamePublisher {
        StartGamePublisher {
            room_id,
            connection_manager: Arc::clone(&self.connection_manager),
            session_config: Arc::clone(&self.session_config),
            turn_config: Arc::clone(&self.turn_config),
            active_session_plans: Arc::clone(&self.active_session_plans),
            metrics: Arc::clone(&self.metrics),
            session_records: self.session_records(),
        }
    }
}

/// Makes one publication for each attempt of an explicit game start.
pub(super) struct StartGamePublisher {
    room_id: RoomId,
    connection_manager: Arc<ConnectionManager>,
    session_config: Arc<SessionConfig>,
    turn_config: Arc<crate::config::TurnConfig>,
    active_session_plans: Arc<dashmap::DashMap<RoomId, ActiveSessionPlan>>,
    metrics: Arc<crate::metrics::ServerMetrics>,
    session_records: Option<Arc<crate::session_records::SessionRecords>>,
}

impl StartGamePublisher {
    /// Build the complete, one-shot publication for an explicit game start.
    ///
    /// The room coordinator invokes this only after capturing its exact routed
    /// member snapshot. Every recipient gets `GameStarting` as phase zero; each
    /// v3 recipient gets its tailored `SessionPlan` as phase one, including an
    /// explicit Relay/Relay no-peer result. Sticky state and metrics are deferred until the database
    /// finalization compare-and-set wins under the final routing guard.
    pub(super) fn builder(&self) -> StartGamePublicationBuilder {
        let room_id = self.room_id;
        let connection_manager = Arc::clone(&self.connection_manager);
        let session_config = Arc::clone(&self.session_config);
        let turn_config = Arc::clone(&self.turn_config);
        let active_session_plans = Arc::clone(&self.active_session_plans);
        let metrics = Arc::clone(&self.metrics);
        let session_records = self.session_records.clone();

        Box::new(move |finalized, game_starting| {
            let mut members: Vec<SessionMember> = finalized
                .members
                .iter()
                .map(|player| {
                    let capabilities = crate::session_capability::resolve_connection_capabilities(
                        connection_manager.project_protocol(&player.id, |protocol| {
                            SessionCapabilities::from(protocol)
                        }),
                    );
                    SessionMember::from_finalized_player(player, capabilities, false)
                })
                .collect();
            let desired = desired_topology_for(&finalized.game_name, &session_config);
            if crate::session_member::direct_endpoint_decides(
                &members,
                desired,
                session_config.enable_direct,
                session_config.enable_webrtc,
            ) {
                let host = crate::session_member::elect_host(
                    finalized.authority_player,
                    members
                        .iter()
                        .zip(&finalized.members)
                        .filter_map(|(member, player)| {
                            player
                                .connection_info
                                .as_deref()
                                .and_then(DirectEndpoint::validated_parts)
                                .map(|_| member)
                        }),
                );
                if let Some((member, player)) = members
                    .iter_mut()
                    .zip(&finalized.members)
                    .find(|(member, _)| Some(member.player_id) == host)
                {
                    member.direct_endpoint = player
                        .connection_info
                        .as_deref()
                        .and_then(DirectEndpoint::from_connection_info);
                }
            }
            let mut decision = choose_session_plan(
                &finalized.game_name,
                finalized.authority_player,
                members,
                &session_config,
            );
            let relay_floor = decision.is_relay();
            if !relay_floor {
                for (member, player) in decision.members.iter_mut().zip(&finalized.members) {
                    member.player_name = player.name.clone();
                }
            }
            let emits_v3_plan = decision.members.iter().any(SessionMember::supports_v3);
            // Wall clock (durable record): TURN credentials carry absolute
            // expiry instants the client sees; capture once per emission.
            let now_unix = decision
                .uses_webrtc_signaling()
                .then(|| jiff::Timestamp::now().as_second());
            let projection = decision
                .projection()
                .with_addressed_seats(&connection_manager, &room_id);
            let mut turn_credentials_issued = 0u64;
            let recipient_messages = decision
                .members
                .iter()
                .map(|member| {
                    let supports_v3 = member.supports_v3();
                    let followup = if supports_v3 {
                        let (ice_servers, minted) = now_unix.map_or_else(
                            || (Vec::new(), 0),
                            |now| {
                                compose_ice_servers_for(
                                    &session_config,
                                    &turn_config,
                                    member.player_id,
                                    now,
                                )
                            },
                        );
                        turn_credentials_issued = turn_credentials_issued.saturating_add(minted);
                        Some(Arc::new(ServerMessage::SessionPlan(Box::new(
                            projection.plan_for_member(member, ice_servers),
                        ))))
                    } else {
                        None
                    };
                    RoomRecipientMessages::with_followup(
                        member.player_id,
                        Arc::clone(&game_starting),
                        followup,
                    )
                })
                .collect();

            let active = ActiveSessionPlan {
                topology: decision.topology,
                transport: decision.transport,
                host: decision.host,
            };
            StartGamePublication {
                recipient_messages,
                after_game_starting: Box::new(move || {
                    metrics.record_topology_selected(active.topology);
                    metrics.record_transport_selected(active.transport);
                    if relay_floor {
                        active_session_plans.remove(&room_id);
                        tracing::debug!(%room_id, "Room finalized to an explicit v3 relay-floor plan");
                    } else {
                        active_session_plans.insert(room_id, active);
                    }
                    if emits_v3_plan {
                        metrics.increment_session_plans_emitted();
                        metrics.add_turn_credentials_issued(turn_credentials_issued);
                        // Per-session attribution (issue #766), mirroring the
                        // server-wide counter at the same seam.
                        if let Some(records) = session_records.as_deref() {
                            records.record_turn_credentials(&room_id, turn_credentials_issued);
                        }
                        tracing::info!(
                            %room_id,
                            topology = ?active.topology,
                            transport = ?active.transport,
                            "Computed v3 session plan"
                        );
                    }
                }),
            }
        })
    }
}

impl EnhancedGameServer {
    /// Isolated session-plan emission harness retained for policy unit tests.
    /// Production finalization uses [`StartGamePublisher::builder`] so
    /// plan state and delivery cannot split from `GameStarting`.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) async fn emit_session_plan(&self, room_id: &RoomId, finalized: &FinalizedRoom) {
        let members = self.session_members_from(&finalized.members);

        let decision = choose_session_plan(
            &finalized.game_name,
            finalized.authority_player,
            members,
            &self.session_config,
        );

        // Record the per-finalized-room topology/transport selection here once;
        // relay-resolved rooms pick Relay/Relay. This is the
        // sole counting site for selection: late join/reconnect and departure
        // re-planning rehydrate the STORED decision instead of re-running
        // `choose_session_plan`, so they can never double-count a room.
        self.metrics.record_topology_selected(decision.topology);
        self.metrics.record_transport_selected(decision.transport);

        // Relay is an explicit v3 no-peer plan but has no sticky entry. Remove
        // any stale stored decision so the map cannot describe a session the
        // room is no longer running.
        if decision.is_relay() {
            self.active_session_plans.remove(room_id);
        } else {
            // Record the sticky decision the room now runs: consulted instead
            // of recomputing on later membership changes.
            self.active_session_plans.insert(
                *room_id,
                ActiveSessionPlan {
                    topology: decision.topology,
                    transport: decision.transport,
                    host: decision.host,
                },
            );
        }

        tracing::info!(
            %room_id,
            topology = ?decision.topology,
            transport = ?decision.transport,
            "Computed v3 session plan"
        );

        // Count one finalization plan event when at least one v3 recipient sees
        // it. Per-recipient frames remain one logical plan publication.
        if decision.members.iter().any(SessionMember::supports_v3) {
            self.metrics.increment_session_plans_emitted();
        }

        let turn_credentials_issued = self.send_session_plans_to_members(room_id, &decision).await;
        self.metrics
            .add_turn_credentials_issued(turn_credentials_issued);
        if let Some(records) = self.session_records() {
            records.record_turn_credentials(room_id, turn_credentials_issued);
        }
    }

    /// Copy a room's stored active session decision out of the map.
    ///
    /// Returns a copied value — never a `DashMap` guard — so callers can freely
    /// `.await` afterwards without risking a shard-lock deadlock.
    pub(crate) fn active_session_plan(&self, room_id: &RoomId) -> Option<ActiveSessionPlan> {
        self.active_session_plans
            .get(room_id)
            .map(|entry| *entry.value())
    }

    /// Drop a room's stored session decision (the room was removed/cleaned up).
    pub(crate) fn clear_active_session_plan(&self, room_id: &RoomId) {
        self.active_session_plans.remove(room_id);
    }

    /// Drop stored session decisions whose room no longer exists in storage.
    ///
    /// Safety net for room-removal paths that don't report per-room ids (e.g.
    /// `cleanup_expired_rooms` returns only counts), run from the maintenance
    /// cleanup task. Room ids are unique UUIDs, so removing an entry for a
    /// nonexistent room can never collide with a future room. Returns the
    /// number of entries removed.
    pub(crate) async fn prune_active_session_plans(&self) -> usize {
        // Snapshot the keys first: never hold a DashMap entry/iterator guard
        // across the `.await`s below.
        let mut room_ids: Vec<RoomId> = self
            .active_session_plans
            .iter()
            .map(|entry| *entry.key())
            .collect();
        if room_ids.is_empty() {
            return 0;
        }
        if let Err(error) = self.database.retain_missing_room_ids(&mut room_ids).await {
            tracing::warn!(%error, "Failed to check rooms while pruning active session plans");
            return 0;
        }
        let mut removed = 0usize;
        for room_id in room_ids {
            if self.active_session_plans.remove(&room_id).is_some() {
                removed = removed.saturating_add(1);
            }
        }
        removed
    }

    /// Mid-session re-planning hook, called from `leave_room` AFTER the
    /// `PlayerLeft` broadcast (for both explicit `LeaveRoom` and disconnects —
    /// `leave_room` is the single choke point) and only when the player was
    /// actually removed.
    ///
    /// Topology and transport are **sticky for the session lifetime**: even
    /// though the capability intersection can only widen when members depart,
    /// the plan is never upgraded mid-session (a data-path migration mid-game
    /// would disrupt gameplay for zero correctness gain — the ladder runs once
    /// at finalize). Only a departure that invalidates a plan *parameter* — a
    /// `host`-topology session whose stored host is **invalid**
    /// ([`ActiveSessionPlan::host_invalid`]: no longer a member, or seated but
    /// no longer capable of the session after a capability-downgrading
    /// reconnect) — triggers a re-emission, via the shared
    /// [`Self::replan_host_session`] (execution-aware re-election + fresh
    /// per-recipient `SessionPlan`s, same topology and transport). The trigger
    /// is deliberately "the stored host is invalid", not "the departed player
    /// was the host": the hook runs after removal, so a departing host is
    /// naturally missing, and the broader gate also self-heals a wedged entry
    /// whose host was already gone or downgraded (an insert-after-departure
    /// race at finalize, concurrent host + candidate departures, an earlier
    /// hook skipped by a transient storage error, or a reconnect that shrank
    /// the host's negotiated capabilities). Failed checks and publications remain
    /// queued for the next maintenance sweep, without requiring another departure.
    /// Any other departure changes no plan parameter, so nothing is re-emitted —
    /// `PlayerLeft` already tells peers to prune the departed member.
    ///
    /// Concurrency: one shared room-mutation guard is intentionally held across
    /// the awaited storage refresh, host election, sticky-plan replacement, and
    /// exact-membership deliveries. Same-node departures and membership
    /// publication therefore serialize; each emitted plan is computed from the
    /// refreshed routed-member snapshot. No `DashMap` entry guard is held across
    /// an `.await`.
    pub(crate) async fn handle_session_member_departure(
        &self,
        room_id: &RoomId,
        departed: &PlayerId,
    ) {
        // Membership publishers use this same local gate. Keep the routed
        // snapshot stable through host election, stored-plan replacement, and
        // all exact-membership deliveries so a pending join/reconnect cannot
        // wedge the plan on a host that nobody was told about.
        let revision = self.queue_session_member_departure(room_id, departed);
        let room_event_guard = self
            .message_coordinator
            .lock_room_event_mutation(room_id)
            .await;

        if self
            .repair_session_after_departure(room_id, departed, room_event_guard)
            .await
        {
            self.pending_session_replans
                .remove_if(room_id, |_, pending| pending.revision == revision);
        }
    }

    /// Retain departure recovery until current room state is reconciled.
    pub(super) fn queue_session_member_departure(
        &self,
        room_id: &RoomId,
        departed: &PlayerId,
    ) -> uuid::Uuid {
        let revision = uuid::Uuid::new_v4();
        self.pending_session_replans.insert(
            *room_id,
            PendingSessionReplan {
                departed: *departed,
                revision,
            },
        );
        revision
    }

    /// Retain admitted recovery across bounded observation waits and caller cancellation.
    pub(crate) async fn retry_pending_session_replans(self: &Arc<Self>) {
        let candidates = self
            .pending_session_replans
            .iter()
            .map(|entry| (*entry.key(), PlayerId::nil()))
            .collect();
        self.session_repair_workers
            .run(
                candidates,
                super::maintenance_workers::MaintenanceWorkers::deadline(),
                Some(self.shutdown_drain_receiver()),
                |(room, _)| {
                    let server = Arc::clone(self);
                    async move { server.retry_pending_session_replan(room).await }
                },
            )
            .await;
    }

    /// Admit one room briefly, then keep its current repair owned until completion.
    async fn retry_pending_session_replan(&self, room: RoomId) -> bool {
        let Ok(guard) = tokio::time::timeout(
            SESSION_REPAIR_ADMISSION_WAIT,
            self.message_coordinator.lock_room_event_mutation(&room),
        )
        .await
        else {
            return false;
        };
        let Some(pending) = self.pending_session_replans.get(&room).map(|entry| *entry) else {
            return false;
        };
        if self
            .repair_session_after_departure(&room, &pending.departed, guard)
            .await
        {
            return self
                .pending_session_replans
                .remove_if(&room, |_, current| current.revision == pending.revision)
                .is_some();
        }
        false
    }

    /// Revalidate one departure and report whether its repair obligation is resolved.
    async fn repair_session_after_departure(
        &self,
        room_id: &RoomId,
        departed: &PlayerId,
        room_event_guard: RoomEventMutationGuard,
    ) -> bool {
        // No stored decision ⇒ the room runs the relay floor (or pre-dates v3):
        // pure v2 semantics, `PlayerLeft` suffices.
        let Some(stored) = self.active_session_plan(room_id) else {
            return true;
        };

        if stored.topology == Topology::Mesh {
            match self
                .database
                .get_room_session_lifecycle_snapshot(room_id)
                .await
            {
                Ok(None) => {
                    self.active_session_plans.remove(room_id);
                }
                Ok(Some(room))
                    if room.lobby_state == LobbyState::Finalized && !room.has_players =>
                {
                    self.active_session_plans.remove(room_id);
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    tracing::warn!(%room_id, %departed, %error, "Failed to fetch room for departure re-planning");
                    return false;
                }
            }
            return true;
        }

        if let Some(host_id) = stored.host.filter(|host| host != departed) {
            match self
                .database
                .get_room_session_host_readiness_snapshot(
                    room_id,
                    &host_id,
                    stored.transport == Transport::Direct,
                )
                .await
            {
                Ok(Some(snapshot)) if snapshot.lobby_state == LobbyState::Finalized => {
                    if snapshot.host_present
                        && crate::session_capability::supports_session(
                            self.session_capabilities(&host_id),
                            stored.topology,
                            stored.transport,
                        )
                        && (stored.transport != Transport::Direct || snapshot.direct_endpoint_ready)
                    {
                        match self
                            .message_coordinator
                            .routed_player_pair(room_id, &host_id, &host_id)
                            .await
                        {
                            Ok(None | Some([true, true])) => return true,
                            Ok(Some(_)) => {}
                            Err(error) => {
                                tracing::warn!(%room_id, %departed, %error, "Failed to resolve host routing for departure re-planning");
                                return false;
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%room_id, %departed, %error, "Failed to fetch host for departure re-planning");
                    return false;
                }
            }
        }

        let room = match self
            .database
            .get_room_session_selection_snapshot_for_transport(
                room_id,
                stored.transport == Transport::Direct,
            )
            .await
        {
            Ok(Some(room)) => room,
            Ok(None) => {
                // The room itself is gone; drop the stale decision.
                self.active_session_plans.remove(room_id);
                return true;
            }
            Err(err) => {
                tracing::warn!(
                    %room_id,
                    %departed,
                    error = %err,
                    "Failed to fetch room for departure re-planning"
                );
                return false;
            }
        };

        // A stored decision exists only for a finalized session; anything else
        // is anomalous and there is no live session to re-plan.
        if room.lobby_state != LobbyState::Finalized {
            return true;
        }

        let routed_player_ids = match self.message_coordinator.routed_player_ids(room_id).await {
            Ok(ids) => ids.map(sorted_routed_player_ids),
            Err(error) => {
                tracing::warn!(
                    %room_id,
                    %departed,
                    %error,
                    "Failed to resolve published room membership for departure re-planning"
                );
                return false;
            }
        };
        let stored_players_empty = room.players.is_empty();
        let members =
            self.session_members_from_selection(room.players.into_iter().filter(|member| {
                routed_player_ids
                    .as_ref()
                    .is_none_or(|routed| routed.binary_search(&member.id).is_ok())
            }));

        // Last published member left. Storage may still hold an admitted
        // member whose route has not committed yet — a failed finalized
        // publication spawns its teardown after releasing this guard, and a
        // join/reconnect transaction commits its route on its own pass. Keep
        // the sticky decision so that member's committed route repairs this
        // session instead of downgrading the whole generation to the relay
        // floor; the maintenance prune drops the entry if the room itself is
        // removed first.
        if members.is_empty() {
            if stored_players_empty {
                self.active_session_plans.remove(room_id);
            }
            return true;
        }

        // Sticky topology/transport: only an invalid *host* invalidates a plan
        // parameter. Mesh departures, and host-topology departures that leave
        // a still-capable stored host in place, re-emit nothing.
        if !stored.host_invalid(&members) {
            return true;
        }

        tracing::info!(
            %room_id,
            %departed,
            stored_host = ?stored.host,
            "Active session host is missing or incapable after a departure; re-electing"
        );

        // Boxed: only a room with a live peer-to-peer host session gets here, and
        // inline this step would size every departure's future, including each
        // disconnect's unregister task (#2019).
        Box::pin(self.replan_host_session(
            room_id,
            stored,
            room.authority_player,
            members,
            room_event_guard,
        ))
        .await
    }

    /// Re-elect the host of a stored `host`-topology session over `members`
    /// (the room's current members with their negotiated capabilities, from
    /// [`Self::session_members_from`]) and re-emit a fresh per-recipient
    /// `SessionPlan` to every member — same sticky topology/transport, new
    /// `host`, fresh per-recipient ICE for WebRTC. Departures use this owned
    /// transaction; finalized additions use [`membership_session_decision`] to
    /// fold the same repair into their lifecycle publication.
    ///
    /// Election is **execution-aware**: only members that negotiated v3 AND
    /// the stored sticky (topology, transport) pair are electable, and Direct
    /// candidates must expose a validated endpoint. A weaker member can
    /// legitimately sit in a finalized room (an incumbent reconnecting with
    /// downgraded capabilities keeps its seat; new seat-fills are gated by
    /// [`joiner_supports_sticky_plan`]) and can even hold authority (plain v2
    /// `RequestAuthority` has no version gate), but it must never be named host
    /// of a session it cannot run — the v3 members would receive a failover
    /// plan naming a host that cannot anchor the selected transport.
    /// [`crate::session_member::elect_eligible_host`] applies the capability and Direct endpoint gates
    /// before authority preference. Finalize-time [`choose_session_plan`] uses
    /// the same gate because `all_support` does not require Direct endpoints.
    ///
    /// If **no** member qualifies, the session ends: the exact publication
    /// removes its stored entry and sends every remaining v3 member an
    /// explicit Relay/Relay reset. The reset clears all connection obligations
    /// with a fresh generation and does not move `session_replans_emitted`.
    ///
    /// Otherwise the stored entry is rewritten in the exact publication hook,
    /// one
    /// `session_replans_emitted` event is counted, and every current member is
    /// best-effort delivered its tailored plan — v3-gated per recipient, so a
    /// v3 relay-only member still receives the plan describing the session
    /// while v2 members receive nothing. Peer lists are capability-filtered on
    /// both sides in `SessionPlanDecision::plan_for`: a member that did not
    /// negotiate the sticky pair gets an **empty** `peers` list (`fallback:
    /// relay` is its data path) and is never listed in capable members' plans
    /// on both sides. A re-elected host of a 1-member room is fine (a star of one with
    /// an empty peer list; a future late-join re-pairs).
    pub(super) async fn replan_host_session(
        &self,
        room_id: &RoomId,
        stored: ActiveSessionPlan,
        authority: Option<PlayerId>,
        members: Vec<SessionMember>,
        room_event_guard: RoomEventMutationGuard,
    ) -> bool {
        self.publish_host_session(room_id, stored, authority, members, room_event_guard, None)
            .await
            == SessionPublication::Committed
    }

    /// Preserve duplicate endpoint writes and publish changed endpoints against exact routing.
    ///
    /// `Err` returns the metadata: the roster changed first, so nothing was stored
    /// or sent, and the caller can try again.
    pub(super) async fn prepare_direct_endpoint_refresh(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        connection_info: ConnectionInfo,
        stored: ActiveSessionPlan,
        room_event_guard: RoomEventMutationGuard,
        source_close: &ConnectionCloseSignal,
    ) -> Result<bool, ConnectionInfo> {
        if let Some((host, port)) = DirectEndpoint::validated_parts(&connection_info) {
            match source_close
                .while_open(
                    self.database
                        .player_direct_endpoint_matches(room_id, player_id, host, port),
                )
                .await
            {
                Some(Ok(true)) => {
                    return Ok(self
                        .store_routed_connection_info(
                            room_id,
                            player_id,
                            connection_info,
                            source_close,
                        )
                        .await);
                }
                Some(Ok(false)) => {}
                Some(Err(_)) | None => return Ok(false),
            }
        }
        let host_remains_eligible = stored.host == Some(*player_id)
            && DirectEndpoint::validated_parts(&connection_info).is_some()
            && crate::session_capability::supports_session(
                self.session_capabilities(player_id),
                stored.topology,
                stored.transport,
            );
        let Some(Ok(Some(mut room))) = source_close
            .while_open(
                self.database
                    .get_room_session_selection_snapshot_for_transport(
                        room_id,
                        !host_remains_eligible,
                    ),
            )
            .await
        else {
            return Ok(false);
        };
        if room.lobby_state != LobbyState::Finalized {
            return Ok(self
                .store_routed_connection_info(room_id, player_id, connection_info, source_close)
                .await);
        }
        let Some(host) = room
            .players
            .iter_mut()
            .find(|player| player.id == *player_id)
        else {
            return Ok(false);
        };
        host.direct_endpoint = DirectEndpoint::from_connection_info(&connection_info);
        let Some(Ok(routed)) = source_close
            .while_open(self.message_coordinator.routed_player_ids(room_id))
            .await
        else {
            return Ok(false);
        };
        let routed = routed.map(sorted_routed_player_ids);
        if routed
            .as_ref()
            .is_some_and(|ids| ids.binary_search(player_id).is_err())
        {
            return Ok(false);
        }
        let members =
            self.session_members_from_selection(room.players.into_iter().filter(|member| {
                routed
                    .as_ref()
                    .is_none_or(|ids| ids.binary_search(&member.id).is_ok())
            }));
        if source_close.requested_reason().is_some() {
            return Ok(false);
        }
        // Once admitted, the owned publication completes its stored update
        // and plan in room order, even if the source closes during delivery.
        match self
            .publish_host_session(
                room_id,
                stored,
                room.authority_player,
                members,
                room_event_guard,
                Some((*player_id, connection_info.clone())),
            )
            .await
        {
            SessionPublication::Committed => Ok(true),
            SessionPublication::RoutingChanged => Err(connection_info),
            SessionPublication::Rejected => Ok(false),
        }
    }

    /// Keep the sender routed until an ordinary metadata write returns from storage.
    async fn store_routed_connection_info(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        connection_info: ConnectionInfo,
        source_close: &ConnectionCloseSignal,
    ) -> bool {
        let Some(Ok(route)) = source_close
            .while_open(
                self.message_coordinator
                    .lease_room_member_route(room_id, player_id),
            )
            .await
        else {
            return false;
        };
        if route.is_routed == Some(false) || source_close.requested_reason().is_some() {
            return false;
        }
        self.database
            .update_player_connection_info(room_id, player_id, connection_info)
            .await
            .unwrap_or(false)
    }

    async fn publish_host_session(
        &self,
        room_id: &RoomId,
        stored: ActiveSessionPlan,
        authority: Option<PlayerId>,
        members: Vec<SessionMember>,
        room_event_guard: RoomEventMutationGuard,
        metadata_update: Option<(PlayerId, ConnectionInfo)>,
    ) -> SessionPublication {
        let resolved = membership_session_decision(Some(stored), authority, members);
        self.publish_resolved_session(
            room_id,
            resolved.decision,
            resolved.active_plan_update,
            resolved.is_replan,
            room_event_guard,
            metadata_update,
            None,
        )
        .await
    }

    /// Publish one already-resolved per-recipient session plan under the room
    /// event guard. `active_plan_update` is the exact sticky-state change to
    /// commit with the frames; `is_replan` counts one mid-session re-plan event;
    /// `revalidate` runs inside the exact-membership transaction so a concurrent
    /// capability change can reject the publication before any frame or state.
    async fn publish_resolved_session(
        &self,
        room_id: &RoomId,
        decision: SessionPlanDecision,
        active_plan_update: Option<Option<ActiveSessionPlan>>,
        is_replan: bool,
        room_event_guard: RoomEventMutationGuard,
        metadata_update: Option<(PlayerId, ConnectionInfo)>,
        revalidate: Option<Box<dyn FnOnce() -> bool + Send>>,
    ) -> SessionPublication {
        tracing::info!(
            %room_id,
            host = ?decision.host,
            topology = ?decision.topology,
            transport = ?decision.transport,
            "Publishing the session plan"
        );

        self.observe_mixed_path_members(room_id, &decision);
        // Wall clock (durable record): TURN credentials carry absolute
        // expiry instants the client sees; capture once per emission.
        let now_unix = decision
            .uses_webrtc_signaling()
            .then(|| jiff::Timestamp::now().as_second());
        let projection = decision
            .projection()
            .with_addressed_seats(&self.connection_manager, room_id);
        let mut turn_credentials_issued = 0_u64;
        let recipient_messages: Vec<_> = decision
            .members
            .iter()
            .map(|member| {
                let messages = self
                    .build_session_plan_message_for_member(&projection, member, now_unix)
                    .map(|(message, minted)| {
                        turn_credentials_issued = turn_credentials_issued.saturating_add(minted);
                        vec![message]
                    })
                    .unwrap_or_default();
                RoomRecipientMessages::in_order(member.player_id, messages)
            })
            .collect();
        // Pure v2 survivors cannot receive the reset. There is no wire
        // publication to commit, so end the stored session under this gate.
        if recipient_messages
            .iter()
            .all(|batch| batch.messages.is_empty())
        {
            if metadata_update.is_some() {
                return SessionPublication::Rejected;
            }
            if active_plan_update == Some(None) {
                self.active_session_plans.remove(room_id);
            }
            return SessionPublication::Committed;
        }
        let expected_members: Vec<_> = decision
            .members
            .iter()
            .map(|member| member.player_id)
            .collect();

        let room_id = *room_id;
        let coordinator_for_job = Arc::clone(&self.message_coordinator);
        let active_session_plans = Arc::clone(&self.active_session_plans);
        let metrics_for_commit = Arc::clone(&self.metrics);
        let metrics_after_phase = Arc::clone(&self.metrics);
        let session_records = self.session_records();
        let database = Arc::clone(&self.database);
        let completion = self.message_coordinator.enqueue_room_event(
            room_event_guard,
            Box::new(move || {
                Box::pin(async move {
                    let outcome = coordinator_for_job
                        .commit_room_messages_if_members_with_hook(
                            &room_id,
                            &expected_members,
                            recipient_messages,
                            vec![],
                            Box::new(move || {
                                Box::pin(async move {
                                    if let Some(revalidate) = revalidate {
                                        if !revalidate() {
                                            return Ok(false);
                                        }
                                    }
                                    if let Some((player_id, info)) = metadata_update {
                                        if !database.update_player_connection_info(&room_id, &player_id, info).await? {
                                            return Ok(false);
                                        }
                                    }
                                    if let Some(updated) = active_plan_update {
                                        if let Some(plan) = updated {
                                            active_session_plans.insert(room_id, plan);
                                        } else {
                                            active_session_plans.remove(&room_id);
                                        }
                                    }
                                    if is_replan {
                                        metrics_for_commit.increment_session_replans_emitted();
                                    }
                                    Ok(true)
                                })
                            }),
                            Box::new(move |_failed_phase_zero| {
                                metrics_after_phase
                                    .add_turn_credentials_issued(turn_credentials_issued);
                                // Per-session attribution (issue #766),
                                // mirroring the server-wide counter at the
                                // same publication-failure seam.
                                if let Some(records) = session_records.as_deref() {
                                    records.record_turn_credentials(
                                        &room_id,
                                        turn_credentials_issued,
                                    );
                                }
                                true
                            }),
                        )
                        .await?;
                    match outcome {
                        RoomMessageTransactionOutcome::Committed => Ok(true),
                        RoomMessageTransactionOutcome::CommittedDegraded { failed_frames } => {
                            tracing::warn!(
                                %room_id,
                                failed_frames,
                                "Session plan committed with degraded frame delivery"
                            );
                            Ok(true)
                        }
                        RoomMessageTransactionOutcome::RoutingChanged => {
                            tracing::debug!(%room_id, "Session plan canceled after routing changed");
                            Err(RosterChanged.into())
                        }
                        RoomMessageTransactionOutcome::HookRejected => Ok(false),
                    }
                })
            }),
        );
        match completion.await {
            Ok(true) => SessionPublication::Committed,
            Ok(false) => SessionPublication::Rejected,
            Err(error) if error.is::<RosterChanged>() => SessionPublication::RoutingChanged,
            Err(error) => {
                tracing::warn!(%room_id, %error, "Session plan publication failed");
                SessionPublication::Rejected
            }
        }
    }

    /// Handle a `PromoteToMesh` room operation (v3 only, issue #1889).
    ///
    /// Any routed seated member may request the promotion. The handler keeps the
    /// source lifecycle, room event gate, and exact roster snapshot through one
    /// publication. Validation refusals leave the relay session untouched.
    pub(super) async fn handle_promote_to_mesh_from_lifecycle(
        self: &Arc<Self>,
        player_id: &PlayerId,
        operation_id: RoomOperationId,
        source_lifecycle: Option<Arc<ClientLifecycle>>,
    ) {
        let routed = source_lifecycle.is_some();
        let Some(lifecycle) =
            source_lifecycle.or_else(|| self.connection_manager.client_lifecycle(player_id))
        else {
            return;
        };
        let Some(close) = self
            .connection_manager
            .close_signal_for_lifecycle(player_id, &lifecycle)
        else {
            return;
        };
        let server = Arc::clone(self);
        let player_id = *player_id;
        let task_close = close.clone();
        let task = tokio::spawn(async move {
            server
                .promote_to_mesh_owned(player_id, operation_id, lifecycle, task_close, routed)
                .await;
        });
        if let Some(Err(error)) = close.while_open(task).await {
            tracing::error!(%player_id, %error, "Mesh promotion transaction failed");
        }
    }

    /// Promote the requester's room, again after each roster change, and answer.
    async fn promote_to_mesh_owned(
        &self,
        player_id: PlayerId,
        operation_id: RoomOperationId,
        lifecycle: Arc<ClientLifecycle>,
        close: ConnectionCloseSignal,
        refresh_activity_on_accept: bool,
    ) {
        let Some(lifecycle_guard) = close.while_open(lifecycle.lock()).await else {
            return;
        };
        if lifecycle.player_id() != player_id
            || !self
                .connection_manager
                .lifecycle_matches(&player_id, &lifecycle)
        {
            return;
        }

        let mut retry = RosterRetry::new();
        let result = loop {
            let result = self.try_promote_to_mesh(&player_id, &close).await;
            if !matches!(result, Err(MeshPromotionRefusal::RosterChanged))
                || !retry.wait(&close).await
            {
                break result;
            }
        };
        let (reason, error_code) = match result {
            Ok(generation) => {
                if refresh_activity_on_accept {
                    self.refresh_client_activity_while_open(&player_id, Some(&close))
                        .await;
                }
                let message = ServerMessage::RoomOperationResult {
                    operation_id,
                    result: Box::new(RoomOperationResult::SessionPromoted { generation }),
                };
                if let Err(error) = self
                    .send_room_setting_reply(&player_id, &close, message, lifecycle_guard)
                    .await
                {
                    tracing::warn!(%player_id, %error, "Mesh promotion reply delivery failed");
                }
                return;
            }
            Err(MeshPromotionRefusal::SourceClosed) => return,
            Err(MeshPromotionRefusal::RosterChanged) => (
                "The room roster changed before the mesh plan published; retry".into(),
                ErrorCode::InvalidRoomState,
            ),
            Err(MeshPromotionRefusal::Refused(reason, error_code)) => (reason, error_code),
        };
        self.fail_mesh_promotion(
            &player_id,
            operation_id,
            &close,
            reason,
            error_code,
            lifecycle_guard,
        )
        .await;
    }

    /// Validate and publish one relay-to-mesh transition under the room gate.
    async fn try_promote_to_mesh(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
    ) -> Result<SessionGeneration, MeshPromotionRefusal> {
        use MeshPromotionRefusal::{Refused, SourceClosed};

        let room_id = close
            .while_open(self.get_client_room(player_id))
            .await
            .ok_or(SourceClosed)?
            .ok_or(Refused(
                "Not currently in a room".into(),
                ErrorCode::NotInRoom,
            ))?;
        // Admission and publication share one room-event ordering.
        let room_event_guard = close
            .while_open(self.message_coordinator.lock_room_event_mutation(&room_id))
            .await
            .ok_or(SourceClosed)?;
        let room = close
            .while_open(
                self.database
                    .get_room_session_selection_snapshot_for_transport(&room_id, false),
            )
            .await
            .ok_or(SourceClosed)?
            .map_err(|error| {
                tracing::error!(%player_id, %room_id, %error, "Mesh promotion failed to load room");
                Refused("Failed to load room".into(), ErrorCode::StorageError)
            })?
            .ok_or(Refused(
                "Room no longer exists".into(),
                ErrorCode::RoomNotFound,
            ))?;
        if room.lobby_state != LobbyState::Finalized {
            return Err(Refused(
                "The room must be finalized before it can be promoted".into(),
                ErrorCode::InvalidRoomState,
            ));
        }
        let game_name = close
            .while_open(self.database.get_room_start_snapshot(&room_id))
            .await
            .ok_or(SourceClosed)?
            .map_err(|error| {
                tracing::error!(%player_id, %room_id, %error, "Mesh promotion failed to load game identity");
                Refused("Failed to load room".into(), ErrorCode::StorageError)
            })?
            .ok_or(Refused(
                "Room no longer exists".into(),
                ErrorCode::RoomNotFound,
            ))?
            .game_name;
        if self
            .active_session_plan(&room_id)
            .is_some_and(|plan| plan.topology != Topology::Relay)
        {
            return Err(Refused(
                "The room already runs a peer-to-peer session".into(),
                ErrorCode::InvalidRoomState,
            ));
        }
        if desired_topology_for(&game_name, &self.session_config) != Topology::Mesh {
            return Err(Refused(
                "This game's session ceiling does not allow mesh".into(),
                ErrorCode::InvalidRoomState,
            ));
        }
        if !self.session_config.enable_webrtc {
            return Err(Refused(
                "WebRTC is disabled for this server".into(),
                ErrorCode::UnsupportedTransport,
            ));
        }

        let routed = close
            .while_open(self.message_coordinator.routed_player_ids(&room_id))
            .await
            .ok_or(SourceClosed)?
            .map_err(|error| {
                tracing::warn!(%player_id, %room_id, %error, "Mesh promotion failed to resolve routing");
                Refused(
                    "Failed to verify the published room roster".into(),
                    ErrorCode::InternalError,
                )
            })?
            .map(sorted_routed_player_ids);
        let members =
            self.session_members_from_selection(room.players.into_iter().filter(|member| {
                routed
                    .as_ref()
                    .is_none_or(|ids| ids.binary_search(&member.id).is_ok())
            }));
        if !members.iter().any(|member| member.player_id == *player_id) {
            return Err(Refused(
                "Not currently routed in the room".into(),
                ErrorCode::NotInRoom,
            ));
        }
        let incompatible: Vec<&str> = members
            .iter()
            .filter(|member| !member.supports_session(Topology::Mesh, Transport::WebRtc))
            .map(|member| member.player_name.as_str())
            .collect();
        if !incompatible.is_empty() {
            return Err(Refused(
                format!(
                    "Every seated player must support mesh over WebRTC; incompatible: {}",
                    incompatible.join(", ")
                )
                .into(),
                ErrorCode::RoomSessionIncompatible,
            ));
        }

        self.publish_mesh_promotion(&room_id, members, room_event_guard)
            .await
            .map_err(|error| match error {
                MeshPromotionError::Incompatible => Refused(
                    "Every routed seat must still support mesh over WebRTC".into(),
                    ErrorCode::RoomSessionIncompatible,
                ),
                MeshPromotionError::Failed => Refused(
                    "Failed to publish the mesh plan".into(),
                    ErrorCode::InternalError,
                ),
                MeshPromotionError::RoutingChanged => MeshPromotionRefusal::RosterChanged,
            })
    }

    /// Publish a fresh Mesh + WebRTC generation and store it as the sticky plan.
    pub(super) async fn publish_mesh_promotion(
        &self,
        room_id: &RoomId,
        members: Vec<SessionMember>,
        room_event_guard: RoomEventMutationGuard,
    ) -> Result<SessionGeneration, MeshPromotionError> {
        let generation = SessionGeneration::new_v4();
        let member_ids: Vec<PlayerId> = members.iter().map(|member| member.player_id).collect();
        let connection_manager = Arc::clone(&self.connection_manager);
        let incompatible = Arc::new(AtomicBool::new(false));
        let incompatible_for_hook = Arc::clone(&incompatible);
        let revalidate = Box::new(move || {
            let capable = member_ids.iter().all(|player_id| {
                connection_manager
                    .project_protocol(player_id, |protocol| {
                        crate::session_capability::supports_session(
                            SessionCapabilities::from(protocol),
                            Topology::Mesh,
                            Transport::WebRtc,
                        )
                    })
                    .unwrap_or(false)
            });
            if !capable {
                incompatible_for_hook.store(true, Ordering::Release);
            }
            capable
        });
        let decision = SessionPlanDecision {
            generation,
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
            members,
        };
        let active = ActiveSessionPlan {
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
        };
        let publication = self
            .publish_resolved_session(
                room_id,
                decision,
                Some(Some(active)),
                true,
                room_event_guard,
                None,
                Some(revalidate),
            )
            .await;
        match publication {
            SessionPublication::Committed => Ok(generation),
            SessionPublication::RoutingChanged => Err(MeshPromotionError::RoutingChanged),
            SessionPublication::Rejected if incompatible.load(Ordering::Acquire) => {
                Err(MeshPromotionError::Incompatible)
            }
            SessionPublication::Rejected => Err(MeshPromotionError::Failed),
        }
    }

    /// Charge the error budget and send one correlated promotion refusal.
    async fn fail_mesh_promotion(
        &self,
        player_id: &PlayerId,
        operation_id: RoomOperationId,
        close: &ConnectionCloseSignal,
        reason: impl Into<String>,
        error_code: ErrorCode,
        lifecycle_guard: tokio::sync::MutexGuard<'_, ()>,
    ) {
        if close
            .while_open(self.connection_manager.charge_error_reply(player_id))
            .await
            != Some(true)
        {
            return;
        }
        let message = ServerMessage::room_operation_failed(operation_id, reason, Some(error_code));
        let _ = self
            .send_room_setting_reply(player_id, close, message, lifecycle_guard)
            .await;
    }

    /// Deliver `decision` to every member as per-recipient `SessionPlan`s,
    /// sharing one TURN credential expiry across the whole emission event.
    /// Returns the total TURN credentials minted (callers feed it into
    /// `add_turn_credentials_issued` once per event).
    ///
    /// Shared by finalize emission ([`Self::emit_session_plan`]) and host
    /// re-planning ([`Self::replan_host_session`]); the normal late-join path
    /// delivers to a single recipient via [`Self::send_session_plan_to`].
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(super) async fn send_session_plans_to_members(
        &self,
        room_id: &RoomId,
        decision: &SessionPlanDecision,
    ) -> u64 {
        // Capture `now` once so every member of one emission event shares one
        // TURN credential expiry (deterministic and testable). Evaluated only
        // for WebRTC plans, where ICE is built per recipient; Host+Direct and
        // explicit Relay/Relay plans carry an empty list and never read it.
        // Wall clock (durable record): credentials are absolute-time records.
        let now_unix = decision
            .uses_webrtc_signaling()
            .then(|| jiff::Timestamp::now().as_second());

        let mut turn_credentials_issued: u64 = 0;
        for member in &decision.members {
            turn_credentials_issued += self
                .send_session_plan_to(room_id, decision, member.player_id, now_unix)
                .await
                .unwrap_or(0);
        }
        turn_credentials_issued
    }

    /// Deliver `decision` to one recipient as a tailored `SessionPlan`, minting
    /// the recipient's ICE list when `now_unix` is set (i.e. the plan's
    /// transport is WebRTC; `now_unix` is the shared credential expiry captured
    /// once per emission event).
    ///
    /// Defense-in-depth v3 gate: a non-v3 connection is never sent a
    /// plan — at finalize all members are v3 by construction (`all_support`),
    /// but a drifted incumbent (a reconnect with downgraded capabilities) can
    /// still lack the session pair. Returns `None` when
    /// gated off (nothing sent), otherwise `Some(minted)` — the number of TURN
    /// credentials minted into the delivered plan.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(super) async fn send_session_plan_to(
        &self,
        room_id: &RoomId,
        decision: &SessionPlanDecision,
        recipient: PlayerId,
        now_unix: Option<i64>,
    ) -> Option<u64> {
        let (message, minted) = self.build_session_plan_message(decision, recipient, now_unix)?;
        let expected_members: Vec<PlayerId> = decision
            .members
            .iter()
            .map(|member| member.player_id)
            .collect();
        // Best-effort but room-scoped delivery: a peer that moved after the
        // decision was built must not receive this plan in its replacement
        // session. The relay floor remains the fallback when delivery fails.
        let delivered = self
            .message_coordinator
            .send_to_player_in_room_if_members(&recipient, room_id, &expected_members, message)
            .await
            .unwrap_or(false);
        delivered.then_some(minted)
    }

    /// Build one v3-gated tailored plan without performing delivery. Reserved
    /// room publications use this to prepare every recipient before atomically
    /// reserving the complete phase set.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) fn build_session_plan_message(
        &self,
        decision: &SessionPlanDecision,
        recipient: PlayerId,
        now_unix: Option<i64>,
    ) -> Option<(Arc<ServerMessage>, u64)> {
        let member = decision
            .members
            .iter()
            .find(|member| member.player_id == recipient)?;
        self.build_session_plan_message_for_member(&decision.projection(), member, now_unix)
    }

    /// Build a v3 plan for a resolved member and count its minted TURN entries.
    pub(super) fn build_session_plan_message_for_member(
        &self,
        projection: &SessionPlanProjection<'_>,
        member: &SessionMember,
        now_unix: Option<i64>,
    ) -> Option<(Arc<ServerMessage>, u64)> {
        if !self.client_supports_v3(&member.player_id) {
            return None;
        }
        let (ice_servers, minted) = match now_unix {
            Some(now_unix) if projection.decision.pairable(member) => {
                self.composed_ice_servers_for(member.player_id, now_unix)
            }
            _ => (Vec::new(), 0),
        };
        let plan = projection.plan_for_member(member, ice_servers);
        Some((Arc::new(ServerMessage::SessionPlan(Box::new(plan))), minted))
    }

    /// Observe a mixed-path membership during a non-relay plan publication
    /// (issue #421): seated members whose negotiated capabilities exclude the
    /// session's sticky pair. Their own plans carry an empty `peers` list and
    /// capable members' plans omit them — the server relays their
    /// WebSocket traffic to everyone, but peer-to-peer traffic between
    /// capable members never reaches them.
    ///
    /// Post-admission-gate this can only arise from an incumbent reconnecting
    /// with downgraded capabilities (a reconnect owns its seat and is never
    /// rejected); each publication counts every such member it observes —
    /// exactly once per publication event, not per delivery retry or outcome.
    /// Finalize needs no call:
    /// a non-relay selection requires [`crate::session_member::all_support`], and the
    /// relay floor is not observed by definition.
    pub(crate) fn observe_mixed_path_members(
        &self,
        room_id: &RoomId,
        decision: &SessionPlanDecision,
    ) {
        if decision.is_relay() {
            return;
        }
        let mixed: Vec<PlayerId> = decision
            .members
            .iter()
            .filter(|member| !decision.pairable(member))
            .map(|member| member.player_id)
            .collect();
        if mixed.is_empty() {
            return;
        }
        tracing::warn!(
            %room_id,
            topology = ?decision.topology,
            transport = ?decision.transport,
            ?mixed,
            "Mixed-path session membership: these members cannot run the sticky \
             topology/transport and only see WebSocket-relayed traffic"
        );
        self.metrics
            .add_mixed_path_members_observed(mixed.len() as u64);
    }

    /// Compose `recipient`'s full ICE list — the operator's static
    /// `session.ice_servers` first (preserved verbatim for back-compat), then
    /// the `[turn]` block's contribution (credential-less STUN, then a TURN
    /// entry freshly minted for `recipient` at `now_unix`, via
    /// [`crate::security::build_ice_servers`]). Returns `(list, minted)` where
    /// `minted` counts the entries carrying credentials (a `username`) — the
    /// exact per-recipient "credential issued" events for
    /// `turn_credentials_issued`.
    ///
    /// This is the **single** ICE composition site in the codebase, shared by
    /// `SessionPlan` delivery ([`Self::send_session_plan_to`]) and the
    /// `RoomJoined` / `Reconnected` pre-gather path
    /// ([`Self::pregather_ice_servers`]), so the two surfaces can never drift.
    pub(crate) fn composed_ice_servers_for(
        &self,
        recipient: PlayerId,
        now_unix: i64,
    ) -> (Vec<IceServer>, u64) {
        compose_ice_servers_for(&self.session_config, &self.turn_config, recipient, now_unix)
    }

    /// Build the ICE pre-gather list for a `RoomJoined` / `Reconnected` payload
    /// (the deferred "RoomJoined ICE pre-gather" refinement): the same
    /// composed list a WebRTC `SessionPlan` would carry, surfaced at join time
    /// so a v3 WebRTC-capable client can gather ICE candidates during the lobby
    /// wait instead of adding that latency at game start. The `SessionPlan` ICE
    /// list supersedes it (fresh credentials always arrive there).
    ///
    /// Returns `Vec::new()` — the field is then skipped on the wire, keeping
    /// the v2 bytes identical — unless [`ice_pregather_eligible`] holds for
    /// this room/recipient (see its doc for the full gate, including why
    /// `Finalized` rooms are excluded: the late-join `SessionPlan` is the sole
    /// issuance site there, so one logical join event never mints twice).
    ///
    /// Metrics: counts one `ice_pregather_emitted` per **non-empty** list (an
    /// eligible joiner with nothing configured emits no field and is not
    /// counted) and adds the minted TURN credentials to the
    /// `turn_credentials_issued` total-issuance counter. Counting happens when
    /// the list is composed into the baseline, before that baseline's delivery
    /// outcome is known: a baseline later rolled back as undeliverable remains
    /// counted here (the credential mints are real and discarded with it).
    pub(crate) fn pregather_ice_servers(
        &self,
        room: &Room,
        player_id: &PlayerId,
    ) -> Vec<IceServer> {
        let eligible = self
            .connection_manager
            .project_protocol(player_id, |protocol| {
                ice_pregather_eligible(
                    &self.session_config,
                    &room.game_name,
                    &room.lobby_state,
                    protocol,
                )
            })
            .unwrap_or(false);
        if !eligible {
            return Vec::new();
        }

        // Wall clock (durable record): TURN credentials carry absolute
        // expiry instants the client sees.
        let now_unix = jiff::Timestamp::now().as_second();
        let (ice_servers, minted) = self.composed_ice_servers_for(*player_id, now_unix);
        if ice_servers.is_empty() {
            // Legitimate even when eligible: no static ICE, no STUN urls, TURN
            // disabled. Nothing reaches the wire, so nothing is counted.
            return ice_servers;
        }

        self.metrics.increment_ice_pregather_emitted();
        self.metrics.add_turn_credentials_issued(minted);
        // Per-session attribution (issue #766), mirroring the server-wide
        // counter at the same composition point.
        if let Some(records) = self.session_records() {
            records.record_turn_credentials(&room.id, minted);
        }
        ice_servers
    }
}

fn compose_ice_servers_for(
    session_config: &SessionConfig,
    turn_config: &crate::config::TurnConfig,
    recipient: PlayerId,
    now_unix: i64,
) -> (Vec<IceServer>, u64) {
    let turn_derived = crate::security::build_ice_servers(turn_config, recipient, now_unix);
    let minted = turn_derived
        .iter()
        .filter(|server| server.username.is_some())
        .count() as u64;
    if session_config.ice_servers.is_empty() {
        return (turn_derived, minted);
    }
    let mut ice = Vec::with_capacity(
        session_config
            .ice_servers
            .len()
            .saturating_add(turn_derived.len()),
    );
    ice.extend(session_config.ice_servers.iter().cloned());
    ice.extend(turn_derived);
    (ice, minted)
}
