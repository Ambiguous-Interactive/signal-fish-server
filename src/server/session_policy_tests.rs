//! Tests for the P3 session-plan selection + emission (`session_policy.rs`).
//!
//! Two layers: pure-logic tests construct [`SessionMember`]s directly and assert
//! the selection ladder, host election, and per-recipient peer/initiate shaping;
//! emission tests build a real server (with a chosen `SessionConfig`), register
//! v3 clients, hand-build a [`FinalizedRoom`], call `emit_session_plan`, and
//! assert on each client's mpsc receiver — including an explicit no-peer relay
//! plan for v3 members and no plan for v2 members (the per-recipient v3 gate).

use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig,
};
use crate::coordination::FinalizedRoom;
use crate::database::DatabaseConfig;
use crate::protocol::{
    ConnectionInfo, IceServer, LobbyState, PlayerId, PlayerInfo, Room, RoomId, ServerMessage,
    Topology, Transport,
};
use crate::server::{EnhancedGameServer, NegotiatedProtocol, ServerConfig};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

use super::session_policy::{
    choose_session_plan, desired_topology_for, elect_host, ice_pregather_eligible, is_valid_pair,
    joiner_supports_sticky_plan, membership_session_decision, ActiveSessionPlan, SessionMember,
    SessionPlanDecision, RELAY_FLOOR, UPGRADE_LADDER,
};

const STATIC_STUN_URL: &str = "stun:static.example.com:3478";
const TURN_STUN_URL: &str = "stun:stun.l.google.com:19302";
const TURN_URL: &str = "turn:turn.example.com:3478";
const TURN_CREDENTIAL_TTL_SECS: u64 = 3600;

/// A fully-inert `[turn]` block (disabled, *no* STUN urls) for the P3 selection /
/// `plan_for` tests that isolate the operator's static `session.ice_servers`: with
/// it, `build_ice_servers` contributes nothing, so a recipient's ICE list equals
/// `session.ice_servers` and the original P3 expectations hold unchanged.
fn turn_off() -> crate::config::TurnConfig {
    crate::config::TurnConfig {
        enabled: false,
        stun_urls: Vec::new(),
        ..crate::config::TurnConfig::default()
    }
}

/// Build the recipient's ICE list exactly as `emit_session_plan` does — the
/// operator's static `session.ice_servers` followed by the per-recipient
/// TURN-derived entries — but only for a WebRTC plan (Host+Direct / Relay carry an
/// empty list). Mirrors the emit site so the pure-logic tests can assert on the
/// ICE a recipient would actually receive now that `SessionPlanDecision` no longer
/// carries an `ice_servers` field.
fn ice_for(
    decision: &SessionPlanDecision,
    recipient: PlayerId,
    session: &SessionConfig,
    turn: &crate::config::TurnConfig,
    now_unix: i64,
) -> Vec<IceServer> {
    if decision.uses_webrtc_signaling() {
        let mut ice = session.ice_servers.clone();
        ice.extend(crate::security::build_ice_servers(
            turn, recipient, now_unix,
        ));
        ice
    } else {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// Pure-logic fixtures.
// ---------------------------------------------------------------------------

/// A fixed, deterministic base instant for test fixtures.
///
/// Using a constant instead of `Timestamp::now()` keeps the pure-logic tests
/// reproducible: host-election tie-breaks resolve on the fixture data alone and
/// never depend on real-clock skew between two `Timestamp::now()` calls.
fn base_time() -> jiff::Timestamp {
    jiff::Timestamp::new(1_700_000_000, 0).expect("fixed timestamp is valid")
}

#[test]
fn ice_ordering_fixtures_are_source_distinguishable() {
    assert_ne!(
        STATIC_STUN_URL, TURN_STUN_URL,
        "static and [turn] STUN fixture URLs must stay distinct so ordering assertions catch swaps"
    );
}

/// A member that supports v3 + the given transports/topologies.
fn member(
    id: PlayerId,
    name: &str,
    version: u16,
    transports: Vec<Transport>,
    topologies: Vec<Topology>,
) -> SessionMember {
    SessionMember {
        player_id: id,
        player_name: name.to_string(),
        is_authority: false,
        joined_at: base_time(),
        direct_endpoint: Some(crate::protocol::DirectEndpoint {
            host: "127.0.0.1".to_string(),
            port: 7777,
        }),
        capabilities: super::session_policy::SessionCapabilities::from(&NegotiatedProtocol {
            version,
            transports,
            topologies,
        }),
    }
}

/// A fully-capable v3 member (relay+webrtc transports, relay+host+mesh topologies).
fn v3_full(id: PlayerId, name: &str) -> SessionMember {
    member(
        id,
        name,
        3,
        vec![Transport::Relay, Transport::WebRtc, Transport::Direct],
        vec![Topology::Relay, Topology::Host, Topology::Mesh],
    )
}

fn mesh_config() -> SessionConfig {
    SessionConfig {
        default_topology: Topology::Mesh,
        ice_servers: vec![IceServer {
            urls: vec![STATIC_STUN_URL.to_string()],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    }
}

fn host_config() -> SessionConfig {
    SessionConfig {
        default_topology: Topology::Host,
        ice_servers: vec![IceServer {
            urls: vec![STATIC_STUN_URL.to_string()],
            username: None,
            credential: None,
        }],
        ..SessionConfig::default()
    }
}

#[test]
fn source_linked_capability_adapter_requires_every_axis_and_member() {
    let config = mesh_config();
    let first = v3_full(PlayerId::from_u128(1), "first");
    for version in [2, 3, u16::MAX] {
        for supports_topology in [false, true] {
            for supports_transport in [false, true] {
                let candidate = member(
                    PlayerId::from_u128(2),
                    "candidate",
                    version,
                    if supports_transport {
                        vec![Transport::WebRtc]
                    } else {
                        Vec::new()
                    },
                    if supports_topology {
                        vec![Topology::Mesh]
                    } else {
                        Vec::new()
                    },
                );
                let expected = if version >= 3 && supports_topology && supports_transport {
                    (Topology::Mesh, Transport::WebRtc)
                } else {
                    RELAY_FLOOR
                };
                for members in [
                    vec![candidate.clone()],
                    vec![first.clone(), candidate.clone()],
                    vec![candidate.clone(), first.clone()],
                ] {
                    let decision = choose_session_plan("game", None, members, &config);
                    assert_eq!((decision.topology, decision.transport), expected);
                }
            }
        }
    }
    let empty = choose_session_plan("game", None, Vec::new(), &config);
    assert_eq!((empty.topology, empty.transport), RELAY_FLOOR);
}

// ---------------------------------------------------------------------------
// Session-selection ladder.
//
// The capability ladder (mesh+webrtc -> host+webrtc -> host+direct -> relay
// floor) is a pure function of {members' capabilities, config gates, per-game
// mapping}. It is expressed once as a data table so every rung — and every
// downgrade trigger — is asserted uniformly; adding a row is the canonical way
// to cover a new selection scenario.
// ---------------------------------------------------------------------------

/// One member's advertised capabilities for a selection-table row.
struct MemberSpec {
    version: u16,
    transports: Vec<Transport>,
    topologies: Vec<Topology>,
}

/// Shorthand for a [`MemberSpec`] row.
fn spec(version: u16, transports: Vec<Transport>, topologies: Vec<Topology>) -> MemberSpec {
    MemberSpec {
        version,
        transports,
        topologies,
    }
}

/// A fully-capable v3 member spec (relay+webrtc+direct, relay+host+mesh).
fn full_spec() -> MemberSpec {
    spec(
        3,
        vec![Transport::Relay, Transport::WebRtc, Transport::Direct],
        vec![Topology::Relay, Topology::Host, Topology::Mesh],
    )
}

/// A host+direct-capable v3 member spec (no WebRTC transport, no mesh topology).
fn host_direct_spec() -> MemberSpec {
    spec(
        3,
        vec![Transport::Relay, Transport::Direct],
        vec![Topology::Relay, Topology::Host],
    )
}

/// Expected outcome of [`choose_session_plan`] for one selection-table row.
struct Expect {
    topology: Topology,
    transport: Transport,
    has_host: bool,
    has_ice: bool,
}

struct SelectionCase {
    name: &'static str,
    game: &'static str,
    members: Vec<MemberSpec>,
    config: SessionConfig,
    expect: Expect,
}

#[test]
fn selection_table_resolves_each_rung_and_downgrade() {
    let stun = vec![IceServer {
        urls: vec!["stun:host".to_string()],
        username: None,
        credential: None,
    }];
    let mapped_cfg = || SessionConfig {
        default_topology: Topology::Relay,
        game_topology_mappings: HashMap::from([("FastFPS".to_string(), Topology::Mesh)]),
        ice_servers: stun.clone(),
        ..SessionConfig::default()
    };

    let cases = vec![
        SelectionCase {
            name: "all-v3 mesh+webrtc selects mesh+webrtc",
            game: "game",
            members: vec![full_spec(), full_spec()],
            config: mesh_config(),
            expect: Expect {
                topology: Topology::Mesh,
                transport: Transport::WebRtc,
                has_host: false,
                has_ice: true,
            },
        },
        SelectionCase {
            name: "default host with webrtc selects host+webrtc",
            game: "game",
            members: vec![full_spec(), full_spec()],
            config: host_config(),
            expect: Expect {
                topology: Topology::Host,
                transport: Transport::WebRtc,
                has_host: true,
                has_ice: true,
            },
        },
        SelectionCase {
            // Members support host+direct but NOT webrtc; the ladder falls
            // through from host+webrtc to host+direct (which carries no ICE).
            name: "host-only-direct members select host+direct",
            game: "game",
            members: vec![host_direct_spec(), host_direct_spec()],
            config: host_config(),
            expect: Expect {
                topology: Topology::Host,
                transport: Transport::Direct,
                has_host: true,
                has_ice: false,
            },
        },
        SelectionCase {
            // One v2 / relay-only member forces the whole room to the floor.
            name: "single relay-only member downgrades to relay",
            game: "game",
            members: vec![
                full_spec(),
                spec(2, vec![Transport::Relay], vec![Topology::Relay]),
            ],
            config: mesh_config(),
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // v3 + mesh topology but missing the WebRTC transport on one member.
            name: "member without webrtc transport downgrades mesh to relay",
            game: "game",
            members: vec![
                full_spec(),
                spec(
                    3,
                    vec![Transport::Relay],
                    vec![Topology::Relay, Topology::Mesh],
                ),
            ],
            config: mesh_config(),
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // `desired` is a *ceiling*: a mesh-preferring room with WebRTC disabled
            // walks past mesh+webrtc and host+webrtc to land on host+direct (members
            // are fully capable and direct stays enabled). It must NOT collapse
            // straight to relay (ADR-0001 §1 ladder — the bug Copilot flagged).
            name: "mesh ceiling with webrtc disabled falls back to host+direct",
            game: "game",
            members: vec![full_spec(), full_spec()],
            config: SessionConfig {
                enable_webrtc: false,
                ..mesh_config()
            },
            expect: Expect {
                topology: Topology::Host,
                transport: Transport::Direct,
                has_host: true,
                has_ice: false,
            },
        },
        SelectionCase {
            // `desired` mesh, but one member lacks the mesh *topology* while still
            // supporting host+webrtc: the ladder falls mesh→host+webrtc, not to
            // relay (WebRTC stays enabled).
            name: "mesh ceiling falls back to host+webrtc when a member lacks mesh topology",
            game: "game",
            members: vec![
                full_spec(),
                spec(
                    3,
                    vec![Transport::Relay, Transport::WebRtc],
                    vec![Topology::Relay, Topology::Host],
                ),
            ],
            config: mesh_config(),
            expect: Expect {
                topology: Topology::Host,
                transport: Transport::WebRtc,
                has_host: true,
                has_ice: true,
            },
        },
        SelectionCase {
            // mesh ceiling, WebRTC disabled: host+direct is the only viable rung,
            // but one member lacks the host *topology*, so every rung fails and the
            // room correctly lands on the relay floor (fallback needs capability).
            name: "mesh ceiling with webrtc disabled downgrades to relay when a member lacks host",
            game: "game",
            members: vec![
                full_spec(),
                spec(
                    3,
                    vec![Transport::Relay, Transport::Direct],
                    vec![Topology::Relay, Topology::Mesh],
                ),
            ],
            config: SessionConfig {
                enable_webrtc: false,
                ..mesh_config()
            },
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // host+direct-capable members, webrtc disabled, direct disabled => relay.
            name: "enable_webrtc=false + enable_direct=false blocks host+direct",
            game: "game",
            members: vec![host_direct_spec(), host_direct_spec()],
            config: SessionConfig {
                enable_webrtc: false,
                enable_direct: false,
                ..host_config()
            },
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // webrtc enabled but members lack webrtc; direct disabled => relay
            // (the host+direct rung is gated off even though members support direct).
            name: "enable_direct=false alone blocks the host+direct path",
            game: "game",
            members: vec![host_direct_spec(), host_direct_spec()],
            config: SessionConfig {
                enable_webrtc: true,
                enable_direct: false,
                ..host_config()
            },
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // default_topology = relay, but the per-game mapping requests mesh.
            name: "per-game mapping upgrades the mapped game to mesh",
            game: "FastFPS",
            members: vec![full_spec(), full_spec()],
            config: mapped_cfg(),
            expect: Expect {
                topology: Topology::Mesh,
                transport: Transport::WebRtc,
                has_host: false,
                has_ice: true,
            },
        },
        SelectionCase {
            // An unmapped game uses the relay default.
            name: "per-game mapping leaves an unmapped game on the relay default",
            game: "OtherGame",
            members: vec![full_spec(), full_spec()],
            config: mapped_cfg(),
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
        SelectionCase {
            // A per-game mapping is a ceiling too: the mapped game prefers mesh, but
            // with WebRTC disabled it falls to host+direct (not relay), exactly like
            // a default-topology mesh ceiling would.
            name: "per-game mesh mapping with webrtc disabled falls back to host+direct",
            game: "FastFPS",
            members: vec![full_spec(), full_spec()],
            config: SessionConfig {
                enable_webrtc: false,
                ..mapped_cfg()
            },
            expect: Expect {
                topology: Topology::Host,
                transport: Transport::Direct,
                has_host: true,
                has_ice: false,
            },
        },
        SelectionCase {
            name: "empty room resolves to relay",
            game: "game",
            members: Vec::new(),
            config: mesh_config(),
            expect: Expect {
                topology: Topology::Relay,
                transport: Transport::Relay,
                has_host: false,
                has_ice: false,
            },
        },
    ];

    for case in cases {
        let members = case
            .members
            .iter()
            .enumerate()
            .map(|(i, s)| {
                member(
                    PlayerId::new_v4(),
                    &format!("P{i}"),
                    s.version,
                    s.transports.clone(),
                    s.topologies.clone(),
                )
            })
            .collect();
        let members: Vec<SessionMember> = members;
        let recipient = members.first().map(|m| m.player_id);
        let decision = choose_session_plan(case.game, None, members, &case.config);

        assert_eq!(
            decision.topology, case.expect.topology,
            "topology [{}]",
            case.name
        );
        assert_eq!(
            decision.transport, case.expect.transport,
            "transport [{}]",
            case.name
        );
        assert_eq!(
            decision.host.is_some(),
            case.expect.has_host,
            "host presence [{}]",
            case.name
        );
        // ICE now flows through the emit site, not the decision: a recipient's
        // plan carries ICE iff the plan is WebRTC (the test configs all set a
        // static STUN list). TURN is disabled here, so ICE presence == WebRTC.
        if let Some(recipient) = recipient {
            let ice = ice_for(&decision, recipient, &case.config, &turn_off(), 0);
            assert_eq!(
                !ice.is_empty(),
                case.expect.has_ice,
                "ice presence [{}]",
                case.name
            );
        } else {
            // Empty room ⇒ relay ⇒ no recipient and no ICE.
            assert!(!case.expect.has_ice, "ice presence [{}]", case.name);
        }
    }
}

/// Exhaustively asserts the selection invariant: across every `desired` ceiling,
/// both transport gates, and a representative spread of member capabilities,
/// [`choose_session_plan`] only ever yields a *legal* (topology, transport) pair
/// and the cross-field couplings hold — relay topology ⇔ relay transport, a host
/// topology always elects a host, ICE accompanies only WebRTC, and the chosen
/// topology never exceeds the desired ceiling. This is the machine-checked guard
/// for the whole class of "topology/transport drift" bugs.
///
/// It guards *legality and overshoot* (every pair is legal; topology never exceeds
/// the ceiling). The downgrade *ladder* itself — that a mesh ceiling falls to host
/// before relay — is pinned separately by
/// `selection_table_resolves_each_rung_and_downgrade`.
#[test]
fn selection_only_ever_yields_a_legal_pair() {
    let member_sets: Vec<Vec<MemberSpec>> = vec![
        vec![],
        vec![full_spec()],
        vec![full_spec(), full_spec()],
        vec![full_spec(), host_direct_spec()],
        vec![host_direct_spec(), host_direct_spec()],
        vec![
            full_spec(),
            spec(2, vec![Transport::Relay], vec![Topology::Relay]),
        ],
        vec![
            full_spec(),
            spec(
                3,
                vec![Transport::Relay, Transport::WebRtc],
                vec![Topology::Relay, Topology::Host],
            ),
        ],
    ];

    for desired in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for enable_webrtc in [false, true] {
            for enable_direct in [false, true] {
                for set in &member_sets {
                    let config = SessionConfig {
                        default_topology: desired,
                        enable_webrtc,
                        enable_direct,
                        ice_servers: vec![IceServer {
                            urls: vec!["stun:host".to_string()],
                            username: None,
                            credential: None,
                        }],
                        ..SessionConfig::default()
                    };
                    let members: Vec<SessionMember> = set
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            member(
                                PlayerId::new_v4(),
                                &format!("P{i}"),
                                s.version,
                                s.transports.clone(),
                                s.topologies.clone(),
                            )
                        })
                        .collect();
                    let recipient = members.first().map(|m| m.player_id);
                    let decision = choose_session_plan("game", None, members, &config);
                    let label = format!(
                        "desired={desired:?} webrtc={enable_webrtc} direct={enable_direct} \
                         members={}",
                        set.len()
                    );

                    assert!(
                        is_valid_pair(decision.topology, decision.transport),
                        "illegal pair {:?}/{:?} [{label}]",
                        decision.topology,
                        decision.transport,
                    );
                    assert_eq!(
                        decision.topology == Topology::Relay,
                        decision.transport == Transport::Relay,
                        "relay topology and relay transport must coincide [{label}]",
                    );
                    assert_eq!(
                        decision.topology == Topology::Host,
                        decision.host.is_some(),
                        "a host is elected exactly when the topology is host [{label}]",
                    );
                    if let Some(recipient) = recipient {
                        let ice = ice_for(&decision, recipient, &config, &turn_off(), 0);
                        assert!(
                            ice.is_empty() || decision.transport == Transport::WebRtc,
                            "ICE servers must accompany only a WebRTC transport [{label}]",
                        );
                    }
                    // The chosen topology never exceeds the `desired` ceiling.
                    let within_ceiling = match desired {
                        Topology::Relay => decision.topology == Topology::Relay,
                        Topology::Host => {
                            matches!(decision.topology, Topology::Relay | Topology::Host)
                        }
                        Topology::Mesh => true,
                    };
                    assert!(
                        within_ceiling,
                        "chosen topology {:?} exceeds desired ceiling {desired:?} [{label}]",
                        decision.topology,
                    );
                }
            }
        }
    }
}

/// Pins the ladder constants to the ADR-0001 §1 waterfall so the single source of
/// truth cannot silently drift from the documented design, and spot-checks that
/// only the four legal pairs pass [`is_valid_pair`].
#[test]
fn ladder_is_the_documented_adr_waterfall() {
    assert_eq!(
        UPGRADE_LADDER,
        [
            (Topology::Mesh, Transport::WebRtc),
            (Topology::Host, Transport::WebRtc),
            (Topology::Host, Transport::Direct),
        ],
        "the upgrade ladder must match ADR-0001 §1 (mesh+webrtc → host+webrtc → host+direct)",
    );
    assert_eq!(RELAY_FLOOR, (Topology::Relay, Transport::Relay));

    for rung in UPGRADE_LADDER {
        assert!(
            is_valid_pair(rung.0, rung.1),
            "ladder rung {rung:?} must be legal"
        );
    }
    assert!(is_valid_pair(RELAY_FLOOR.0, RELAY_FLOOR.1));

    // Representative illegal pairings must be rejected.
    assert!(!is_valid_pair(Topology::Mesh, Transport::Direct));
    assert!(!is_valid_pair(Topology::Mesh, Transport::Relay));
    assert!(!is_valid_pair(Topology::Host, Transport::Relay));
    assert!(!is_valid_pair(Topology::Relay, Transport::WebRtc));
    assert!(!is_valid_pair(Topology::Relay, Transport::Direct));
}

/// Pins the relay and WebRTC classifiers across all four legal pairs, derived
/// from the single source of truth ([`UPGRADE_LADDER`] plus [`RELAY_FLOOR`]) so a
/// ladder edit reshapes it automatically (mirrors [`is_valid_pair`]).
///
/// Distinct from `selection_only_ever_yields_a_legal_pair`, which reads the
/// `topology` / `transport` fields and so cannot catch an inverted accessor body:
/// this calls `is_relay()` / `uses_webrtc_signaling()` directly. It pins the
/// discriminator the doc drift hinged on: `Host + Direct` is non-relay yet
/// non-WebRTC (it gets a `SessionPlan` without ICE or WebRTC signaling).
#[test]
fn plan_classifiers_track_relay_topology_and_webrtc_transport() {
    let mut non_relay_non_webrtc = Vec::new();

    for (topology, transport) in UPGRADE_LADDER
        .into_iter()
        .chain(std::iter::once(RELAY_FLOOR))
    {
        let decision = SessionPlanDecision {
            generation: uuid::Uuid::new_v4(),
            topology,
            transport,
            host: None,
            members: Vec::new(),
        };

        assert_eq!(
            decision.is_relay(),
            topology == Topology::Relay,
            "is_relay() must be true iff the topology is Relay ({topology:?}/{transport:?})",
        );
        assert_eq!(
            decision.uses_webrtc_signaling(),
            transport == Transport::WebRtc,
            "uses_webrtc_signaling() must be true iff the transport is WebRtc \
             ({topology:?}/{transport:?})",
        );

        if !decision.is_relay() && !decision.uses_webrtc_signaling() {
            non_relay_non_webrtc.push((topology, transport));
        }
    }

    // A non-relay plan does NOT imply WebRTC signaling. `Host + Direct` is the
    // discriminating rung: using `is_relay()` as the WebRTC gate would attach
    // ICE and allow signaling for a LAN-only session.
    assert_eq!(
        non_relay_non_webrtc,
        vec![(Topology::Host, Transport::Direct)],
        "exactly one legal pair is non-relay yet non-WebRTC: Host + Direct (a \
         SessionPlan is emitted without WebRTC signaling)",
    );
}

// ---------------------------------------------------------------------------
// Host election.
// ---------------------------------------------------------------------------

#[test]
fn host_election_prefers_authority_over_earlier_joiner() {
    let early = PlayerId::new_v4();
    let authority = PlayerId::new_v4();
    let now = base_time();

    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = now - jiff::SignedDuration::from_secs(100);
    let mut authority_member = v3_full(authority, "Authority");
    authority_member.joined_at = now; // joined later
    authority_member.is_authority = true;

    let members = vec![early_member, authority_member];
    let decision = choose_session_plan("game", Some(authority), members, &host_config());
    assert_eq!(decision.host, Some(authority));
}

#[test]
fn host_election_uses_earliest_joiner_without_authority() {
    let early = PlayerId::new_v4();
    let late = PlayerId::new_v4();
    let now = base_time();

    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = now - jiff::SignedDuration::from_secs(50);
    let mut late_member = v3_full(late, "Late");
    late_member.joined_at = now;

    // Order in the slice should not matter — late listed first.
    let members = vec![late_member, early_member];
    let decision = choose_session_plan("game", None, members, &host_config());
    assert_eq!(decision.host, Some(early));
}

#[test]
fn host_election_breaks_timestamp_ties_by_smaller_uuid() {
    let now = base_time();
    let id_a = PlayerId::new_v4();
    let id_b = PlayerId::new_v4();
    let smaller = id_a.min(id_b);

    let mut a = v3_full(id_a, "A");
    a.joined_at = now;
    let mut b = v3_full(id_b, "B");
    b.joined_at = now; // identical timestamp

    let decision = choose_session_plan("game", None, vec![a, b], &host_config());
    assert_eq!(decision.host, Some(smaller));
}

#[test]
fn host_election_is_deterministic_regardless_of_order() {
    let now = base_time();
    let id_a = PlayerId::new_v4();
    let id_b = PlayerId::new_v4();
    let id_c = PlayerId::new_v4();

    let build = |order: [(PlayerId, &str); 3]| {
        let members: Vec<SessionMember> = order
            .into_iter()
            .map(|(id, name)| {
                let mut m = v3_full(id, name);
                m.joined_at = now; // all tie => smallest UUID wins
                m
            })
            .collect();
        choose_session_plan("game", None, members, &host_config()).host
    };

    let host1 = build([(id_a, "A"), (id_b, "B"), (id_c, "C")]);
    let host2 = build([(id_c, "C"), (id_a, "A"), (id_b, "B")]);
    assert_eq!(host1, host2);
    assert_eq!(host1, Some(id_a.min(id_b).min(id_c)));
}

#[test]
fn host_direct_requires_a_valid_endpoint_and_elects_an_executable_host() {
    let authority = PlayerId::new_v4();
    let executable = PlayerId::new_v4();
    let mut authority_member = member(
        authority,
        "Authority",
        3,
        vec![Transport::Relay, Transport::Direct],
        vec![Topology::Relay, Topology::Host],
    );
    authority_member.direct_endpoint = None;
    let executable_member = member(
        executable,
        "Executable",
        3,
        vec![Transport::Relay, Transport::Direct],
        vec![Topology::Relay, Topology::Host],
    );
    let cfg = SessionConfig {
        enable_webrtc: false,
        ..host_config()
    };

    let decision = choose_session_plan(
        "game",
        Some(authority),
        vec![authority_member, executable_member],
        &cfg,
    );

    assert_eq!(decision.topology, Topology::Host);
    assert_eq!(decision.transport, Transport::Direct);
    assert_eq!(decision.host, Some(executable));
    let plan = decision.plan_for(authority, Vec::new());
    assert_eq!(
        plan.direct_endpoint,
        Some(crate::protocol::DirectEndpoint {
            host: "127.0.0.1".to_string(),
            port: 7777,
        })
    );
}

#[test]
fn host_direct_rejects_missing_and_malformed_host_endpoints() {
    let cases = [
        ("missing", None),
        (
            "zero port",
            Some(ConnectionInfo::Direct {
                host: "192.0.2.10".to_string(),
                port: 0,
            }),
        ),
        (
            "unspecified address",
            Some(ConnectionInfo::Direct {
                host: "0.0.0.0".to_string(),
                port: 7777,
            }),
        ),
        (
            "non-direct metadata",
            Some(ConnectionInfo::Custom {
                data: serde_json::Value::Null,
            }),
        ),
    ];
    let cfg = SessionConfig {
        enable_webrtc: false,
        ..host_config()
    };

    for (name, endpoint) in cases {
        let mut candidate = member(
            PlayerId::new_v4(),
            "Candidate",
            3,
            vec![Transport::Relay, Transport::Direct],
            vec![Topology::Relay, Topology::Host],
        );
        candidate.direct_endpoint = endpoint
            .as_ref()
            .and_then(crate::protocol::DirectEndpoint::from_connection_info);
        let decision = choose_session_plan("game", None, vec![candidate], &cfg);
        assert_eq!(
            (decision.topology, decision.transport, decision.host),
            (Topology::Relay, Transport::Relay, None),
            "{name} must make Host + Direct ineligible"
        );
        assert_eq!(
            decision
                .plan_for(decision.members[0].player_id, Vec::new())
                .direct_endpoint,
            None
        );
    }
}

#[test]
fn elect_host_prefers_explicit_authority_over_earliest_joiner() {
    // The explicit authority must win even though another member joined earlier.
    let authority = PlayerId::new_v4();
    let early = PlayerId::new_v4();
    let now = base_time();

    let mut authority_member = v3_full(authority, "Authority");
    authority_member.joined_at = now; // joined later
    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = now - jiff::SignedDuration::from_secs(100);

    // `is_authority` is intentionally left false on every member to prove
    // election keys off the explicit `authority` argument, not the proxy flag.
    let members = vec![authority_member, early_member];
    assert_eq!(elect_host(Some(authority), &members), Some(authority));
}

#[test]
fn elect_host_falls_through_to_earliest_joiner_when_authority_absent() {
    // An authority id that is not among the members is ignored; election falls
    // through to the earliest joiner.
    let absent_authority = PlayerId::new_v4();
    let early = PlayerId::new_v4();
    let late = PlayerId::new_v4();
    let now = base_time();

    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = now - jiff::SignedDuration::from_secs(50);
    let mut late_member = v3_full(late, "Late");
    late_member.joined_at = now;

    let members = vec![late_member, early_member];
    assert_eq!(elect_host(Some(absent_authority), &members), Some(early));
    // No authority at all behaves identically.
    assert_eq!(elect_host(None, &members), Some(early));
}

#[test]
fn elect_host_returns_none_for_empty_members() {
    assert_eq!(elect_host(Some(PlayerId::new_v4()), &[]), None);
    assert_eq!(elect_host(None, &[]), None);
}

// ---------------------------------------------------------------------------
// plan_for: mesh.
// ---------------------------------------------------------------------------

#[test]
fn plan_for_mesh_excludes_self_and_has_antisymmetric_initiate() {
    let a = PlayerId::new_v4();
    let b = PlayerId::new_v4();
    let c = PlayerId::new_v4();
    let members = vec![v3_full(a, "A"), v3_full(b, "B"), v3_full(c, "C")];
    let decision = choose_session_plan("game", None, members, &mesh_config());

    let cfg = mesh_config();
    let turn = turn_off();
    for &recipient in &[a, b, c] {
        let ice = ice_for(&decision, recipient, &cfg, &turn, 0);
        let plan = decision.plan_for(recipient, ice);
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.fallback, Transport::Relay);
        // ICE servers present for webrtc (the static STUN from `mesh_config`).
        assert_eq!(plan.ice_servers.len(), 1);
        // No self in the peer list.
        assert!(plan.peers.iter().all(|p| p.player_id != recipient));
        // Exactly the other two members.
        assert_eq!(plan.peers.len(), 2);
    }

    // Antisymmetry: for each unordered pair, exactly one side initiates.
    let initiates = |from: PlayerId, to: PlayerId| {
        decision
            .plan_for(from, Vec::new())
            .peers
            .iter()
            .find(|p| p.player_id == to)
            .map(|p| p.initiate)
            .expect("peer present")
    };
    for &(x, y) in &[(a, b), (a, c), (b, c)] {
        assert_ne!(
            initiates(x, y),
            initiates(y, x),
            "exactly one side of each pair must initiate"
        );
    }
}

#[test]
fn plan_for_mesh_has_no_ice_servers_when_config_has_none() {
    let a = PlayerId::new_v4();
    let b = PlayerId::new_v4();
    let members = vec![v3_full(a, "A"), v3_full(b, "B")];
    let cfg = SessionConfig {
        default_topology: Topology::Mesh,
        ice_servers: Vec::new(),
        ..SessionConfig::default()
    };
    let decision = choose_session_plan("game", None, members, &cfg);
    // Still a webrtc mesh plan, but ice_servers is empty (config supplied none and
    // TURN is disabled, so `ice_for` produces nothing).
    assert_eq!(decision.transport, Transport::WebRtc);
    let ice = ice_for(&decision, a, &cfg, &turn_off(), 0);
    let plan = decision.plan_for(a, ice);
    assert!(plan.ice_servers.is_empty());
}

// ---------------------------------------------------------------------------
// plan_for: host.
// ---------------------------------------------------------------------------

#[test]
fn plan_for_host_non_host_recipient_targets_only_host() {
    let host_id = PlayerId::new_v4();
    let client_a = PlayerId::new_v4();
    let client_b = PlayerId::new_v4();

    let mut host_member = v3_full(host_id, "Host");
    host_member.is_authority = true;
    let members = vec![
        host_member,
        v3_full(client_a, "ClientA"),
        v3_full(client_b, "ClientB"),
    ];
    let decision = choose_session_plan("game", Some(host_id), members, &host_config());
    assert_eq!(decision.host, Some(host_id));

    let plan = decision.plan_for(client_a, Vec::new());
    assert_eq!(plan.topology, Topology::Host);
    assert_eq!(plan.host, Some(host_id));
    assert_eq!(plan.peers.len(), 1);
    let peer = &plan.peers[0];
    assert_eq!(peer.player_id, host_id);
    assert!(peer.initiate, "clients initiate to the host");
    assert!(peer.is_authority, "the host peer is marked authority");
}

#[test]
fn plan_for_host_host_recipient_targets_all_clients() {
    let host_id = PlayerId::new_v4();
    let client_a = PlayerId::new_v4();
    let client_b = PlayerId::new_v4();

    let mut host_member = v3_full(host_id, "Host");
    host_member.is_authority = true;
    let members = vec![
        host_member,
        v3_full(client_a, "ClientA"),
        v3_full(client_b, "ClientB"),
    ];
    let decision = choose_session_plan("game", Some(host_id), members, &host_config());

    let plan = decision.plan_for(host_id, Vec::new());
    assert_eq!(plan.peers.len(), 2, "host sees every client");
    assert!(
        plan.peers.iter().all(|p| !p.initiate),
        "host initiates to none"
    );
    assert!(
        plan.peers.iter().all(|p| !p.is_authority),
        "client peers are not marked authority from the host's view"
    );
    // The host never lists itself.
    assert!(plan.peers.iter().all(|p| p.player_id != host_id));
    let listed: std::collections::HashSet<PlayerId> =
        plan.peers.iter().map(|p| p.player_id).collect();
    assert!(listed.contains(&client_a));
    assert!(listed.contains(&client_b));
}

// ---------------------------------------------------------------------------
// plan_for: capability filter (re-issued / late-join peer lists).
//
// Rehydrated member lists (host failover, self-heal, reconnect) can contain
// members that never negotiated the session's sticky pair — new seat-fills
// are gated at admission (issue #421), but an incumbent reconnecting with
// downgraded capabilities keeps its seat. A WebRTC pair is doomed unless
// BOTH sides negotiated the transport (`handle_signal` rejects either
// direction and the offers burn signal rate-limit budget), so `plan_for`
// filters `peers[]` on both sides with the shared session-capability predicate.
// Host election wraps that predicate with Direct endpoint readiness; non-host
// Direct clients do not need to expose an endpoint.
// At finalize the filter is a no-op (`all_support` gates selection), which the
// emit_* tests above already pin by asserting full peer lists.
// ---------------------------------------------------------------------------

/// A v3 member that negotiated only the relay floor — the seat-filling joiner
/// shape that can legitimately sit inside a finalized non-relay room.
fn relay_only_member(id: PlayerId, name: &str) -> SessionMember {
    member(id, name, 3, vec![Transport::Relay], vec![Topology::Relay])
}

#[test]
fn plan_for_mesh_filters_peers_to_session_capable_members_on_both_sides() {
    // A mesh+webrtc rehydrated decision over {two capable, one relay-only}:
    // capable recipients must not see the relay-only member listed (no doomed
    // offers toward it), and the relay-only recipient's own plan must carry an
    // EMPTY peer list (it must not be told to offer to anyone) — truthful:
    // it has no P2P peers and the relay floor is its data path.
    let a = PlayerId::new_v4();
    let b = PlayerId::new_v4();
    let relay_only = PlayerId::new_v4();
    let stored = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    let decision = stored.decision_with(vec![
        v3_full(a, "A"),
        v3_full(b, "B"),
        relay_only_member(relay_only, "RelayOnly"),
    ]);

    for &recipient in &[a, b] {
        let plan = decision.plan_for(recipient, Vec::new());
        assert_eq!(
            plan.peers.len(),
            1,
            "a capable member pairs only with the other capable member"
        );
        assert!(
            plan.peers.iter().all(|peer| peer.player_id != relay_only),
            "the relay-only member must never appear in a capable member's peers"
        );
    }

    let degenerate = decision.plan_for(relay_only, Vec::new());
    assert!(
        degenerate.peers.is_empty(),
        "a recipient that cannot run the session has no P2P peers"
    );
    assert_eq!(degenerate.topology, Topology::Mesh);
    assert_eq!(degenerate.transport, Transport::WebRtc);
    assert_eq!(
        degenerate.fallback,
        Transport::Relay,
        "the relay floor remains its data path"
    );
}

#[test]
fn plan_for_host_filters_peers_to_session_capable_members_on_both_sides() {
    // A host+webrtc rehydrated decision over {host, capable client, relay-only
    // client}: the host's plan lists ONLY the capable client; the capable
    // client still targets the host (initiate=true); the relay-only client's
    // plan has EMPTY peers (it must NOT be told to offer to the host) while
    // `host` stays as elected — informational.
    let host_id = PlayerId::new_v4();
    let client = PlayerId::new_v4();
    let relay_only = PlayerId::new_v4();
    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(host_id),
    };
    let decision = stored.decision_with(vec![
        v3_full(host_id, "Host"),
        v3_full(client, "Client"),
        relay_only_member(relay_only, "RelayOnly"),
    ]);

    let host_plan = decision.plan_for(host_id, Vec::new());
    assert_eq!(
        host_plan.peers.len(),
        1,
        "the host answers only session-capable clients"
    );
    assert_eq!(host_plan.peers[0].player_id, client);
    assert!(!host_plan.peers[0].initiate, "the host initiates to none");

    let client_plan = decision.plan_for(client, Vec::new());
    assert_eq!(client_plan.peers.len(), 1);
    assert_eq!(client_plan.peers[0].player_id, host_id);
    assert!(
        client_plan.peers[0].initiate,
        "a capable client still offers to the host"
    );

    let degenerate = decision.plan_for(relay_only, Vec::new());
    assert!(
        degenerate.peers.is_empty(),
        "a relay-only client must not be told to offer to the host"
    );
    assert_eq!(
        degenerate.host,
        Some(host_id),
        "the host field stays as elected (informational)"
    );

    let stale_host = stored.decision_with(vec![
        relay_only_member(host_id, "DowngradedHost"),
        v3_full(client, "Client"),
    ]);
    let client_plan = stale_host.plan_for(client, Vec::new());
    assert!(
        client_plan.peers.is_empty(),
        "a stale unpairable host must fail closed instead of being advertised"
    );
}

// ---------------------------------------------------------------------------
// seat-fill admission predicate (issue #421).
//
// A finalized non-relay session runs one (topology, transport) pair every
// finalize-time member negotiated. `joiner_supports_sticky_plan` is the
// admission gate's predicate: it must demand v3 plus BOTH sticky axes (the
// exact membership shape selection required at finalize) while staying
// endpoint-agnostic — only an elected host needs a validated Direct endpoint.
// ---------------------------------------------------------------------------

#[test]
fn seat_fill_predicate_tracks_version_and_both_sticky_axes() {
    let mesh_webrtc = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    let host_direct = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::Direct,
        host: None,
    };

    // (label, protocol, stored pair, expected verdict)
    let cases: &[(&str, NegotiatedProtocol, ActiveSessionPlan, bool)] = &[
        (
            "v3 full supports the mesh+webrtc rung",
            v3_webrtc(),
            mesh_webrtc,
            true,
        ),
        (
            "v3 full supports host+direct as a client: no endpoint needed for admission",
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::Direct],
                topologies: vec![Topology::Relay, Topology::Host],
            },
            host_direct,
            true,
        ),
        (
            "v3 relay-only cannot join a mesh+webrtc session",
            v3_relay_only(),
            mesh_webrtc,
            false,
        ),
        (
            "negotiating the transport without the topology is not enough",
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::WebRtc],
                topologies: vec![Topology::Relay],
            },
            mesh_webrtc,
            false,
        ),
        (
            "negotiating the topology without the transport is not enough",
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay],
                topologies: vec![Topology::Relay, Topology::Mesh],
            },
            mesh_webrtc,
            false,
        ),
        (
            "a v2 connection can never satisfy a non-relay sticky pair",
            NegotiatedProtocol::default(),
            mesh_webrtc,
            false,
        ),
    ];

    for (label, protocol, stored, expected) in cases {
        assert_eq!(
            joiner_supports_sticky_plan(protocol, stored),
            *expected,
            "{label}"
        );
    }
}

#[test]
fn host_invalid_flags_absent_and_unpairable_hosts() {
    // `host_invalid` is the re-plan trigger for both membership-touching
    // events. It must fire when the stored host is absent, recorded as None,
    // or — the reconnect-with-downgraded-capabilities race — still a member
    // but no longer capable of the stored session; and must stay quiet for a
    // present, capable host and for non-host topologies.
    let host_id = PlayerId::new_v4();
    let other = PlayerId::new_v4();
    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(host_id),
    };

    // Present and fully capable: valid.
    assert!(!stored.host_invalid(&[v3_full(host_id, "Host"), v3_full(other, "Other")]));

    // Absent from the member list: invalid.
    assert!(stored.host_invalid(&[v3_full(other, "Other")]));

    // No host recorded at all: invalid.
    let hostless = ActiveSessionPlan {
        host: None,
        ..stored
    };
    assert!(hostless.host_invalid(&[v3_full(host_id, "Host")]));

    // Present but downgraded to relay-only (cannot run host+webrtc): invalid —
    // a member-but-unpairable host would otherwise wedge forever (departure
    // re-planning never fires for a member that stays seated).
    assert!(stored.host_invalid(&[
        relay_only_member(host_id, "DowngradedHost"),
        v3_full(other, "Other"),
    ]));

    // Present with the transport but not the host topology: invalid too (the
    // predicate is the full sticky pair, not the transport alone).
    assert!(stored.host_invalid(&[
        member(
            host_id,
            "MeshOnlyHost",
            3,
            vec![Transport::Relay, Transport::WebRtc],
            vec![Topology::Relay, Topology::Mesh],
        ),
        v3_full(other, "Other"),
    ]));

    // Non-host topologies have no host parameter to invalidate.
    let mesh = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    assert!(!mesh.host_invalid(&[v3_full(other, "Other")]));
    assert!(!mesh.host_invalid(&[]));
}

#[test]
fn direct_host_reconnect_and_failover_revalidate_endpoint_availability() {
    let old_host = PlayerId::new_v4();
    let replacement = PlayerId::new_v4();
    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::Direct,
        host: Some(old_host),
    };
    let mut old_host_without_endpoint = member(
        old_host,
        "OldHost",
        3,
        vec![Transport::Relay, Transport::Direct],
        vec![Topology::Relay, Topology::Host],
    );
    old_host_without_endpoint.direct_endpoint = None;
    let replacement_with_endpoint = member(
        replacement,
        "Replacement",
        3,
        vec![Transport::Relay, Transport::Direct],
        vec![Topology::Relay, Topology::Host],
    );

    assert!(
        stored.host_invalid(&[
            old_host_without_endpoint.clone(),
            replacement_with_endpoint.clone()
        ]),
        "a Direct host that reconnects without endpoint metadata cannot remain authoritative"
    );

    let resolved = membership_session_decision(
        Some(stored),
        Some(old_host),
        vec![old_host_without_endpoint.clone(), replacement_with_endpoint],
    );
    assert_eq!(resolved.decision.host, Some(replacement));
    assert_eq!(
        resolved
            .decision
            .plan_for(old_host, Vec::new())
            .direct_endpoint,
        Some(crate::protocol::DirectEndpoint {
            host: "127.0.0.1".to_string(),
            port: 7777,
        })
    );
    assert!(resolved.is_replan);

    let no_replacement = membership_session_decision(
        Some(stored),
        Some(old_host),
        vec![old_host_without_endpoint],
    );
    assert_eq!(no_replacement.decision.topology, Topology::Relay);
    assert_eq!(no_replacement.decision.transport, Transport::Relay);
    assert_eq!(no_replacement.active_plan_update, Some(None));
    assert!(!no_replacement.is_replan);
}

#[test]
fn membership_decision_preserves_or_replaces_host_by_session_path() {
    let incumbent = PlayerId::new_v4();
    let departed = PlayerId::new_v4();
    let early = PlayerId::new_v4();
    let authority = PlayerId::new_v4();

    let host_plan = |host| ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(host),
    };
    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = base_time();
    let mut authority_member = v3_full(authority, "Authority");
    authority_member.joined_at = base_time() + jiff::SignedDuration::from_secs(1);

    let cases = vec![
        (
            "valid incumbent host remains sticky",
            host_plan(incumbent),
            vec![v3_full(incumbent, "Incumbent"), authority_member.clone()],
            Some(incumbent),
            false,
        ),
        (
            "invalid host is replaced by capable authority",
            host_plan(departed),
            vec![early_member.clone(), authority_member.clone()],
            Some(authority),
            true,
        ),
        (
            "incapable authority cannot displace capable fallback",
            host_plan(departed),
            vec![
                early_member.clone(),
                relay_only_member(authority, "Authority"),
            ],
            Some(early),
            true,
        ),
        (
            "non-host topology remains hostless",
            ActiveSessionPlan {
                topology: Topology::Mesh,
                transport: Transport::WebRtc,
                host: None,
            },
            vec![early_member, authority_member],
            None,
            false,
        ),
    ];

    for (name, stored, members, expected_host, expected_replan) in cases {
        let resolved = membership_session_decision(Some(stored), Some(authority), members);
        let expected_update = expected_replan
            .then(|| Some(host_plan(expected_host.expect("a replan elects a host"))));
        assert_eq!(
            resolved.decision.host, expected_host,
            "{name}: published host identity"
        );
        assert_eq!(
            resolved.active_plan_update, expected_update,
            "{name}: persisted sticky-plan update"
        );
        assert_eq!(
            resolved.is_replan, expected_replan,
            "{name}: replan classification"
        );
    }
}

// ---------------------------------------------------------------------------
// ice_servers gating.
// ---------------------------------------------------------------------------

#[test]
fn ice_servers_empty_when_transport_not_webrtc() {
    // Host + Direct path: ICE servers must be empty even though config has them.
    let members = vec![
        member(
            PlayerId::new_v4(),
            "A",
            3,
            vec![Transport::Relay, Transport::Direct],
            vec![Topology::Relay, Topology::Host],
        ),
        member(
            PlayerId::new_v4(),
            "B",
            3,
            vec![Transport::Relay, Transport::Direct],
            vec![Topology::Relay, Topology::Host],
        ),
    ];
    let cfg = host_config();
    let decision = choose_session_plan("game", None, members, &cfg);
    assert_eq!(decision.transport, Transport::Direct);
    // A non-WebRTC plan carries no ICE even though the config supplies a STUN list.
    let recipient = members_first_id(&decision);
    let ice = ice_for(
        &decision,
        recipient,
        &cfg,
        &crate::config::TurnConfig::default(),
        0,
    );
    assert!(ice.is_empty());
    let plan = decision.plan_for(recipient, ice);
    assert!(plan.ice_servers.is_empty());
}

/// Helper: pick any member id from a decision (for plan_for in a small test).
fn members_first_id(decision: &super::session_policy::SessionPlanDecision) -> PlayerId {
    decision
        .members
        .first()
        .expect("at least one member")
        .player_id
}

// ---------------------------------------------------------------------------
// Emission tests (server + mpsc harness).
// ---------------------------------------------------------------------------

static PORT: AtomicU16 = AtomicU16::new(53000);

fn next_addr() -> SocketAddr {
    let port = PORT.fetch_add(1, Ordering::Relaxed);
    format!("127.0.0.1:{port}").parse().expect("valid addr")
}

/// Build a server with the given session config and a fully-inert TURN config
/// ([`turn_off`]: disabled, no STUN), so the P3 emission tests continue to observe
/// ICE coming *only* from `session.ice_servers`. The P4 ICE-emission tests use
/// [`create_server_with_session_and_turn`] to supply an active `[turn]` block.
async fn create_server_with_session(session: SessionConfig) -> Arc<EnhancedGameServer> {
    create_server_with_session_and_turn(session, turn_off()).await
}

/// Build a server with the given session **and** TURN config, so the P4 ICE-
/// emission tests can exercise minted TURN credentials end to end.
async fn create_server_with_session_and_turn(
    session: SessionConfig,
    turn: crate::config::TurnConfig,
) -> Arc<EnhancedGameServer> {
    create_server_with_configs(session, turn, ServerConfig::default()).await
}

/// Build a session test server with explicit maintenance timing when needed.
async fn create_server_with_configs(
    session: SessionConfig,
    turn: crate::config::TurnConfig,
    config: ServerConfig,
) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        config,
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        session,
        turn,
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct test server")
}

async fn register_client(
    server: &EnhancedGameServer,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(16);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            next_addr(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    (player_id, receiver)
}

fn v3_webrtc() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Host, Topology::Mesh],
    }
}

/// A v3 client that negotiated ONLY the relay transport/topology: a valid v3
/// peer (it may receive `SessionPlan`s) whose data path is the floor — it can
/// never run, nor host, a non-relay session.
fn v3_relay_only() -> NegotiatedProtocol {
    NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay],
        topologies: vec![Topology::Relay],
    }
}

async fn recv(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) -> Arc<ServerMessage> {
    timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("message present")
}

async fn assert_silent(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    match timeout(Duration::from_millis(100), receiver.recv()).await {
        Err(_) => {}
        Ok(Some(message)) => panic!("expected no message to be delivered, got {message:?}"),
        Ok(None) => panic!("channel closed while checking for silence"),
    }
}

fn player_info(id: PlayerId, name: &str, is_authority: bool) -> PlayerInfo {
    PlayerInfo {
        id,
        name: name.to_string(),
        is_authority,
        is_ready: true,
        connected_at: Some(base_time()),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "region-a".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    }
}

fn finalized(
    game_name: &str,
    members: Vec<PlayerInfo>,
    authority: Option<PlayerId>,
) -> FinalizedRoom {
    FinalizedRoom {
        game_name: game_name.to_string(),
        authority_player: authority,
        members,
    }
}

async fn emit_session_plan_for_published_members(
    server: &EnhancedGameServer,
    room_id: &RoomId,
    finalized: &FinalizedRoom,
) {
    let members: Vec<PlayerId> = finalized.members.iter().map(|member| member.id).collect();
    publish_room_members(server, room_id, &members).await;
    server.emit_session_plan(room_id, finalized).await;
}

async fn publish_room_members(server: &EnhancedGameServer, room_id: &RoomId, members: &[PlayerId]) {
    for member in members {
        if server.get_client_room(member).await != Some(*room_id) {
            server.assign_client_to_room(member, *room_id).await;
        }
    }
}

async fn unpublish_room_member(server: &EnhancedGameServer, player_id: &PlayerId) {
    let delivery = server
        .connection_manager
        .clear_room_assignment(player_id)
        .expect("fixture member remains connected");
    server
        .message_coordinator
        .register_local_client(*player_id, None, delivery)
        .await
        .expect("fixture route removal succeeds");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_game_builder_gates_each_plan_by_that_exact_members_version() {
    let server = create_server_with_session(mesh_config()).await;
    let (v3_member, _v3_rx) = register_client(&server).await;
    let (v2_member, _v2_rx) = register_client(&server).await;
    server.set_client_protocol(&v3_member, v3_webrtc());

    let room_id = RoomId::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(v3_member, "V3", false),
            player_info(v2_member, "V2", false),
        ],
        None,
    );
    let publication = (server.start_game_publisher(room_id).builder())(
        &finalized,
        Arc::new(ServerMessage::GameStarting {
            peer_connections: Vec::new(),
        }),
    );

    let message_counts: Vec<_> = publication
        .recipient_messages
        .iter()
        .map(|batch| (batch.player_id, batch.messages.len()))
        .collect();
    assert_eq!(
        message_counts,
        vec![(v3_member, 2), (v2_member, 1)],
        "only the exact v3 recipient gets GameStarting plus SessionPlan"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn start_game_builder_accumulates_turn_credentials_for_every_recipient() {
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let mut members = Vec::new();
    for name in ["A", "B"] {
        let (id, _rx) = register_client(&server).await;
        server.set_client_protocol(&id, v3_webrtc());
        members.push(player_info(id, name, false));
    }

    let room_id = RoomId::new_v4();
    let finalized = finalized("mesh-game", members, None);
    let before = selection_counters(&server);
    let publication = (server.start_game_publisher(room_id).builder())(
        &finalized,
        Arc::new(ServerMessage::GameStarting {
            peer_connections: Vec::new(),
        }),
    );

    assert_eq!(publication.recipient_messages.len(), 2);
    assert_eq!(
        selection_counters(&server),
        before,
        "metrics remain deferred until GameStarting commits"
    );

    (publication.after_game_starting)();
    let after = selection_counters(&server);
    assert_eq!(
        after.turn_credentials_issued,
        before.turn_credentials_issued + 2,
        "the deferred hook accumulates one mint from every recipient"
    );
    assert_eq!(
        after.session_plans_emitted,
        before.session_plans_emitted + 1
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_all_v3_mesh_room_sends_one_plan_each_with_correct_initiate() {
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    let alice_plan = match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("alice expected SessionPlan, got {other:?}"),
    };
    let bob_plan = match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("bob expected SessionPlan, got {other:?}"),
    };

    for plan in [&alice_plan, &bob_plan] {
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.fallback, Transport::Relay);
        assert!(plan.host.is_none());
        assert_eq!(plan.peers.len(), 1);
        assert_eq!(plan.ice_servers.len(), 1);
    }

    // Each names the other, and exactly one initiates (glare avoidance).
    assert_eq!(alice_plan.peers[0].player_id, bob);
    assert_eq!(bob_plan.peers[0].player_id, alice);
    assert_ne!(alice_plan.peers[0].initiate, bob_plan.peers[0].initiate);
    assert_eq!(alice_plan.peers[0].initiate, alice < bob);

    // Exactly one plan per recipient.
    assert_silent(&mut alice_rx).await;
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_host_room_pairs_clients_with_host() {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client_a, mut client_a_rx) = register_client(&server).await;
    let (client_b, mut client_b_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&client_a, v3_webrtc());
    server.set_client_protocol(&client_b, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "host-game",
        vec![
            player_info(host, "Host", true),
            player_info(client_a, "ClientA", false),
            player_info(client_b, "ClientB", false),
        ],
        Some(host),
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    // Host receives a plan listing both clients, all initiate=false.
    let host_plan = match recv(&mut host_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("host expected SessionPlan, got {other:?}"),
    };
    assert_eq!(host_plan.topology, Topology::Host);
    assert_eq!(host_plan.host, Some(host));
    assert_eq!(host_plan.peers.len(), 2);
    assert!(host_plan.peers.iter().all(|p| !p.initiate));

    // Each client receives a plan with the host only, initiate=true.
    for rx in [&mut client_a_rx, &mut client_b_rx] {
        let plan = match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => plan.clone(),
            other => panic!("client expected SessionPlan, got {other:?}"),
        };
        assert_eq!(plan.peers.len(), 1);
        assert_eq!(plan.peers[0].player_id, host);
        assert!(plan.peers[0].initiate);
        assert!(plan.peers[0].is_authority);
    }

    assert_silent(&mut host_rx).await;
    assert_silent(&mut client_a_rx).await;
    assert_silent(&mut client_b_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_default_config_finalizes_v3_webrtc_room_to_mesh() {
    // The shipped default is mesh-first (#729): a default-config room of
    // v3 + webrtc members settles on the richest rung (Mesh + WebRtc) instead
    // of the relay floor. The explicit relay-desired opt-out is pinned by
    // `emit_relay_desired_config_sends_explicit_no_peer_plan_to_v3_room`.
    let server = create_server_with_session(SessionConfig::default()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    let alice_plan = match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("alice expected SessionPlan, got {other:?}"),
    };
    let bob_plan = match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("bob expected SessionPlan, got {other:?}"),
    };

    for plan in [&alice_plan, &bob_plan] {
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.fallback, Transport::Relay);
        assert_eq!(plan.peers.len(), 1);
    }
    // No static ICE and no `[turn]` block: the plan carries no ICE list (the
    // empty list is skipped on the wire, nothing is minted or counted).
    assert!(alice_plan.ice_servers.is_empty());
    assert!(bob_plan.ice_servers.is_empty());
    // Each names the other, and exactly one initiates (glare avoidance).
    assert_eq!(alice_plan.peers[0].player_id, bob);
    assert_eq!(bob_plan.peers[0].player_id, alice);
    assert_ne!(alice_plan.peers[0].initiate, bob_plan.peers[0].initiate);
    assert_silent(&mut alice_rx).await;
    assert_silent(&mut bob_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_relay_desired_config_sends_explicit_no_peer_plan_to_v3_room() {
    // Pinning the relay-first opt-out (#729): `default_topology: "relay"`
    // caps the desired ceiling at the relay floor, so even an all-v3+webrtc
    // room gets the explicit no-peer relay plan instead of a WebRTC rung.
    let server = create_server_with_session(SessionConfig {
        default_topology: Topology::Relay,
        ..SessionConfig::default()
    })
    .await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    for receiver in [&mut alice_rx, &mut bob_rx] {
        match recv(receiver).await.as_ref() {
            ServerMessage::SessionPlan(plan) => {
                assert_eq!(plan.topology, Topology::Relay);
                assert_eq!(plan.transport, Transport::Relay);
                assert!(plan.peers.is_empty());
            }
            other => panic!("expected explicit relay plan, got {other:?}"),
        }
        assert_silent(receiver).await;
    }
}

// ---------------------------------------------------------------------------
// P4 ICE / TURN emission.
// ---------------------------------------------------------------------------

/// A `mesh` `SessionConfig` with *no* static `ice_servers`, so every ICE entry a
/// recipient receives comes purely from the `[turn]` block (clean assertions).
fn mesh_config_no_static_ice() -> SessionConfig {
    SessionConfig {
        default_topology: Topology::Mesh,
        ice_servers: Vec::new(),
        ..SessionConfig::default()
    }
}

/// An enabled static-secret `[turn]` block with a STUN url and a TURN url.
fn enabled_turn() -> crate::config::TurnConfig {
    crate::config::TurnConfig {
        enabled: true,
        static_auth_secret: "super-secret".to_string(),
        urls: vec![TURN_URL.to_string()],
        stun_urls: vec![TURN_STUN_URL.to_string()],
        credential_ttl_secs: TURN_CREDENTIAL_TTL_SECS,
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_webrtc_room_with_turn_gives_each_recipient_distinct_credentials() {
    // Acceptance (a): with `[turn]` enabled, each recipient's SessionPlan carries
    // the public STUN entry plus a TURN entry whose username embeds *that*
    // recipient's id — distinct, time-limited credentials per player.
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    let alice_plan = match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("alice expected SessionPlan, got {other:?}"),
    };
    let bob_plan = match recv(&mut bob_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("bob expected SessionPlan, got {other:?}"),
    };

    // Each plan: STUN entry (credential-less) followed by a TURN entry (with creds).
    for plan in [&alice_plan, &bob_plan] {
        assert_eq!(plan.ice_servers.len(), 2, "STUN + TURN");
        assert_eq!(plan.ice_servers[0].urls, vec![TURN_STUN_URL]);
        assert!(plan.ice_servers[0].username.is_none());
        assert!(plan.ice_servers[0].credential.is_none());
        assert_eq!(plan.ice_servers[1].urls, vec![TURN_URL]);
        assert!(plan.ice_servers[1].username.is_some());
        assert!(plan.ice_servers[1].credential.is_some());
    }

    let alice_user = alice_plan.ice_servers[1].username.clone().unwrap();
    let bob_user = bob_plan.ice_servers[1].username.clone().unwrap();
    // Each username embeds the recipient's own id.
    assert!(alice_user.ends_with(&alice.to_string()));
    assert!(bob_user.ends_with(&bob.to_string()));
    // Distinct usernames and credentials per recipient...
    assert_ne!(alice_user, bob_user);
    assert_ne!(
        alice_plan.ice_servers[1].credential,
        bob_plan.ice_servers[1].credential
    );
    // ...but a shared expiry (one `now` captured per finalize): the `{expiry}:`
    // prefix is identical.
    let alice_expiry = alice_user.split(':').next().unwrap();
    let bob_expiry = bob_user.split(':').next().unwrap();
    assert_eq!(alice_expiry, bob_expiry, "all members share one expiry");
    // Expiry is in the future (now + ttl), not a wrapped/past value.
    let expiry: i64 = alice_expiry.parse().expect("expiry is an integer");
    assert!(expiry > jiff::Timestamp::now().as_second());
}

/// A recipient that never negotiated this session's (topology, transport) is
/// told the truth — `peers: []` and the relay fallback — so it can never run
/// ICE for this session. Minting for it hands out live TURN credentials that
/// can only be used as free relay capacity, the exact reason the pre-gather
/// path refuses to mint for such a recipient.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn non_pairable_recipient_receives_no_minted_turn_credentials() {
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let (capable, _capable_rx) = register_client(&server).await;
    let (seat_filler, _seat_filler_rx) = register_client(&server).await;
    server.set_client_protocol(&capable, v3_webrtc());
    server.set_client_protocol(&seat_filler, v3_relay_only());

    // A mesh + WebRTC session whose late joiner negotiated relay only.
    let decision = SessionPlanDecision {
        generation: uuid::Uuid::new_v4(),
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
        members: vec![
            v3_full(capable, "Capable"),
            member(
                seat_filler,
                "SeatFiller",
                3,
                vec![Transport::Relay],
                vec![Topology::Relay],
            ),
        ],
    };
    assert!(
        decision.pairable(&decision.members[0]),
        "the capable fixture member participates in the production pairing decision"
    );
    assert!(
        !decision.pairable(&decision.members[1]),
        "fixture precondition: the seat filler can never appear in this session's pairs"
    );
    let now_unix = jiff::Timestamp::now().as_second();

    let (capable_message, capable_minted) = server
        .build_session_plan_message(&decision, capable, Some(now_unix))
        .expect("a v3 recipient receives a plan");
    assert_eq!(
        capable_minted, 1,
        "a pairable recipient still receives its own TURN credential"
    );
    match capable_message.as_ref() {
        ServerMessage::SessionPlan(plan) => assert!(
            plan.ice_servers
                .iter()
                .any(|server| server.username.is_some()),
            "a pairable recipient's plan carries credentials"
        ),
        other => panic!("expected SessionPlan, got {other:?}"),
    }

    let (message, minted) = server
        .build_session_plan_message(&decision, seat_filler, Some(now_unix))
        .expect("a v3 recipient receives a plan even when it cannot pair");
    match message.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert!(
                plan.peers.is_empty(),
                "a non-pairable recipient has no P2P peers"
            );
            assert!(
                plan.ice_servers.is_empty(),
                "a non-pairable recipient must receive no ICE it could never use: {:?}",
                plan.ice_servers
            );
        }
        other => panic!("expected SessionPlan, got {other:?}"),
    }
    assert_eq!(
        minted, 0,
        "no TURN credential may be issued to a recipient that cannot join the session"
    );
}

/// The mixed-path observation seam (issue #421): a non-relay publication over
/// members that include one which cannot run the sticky pair counts that
/// member exactly once per publication; the relay floor and fully capable
/// memberships count nothing.
///
/// Miri skips this: the observer is plain counting over an in-memory decision
/// (no unsafe, no concurrency); the production wiring is pinned end to end by
/// the drifted-reconnect e2e metric assertions, which run natively.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn mixed_path_membership_is_observed_per_publication() {
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let room_id = RoomId::new_v4();

    let mesh_webrtc = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    let capable = v3_full(PlayerId::new_v4(), "Capable");
    let drifted = relay_only_member(PlayerId::new_v4(), "DriftedReconnector");
    let decision = mesh_webrtc.decision_with(vec![capable.clone(), drifted.clone()]);

    server.observe_mixed_path_members(&room_id, &decision);
    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        1,
        "one incapable member in a non-relay publication counts once"
    );

    // A second publication over the same membership observes them again.
    server.observe_mixed_path_members(
        &room_id,
        &mesh_webrtc.decision_with(vec![capable.clone(), drifted.clone()]),
    );
    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        2,
        "each publication counts the members it observed"
    );

    // A fully capable non-relay membership counts nothing.
    let all_capable =
        mesh_webrtc.decision_with(vec![capable.clone(), v3_full(PlayerId::new_v4(), "B")]);
    server.observe_mixed_path_members(&room_id, &all_capable);
    // ...and the relay floor is never observed by definition.
    let floor = SessionPlanDecision {
        generation: uuid::Uuid::new_v4(),
        topology: Topology::Relay,
        transport: Transport::Relay,
        host: None,
        members: vec![capable, drifted],
    };
    server.observe_mixed_path_members(&room_id, &floor);
    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .transport
            .mixed_path_members_observed,
        2,
        "capable memberships and the relay floor must not move the counter"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_webrtc_room_with_turn_disabled_carries_only_public_stun() {
    // Acceptance (b): with `[turn]` disabled but `stun_urls` set, each plan carries
    // only the public STUN entry — no credentials.
    let turn = crate::config::TurnConfig {
        enabled: false,
        ..enabled_turn()
    };
    let server = create_server_with_session_and_turn(mesh_config_no_static_ice(), turn).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    for rx in [&mut alice_rx, &mut bob_rx] {
        let plan = match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => plan.clone(),
            other => panic!("expected SessionPlan, got {other:?}"),
        };
        assert_eq!(plan.ice_servers.len(), 1, "STUN only when TURN disabled");
        assert_eq!(plan.ice_servers[0].urls, vec![TURN_STUN_URL]);
        assert!(plan.ice_servers[0].username.is_none());
        assert!(plan.ice_servers[0].credential.is_none());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_webrtc_room_prepends_static_ice_then_turn() {
    // The operator's static `session.ice_servers` are preserved verbatim and come
    // first; the TURN-derived STUN + TURN entries follow.
    let server = create_server_with_session_and_turn(mesh_config(), enabled_turn()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    // Bob is registered (so the mesh has two v3 members and resolves to webrtc) but
    // his plan is not asserted on here.
    let (bob, _bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    let alice_plan = match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("alice expected SessionPlan, got {other:?}"),
    };
    // Static STUN (from mesh_config), then TURN STUN, then TURN creds: 3 entries.
    assert_eq!(alice_plan.ice_servers.len(), 3);
    // The operator's static entry is first and untouched.
    assert_eq!(alice_plan.ice_servers[0].urls, vec![STATIC_STUN_URL]);
    assert!(alice_plan.ice_servers[0].username.is_none());
    assert!(alice_plan.ice_servers[0].credential.is_none());
    assert_eq!(
        alice_plan.ice_servers[1].urls,
        vec![TURN_STUN_URL],
        "the [turn] STUN entry must remain between static ICE and minted TURN"
    );
    assert!(alice_plan.ice_servers[1].username.is_none());
    assert!(alice_plan.ice_servers[1].credential.is_none());
    // The last entry is the minted TURN credential.
    assert_eq!(alice_plan.ice_servers[2].urls, vec![TURN_URL]);
    assert!(alice_plan.ice_servers[2].username.is_some());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_host_direct_room_carries_empty_ice_even_with_turn_enabled() {
    // Host+Direct is non-WebRTC: it must carry an empty ICE list regardless of the
    // `[turn]` block (ICE is only meaningful for WebRTC).
    let cfg = SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ice_servers: Vec::new(),
        ..SessionConfig::default()
    };
    let server = create_server_with_session_and_turn(cfg, enabled_turn()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client, mut client_rx) = register_client(&server).await;
    // Direct-capable (no WebRTC) v3 members so the room resolves to Host+Direct.
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    server.set_client_protocol(&host, direct.clone());
    server.set_client_protocol(&client, direct);

    let room_id = uuid::Uuid::new_v4();
    let mut host_info = player_info(host, "Host", true);
    host_info.connection_info = Some(Box::new(ConnectionInfo::Direct {
        host: "192.0.2.10".to_string(),
        port: 7777,
    }));
    let finalized = finalized(
        "host-game",
        vec![host_info, player_info(client, "Client", false)],
        Some(host),
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    for rx in [&mut host_rx, &mut client_rx] {
        let plan = match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => plan.clone(),
            other => panic!("expected SessionPlan, got {other:?}"),
        };
        assert_eq!(plan.transport, Transport::Direct);
        assert_eq!(
            plan.direct_endpoint,
            Some(crate::protocol::DirectEndpoint {
                host: "192.0.2.10".to_string(),
                port: 7777,
            })
        );
        assert!(
            plan.ice_servers.is_empty(),
            "a non-WebRTC plan carries no ICE even with TURN enabled"
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_host_direct_room_without_endpoint_falls_back_to_relay() {
    // Regression for #251: advertising Host + Direct capabilities is not enough
    // to make that rung executable. Without a self-declared direct endpoint from
    // an eligible host, every recipient must receive the relay floor instead.
    let cfg = SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    };
    let server = create_server_with_session_and_turn(cfg, turn_off()).await;
    let (authority, mut authority_rx) = register_client(&server).await;
    let (client, mut client_rx) = register_client(&server).await;
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    server.set_client_protocol(&authority, direct.clone());
    server.set_client_protocol(&client, direct);

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "host-game",
        vec![
            player_info(authority, "Authority", true),
            player_info(client, "Client", false),
        ],
        Some(authority),
    );

    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;

    for rx in [&mut authority_rx, &mut client_rx] {
        let plan = match recv(rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => plan.clone(),
            other => panic!("expected SessionPlan, got {other:?}"),
        };
        assert_eq!(plan.topology, Topology::Relay);
        assert_eq!(plan.transport, Transport::Relay);
        assert_eq!(plan.host, None);
        assert!(plan.peers.is_empty());
    }
}

// ---------------------------------------------------------------------------
// P5 metric increments at finalize (emit_session_plan).
// ---------------------------------------------------------------------------

/// Snapshot of the P5 selection counters for compact before/after assertions.
#[derive(Debug, PartialEq, Eq)]
struct SelectionCounters {
    session_plans_emitted: u64,
    topology_mesh: u64,
    topology_host: u64,
    topology_relay: u64,
    transport_webrtc: u64,
    transport_direct: u64,
    transport_relay: u64,
    turn_credentials_issued: u64,
}

fn selection_counters(server: &EnhancedGameServer) -> SelectionCounters {
    let m = &server.metrics;
    SelectionCounters {
        session_plans_emitted: m.session_plans_emitted.load(Ordering::Relaxed),
        topology_mesh: m.topology_mesh_selected.load(Ordering::Relaxed),
        topology_host: m.topology_host_selected.load(Ordering::Relaxed),
        topology_relay: m.topology_relay_selected.load(Ordering::Relaxed),
        transport_webrtc: m.transport_webrtc_selected.load(Ordering::Relaxed),
        transport_direct: m.transport_direct_selected.load(Ordering::Relaxed),
        transport_relay: m.transport_relay_selected.load(Ordering::Relaxed),
        turn_credentials_issued: m.turn_credentials_issued.load(Ordering::Relaxed),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_mesh_webrtc_finalize_increments_topology_transport_and_session_plans() {
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    let before = selection_counters(&server);
    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;
    // Drain the two plans so the receivers stay alive for the duration.
    let _ = recv(&mut alice_rx).await;
    let _ = recv(&mut bob_rx).await;
    let after = selection_counters(&server);

    assert_eq!(after.topology_mesh, before.topology_mesh + 1);
    assert_eq!(after.transport_webrtc, before.transport_webrtc + 1);
    assert_eq!(
        after.session_plans_emitted,
        before.session_plans_emitted + 1,
        "exactly one v3 SessionPlan finalize event"
    );
    // No TURN block configured (mesh_config + turn_off) => no credentials minted.
    assert_eq!(
        after.turn_credentials_issued, before.turn_credentials_issued,
        "no TURN credentials when the [turn] block is inert"
    );
    // Untouched counters stay put.
    assert_eq!(after.topology_host, before.topology_host);
    assert_eq!(after.topology_relay, before.topology_relay);
    assert_eq!(after.transport_relay, before.transport_relay);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_mesh_webrtc_with_turn_counts_one_credential_per_recipient() {
    // Two webrtc recipients with an enabled static-secret TURN block => one minted
    // TURN entry per recipient => turn_credentials_issued += 2 for this finalize.
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );

    let before = selection_counters(&server);
    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;
    let _ = recv(&mut alice_rx).await;
    let _ = recv(&mut bob_rx).await;
    let after = selection_counters(&server);

    assert_eq!(
        after.turn_credentials_issued,
        before.turn_credentials_issued + 2,
        "one TURN credential minted per WebRTC recipient (two members)"
    );
    assert_eq!(after.topology_mesh, before.topology_mesh + 1);
    assert_eq!(after.transport_webrtc, before.transport_webrtc + 1);
    assert_eq!(
        after.session_plans_emitted,
        before.session_plans_emitted + 1
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_relay_resolved_finalize_sends_explicit_plan_only_to_v3() {
    // One v3 + one default v2 (relay-only) member => relay floor.
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    // legacy stays v2 / relay-only.

    let room_id = uuid::Uuid::new_v4();
    let finalized = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(legacy, "Legacy", false),
        ],
        None,
    );

    let before = selection_counters(&server);
    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;
    match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Relay);
            assert_eq!(plan.transport, Transport::Relay);
            assert!(plan.peers.is_empty());
            assert!(plan.ice_servers.is_empty());
        }
        other => panic!("v3 member expected explicit relay plan, got {other:?}"),
    }
    assert_silent(&mut legacy_rx).await;
    let after = selection_counters(&server);

    assert_eq!(
        after.topology_relay,
        before.topology_relay + 1,
        "a relay-resolved finalize counts the relay topology"
    );
    assert_eq!(
        after.transport_relay,
        before.transport_relay + 1,
        "a relay-resolved finalize counts the relay transport"
    );
    assert_eq!(
        after.session_plans_emitted,
        before.session_plans_emitted + 1,
        "one explicit v3 relay-plan publication is counted"
    );
    assert_eq!(after.topology_mesh, before.topology_mesh);
    assert_eq!(after.transport_webrtc, before.transport_webrtc);
}

// ---------------------------------------------------------------------------
// Stored ActiveSessionPlan (the sticky per-room decision).
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_session_plan_stores_active_plan_for_non_relay_decisions() {
    // A mesh finalize stores {Mesh, WebRtc, host: None}; a host finalize stores
    // {Host, WebRtc, host: Some(elected)} — the source of truth for late-join
    // and departure re-planning.
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (bob, mut bob_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    server.set_client_protocol(&bob, v3_webrtc());

    let room_id = uuid::Uuid::new_v4();
    let finalized_room = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(bob, "Bob", false),
        ],
        None,
    );
    assert!(
        server.active_session_plan(&room_id).is_none(),
        "no decision is stored before finalize"
    );
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    let _ = recv(&mut alice_rx).await;
    let _ = recv(&mut bob_rx).await;
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
        })
    );

    // Host-topology server: the stored entry carries the elected host.
    let host_server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&host_server).await;
    let (client, mut client_rx) = register_client(&host_server).await;
    host_server.set_client_protocol(&host, v3_webrtc());
    host_server.set_client_protocol(&client, v3_webrtc());

    let host_room_id = uuid::Uuid::new_v4();
    let finalized_host_room = finalized(
        "host-game",
        vec![
            player_info(host, "Host", true),
            player_info(client, "Client", false),
        ],
        Some(host),
    );
    emit_session_plan_for_published_members(&host_server, &host_room_id, &finalized_host_room)
        .await;
    let _ = recv(&mut host_rx).await;
    let _ = recv(&mut client_rx).await;
    assert_eq!(
        host_server.active_session_plan(&host_room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        })
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn emit_session_plan_relay_resolution_removes_stale_stored_entry() {
    // A relay-resolved finalize stores nothing AND removes any stale entry (a
    // room can re-finalize after future definalization flows).
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    // legacy stays on the default v2 / relay-only protocol.

    let room_id = uuid::Uuid::new_v4();
    // Simulate a stale decision from an earlier (richer) finalize.
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
        },
    );

    let finalized_room = finalized(
        "mesh-game",
        vec![
            player_info(alice, "Alice", false),
            player_info(legacy, "Legacy", false),
        ],
        None,
    );
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;

    match recv(&mut alice_rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => {
            assert_eq!(plan.topology, Topology::Relay);
            assert_eq!(plan.transport, Transport::Relay);
            assert!(plan.peers.is_empty());
        }
        other => panic!("expected explicit relay reset, got {other:?}"),
    }
    assert_silent(&mut legacy_rx).await;
    assert!(
        server.active_session_plan(&room_id).is_none(),
        "a relay-resolved finalize must remove the stale stored decision"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn clear_active_session_plan_removes_the_stored_entry() {
    // `clear_active_session_plan` is the room-removal seam: it must actually
    // drop the stored decision. Store one, clear it, and assert it is gone.
    // Kills the `clear_active_session_plan -> ()` (no-op) mutant
    // (session_policy.rs:690): under that mutant the entry would survive.
    let server = create_server_with_session(mesh_config()).await;
    let room_id = uuid::Uuid::new_v4();
    let stored = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    server.active_session_plans.insert(room_id, stored);
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(stored),
        "precondition: the plan is stored before clearing"
    );

    server.clear_active_session_plan(&room_id);

    assert!(
        server.active_session_plan(&room_id).is_none(),
        "clear_active_session_plan must actually remove the stored decision"
    );
}

// ---------------------------------------------------------------------------
// Departure re-planning (host failover) — handle_session_member_departure.
// ---------------------------------------------------------------------------

/// Build a REAL finalized DB room owned by `owner` with `others` as additional
/// members (room is exactly full), so `handle_session_member_departure` —
/// which re-reads membership and `lobby_state` from storage — sees a live
/// finalized session. `supports_authority` is true, so `owner` is the room's
/// authority (and thus the finalize-time host election winner).
async fn finalized_db_room_with(
    server: &EnhancedGameServer,
    owner: PlayerId,
    others: &[(PlayerId, &str)],
) -> crate::protocol::RoomId {
    let max_players = u8::try_from(others.len() + 1).expect("test rooms are small");
    let room = server
        .database
        .create_room(
            "host-game".to_string(),
            None,
            max_players,
            true,
            owner,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("create room");
    for (offset, (id, name)) in others.iter().enumerate() {
        let mut info = player_info(*id, name, false);
        // Members must start NOT ready: the toggle below flips each one to
        // ready (the shared `player_info` fixture defaults to ready).
        info.is_ready = false;
        // Distinct, increasing join times (the owner's `connected_at` is `now`,
        // far after `base_time()`), so post-departure re-election
        // deterministically picks the first `other`.
        info.connected_at = Some(
            base_time()
                + jiff::SignedDuration::from_secs(
                    i64::try_from(offset).expect("test offset fits i64"),
                ),
        );
        server
            .database
            .add_player_to_room(&room.id, info)
            .await
            .expect("add member");
    }

    server
        .database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("transition to lobby");
    let mut all_members = vec![owner];
    all_members.extend(others.iter().map(|(id, _)| *id));
    for id in &all_members {
        server
            .database
            .toggle_player_ready(&room.id, id)
            .await
            .expect("toggle ready");
    }
    let start_snapshot = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists before finalize");
    let expectation = crate::database::FinalizeRoomGameExpectation::from_room(&start_snapshot);
    server
        .database
        .finalize_room_game(&room.id, &expectation)
        .await
        .expect("finalize room");
    let stored = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room exists");
    assert_eq!(stored.lobby_state, crate::protocol::LobbyState::Finalized);
    room.id
}

/// Expect the next message on `rx` to be a `SessionPlan` and return it.
async fn expect_plan(
    rx: &mut mpsc::Receiver<Arc<ServerMessage>>,
    who: &str,
) -> Box<crate::protocol::SessionPlanPayload> {
    match recv(rx).await.as_ref() {
        ServerMessage::SessionPlan(plan) => plan.clone(),
        other => panic!("{who} expected SessionPlan, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_reemits_fresh_plans_with_reelected_host() {
    // Host failover: the stored host departs a Finalized host+webrtc room. The
    // remaining members each receive exactly ONE fresh SessionPlan with the
    // SAME (sticky) topology/transport, the re-elected host (earliest joiner of
    // the remaining — the DB cleared the departed authority), and correct
    // per-recipient peers/initiate. The stored entry is updated and the re-plan
    // event is counted once.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client_a, mut client_a_rx) = register_client(&server).await;
    let (client_b, mut client_b_rx) = register_client(&server).await;
    for id in [&host, &client_a, &client_b] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(client_a, "ClientA"), (client_b, "ClientB")],
    )
    .await;

    // Finalize-time emission stores {Host, WebRtc, host}.
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("host-game", members, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    for (rx, who) in [
        (&mut host_rx, "host"),
        (&mut client_a_rx, "client_a"),
        (&mut client_b_rx, "client_b"),
    ] {
        let _ = expect_plan(rx, who).await;
    }
    assert_eq!(
        server.active_session_plan(&room_id).map(|plan| plan.host),
        Some(Some(host))
    );

    // The host departs: removed from storage (which clears its authority),
    // then the departure hook runs.
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    let plans_before = server.metrics.session_plans_emitted.load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    // client_a joined before client_b (explicit connected_at offsets), so it is
    // the re-elected host.
    let new_host = client_a;
    let plan_a = expect_plan(&mut client_a_rx, "client_a").await;
    let plan_b = expect_plan(&mut client_b_rx, "client_b").await;
    for plan in [&plan_a, &plan_b] {
        assert_eq!(plan.topology, Topology::Host, "topology is sticky");
        assert_eq!(plan.transport, Transport::WebRtc, "transport is sticky");
        assert_eq!(plan.host, Some(new_host), "both plans name the new host");
        assert_eq!(plan.fallback, Transport::Relay);
    }
    // The new host answers its single remaining client.
    assert_eq!(plan_a.peers.len(), 1);
    assert_eq!(plan_a.peers[0].player_id, client_b);
    assert!(!plan_a.peers[0].initiate, "the host initiates to none");
    // The remaining client offers to the new host.
    assert_eq!(plan_b.peers.len(), 1);
    assert_eq!(plan_b.peers[0].player_id, new_host);
    assert!(plan_b.peers[0].initiate, "clients offer to the host");
    assert!(plan_b.peers[0].is_authority);

    // Exactly one plan each; the departed host got nothing.
    assert_silent(&mut client_a_rx).await;
    assert_silent(&mut client_b_rx).await;
    assert_silent(&mut host_rx).await;

    // Stored entry rewritten with the new host; metrics: one re-plan event,
    // finalize counter untouched.
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(new_host),
        })
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1,
        "one departure-triggered re-plan event"
    );
    assert_eq!(
        server.metrics.session_plans_emitted.load(Ordering::Relaxed),
        plans_before,
        "re-plans never count as finalize emissions"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_replan_mints_fresh_turn_credentials_per_recipient() {
    // With an enabled [turn] block, the failover re-plan mints fresh
    // per-recipient credentials (one per remaining member, distinct usernames
    // embedding each recipient's id, one shared expiry) and counts them on the
    // shared turn_credentials_issued counter.
    let server = create_server_with_session_and_turn(host_config(), enabled_turn()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client_a, mut client_a_rx) = register_client(&server).await;
    let (client_b, mut client_b_rx) = register_client(&server).await;
    for id in [&host, &client_a, &client_b] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(client_a, "ClientA"), (client_b, "ClientB")],
    )
    .await;
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("host-game", members, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    for (rx, who) in [
        (&mut host_rx, "host"),
        (&mut client_a_rx, "client_a"),
        (&mut client_b_rx, "client_b"),
    ] {
        let _ = expect_plan(rx, who).await;
    }

    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    let creds_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    let plan_a = expect_plan(&mut client_a_rx, "client_a").await;
    let plan_b = expect_plan(&mut client_b_rx, "client_b").await;
    let turn_user = |plan: &crate::protocol::SessionPlanPayload, who: &str| {
        plan.ice_servers
            .iter()
            .find_map(|server| server.username.clone())
            .unwrap_or_else(|| panic!("{who}'s re-plan must carry a minted TURN credential"))
    };
    let user_a = turn_user(&plan_a, "client_a");
    let user_b = turn_user(&plan_b, "client_b");
    assert!(user_a.ends_with(&client_a.to_string()));
    assert!(user_b.ends_with(&client_b.to_string()));
    assert_ne!(user_a, user_b, "credentials are per recipient");
    // One shared expiry per re-plan event (single captured `now`).
    let expiry_a = user_a.split(':').next().expect("expiry prefix");
    let expiry_b = user_b.split(':').next().expect("expiry prefix");
    assert_eq!(expiry_a, expiry_b);
    let expiry: i64 = expiry_a.parse().expect("expiry is an integer");
    assert!(
        expiry > jiff::Timestamp::now().as_second(),
        "freshly minted credentials expire in the future"
    );

    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        creds_before + 2,
        "one credential minted per remaining recipient"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_replan_skips_v2_members() {
    // Per-recipient v3 gate on the re-plan path: a v2 member (possible
    // mid-session via a seat-filling late join) never receives a SessionPlan;
    // v3 members still get theirs.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (v3_client, mut v3_client_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&v3_client, v3_webrtc());
    // legacy stays on the default v2 / relay-only protocol.

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(v3_client, "V3Client"), (legacy, "Legacy")],
    )
    .await;
    publish_room_members(&server, &room_id, &[host, v3_client, legacy]).await;
    // Hand-store the running decision (a real finalize with a v2 member would
    // have resolved to relay; the v2 member is modeled as a post-finalize
    // seat-filler).
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    // v3_client joined first among the remaining, so it is the new host; it
    // receives a plan. The v2 member receives NOTHING — and, since it cannot
    // run the session, it must not be listed in the new host's peers either.
    let plan = expect_plan(&mut v3_client_rx, "v3_client").await;
    assert_eq!(plan.host, Some(v3_client));
    assert!(
        plan.peers.is_empty(),
        "the v2 member cannot signal and must not appear in the new host's plan"
    );
    assert_silent(&mut legacy_rx).await;
    assert_silent(&mut v3_client_rx).await;
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_election_skips_relay_only_authority() {
    // Capability-aware election: the departed host leaves behind a v3
    // RELAY-ONLY seat-filler that HOLDS AUTHORITY (plain v2 `RequestAuthority`
    // has no version gate) and joined earlier than the other member — so BOTH
    // preference rules (authority, earliest joiner) would pick it if election
    // ignored capabilities. It cannot run the stored host+webrtc session, so
    // the v3+webrtc member must be elected instead. Both remaining members are
    // v3, so both receive the fresh plan, but peer lists are capability-
    // filtered on BOTH sides: the relay-only member's plan has EMPTY peers (it
    // must not be told to offer to the new host; its data path stays the relay
    // fallback) and the new host's plan does not list it; one re-plan event is
    // counted.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (relay_authority, mut relay_authority_rx) = register_client(&server).await;
    let (webrtc_member, mut webrtc_member_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&relay_authority, v3_relay_only());
    server.set_client_protocol(&webrtc_member, v3_webrtc());

    // relay_authority is listed first => earliest `connected_at` among the
    // remaining members (finalized_db_room_with assigns increasing offsets).
    let room_id = finalized_db_room_with(
        &server,
        host,
        &[
            (relay_authority, "RelayAuthority"),
            (webrtc_member, "WebrtcMember"),
        ],
    )
    .await;
    publish_room_members(&server, &room_id, &[host, relay_authority, webrtc_member]).await;
    // The running session is host+webrtc (the relay-only member is modeled as
    // a post-finalize seat-filler; a real finalize with it present would have
    // resolved to the relay floor and stored nothing).
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    // The host departs (clearing its authority); the relay-only member then
    // claims authority before the departure hook runs.
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    assert!(server
        .database
        .update_room_authority(&room_id, Some(relay_authority))
        .await
        .expect("authority update succeeds"));
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    // The v3+webrtc member is elected despite the authority/earliest-joiner
    // preference for the relay-only member.
    let authority_plan = expect_plan(&mut relay_authority_rx, "relay_authority").await;
    let member_plan = expect_plan(&mut webrtc_member_rx, "webrtc_member").await;
    for plan in [&authority_plan, &member_plan] {
        assert_eq!(plan.topology, Topology::Host, "topology is sticky");
        assert_eq!(plan.transport, Transport::WebRtc, "transport is sticky");
        assert_eq!(
            plan.host,
            Some(webrtc_member),
            "the capability filter must exclude the relay-only authority from election"
        );
    }
    // Peer lists are capability-filtered on both sides: the relay-only
    // authority is not told to offer to the new host (empty peers — the relay
    // floor is its data path), and the new host's plan does not list the
    // relay-only member as a client (its only would-be client cannot signal).
    assert!(
        authority_plan.peers.is_empty(),
        "the relay-only member's plan must carry an empty peer list"
    );
    assert!(
        member_plan.peers.is_empty(),
        "the new host's plan must not list the transport-incapable member"
    );
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(webrtc_member),
        })
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1,
        "one re-plan event"
    );

    // Exactly one plan each; the departed host got nothing.
    assert_silent(&mut relay_authority_rx).await;
    assert_silent(&mut webrtc_member_rx).await;
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_failover_replan_filters_peer_lists_to_session_capable_members() {
    // End-to-end failover shape of the capability filter across THREE remaining
    // members {relay-only, capable_a, capable_b}: capable_a (earliest capable
    // joiner) is elected; its host plan lists ONLY capable_b; capable_b's plan
    // still targets the new host (initiate=true); the relay-only member — a v3
    // recipient — receives its plan with EMPTY peers (it must not be told to
    // offer to the host). Every plan names the same elected host.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (relay_only, mut relay_only_rx) = register_client(&server).await;
    let (capable_a, mut capable_a_rx) = register_client(&server).await;
    let (capable_b, mut capable_b_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&relay_only, v3_relay_only());
    server.set_client_protocol(&capable_a, v3_webrtc());
    server.set_client_protocol(&capable_b, v3_webrtc());

    // relay_only is listed first => earliest joiner among the remaining (it
    // would win the election if the capability filter were ignored).
    let room_id = finalized_db_room_with(
        &server,
        host,
        &[
            (relay_only, "RelayOnly"),
            (capable_a, "CapableA"),
            (capable_b, "CapableB"),
        ],
    )
    .await;
    publish_room_members(&server, &room_id, &[host, relay_only, capable_a, capable_b]).await;
    // The running session is host+webrtc (the relay-only member is modeled as
    // a post-finalize seat-filler; a real finalize with it present would have
    // resolved to the relay floor and stored nothing).
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    let relay_only_plan = expect_plan(&mut relay_only_rx, "relay_only").await;
    let plan_a = expect_plan(&mut capable_a_rx, "capable_a").await;
    let plan_b = expect_plan(&mut capable_b_rx, "capable_b").await;
    for plan in [&relay_only_plan, &plan_a, &plan_b] {
        assert_eq!(plan.topology, Topology::Host, "topology is sticky");
        assert_eq!(plan.transport, Transport::WebRtc, "transport is sticky");
        assert_eq!(
            plan.host,
            Some(capable_a),
            "the earliest session-capable joiner is elected"
        );
    }

    // The new host's star contains only the capable client.
    assert_eq!(
        plan_a.peers.len(),
        1,
        "the host's plan lists only session-capable clients"
    );
    assert_eq!(plan_a.peers[0].player_id, capable_b);
    assert!(!plan_a.peers[0].initiate, "the host initiates to none");

    // The capable client still offers to the new host.
    assert_eq!(plan_b.peers.len(), 1);
    assert_eq!(plan_b.peers[0].player_id, capable_a);
    assert!(
        plan_b.peers[0].initiate,
        "capable clients offer to the host"
    );

    // The relay-only member's plan instructs no pairing at all.
    assert!(
        relay_only_plan.peers.is_empty(),
        "a relay-only member must not be told to initiate to the host"
    );

    // Exactly one plan each; the departed host got nothing.
    assert_silent(&mut relay_only_rx).await;
    assert_silent(&mut capable_a_rx).await;
    assert_silent(&mut capable_b_rx).await;
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
async fn running_direct_endpoint_loss_elects_ready_peer_and_ignores_other_sessions() {
    let server = create_server_with_session(SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    })
    .await;
    let (host, mut host_rx) = register_client(&server).await;
    let (peer, mut peer_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    for id in [host, peer] {
        server.set_client_protocol(&id, direct.clone());
    }
    let room_id =
        finalized_db_room_with(&server, host, &[(peer, "Peer"), (legacy, "Legacy")]).await;
    publish_room_members(&server, &room_id, &[host, peer, legacy]).await;
    let endpoint = ConnectionInfo::Direct {
        host: "192.0.2.50".into(),
        port: 5555,
    };
    for plan in [
        None,
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        }),
        Some(ActiveSessionPlan {
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
        }),
    ] {
        if let Some(plan) = plan {
            server.active_session_plans.insert(room_id, plan);
        } else {
            server.active_session_plans.remove(&room_id);
        }
        server
            .handle_provide_connection_info(&host, endpoint.clone())
            .await;
        assert_silent(&mut host_rx).await;
        assert_silent(&mut peer_rx).await;
    }
    server
        .handle_provide_connection_info(&peer, endpoint.clone())
        .await;
    let active = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::Direct,
        host: Some(host),
    };
    server.active_session_plans.insert(room_id, active);
    let before = server.metrics.snapshot().await.transport;
    server
        .handle_provide_connection_info(
            &host,
            ConnectionInfo::Direct {
                host: "0.0.0.0".into(),
                port: 0,
            },
        )
        .await;
    let host_plan = expect_plan(&mut host_rx, "old host").await;
    let peer_plan = expect_plan(&mut peer_rx, "replacement host").await;
    assert_eq!(host_plan.generation, peer_plan.generation);
    for plan in [&host_plan, &peer_plan] {
        assert_eq!(plan.host, Some(peer));
        assert_eq!(plan.topology, Topology::Host);
        assert_eq!(plan.transport, Transport::Direct);
        assert_eq!(
            plan.direct_endpoint,
            crate::protocol::DirectEndpoint::from_connection_info(&endpoint)
        );
        assert!(plan.ice_servers.is_empty());
    }
    assert_eq!(host_plan.peers.len(), 1);
    assert_eq!(host_plan.peers[0].player_id, peer);
    assert!(host_plan.peers[0].initiate);
    assert_eq!(peer_plan.peers.len(), 1);
    assert_eq!(peer_plan.peers[0].player_id, host);
    assert!(!peer_plan.peers[0].initiate);
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            host: Some(peer),
            ..active
        })
    );
    let after = server.metrics.snapshot().await.transport;
    assert_eq!(
        after.session_replans_emitted,
        before.session_replans_emitted + 1
    );
    assert_eq!(
        after.turn_credentials_issued,
        before.turn_credentials_issued
    );
    assert_silent(&mut legacy_rx).await;
    assert_silent(&mut host_rx).await;
    assert_silent(&mut peer_rx).await;
}

/// #636: read alternate Direct endpoints only when the stored host needs replacement.
#[tokio::test(start_paused = true)]
async fn running_direct_endpoint_refresh_projects_candidates_only_for_failover() {
    for (case, endpoint_lost, downgraded) in [
        ("healthy replacement", false, false),
        ("endpoint loss", true, false),
        ("capability loss", false, true),
    ] {
        let server = create_server_with_session(SessionConfig {
            default_topology: Topology::Host,
            enable_webrtc: false,
            enable_direct: true,
            ..SessionConfig::default()
        })
        .await;
        let (host, mut host_rx) = register_client(&server).await;
        let (peer, mut peer_rx) = register_client(&server).await;
        let direct = NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::Direct],
            topologies: vec![Topology::Relay, Topology::Host],
        };
        for player in [host, peer] {
            server.set_client_protocol(&player, direct.clone());
        }
        let room = finalized_db_room_with(&server, host, &[(peer, "Peer-雪")]).await;
        publish_room_members(&server, &room, &[host, peer]).await;
        let old_endpoint = ConnectionInfo::Direct {
            host: "192.0.2.10".into(),
            port: 7777,
        };
        let peer_endpoint = ConnectionInfo::Direct {
            host: "192.0.2.30".into(),
            port: 9999,
        };
        for (player, endpoint) in [(host, &old_endpoint), (peer, &peer_endpoint)] {
            assert!(server
                .database
                .update_player_connection_info(&room, &player, endpoint.clone())
                .await
                .unwrap());
        }
        let players = server.database.get_room_players(&room).await.unwrap();
        let host_name = players
            .iter()
            .find(|player| player.id == host)
            .unwrap()
            .name
            .clone();
        server
            .emit_session_plan(&room, &finalized("host-game", players, Some(host)))
            .await;
        let initial = expect_plan(&mut host_rx, case).await;
        let _ = expect_plan(&mut peer_rx, case).await;
        if downgraded {
            server.set_client_protocol(&host, v3_relay_only());
        }
        let replacement = ConnectionInfo::Direct {
            host: if endpoint_lost {
                "0.0.0.0"
            } else {
                "192.0.2.20"
            }
            .into(),
            port: 8888,
        };
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        let before = database.session_direct_projection_reads_for_test();
        server
            .handle_provide_connection_info(&host, replacement.clone())
            .await;
        let host_plan = expect_plan(&mut host_rx, case).await;
        let peer_plan = expect_plan(&mut peer_rx, case).await;
        let elected = if endpoint_lost || downgraded {
            peer
        } else {
            host
        };
        let endpoint = if elected == host {
            &replacement
        } else {
            &peer_endpoint
        };
        assert_ne!(host_plan.generation, initial.generation, "{case}");
        assert_eq!(host_plan.generation, peer_plan.generation, "{case}");
        for plan in [&host_plan, &peer_plan] {
            assert_eq!(plan.topology, Topology::Host, "{case}");
            assert_eq!(plan.transport, Transport::Direct, "{case}");
            assert_eq!(plan.host, Some(elected), "{case}");
            assert_eq!(
                plan.direct_endpoint,
                crate::protocol::DirectEndpoint::from_connection_info(endpoint),
                "{case}"
            );
            assert!(plan.ice_servers.is_empty(), "{case}");
            assert_eq!(plan.fallback, Transport::Relay, "{case}");
        }
        for (recipient, plan, other, other_name) in [
            (host, &host_plan, peer, "Peer-雪"),
            (peer, &peer_plan, host, host_name.as_str()),
        ] {
            let peers: Vec<_> = plan
                .peers
                .iter()
                .map(|peer| {
                    (
                        peer.player_id,
                        peer.player_name.as_str(),
                        peer.is_authority,
                        peer.initiate,
                    )
                })
                .collect();
            let expected = if downgraded {
                vec![]
            } else {
                vec![(other, other_name, other == elected, recipient != elected)]
            };
            assert_eq!(peers, expected, "{case}, recipient={recipient}");
        }
        assert_eq!(
            server.active_session_plan(&room),
            Some(ActiveSessionPlan {
                topology: Topology::Host,
                transport: Transport::Direct,
                host: Some(elected),
            }),
            "{case}"
        );
        let stored = server
            .database
            .get_room_by_id(&room)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.players[&host].connection_info,
            Some(Box::new(replacement)),
            "{case}"
        );
        assert_eq!(
            stored.players[&peer].connection_info,
            Some(Box::new(peer_endpoint)),
            "{case}"
        );
        assert_eq!(
            database.session_direct_projection_reads_for_test() - before,
            u32::from(endpoint_lost || downgraded),
            "{case}"
        );
        assert_plan_queue_empty(&mut host_rx);
        assert_plan_queue_empty(&mut peer_rx);
    }
}

#[tokio::test(start_paused = true)]
async fn running_direct_host_endpoint_refresh_is_atomic_serialized_and_cancellation_safe() {
    let server = create_server_with_session(SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    })
    .await;
    let (host, mut host_rx) = register_client(&server).await;
    let (peer, mut peer_rx) = register_client(&server).await;
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    for id in [host, peer] {
        server.set_client_protocol(&id, direct.clone());
    }
    let room_id = finalized_db_room_with(&server, host, &[(peer, "Peer")]).await;
    publish_room_members(&server, &room_id, &[host, peer]).await;
    let old = ConnectionInfo::Direct {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    server.handle_provide_connection_info(&host, old).await;
    let members = server.database.get_room_players(&room_id).await.unwrap();
    server
        .emit_session_plan(&room_id, &finalized("host-game", members, Some(host)))
        .await;
    let initial = expect_plan(&mut host_rx, "host").await;
    let _ = expect_plan(&mut peer_rx, "peer").await;
    let replacement = ConnectionInfo::Direct {
        host: "192.0.2.20".into(),
        port: 8888,
    };
    // A failed narrow endpoint lookup must leave both storage and publication intact.
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    let original_metadata = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap()
        .players[&host]
        .connection_info
        .clone();
    let original_plan = server.active_session_plan(&room_id);
    database.fail_get_room_by_id_for_test(true);
    server
        .handle_provide_connection_info(&host, replacement.clone())
        .await;
    database.fail_get_room_by_id_for_test(false);
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::InternalError),
            ..
        }
    ));
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .players[&host]
            .connection_info,
        original_metadata
    );
    assert_eq!(server.active_session_plan(&room_id), original_plan);
    assert_silent(&mut host_rx).await;
    assert_silent(&mut peer_rx).await;
    server
        .handle_provide_connection_info(&host, replacement.clone())
        .await;
    let host_plan = expect_plan(&mut host_rx, "host").await;
    let peer_plan = expect_plan(&mut peer_rx, "peer").await;
    assert_ne!(initial.generation, host_plan.generation);
    assert_eq!(host_plan.generation, peer_plan.generation);
    for plan in [&host_plan, &peer_plan] {
        assert_eq!(plan.host, Some(host));
        assert_eq!(plan.transport, Transport::Direct);
        assert_eq!(
            plan.direct_endpoint,
            crate::protocol::DirectEndpoint::from_connection_info(&replacement)
        );
        assert!(plan.ice_servers.is_empty());
    }
    server
        .handle_provide_connection_info(&host, replacement.clone())
        .await;
    server
        .handle_provide_connection_info(&peer, replacement.clone())
        .await;
    assert_silent(&mut host_rx).await;
    assert_silent(&mut peer_rx).await;

    let stored_plan = server.active_session_plan(&room_id);
    let next = ConnectionInfo::Direct {
        host: "192.0.2.30".into(),
        port: 9999,
    };
    // A failure without a roster change ends the update at once.
    let begin = tokio::time::Instant::now();
    server
        .message_coordinator
        .fail_room_transactions_for_test(true);
    server
        .handle_provide_connection_info(&host, next.clone())
        .await;
    server
        .message_coordinator
        .fail_room_transactions_for_test(false);
    assert!(begin.elapsed().is_zero());
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::InternalError),
            ..
        }
    ));
    // The update ends with an error if the roster never settles.
    server
        .message_coordinator
        .fail_room_transactions_with_routing_changed_for_test(u32::MAX);
    server
        .handle_provide_connection_info(&host, next.clone())
        .await;
    assert!(matches!(
        recv(&mut host_rx).await.as_ref(),
        ServerMessage::Error {
            error_code: Some(crate::protocol::ErrorCode::InternalError),
            ..
        }
    ));
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        room.players[&host]
            .connection_info
            .as_deref()
            .and_then(crate::protocol::DirectEndpoint::from_connection_info),
        crate::protocol::DirectEndpoint::from_connection_info(&replacement)
    );
    assert_eq!(server.active_session_plan(&room_id), stored_plan);
    assert_silent(&mut peer_rx).await;
    // One roster change during the update must not lose the endpoint (#2165).
    server
        .message_coordinator
        .fail_room_transactions_with_routing_changed_for_test(1);
    server
        .handle_provide_connection_info(&host, next.clone())
        .await;
    for (rx, who) in [(&mut host_rx, "retry host"), (&mut peer_rx, "retry peer")] {
        assert_eq!(
            expect_plan(rx, who).await.direct_endpoint,
            crate::protocol::DirectEndpoint::from_connection_info(&next)
        );
    }

    for _ in 0..16 {
        server
            .message_coordinator
            .send_to_player(&peer, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    // The full queue removes the peer's route, and the host gets the new plan.
    server
        .handle_provide_connection_info(&host, replacement.clone())
        .await;
    for _ in 0..16 {
        assert!(matches!(
            recv(&mut peer_rx).await.as_ref(),
            ServerMessage::Pong
        ));
    }
    let plan = expect_plan(&mut host_rx, "healthy survivor").await;
    assert_eq!(
        plan.direct_endpoint,
        crate::protocol::DirectEndpoint::from_connection_info(&replacement)
    );
    assert!(plan.peers.is_empty());
    assert_silent(&mut peer_rx).await;

    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .expect("in-memory fixture");
    database.pause_next_update_player_connection_info_for_test();
    let owned_server = Arc::clone(&server);
    let caller = tokio::spawn(async move {
        owned_server
            .handle_provide_connection_info(
                &host,
                ConnectionInfo::Direct {
                    host: "192.0.2.40".into(),
                    port: 4444,
                },
            )
            .await;
    });
    database
        .wait_for_update_player_connection_info_for_test()
        .await;
    let next_server = Arc::clone(&server);
    let mut next_update = tokio::spawn(async move {
        next_server
            .handle_provide_connection_info(
                &host,
                ConnectionInfo::Direct {
                    host: "192.0.2.60".into(),
                    port: 6666,
                },
            )
            .await;
    });
    let leaving_server = Arc::clone(&server);
    let mut leaving = tokio::spawn(async move {
        leaving_server.leave_room(&peer).await;
    });
    assert!(timeout(Duration::from_millis(1), &mut next_update)
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(1), &mut leaving)
        .await
        .is_err());
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    database.release_update_player_connection_info_for_test();
    let committed = expect_plan(&mut host_rx, "canceled caller transaction").await;
    assert_eq!(committed.direct_endpoint.unwrap().host, "192.0.2.40");
    next_update.await.expect("serialized update completes");
    leaving.await.expect("serialized membership completes");
    let mut saw_final_update = false;
    let mut saw_departure = false;
    for _ in 0..2 {
        match recv(&mut host_rx).await.as_ref() {
            ServerMessage::SessionPlan(plan) => {
                assert_eq!(plan.direct_endpoint.as_ref().unwrap().host, "192.0.2.60");
                assert!(plan.peers.is_empty());
                saw_final_update = true;
            }
            ServerMessage::PlayerLeft { player_id, .. } => {
                assert_eq!(*player_id, peer);
                saw_departure = true;
            }
            other => panic!("unexpected serialized control: {other:?}"),
        }
    }
    assert!(saw_final_update && saw_departure);
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        room.players[&host]
            .connection_info
            .as_deref()
            .and_then(crate::protocol::DirectEndpoint::from_connection_info),
        Some(crate::protocol::DirectEndpoint {
            host: "192.0.2.60".into(),
            port: 6666
        })
    );
    assert!(!room.players.contains_key(&peer));
    let stale = server.client_lifecycle(&host).unwrap();
    server.connection_manager.remove_client(&host);
    server
        .handle_provide_connection_info_from_lifecycle(
            &host,
            ConnectionInfo::Direct {
                host: "stale.example".into(),
                port: 7777,
            },
            Some(stale),
        )
        .await;
    let unchanged = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        unchanged.players[&host]
            .connection_info
            .as_deref()
            .and_then(crate::protocol::DirectEndpoint::from_connection_info),
        Some(crate::protocol::DirectEndpoint {
            host: "192.0.2.60".into(),
            port: 6666
        })
    );
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn running_direct_endpoint_loss_resets_before_departure_and_stays_relay() {
    // Regression #907: ending a host session must clear surviving Direct obligations.
    let cfg = SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    };
    let server = create_server_with_session_and_turn(cfg, enabled_turn()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (survivor, mut survivor_rx) = register_client(&server).await;
    let (departing, mut departing_rx) = register_client(&server).await;
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    for player in [&host, &survivor, &departing] {
        server.set_client_protocol(player, direct.clone());
    }
    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(survivor, "Survivor"), (departing, "Departing")],
    )
    .await;
    publish_room_members(&server, &room_id, &[host, survivor, departing]).await;
    server
        .handle_provide_connection_info(
            &host,
            ConnectionInfo::Direct {
                host: "192.0.2.10".to_string(),
                port: 7777,
            },
        )
        .await;
    let members = server.database.get_room_players(&room_id).await.unwrap();
    server
        .emit_session_plan(&room_id, &finalized("host-game", members, Some(host)))
        .await;
    let initial = expect_plan(&mut survivor_rx, "survivor").await;
    assert_eq!(initial.transport, Transport::Direct);
    assert_eq!(initial.peers.len(), 1);
    assert_eq!(initial.peers[0].player_id, host);
    assert!(initial.direct_endpoint.is_some());
    let _ = expect_plan(&mut host_rx, "host").await;
    let _ = expect_plan(&mut departing_rx, "departing").await;
    let before = server.metrics.snapshot().await.transport;

    server
        .handle_provide_connection_info(
            &host,
            ConnectionInfo::Direct {
                host: "0.0.0.0".to_string(),
                port: 0,
            },
        )
        .await;
    let mut reset_generation = None;
    for (rx, who) in [(&mut host_rx, "host"), (&mut survivor_rx, "survivor")] {
        let reset = expect_plan(rx, who).await;
        assert_ne!(reset.generation, initial.generation);
        if let Some(generation) = reset_generation {
            assert_eq!(reset.generation, generation);
        }
        reset_generation = Some(reset.generation);
        assert_eq!(reset.topology, Topology::Relay);
        assert_eq!(reset.transport, Transport::Relay);
        assert_eq!(reset.host, None);
        assert_eq!(reset.direct_endpoint, None);
        assert!(reset.peers.is_empty());
        assert!(reset.ice_servers.is_empty());
        assert_eq!(reset.fallback, Transport::Relay);
        assert_silent(rx).await;
    }
    let _ = expect_plan(&mut departing_rx, "departing").await;
    server.leave_room(&departing).await;
    for rx in [&mut host_rx, &mut survivor_rx] {
        assert!(
            matches!(recv(rx).await.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == departing)
        );
        assert_silent(rx).await;
    }
    server
        .handle_provide_connection_info(
            &host,
            ConnectionInfo::Direct {
                host: "192.0.2.10".into(),
                port: 7777,
            },
        )
        .await;
    assert_silent(&mut host_rx).await;
    assert_silent(&mut survivor_rx).await;
    assert!(server.active_session_plan(&room_id).is_none());
    let after = server.metrics.snapshot().await.transport;
    assert_eq!(
        after.session_replans_emitted,
        before.session_replans_emitted
    );
    assert_eq!(
        after.turn_credentials_issued,
        before.turn_credentials_issued
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_with_only_v2_survivor_ends_session_without_v3_frames() {
    let server = create_server_with_session(host_config()).await;
    let (host, _host_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    let room_id = finalized_db_room_with(&server, host, &[(legacy, "Legacy")]).await;
    publish_room_members(&server, &room_id, &[host, legacy]).await;
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .unwrap();
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room_id, &host)
        .await;
    assert!(server.active_session_plan(&room_id).is_none());
    assert_silent(&mut legacy_rx).await;
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn rejected_relay_reset_retains_active_plan_until_publication() {
    let server = create_server_with_session(host_config()).await;
    let (survivor, mut survivor_rx) = register_client(&server).await;
    server.set_client_protocol(&survivor, v3_relay_only());
    let room_id = RoomId::new_v4();
    publish_room_members(&server, &room_id, &[survivor]).await;
    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(PlayerId::new_v4()),
    };
    server.active_session_plans.insert(room_id, stored);
    let members = server.session_members_from(&[player_info(survivor, "Survivor", false)]);
    server
        .message_coordinator
        .fail_room_transactions_with_routing_changed_for_test(1);
    for rejected in [true, false] {
        let guard = server
            .message_coordinator
            .lock_room_event_mutation(&room_id)
            .await;
        server
            .replan_host_session(&room_id, stored, None, members.clone(), guard)
            .await;
        if rejected {
            assert_eq!(server.active_session_plan(&room_id), Some(stored));
            assert_silent(&mut survivor_rx).await;
        } else {
            let reset = expect_plan(&mut survivor_rx, "survivor").await;
            assert_eq!(reset.topology, Topology::Relay);
            assert_eq!(reset.transport, Transport::Relay);
            assert!(server.active_session_plan(&room_id).is_none());
            assert_silent(&mut survivor_rx).await;
        }
    }
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_departure_with_no_electable_member_resets_plan_without_replan() {
    // No remaining member can run the stored host+webrtc session (one pure v2
    // member, one v3 relay-only member): the stored entry is removed, nobody
    // receives a replacement host plan. The v3 relay-only member receives an
    // explicit relay reset; v2 stays silent. `session_replans_emitted` does not
    // move because the session ends.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    let (relay_only, mut relay_only_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    // legacy stays on the default v2 / relay-only protocol.
    server.set_client_protocol(&relay_only, v3_relay_only());

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(legacy, "Legacy"), (relay_only, "RelayOnly")],
    )
    .await;
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    // Publish every member's route: with all members routed, the departure
    // below exercises the no-electable repair-drop arm itself (remaining
    // members exist but none can run the stored session), not the
    // last-published-member shortcut.
    publish_room_members(&server, &room_id, &[host, legacy, relay_only]).await;

    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    assert!(
        server.active_session_plan(&room_id).is_none(),
        "with no electable member the stored plan must be dropped"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before,
        "dropping the plan is NOT a re-plan event"
    );
    assert_silent(&mut legacy_rx).await;
    let reset = expect_plan(&mut relay_only_rx, "relay_only").await;
    assert_eq!(reset.topology, Topology::Relay);
    assert_eq!(reset.transport, Transport::Relay);
    assert_eq!(reset.host, None);
    assert_eq!(reset.direct_endpoint, None);
    assert!(reset.peers.is_empty());
    assert!(reset.ice_servers.is_empty());
    assert_silent(&mut relay_only_rx).await;
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn non_host_departure_heals_already_missing_host() {
    // Self-heal pin: the stored host is ALREADY absent from the member list
    // (hand-wired, simulating the finalize insert-after-departure race, a
    // concurrent host+candidate departure interleaving, or a departure hook
    // skipped by a transient storage error). A NON-host member departing must
    // still trigger re-election — the gate is "the stored host is invalid
    // (missing or unpairable)", not "the departed player was the host" —
    // emitting fresh plans to the remaining members and counting one re-plan
    // event.
    let server = create_server_with_session(host_config()).await;
    let (owner, mut owner_rx) = register_client(&server).await;
    let (member_b, mut member_b_rx) = register_client(&server).await;
    let (member_c, mut member_c_rx) = register_client(&server).await;
    for id in [&owner, &member_b, &member_c] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = finalized_db_room_with(&server, owner, &[(member_b, "B"), (member_c, "C")]).await;
    publish_room_members(&server, &room_id, &[owner, member_b, member_c]).await;
    // Wedged entry: the recorded host was never (or is no longer) a member.
    let ghost_host = PlayerId::new_v4();
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(ghost_host),
        },
    );

    // A NON-host member departs.
    server
        .database
        .remove_player_from_room(&room_id, &member_c)
        .await
        .expect("remove member_c");
    unpublish_room_member(&server, &member_c).await;
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &member_c)
        .await;

    // The owner holds authority and qualifies, so it is the healed host; both
    // remaining members get exactly one fresh plan naming it.
    let owner_plan = expect_plan(&mut owner_rx, "owner").await;
    let b_plan = expect_plan(&mut member_b_rx, "member_b").await;
    for plan in [&owner_plan, &b_plan] {
        assert_eq!(plan.topology, Topology::Host);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.host, Some(owner), "healed host is the authority");
    }
    assert_eq!(b_plan.peers.len(), 1);
    assert_eq!(b_plan.peers[0].player_id, owner);
    assert!(b_plan.peers[0].initiate, "clients offer to the healed host");
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(owner),
        }),
        "the wedged entry is healed in place"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1,
        "the heal is one re-plan event"
    );
    assert_silent(&mut owner_rx).await;
    assert_silent(&mut member_b_rx).await;
    assert_silent(&mut member_c_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn non_host_departure_heals_present_but_unpairable_host() {
    // The widened `host_invalid` gate: the stored host is still a MEMBER but
    // its connection now reports relay-only capabilities (hand-wired, modeling
    // the reconnect-with-downgraded-capabilities race — the only way a seated
    // host can stop satisfying the session predicate). Departure re-planning
    // never fires for a member that stays seated, so before the widening this
    // wedged forever. A NON-host departure must now trigger re-election to the
    // capable member: both remaining v3 members get a fresh plan naming the
    // new host (the downgraded ex-host with EMPTY peers — it cannot pair), the
    // stored entry is rewritten, and one re-plan event is counted.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (capable, mut capable_rx) = register_client(&server).await;
    let (departing, mut departing_rx) = register_client(&server).await;
    // The stored host's connection no longer carries the host+webrtc pair.
    server.set_client_protocol(&host, v3_relay_only());
    server.set_client_protocol(&capable, v3_webrtc());
    server.set_client_protocol(&departing, v3_webrtc());

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(capable, "Capable"), (departing, "Departing")],
    )
    .await;
    publish_room_members(&server, &room_id, &[host, capable, departing]).await;
    // The running session still names the (now-downgraded) host.
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    // A NON-host member departs; the host itself never left.
    server
        .database
        .remove_player_from_room(&room_id, &departing)
        .await
        .expect("remove departing");
    unpublish_room_member(&server, &departing).await;
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &departing)
        .await;

    // The capable member is elected (the downgraded host also holds authority
    // as the room owner — the capability filter must outrank it).
    let host_plan = expect_plan(&mut host_rx, "downgraded ex-host").await;
    let capable_plan = expect_plan(&mut capable_rx, "capable").await;
    for plan in [&host_plan, &capable_plan] {
        assert_eq!(plan.topology, Topology::Host, "topology is sticky");
        assert_eq!(plan.transport, Transport::WebRtc, "transport is sticky");
        assert_eq!(
            plan.host,
            Some(capable),
            "a present-but-unpairable host must be replaced by the capable member"
        );
    }
    assert!(
        host_plan.peers.is_empty(),
        "the downgraded ex-host cannot pair; its data path is the relay floor"
    );
    assert!(
        capable_plan.peers.is_empty(),
        "the new host's star excludes the unpairable ex-host"
    );
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(capable),
        }),
        "the wedged entry is healed in place"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1,
        "one re-plan event"
    );
    assert_silent(&mut host_rx).await;
    assert_silent(&mut capable_rx).await;
    assert_silent(&mut departing_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn departure_with_unpairable_host_and_no_qualifier_resets_plan() {
    // The widened gate's no-qualifier arm: the stored host is a member but
    // downgraded to relay-only, and the only other member (a v2 client) then
    // departs. `host_invalid` fires, no remaining member can run the session,
    // so the stored entry is removed and the v3 ex-host receives an explicit
    // relay reset. `session_replans_emitted` does not move.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (legacy, mut legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_relay_only());
    // legacy stays on the default v2 / relay-only protocol.

    let room_id = finalized_db_room_with(&server, host, &[(legacy, "Legacy")]).await;
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    // Publish every member's route so the legacy departure below exercises
    // the no-qualifier repair-drop arm itself (a routed, downgraded ex-host
    // remains), not the last-published-member shortcut.
    publish_room_members(&server, &room_id, &[host, legacy]).await;

    server
        .database
        .remove_player_from_room(&room_id, &legacy)
        .await
        .expect("remove legacy");
    unpublish_room_member(&server, &legacy).await;
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);
    server
        .handle_session_member_departure(&room_id, &legacy)
        .await;

    assert!(
        server.active_session_plan(&room_id).is_none(),
        "an unpairable host with no electable replacement must drop the stored plan"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before,
        "dropping the plan is NOT a re-plan event"
    );
    let reset = expect_plan(&mut host_rx, "downgraded host").await;
    assert_eq!(reset.topology, Topology::Relay);
    assert_eq!(reset.transport, Transport::Relay);
    assert_eq!(reset.host, None);
    assert!(reset.peers.is_empty());
    assert_silent(&mut host_rx).await;
    assert_silent(&mut legacy_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn non_host_departures_do_not_replan() {
    // Sticky plans: a departure that changes no plan parameter re-emits nothing
    // and leaves the stored entry untouched. Covers BOTH a host-topology client
    // departure and a mesh member departure.
    // --- host topology, client departs ---
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client_a, mut client_a_rx) = register_client(&server).await;
    let (client_b, _client_b_rx) = register_client(&server).await;
    for id in [&host, &client_a, &client_b] {
        server.set_client_protocol(id, v3_webrtc());
    }
    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(client_a, "ClientA"), (client_b, "ClientB")],
    )
    .await;
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("host-game", members, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    let _ = expect_plan(&mut host_rx, "host").await;
    let _ = expect_plan(&mut client_a_rx, "client_a").await;
    let stored_before = server.active_session_plan(&room_id);
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);

    server
        .database
        .remove_player_from_room(&room_id, &client_b)
        .await
        .expect("remove client_b");
    unpublish_room_member(&server, &client_b).await;
    server
        .handle_session_member_departure(&room_id, &client_b)
        .await;

    assert_silent(&mut host_rx).await;
    assert_silent(&mut client_a_rx).await;
    assert_eq!(
        server.active_session_plan(&room_id),
        stored_before,
        "a client departure leaves the stored decision untouched"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before
    );

    // --- mesh topology, member departs ---
    let mesh_server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&mesh_server).await;
    let (bob, _bob_rx) = register_client(&mesh_server).await;
    let (carol, mut carol_rx) = register_client(&mesh_server).await;
    for id in [&alice, &bob, &carol] {
        mesh_server.set_client_protocol(id, v3_webrtc());
    }
    let mesh_room_id =
        finalized_db_room_with(&mesh_server, alice, &[(bob, "Bob"), (carol, "Carol")]).await;
    let mesh_members = mesh_server
        .database
        .get_room_players(&mesh_room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("mesh-game", mesh_members, None);
    emit_session_plan_for_published_members(&mesh_server, &mesh_room_id, &finalized_room).await;
    let _ = expect_plan(&mut alice_rx, "alice").await;
    let _ = expect_plan(&mut carol_rx, "carol").await;
    let mesh_stored_before = mesh_server.active_session_plan(&mesh_room_id);
    assert_eq!(
        mesh_stored_before.map(|plan| plan.topology),
        Some(Topology::Mesh)
    );

    mesh_server
        .database
        .remove_player_from_room(&mesh_room_id, &bob)
        .await
        .expect("remove bob");
    unpublish_room_member(&mesh_server, &bob).await;
    mesh_server
        .handle_session_member_departure(&mesh_room_id, &bob)
        .await;

    assert_silent(&mut alice_rx).await;
    assert_silent(&mut carol_rx).await;
    assert_eq!(
        mesh_server.active_session_plan(&mesh_room_id),
        mesh_stored_before,
        "a mesh member departure leaves the stored decision untouched"
    );
    assert_eq!(
        mesh_server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn departure_from_relay_floor_room_does_nothing() {
    // No stored decision (relay floor) => the hook is a no-op: no messages, no
    // counters, no entry materialized.
    let server = create_server_with_session(mesh_config()).await;
    let (alice, mut alice_rx) = register_client(&server).await;
    let (legacy, _legacy_rx) = register_client(&server).await;
    server.set_client_protocol(&alice, v3_webrtc());
    // legacy stays v2 / relay-only => the room finalized to the relay floor.

    let room_id = finalized_db_room_with(&server, alice, &[(legacy, "Legacy")]).await;
    assert!(server.active_session_plan(&room_id).is_none());

    server
        .database
        .remove_player_from_room(&room_id, &legacy)
        .await
        .expect("remove legacy");
    unpublish_room_member(&server, &legacy).await;
    server
        .handle_session_member_departure(&room_id, &legacy)
        .await;

    assert_silent(&mut alice_rx).await;
    assert!(server.active_session_plan(&room_id).is_none());
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn departure_from_non_finalized_room_does_nothing() {
    // A stored entry with a non-Finalized room (anomalous) emits nothing — there
    // is no live session to re-plan.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client, mut client_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&client, v3_webrtc());

    // Room stays in the default Waiting state (capacity 3 leaves it unfull).
    let room = server
        .database
        .create_room(
            "host-game".to_string(),
            None,
            3,
            true,
            host,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("create room");
    server
        .database
        .add_player_to_room(&room.id, player_info(client, "Client", false))
        .await
        .expect("add client");
    server.active_session_plans.insert(
        room.id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    server
        .database
        .remove_player_from_room(&room.id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room.id, &host)
        .await;

    assert_silent(&mut host_rx).await;
    assert_silent(&mut client_rx).await;
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn last_member_departure_keeps_sticky_decision_while_storage_holds_an_unrouted_member() {
    // A failed finalized publication can leave an admitted member whose route
    // never committed while its teardown is still pending (the teardown task
    // is spawned only after the room mutation gate is released), and a
    // join/reconnect transaction commits its route on its own pass. When the
    // last PUBLISHED member departs in that state, the sticky decision must
    // survive so that member's eventual committed route repairs this session
    // instead of downgrading the whole generation to the relay floor. Only
    // once storage empties too is the session over.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (pending, mut pending_rx) = register_client(&server).await;
    for id in [&host, &pending] {
        server.set_client_protocol(id, v3_webrtc());
    }

    // Finalized room with both members admitted, but only the host's route
    // published: `pending` is exactly an admitted-but-unrouted member. The
    // emission is computed over the routed view, mirroring production
    // publications, which resolve live members from routing.
    let room_id = finalized_db_room_with(&server, host, &[(pending, "Pending")]).await;
    let routed_view: Vec<_> = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players")
        .into_iter()
        .filter(|member| member.id == host)
        .collect();
    publish_room_members(&server, &room_id, &[host]).await;
    server
        .emit_session_plan(&room_id, &finalized("host-game", routed_view, Some(host)))
        .await;
    let _ = expect_plan(&mut host_rx, "host").await;

    // The host departs: no routed member remains, but storage still holds the
    // unrouted `pending`.
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    assert_silent(&mut host_rx).await;
    assert_silent(&mut pending_rx).await;
    let stored = server.active_session_plan(&room_id);
    assert!(
        stored.is_some(),
        "the sticky decision survives while storage still holds a member"
    );

    // `pending`'s eventual committed route must repair this session to the
    // same sticky (topology, transport) with `pending` elected host — not the
    // relay floor a missing decision would produce.
    let pending_info = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players")
        .into_iter()
        .find(|member| member.id == pending)
        .expect("pending member still stored");
    let resolved = membership_session_decision(
        stored,
        None,
        server.session_members_from(std::slice::from_ref(&pending_info)),
    );
    assert!(resolved.is_replan, "a surviving invalid-host plan replans");
    assert_eq!(resolved.decision.topology, Topology::Host);
    assert_eq!(resolved.decision.transport, Transport::WebRtc);
    assert_eq!(
        resolved.decision.host,
        Some(pending),
        "the remaining capable member is elected host"
    );
    assert_eq!(
        resolved.active_plan_update,
        Some(Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(pending),
        }))
    );

    // Once storage empties too, the departure drops the entry.
    server
        .database
        .remove_player_from_room(&room_id, &pending)
        .await
        .expect("remove pending");
    server
        .handle_session_member_departure(&room_id, &pending)
        .await;
    assert!(
        server.active_session_plan(&room_id).is_none(),
        "an empty storage ends the session and drops the entry"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn last_member_departure_removes_stored_entry() {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (client, mut client_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());
    server.set_client_protocol(&client, v3_webrtc());

    let room_id = finalized_db_room_with(&server, host, &[(client, "Client")]).await;
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("host-game", members, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    let _ = expect_plan(&mut host_rx, "host").await;
    let _ = expect_plan(&mut client_rx, "client").await;

    // Client leaves first: triggers nothing (non-host), entry retained.
    server
        .database
        .remove_player_from_room(&room_id, &client)
        .await
        .expect("remove client");
    unpublish_room_member(&server, &client).await;
    server
        .handle_session_member_departure(&room_id, &client)
        .await;
    assert!(server.active_session_plan(&room_id).is_some());

    // The host departs an otherwise-empty room: the entry is removed without
    // any re-emission (nobody is left to receive one).
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    assert!(
        server.active_session_plan(&room_id).is_none(),
        "the stored decision is dropped when the room empties"
    );
    assert_silent(&mut host_rx).await;
    assert_silent(&mut client_rx).await;
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn departure_when_room_is_gone_removes_stored_entry() {
    // The room vanished from storage (cleaned up concurrently): the stale
    // stored decision is dropped and nothing is emitted.
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    server.set_client_protocol(&host, v3_webrtc());

    let room_id = uuid::Uuid::new_v4(); // never created in storage
    server.active_session_plans.insert(
        room_id,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );

    server
        .handle_session_member_departure(&room_id, &host)
        .await;

    assert!(server.active_session_plan(&room_id).is_none());
    assert_silent(&mut host_rx).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn prune_active_session_plans_drops_only_dead_rooms() {
    // The maintenance sweep removes entries whose room no longer exists and
    // keeps entries for live rooms.
    let server = create_server_with_session(host_config()).await;
    let (owner, _owner_rx) = register_client(&server).await;
    server.set_client_protocol(&owner, v3_webrtc());

    let live_room = server
        .database
        .create_room(
            "host-game".to_string(),
            None,
            2,
            true,
            owner,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("create room");
    let dead_room_id = uuid::Uuid::new_v4();
    let entry = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    server.active_session_plans.insert(live_room.id, entry);
    server.active_session_plans.insert(dead_room_id, entry);

    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.fail_get_room_by_id_for_test(true);
    assert_eq!(server.prune_active_session_plans().await, 0);
    assert_eq!(server.active_session_plan(&live_room.id), Some(entry));
    assert_eq!(server.active_session_plan(&dead_room_id), Some(entry));
    database.fail_get_room_by_id_for_test(false);
    database.reset_get_room_by_id_calls_for_test();
    let removed = server.prune_active_session_plans().await;
    assert_eq!(
        database.get_room_by_id_calls_for_test(),
        1,
        "one storage snapshot must cover every cached session"
    );

    assert_eq!(removed, 1, "exactly the dead room's entry is pruned");
    assert_eq!(server.active_session_plan(&live_room.id), Some(entry));
    assert!(server.active_session_plan(&dead_room_id).is_none());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_room_host_disconnect_triggers_failover_replan() {
    // End-to-end through the real choke point: `leave_room` (the path BOTH
    // explicit LeaveRoom and disconnects take) broadcasts PlayerLeft and then
    // re-plans. Each remaining member sees PlayerLeft FOLLOWED BY a fresh
    // SessionPlan naming the re-elected host.
    let server = create_server_with_session(host_config()).await;
    let (host, _host_rx) = register_client(&server).await;
    let (client_a, mut client_a_rx) = register_client(&server).await;
    let (client_b, mut client_b_rx) = register_client(&server).await;
    for id in [&host, &client_a, &client_b] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = finalized_db_room_with(
        &server,
        host,
        &[(client_a, "ClientA"), (client_b, "ClientB")],
    )
    .await;
    // Room assignment wires the message coordinator so broadcast + targeted
    // sends reach the receivers.
    for id in [&host, &client_a, &client_b] {
        server
            .connection_manager
            .assign_client_to_room(id, room_id)
            .await;
    }
    let members = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("room players");
    let finalized_room = finalized("host-game", members, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized_room).await;
    let _ = expect_plan(&mut client_a_rx, "client_a").await;
    let _ = expect_plan(&mut client_b_rx, "client_b").await;

    // The host leaves through the production path.
    server.leave_room(&host).await;

    for (rx, who) in [
        (&mut client_a_rx, "client_a"),
        (&mut client_b_rx, "client_b"),
    ] {
        match recv(rx).await.as_ref() {
            ServerMessage::PlayerLeft { player_id, .. } => assert_eq!(*player_id, host),
            other => panic!("{who} expected PlayerLeft first, got {other:?}"),
        }
        // The departing host was the room's authority: the cleared role is
        // announced before the session is re-planned around the new host.
        match recv(rx).await.as_ref() {
            ServerMessage::AuthorityChanged {
                authority_player: None,
                you_are_authority: false,
            } => {}
            other => panic!("{who} expected the cleared authority, got {other:?}"),
        }
        let plan = expect_plan(rx, who).await;
        assert_eq!(plan.topology, Topology::Host);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(
            plan.host,
            Some(client_a),
            "{who}'s fresh plan names the re-elected host (earliest remaining joiner)"
        );
    }
    assert_silent(&mut client_a_rx).await;
    assert_silent(&mut client_b_rx).await;
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        1
    );
}

// ---------------------------------------------------------------------------
// Property-based invariants over the pure selection core (Deliverable C2).
//
// These complement the example-based tables above: proptest drives randomized
// member sets (capability profiles, join times, authority designations) and
// randomized `SessionConfig`s through `choose_session_plan` / `elect_host` /
// `plan_for` and asserts the CONTRACT-level invariants (legal pairs, the
// desired ceiling, first-fit ladder semantics, permutation stability,
// endpoint-aware subset behavior, glare antisymmetry, star shape, and
// capability filtering) by
// recomputing each expectation independently from member/config data — never
// by calling the code under test a second way.
//
// All proptest tests carry `#[cfg_attr(miri, ignore)]` per repository policy
// (see tests/ci_config_tests.rs::test_proptest_tests_ignored_under_miri).
// ---------------------------------------------------------------------------
mod properties {
    use super::super::session_policy::{
        choose_session_plan, elect_host, is_valid_pair, ActiveSessionPlan, SessionMember,
        SessionPlanDecision, RELAY_FLOOR, UPGRADE_LADDER,
    };
    use super::base_time;
    use crate::config::SessionConfig;
    use crate::protocol::{IceServer, PlayerId, Topology, Transport};
    use crate::session_member::local_initiates;
    use proptest::prelude::*;
    use std::collections::HashMap;
    use uuid::Uuid;

    /// The game name the generated configs may map; selection is queried with
    /// either this name or an unmapped one, exercising both the per-game
    /// override and the default-topology fallback.
    const MAPPED_GAME: &str = "mapped-game";
    const UNMAPPED_GAME: &str = "unmapped-game";

    // -- Independent re-computations of the documented contract --------------
    // (deliberately NOT calling the private helpers in session_policy.rs)

    /// ADR-0001 §1 richness rank: Relay < Host < Mesh.
    fn rank(topology: Topology) -> u8 {
        match topology {
            Topology::Relay => 0,
            Topology::Host => 1,
            Topology::Mesh => 2,
        }
    }

    /// Config transport gates: relay is the mandatory floor.
    fn transport_allowed(cfg: &SessionConfig, transport: Transport) -> bool {
        match transport {
            Transport::Relay => true,
            Transport::Direct => cfg.enable_direct,
            Transport::WebRtc => cfg.enable_webrtc,
        }
    }

    /// Session-selection capability predicate, recomputed from raw member data.
    fn member_supports(member: &SessionMember, topology: Topology, transport: Transport) -> bool {
        member.capabilities.version >= 3
            && match topology {
                Topology::Relay => member.capabilities.relay_topology,
                Topology::Host => member.capabilities.host_topology,
                Topology::Mesh => member.capabilities.mesh_topology,
            }
            && match transport {
                Transport::Relay => member.capabilities.relay_transport,
                Transport::Direct => member.capabilities.direct_transport,
                Transport::WebRtc => member.capabilities.webrtc_transport,
            }
    }

    /// Independent executable-host predicate. Generated endpoints are either
    /// absent, this valid loopback target, or an invalid unspecified address.
    fn member_can_host(member: &SessionMember, topology: Topology, transport: Transport) -> bool {
        member_supports(member, topology, transport)
            && (transport != Transport::Direct
                || matches!(
                    member.direct_endpoint,
                    Some(crate::protocol::DirectEndpoint { ref host, port })
                        if host == "127.0.0.1" && port == 7777
                ))
    }

    /// Whether one ladder rung fits: ceiling + config gate + every member.
    fn rung_fits(
        members: &[SessionMember],
        desired: Topology,
        cfg: &SessionConfig,
        (topology, transport): (Topology, Transport),
    ) -> bool {
        rank(topology) <= rank(desired)
            && transport_allowed(cfg, transport)
            && !members.is_empty()
            && members
                .iter()
                .all(|member| member_supports(member, topology, transport))
            && (transport != Transport::Direct
                || members
                    .iter()
                    .any(|member| member_can_host(member, topology, transport)))
    }

    /// The desired ceiling exactly as `choose_session_plan` resolves it.
    fn desired_for(cfg: &SessionConfig, game: &str) -> Topology {
        cfg.game_topology_mappings
            .get(game)
            .copied()
            .unwrap_or(cfg.default_topology)
    }

    /// Index of the pair in the richest-first ladder (floor = ladder length),
    /// so "never poorer" is a simple `<=` on indices.
    fn rung_index(topology: Topology, transport: Transport) -> usize {
        UPGRADE_LADDER
            .into_iter()
            .position(|rung| rung == (topology, transport))
            .unwrap_or(UPGRADE_LADDER.len())
    }

    // -- Strategies -----------------------------------------------------------

    /// One member's raw capability surface + a small join-time offset (small
    /// range on purpose, so equal `joined_at` values occur and the
    /// smaller-UUID election tie-break is actually exercised).
    fn arb_caps() -> impl Strategy<Value = (u16, Vec<Transport>, Vec<Topology>, u8, i64)> {
        (
            2u16..=4u16,
            proptest::sample::subsequence(
                vec![Transport::Relay, Transport::Direct, Transport::WebRtc],
                0..=3,
            ),
            proptest::sample::subsequence(
                vec![Topology::Relay, Topology::Host, Topology::Mesh],
                0..=3,
            ),
            0u8..3u8,
            0i64..4i64,
        )
    }

    /// 1..=max members with DISTINCT ids. Ids are assigned from a shuffled
    /// pool so UUID order is decorrelated from join order (otherwise the
    /// earliest joiner would always hold the smallest UUID and the glare /
    /// tie-break assertions would never see the other orderings).
    fn arb_members(max: usize) -> impl Strategy<Value = Vec<SessionMember>> {
        proptest::collection::vec(arb_caps(), 1..=max)
            .prop_flat_map(|caps| {
                let ids: Vec<u128> = (1..=caps.len() as u128).collect();
                (Just(caps), Just(ids).prop_shuffle())
            })
            .prop_map(|(caps, ids)| {
                caps.into_iter()
                    .zip(ids)
                    .map(
                        |((version, transports, topologies, endpoint_kind, offset), id)| {
                            SessionMember {
                                player_id: Uuid::from_u128(id),
                                player_name: format!("p{id}"),
                                is_authority: false,
                                joined_at: base_time() + jiff::SignedDuration::from_secs(offset),
                                direct_endpoint: match endpoint_kind {
                                    1 => Some(crate::protocol::DirectEndpoint {
                                        host: "127.0.0.1".to_string(),
                                        port: 7777,
                                    }),
                                    _ => None,
                                },
                                capabilities:
                                    super::super::session_policy::SessionCapabilities::from(
                                        &crate::server::NegotiatedProtocol {
                                            version,
                                            transports,
                                            topologies,
                                        },
                                    ),
                            }
                        },
                    )
                    .collect()
            })
    }

    /// A randomized session config (both gates, default topology, an optional
    /// per-game mapping) plus the game name selection is queried with.
    fn arb_cfg_and_game() -> impl Strategy<Value = (SessionConfig, &'static str)> {
        let topo =
            || proptest::sample::select(vec![Topology::Relay, Topology::Host, Topology::Mesh]);
        (
            any::<bool>(),
            any::<bool>(),
            topo(),
            proptest::option::of(topo()),
            any::<bool>(),
        )
            .prop_map(|(webrtc, direct, default_topology, mapped, use_mapped)| {
                let mut cfg = SessionConfig {
                    default_topology,
                    enable_webrtc: webrtc,
                    enable_direct: direct,
                    game_topology_mappings: HashMap::new(),
                    ..SessionConfig::default()
                };
                if let Some(mapped_topology) = mapped {
                    cfg.game_topology_mappings
                        .insert(MAPPED_GAME.to_string(), mapped_topology);
                }
                let game = if use_mapped {
                    MAPPED_GAME
                } else {
                    UNMAPPED_GAME
                };
                (cfg, game)
            })
    }

    /// An authority designation: absent, a seated member (by index), or an id
    /// that is NOT in the room (a departed authority is cleared in
    /// production, but `elect_host` must also tolerate an absent id).
    fn arb_authority(member_count: usize) -> impl Strategy<Value = Option<PlayerId>> {
        prop_oneof![
            Just(None),
            (0..member_count).prop_map(|idx| Some(Uuid::from_u128(idx as u128 + 1))),
            Just(Some(Uuid::from_u128(0xDEAD_0001))),
        ]
    }

    /// One of the three legal non-relay rungs (a stored `ActiveSessionPlan`
    /// pair, as recorded at finalize).
    fn arb_stored_pair() -> impl Strategy<Value = (Topology, Transport)> {
        proptest::sample::select(UPGRADE_LADDER.to_vec())
    }

    // -- choose_session_plan --------------------------------------------------

    proptest! {
        /// Deterministic offerer designation: antisymmetric for distinct ids,
        /// irreflexive for any id — exactly one side of every pair offers.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn local_initiates_is_antisymmetric_and_irreflexive(a in any::<u128>(), b in any::<u128>()) {
            let (a, b) = (Uuid::from_u128(a), Uuid::from_u128(b));
            prop_assert!(!local_initiates(a, a));
            prop_assert!(!local_initiates(b, b));
            if a != b {
                prop_assert_ne!(local_initiates(a, b), local_initiates(b, a));
                prop_assert_eq!(local_initiates(a, b), a < b);
            }
        }

        /// The selection is always one of the four legal pairs, never exceeds
        /// the desired ceiling, and is EXACTLY the first fitting rung of the
        /// richest-first ladder (the relay floor iff no rung fits).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn selection_is_first_fitting_rung_under_ceiling(
            members in arb_members(5),
            (cfg, game) in arb_cfg_and_game(),
            authority in arb_authority(5),
        ) {
            let desired = desired_for(&cfg, game);
            let expected = UPGRADE_LADDER
                .into_iter()
                .find(|&rung| rung_fits(&members, desired, &cfg, rung))
                .unwrap_or(RELAY_FLOOR);

            let decision = choose_session_plan(game, authority, members.clone(), &cfg);

            prop_assert!(is_valid_pair(decision.topology, decision.transport));
            prop_assert!(rank(decision.topology) <= rank(desired), "ceiling violated");
            prop_assert_eq!(
                (decision.topology, decision.transport),
                expected,
                "selection must be the first fitting rung (or the floor when none fits)"
            );
            // Relay iff no rung fits — implied by the equality above, restated
            // as the explicit floor-soundness contract.
            let any_rung_fits = UPGRADE_LADDER
                .into_iter()
                .any(|rung| rung_fits(&members, desired, &cfg, rung));
            prop_assert_eq!(decision.topology == Topology::Relay, !any_rung_fits);

            let recipient = decision.members[0].player_id;
            let plan = decision.plan_for(recipient, Vec::new());
            if decision.transport == Transport::Direct {
                let host = decision.host.expect("Direct plan elects a host");
                prop_assert!(members.iter().any(|member| {
                    member.player_id == host
                        && member_can_host(member, Topology::Host, Transport::Direct)
                }), "Direct host must have a usable endpoint");
                prop_assert!(plan.direct_endpoint.is_some());
            } else {
                prop_assert_eq!(plan.direct_endpoint, None);
            }
        }

        /// Host shape: a host is elected iff the topology is `host`; the host
        /// is always an executable seated member; an executable seated
        /// authority is always preferred.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn selection_host_shape_matches_topology_and_authority(
            members in arb_members(5),
            (cfg, game) in arb_cfg_and_game(),
            authority in arb_authority(5),
        ) {
            let decision = choose_session_plan(game, authority, members.clone(), &cfg);

            if decision.topology == Topology::Host {
                let host = decision.host.expect("host topology elects a host");
                prop_assert!(members.iter().any(|m| {
                    m.player_id == host
                        && member_can_host(m, decision.topology, decision.transport)
                }), "selected host must be executable");
                if let Some(auth) = authority {
                    if members.iter().any(|m| {
                        m.player_id == auth
                            && member_can_host(m, decision.topology, decision.transport)
                    }) {
                        prop_assert_eq!(host, auth, "seated authority must be preferred");
                    }
                }
            } else {
                prop_assert_eq!(decision.host, None);
            }
        }

        /// Member-order independence: permuting the member list never changes
        /// the selected (topology, transport, host).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn selection_is_member_order_independent(
            (members, shuffled) in arb_members(5)
                .prop_flat_map(|m| (Just(m.clone()), Just(m).prop_shuffle())),
            (cfg, game) in arb_cfg_and_game(),
            authority in arb_authority(5),
        ) {
            let a = choose_session_plan(game, authority, members, &cfg);
            let b = choose_session_plan(game, authority, shuffled, &cfg);
            prop_assert_eq!(a.topology, b.topology);
            prop_assert_eq!(a.transport, b.transport);
            prop_assert_eq!(a.host, b.host);
        }

        /// Removing members cannot make a capability-compatible rung poorer.
        /// The sole exception is intentionally removing every usable Direct
        /// endpoint: Host + Direct is existentially anchored by at least one
        /// host, so that subset must fall to the relay floor.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn selection_subset_only_gets_poorer_after_losing_every_direct_anchor(
            (members, subset_indices) in arb_members(6).prop_flat_map(|m| {
                let len = m.len();
                let indices: Vec<usize> = (0..len).collect();
                (Just(m), proptest::sample::subsequence(indices, 1..=len))
            }),
            (cfg, game) in arb_cfg_and_game(),
            authority in arb_authority(6),
        ) {
            let subset: Vec<SessionMember> = subset_indices
                .iter()
                .map(|&i| members[i].clone())
                .collect();

            let full = choose_session_plan(game, authority, members, &cfg);
            let sub = choose_session_plan(game, authority, subset.clone(), &cfg);

            let subset_is_poorer = rung_index(sub.topology, sub.transport)
                > rung_index(full.topology, full.transport);
            if subset_is_poorer {
                prop_assert_eq!(full.transport, Transport::Direct);
                prop_assert!(!subset.iter().any(|member| {
                    member_can_host(member, Topology::Host, Transport::Direct)
                }), "poorer Direct subset must have lost every endpoint host");
                prop_assert_eq!(
                    (sub.topology, sub.transport),
                    RELAY_FLOOR,
                    "losing every Direct endpoint must fall to relay"
                );
            }
        }
    }

    // -- elect_host -----------------------------------------------------------

    proptest! {
        /// Election is permutation-stable and lands on the spec-level minimum:
        /// a seated authority wins outright; otherwise the elected member has
        /// the minimal (joined_at, player_id) key — i.e. earliest joiner with
        /// the smaller-UUID tie-break (ties DO occur here: join offsets are
        /// drawn from a 4-value range).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn elect_host_is_permutation_stable_and_minimal(
            (members, shuffled) in arb_members(6)
                .prop_flat_map(|m| (Just(m.clone()), Just(m).prop_shuffle())),
            authority in arb_authority(6),
        ) {
            let elected = elect_host(authority, &members);
            prop_assert_eq!(elect_host(authority, &shuffled), elected, "permutation changed the host");

            let elected = elected.expect("non-empty member list elects a host");
            let seated_authority = authority
                .filter(|id| members.iter().any(|m| m.player_id == *id));
            match seated_authority {
                Some(auth) => prop_assert_eq!(elected, auth, "seated authority must win"),
                None => {
                    let winner = members
                        .iter()
                        .find(|m| m.player_id == elected)
                        .expect("elected host is a member");
                    for member in &members {
                        prop_assert!(
                            (winner.joined_at, winner.player_id)
                                <= (member.joined_at, member.player_id),
                            "elected host must minimize (joined_at, player_id)"
                        );
                    }
                }
            }
        }

        /// The replan-site election (replan_host_session): the member slice is
        /// pre-filtered to executable host members and the authority preference
        /// passes through the SAME filter, so an authority that cannot run the
        /// session is neither preferred nor electable — authority never
        /// outranks the capability gate. Mirrors the production filter exactly
        /// (capability recomputed independently).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn replan_election_filters_authority_and_members_by_capability(
            members in arb_members(6),
            authority in arb_authority(6),
            (topology, transport) in arb_stored_pair(),
        ) {
            // The production filter from replan_host_session, with the
            // capability predicate recomputed from raw member data.
            let electable: Vec<SessionMember> = members
                .iter()
                .filter(|m| member_can_host(m, topology, transport))
                .cloned()
                .collect();
            let electable_authority = authority
                .filter(|id| electable.iter().any(|m| m.player_id == *id));

            let elected = elect_host(electable_authority, &electable);

            prop_assert_eq!(elected.is_none(), electable.is_empty(), "no qualifier <=> no host");
            if let Some(host) = elected {
                let host_member = members
                    .iter()
                    .find(|m| m.player_id == host)
                    .expect("elected host is a member");
                prop_assert!(
                    member_can_host(host_member, topology, transport),
                    "an elected host must be able to execute the stored session pair"
                );
                // A capable seated authority always wins the filtered election.
                if let Some(auth) = authority {
                    if electable.iter().any(|m| m.player_id == auth) {
                        prop_assert_eq!(host, auth);
                    } else {
                        // An incapable (or absent) authority must never be
                        // elected unless it independently qualifies — which
                        // the branch above already covers.
                        prop_assert!(
                            host != auth
                                || members
                                    .iter()
                                    .any(|m| m.player_id == auth
                                        && member_can_host(m, topology, transport))
                        );
                    }
                }
            }
        }
    }

    // -- plan_for ---------------------------------------------------------------

    /// Assert every per-recipient contract of `plan_for` for one decision:
    /// recipient exclusion, two-sided capability filtering, glare-correct mesh
    /// flags, star-shaped host plans, empty peers for non-pairable recipients,
    /// verbatim ICE passthrough, and the relay fallback constant.
    fn assert_plan_for_contract(
        decision: &SessionPlanDecision,
        members: &[SessionMember],
    ) -> Result<(), TestCaseError> {
        let projection = decision.projection();
        for recipient in members {
            let r = recipient.player_id;
            let ice = vec![IceServer {
                urls: vec![format!("stun:probe/{r}")],
                username: None,
                credential: None,
            }];
            let plan = projection.plan_for_member(recipient, ice.clone());
            prop_assert_eq!(plan.generation, decision.generation);

            // Envelope: the decision's pair/host, the floor fallback, and the
            // caller's ICE list passed through verbatim (per-recipient TURN
            // minting happens at the emit site, not in plan_for).
            prop_assert_eq!(plan.topology, decision.topology);
            prop_assert_eq!(plan.transport, decision.transport);
            prop_assert_eq!(plan.host, decision.host);
            prop_assert_eq!(plan.fallback, Transport::Relay);
            if decision.transport == Transport::Direct && decision.host.is_some() {
                prop_assert!(plan.direct_endpoint.is_some());
            } else {
                prop_assert_eq!(plan.direct_endpoint, None);
            }
            prop_assert_eq!(
                serde_json::to_value(&plan.ice_servers).expect("ice serializes"),
                serde_json::to_value(&ice).expect("ice serializes"),
                "plan_for must pass the recipient's ICE list through verbatim"
            );

            // Peers never include the recipient and never include a member
            // that cannot run the session pair (two-sided filter).
            for peer in &plan.peers {
                prop_assert_ne!(peer.player_id, r, "recipient listed as its own peer");
                let peer_member = members
                    .iter()
                    .find(|m| m.player_id == peer.player_id)
                    .expect("every listed peer is a member");
                prop_assert_eq!(&peer.player_name, &peer_member.player_name);
                prop_assert!(
                    member_supports(peer_member, decision.topology, decision.transport),
                    "peer list names a member that cannot run the session"
                );
            }

            let recipient_capable =
                member_supports(recipient, decision.topology, decision.transport);
            if !recipient_capable {
                prop_assert!(
                    plan.peers.is_empty(),
                    "a non-pairable recipient must receive an empty peer list"
                );
                continue;
            }

            match decision.topology {
                Topology::Mesh => {
                    // Exactness: every OTHER capable member, with the glare flag.
                    let mut expected: Vec<(PlayerId, bool)> = members
                        .iter()
                        .filter(|m| {
                            m.player_id != r
                                && member_supports(m, decision.topology, decision.transport)
                        })
                        .map(|m| (m.player_id, local_initiates(r, m.player_id)))
                        .collect();
                    let mut actual: Vec<(PlayerId, bool)> = plan
                        .peers
                        .iter()
                        .map(|p| (p.player_id, p.initiate))
                        .collect();
                    expected.sort();
                    actual.sort();
                    prop_assert_eq!(actual, expected, "mesh peer set must be exact");
                }
                Topology::Host => {
                    let host = decision
                        .host
                        .expect("host decisions under test carry a host");
                    if r == host {
                        // The host answers every capable client.
                        let mut expected: Vec<(PlayerId, bool)> = members
                            .iter()
                            .filter(|m| {
                                m.player_id != host
                                    && member_supports(m, decision.topology, decision.transport)
                            })
                            .map(|m| (m.player_id, false))
                            .collect();
                        let mut actual: Vec<(PlayerId, bool)> = plan
                            .peers
                            .iter()
                            .map(|p| (p.player_id, p.initiate))
                            .collect();
                        expected.sort();
                        actual.sort();
                        prop_assert_eq!(actual, expected, "host peer set must be exact");
                        for peer in &plan.peers {
                            prop_assert!(!peer.is_authority, "clients are not the authority peer");
                        }
                    } else {
                        // A capable client offers to exactly the host.
                        prop_assert_eq!(plan.peers.len(), 1, "star clients see only the host");
                        prop_assert_eq!(plan.peers[0].player_id, host);
                        prop_assert!(plan.peers[0].initiate, "clients offer to the host");
                        prop_assert!(plan.peers[0].is_authority, "the host peer is the authority");
                    }
                }
                Topology::Relay => {
                    prop_assert!(plan.peers.is_empty(), "relay floor plans carry no peers");
                }
            }
        }
        Ok(())
    }

    proptest! {
        /// plan_for over finalize-shaped decisions (built by
        /// `choose_session_plan`, where a non-relay pair implies every member
        /// is capable, so the capability filter is provably a no-op there).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn plan_for_contract_holds_for_finalize_decisions(
            members in arb_members(5),
            (cfg, game) in arb_cfg_and_game(),
            authority in arb_authority(5),
        ) {
            let decision = choose_session_plan(game, authority, members.clone(), &cfg);
            assert_plan_for_contract(&decision, &members)?;
        }

        /// plan_for over replan/late-join-shaped decisions: a STORED sticky
        /// pair rehydrated over a CURRENT member list that may contain members
        /// that never negotiated the pair (seat-fillers) — the case where the
        /// two-sided capability filter actually bites. The host is re-elected
        /// through the production capability filter; when nobody qualifies the
        /// hostless defensive arm must emit no peers at all.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn plan_for_contract_holds_for_rehydrated_stored_plans(
            members in arb_members(5),
            authority in arb_authority(5),
            (topology, transport) in arb_stored_pair(),
        ) {
            let electable: Vec<SessionMember> = members
                .iter()
                .filter(|m| member_can_host(m, topology, transport))
                .cloned()
                .collect();
            let electable_authority = authority
                .filter(|id| electable.iter().any(|m| m.player_id == *id));
            let host = if topology == Topology::Host {
                elect_host(electable_authority, &electable)
            } else {
                None
            };

            let stored = ActiveSessionPlan { topology, transport, host };
            let decision = stored.decision_with(members.clone());

            if topology == Topology::Host && host.is_none() {
                // Degenerate hostless host plan (production drops the entry
                // instead of emitting, but plan_for stays defensive): nobody
                // may be told to connect to anyone.
                for member in &members {
                    let plan = decision.plan_for(member.player_id, Vec::new());
                    prop_assert!(plan.peers.is_empty());
                }
            } else {
                assert_plan_for_contract(&decision, &members)?;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ICE pre-gather on RoomJoined / Reconnected (the deferred refinement).
//
// Pure-logic tests pin the eligibility predicate's full gating matrix (every
// conjunct flipped independently) and the desired-topology lookup; server-based
// tests pin the shared composition helper's ordering (static ice_servers first,
// then the [turn] STUN entry, then the minted TURN entry) and the
// `pregather_ice_servers` metrics contract (one `ice_pregather_emitted` per
// non-empty list actually handed out; minted credentials counted on the shared
// `turn_credentials_issued` total; nothing counted for ineligible or
// nothing-configured calls).
// ---------------------------------------------------------------------------

/// A session config under which the pre-gather baseline below is eligible:
/// pre-gather on, WebRTC on, mesh desired by default, one relay-desired game
/// mapped for the per-game-override conjunct.
fn pregather_session_config() -> SessionConfig {
    let mut mappings = HashMap::new();
    mappings.insert("relay-game".to_string(), Topology::Relay);
    SessionConfig {
        default_topology: Topology::Mesh,
        game_topology_mappings: mappings,
        ..SessionConfig::default()
    }
}

#[test]
fn desired_topology_prefers_per_game_mapping_over_default() {
    let cfg = pregather_session_config();
    assert_eq!(desired_topology_for("relay-game", &cfg), Topology::Relay);
    assert_eq!(desired_topology_for("unmapped-game", &cfg), Topology::Mesh);
}

/// Pins the exact-match (case-sensitive) mapping lookup: a key differing only
/// by ASCII case must NOT match the game name. A future "friendly"
/// case-insensitive lookup would silently change which games receive
/// peer-to-peer upgrades.
#[test]
fn topology_mapping_lookup_is_case_sensitive() {
    let mut cfg = pregather_session_config();
    cfg.game_topology_mappings
        .insert("FastFPS".to_string(), Topology::Host);
    assert_eq!(desired_topology_for("fastfps", &cfg), Topology::Mesh);
    assert_eq!(desired_topology_for("FASTFPS", &cfg), Topology::Mesh);
    assert_eq!(desired_topology_for("FastFPS", &cfg), Topology::Host);
}

/// #1464: check the live lookup/state adapter against an independent bit-set oracle.
#[test]
#[cfg_attr(miri, ignore)]
fn ice_pregather_adapter_matches_protocol_matrix() {
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let states = [
        LobbyState::Waiting,
        LobbyState::Lobby,
        LobbyState::Finalized,
    ];
    let mut cases = 0;
    for pregather in [false, true] {
        for webrtc in [false, true] {
            for (default_index, default_topology) in topologies.iter().enumerate() {
                // None uses the default; each mapped value must override it.
                for mapping in [None, Some(0), Some(1), Some(2)] {
                    let mut cfg = SessionConfig {
                        enable_ice_pregather: pregather,
                        enable_webrtc: webrtc,
                        default_topology: *default_topology,
                        ..SessionConfig::default()
                    };
                    if let Some(index) = mapping {
                        cfg.game_topology_mappings
                            .insert("matrix-game".into(), topologies[index]);
                    }
                    let desired_index = mapping.unwrap_or(default_index);
                    for (state_index, state) in states.iter().enumerate() {
                        for version in [0, 1, 2, 3, 4, u16::MAX] {
                            for mask in 0_u8..64 {
                                for repeated in [false, true] {
                                    let mut profile = NegotiatedProtocol {
                                        version,
                                        topologies: topologies
                                            .iter()
                                            .enumerate()
                                            .filter(|(index, _)| mask & (1 << index) != 0)
                                            .map(|(_, axis)| *axis)
                                            .collect(),
                                        transports: transports
                                            .iter()
                                            .enumerate()
                                            .filter(|(index, _)| mask & (8 << index) != 0)
                                            .map(|(_, axis)| *axis)
                                            .collect(),
                                    };
                                    if repeated {
                                        profile.topologies.reverse();
                                        profile.topologies.extend_from_within(..);
                                        profile.transports.reverse();
                                        profile.transports.extend_from_within(..);
                                    }
                                    let expected = pregather
                                        && webrtc
                                        && desired_index != 0
                                        && state_index != 2
                                        && version > 2
                                        && mask & 32 != 0
                                        && (mask & (1 << desired_index) != 0
                                            || (desired_index == 2 && mask & 2 != 0));
                                    assert_eq!(
                                        ice_pregather_eligible(&cfg, "matrix-game", state, &profile),
                                        expected,
                                        "pregather={pregather} webrtc={webrtc} default={default_index} \
                                         mapping={mapping:?} state={state:?} version={version} \
                                         mask={mask} repeated={repeated}"
                                    );
                                    cases += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 110_592);
}

#[test]
fn ice_pregather_eligibility_flips_every_conjunct_independently() {
    let cfg = pregather_session_config();
    let v3 = v3_webrtc();

    // Baseline: every conjunct holds.
    assert!(ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3
    ));
    // The `Lobby` (full, pre-finalize) state is just as eligible as `Waiting`.
    assert!(ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Lobby,
        &v3
    ));

    // 1. Kill switch off.
    let pregather_off = SessionConfig {
        enable_ice_pregather: false,
        ..pregather_session_config()
    };
    assert!(!ice_pregather_eligible(
        &pregather_off,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3
    ));

    // 2. WebRTC transport disabled: no WebRTC plan can ever be selected, so
    //    pre-gathered candidates could never be used.
    let webrtc_off = SessionConfig {
        enable_webrtc: false,
        ..pregather_session_config()
    };
    assert!(!ice_pregather_eligible(
        &webrtc_off,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3
    ));

    // 3. Relay-desired game (per-game mapping, and via the default).
    assert!(!ice_pregather_eligible(
        &cfg,
        "relay-game",
        &LobbyState::Waiting,
        &v3
    ));
    let relay_default = SessionConfig {
        default_topology: Topology::Relay,
        game_topology_mappings: HashMap::new(),
        ..SessionConfig::default()
    };
    assert!(!ice_pregather_eligible(
        &relay_default,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3
    ));
    // A host-desired game is still eligible (host + webrtc is a WebRTC rung).
    let host_default = SessionConfig {
        default_topology: Topology::Host,
        game_topology_mappings: HashMap::new(),
        ..SessionConfig::default()
    };
    assert!(ice_pregather_eligible(
        &host_default,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3
    ));

    // 4. Finalized room: the late-join/reconnect path delivers a fresh
    //    SessionPlan immediately after, so pre-gather would double-mint.
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Finalized,
        &v3
    ));

    // 5. Recipient below v3 (the default negotiated protocol is v2).
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &NegotiatedProtocol::default()
    ));
    let v2_with_webrtc = NegotiatedProtocol {
        version: 2,
        ..v3_webrtc()
    };
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v2_with_webrtc
    ));

    // 6. Recipient without the WebRTC transport (even at v3, with the
    //    topology set intact).
    let v3_no_webrtc_transport = NegotiatedProtocol {
        transports: vec![Transport::Relay],
        ..v3_webrtc()
    };
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3_no_webrtc_transport
    ));

    // 7. Recipient whose negotiated topologies miss the game's desired one
    //    (WebRTC transport intact): a relay-only topology set can never appear
    //    in any WebRTC plan, ...
    let v3_relay_only_topology = NegotiatedProtocol {
        topologies: vec![Topology::Relay],
        ..v3_webrtc()
    };
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3_relay_only_topology
    ));
    // A host-capable client can use the Host/WebRTC fallback below Mesh.
    let v3_host_capable = NegotiatedProtocol {
        topologies: vec![Topology::Relay, Topology::Host],
        ..v3_webrtc()
    };
    assert!(ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3_host_capable
    ));
    // ... while containing the desired topology (not necessarily every
    // topology) is enough: the same host-capped set is eligible for a
    // host-desired game.
    assert!(ice_pregather_eligible(
        &host_default,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3_host_capable
    ));
    // The canonical relay-floor v3 client (relay-only transport AND topology)
    // flips both recipient conjuncts at once and stays ineligible.
    assert!(!ice_pregather_eligible(
        &cfg,
        "unmapped-game",
        &LobbyState::Waiting,
        &v3_relay_only()
    ));
}

/// Build a `Room` fixture in the given lobby state for the pre-gather tests.
fn pregather_room(game_name: &str, lobby_state: LobbyState) -> Room {
    let mut room = Room::new(
        game_name.to_string(),
        "ROOM01".to_string(),
        4,
        true,
        "matchbox".to_string(),
    );
    room.lobby_state = lobby_state;
    room
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn composed_ice_servers_orders_static_then_stun_then_turn() {
    // The single shared composition seam (used by SessionPlan emission AND
    // pre-gather): operator's static list first (verbatim), then the [turn]
    // block's STUN entry, then the minted per-recipient TURN entry.
    let server = create_server_with_session_and_turn(mesh_config(), enabled_turn()).await;
    let (recipient, _rx) = register_client(&server).await;

    let now_unix = 1_700_000_000;
    let (ice, minted) = server.composed_ice_servers_for(recipient, now_unix);

    assert_eq!(ice.len(), 3, "static + STUN + TURN");
    // Static entry, verbatim and credential-less.
    assert_eq!(ice[0].urls, vec![STATIC_STUN_URL]);
    assert!(ice[0].username.is_none());
    assert!(ice[0].credential.is_none());
    // [turn] STUN entry, credential-less.
    assert_eq!(ice[1].urls, vec![TURN_STUN_URL]);
    assert!(ice[1].username.is_none());
    assert!(ice[1].credential.is_none());
    // Minted TURN entry embedding the shared expiry and THIS recipient's id.
    assert_eq!(ice[2].urls, vec![TURN_URL]);
    assert_eq!(
        ice[2].username.as_deref(),
        Some(
            format!(
                "{}:{recipient}",
                now_unix + i64::try_from(TURN_CREDENTIAL_TTL_SECS).expect("test TTL fits i64")
            )
            .as_str()
        )
    );
    assert!(ice[2].credential.is_some());
    assert_eq!(minted, 1, "exactly the credentialed TURN entry is minted");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn composed_ice_servers_empty_when_nothing_configured() {
    // No static ICE, TURN disabled, no STUN urls: the composition is empty and
    // nothing is minted.
    let server = create_server_with_session_and_turn(mesh_config_no_static_ice(), turn_off()).await;
    let (recipient, _rx) = register_client(&server).await;

    let (ice, minted) = server.composed_ice_servers_for(recipient, 1_700_000_000);
    assert!(ice.is_empty());
    assert_eq!(minted, 0);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn pregather_counts_emission_and_minted_credentials_when_eligible() {
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let (joiner, _rx) = register_client(&server).await;
    server.set_client_protocol(&joiner, v3_webrtc());

    let room = pregather_room("mesh-game", LobbyState::Waiting);
    let emitted_before = server.metrics.ice_pregather_emitted.load(Ordering::Relaxed);
    let creds_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);

    let ice = server.pregather_ice_servers(&room, &joiner);

    assert_eq!(ice.len(), 2, "STUN + minted TURN");
    let username = ice[1].username.as_deref().expect("TURN entry has username");
    assert!(
        username.ends_with(&format!(":{joiner}")),
        "credential embeds the joiner's id: {username}"
    );
    assert_eq!(
        server.metrics.ice_pregather_emitted.load(Ordering::Relaxed),
        emitted_before + 1,
        "one pre-gather emission per non-empty list"
    );
    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        creds_before + 1,
        "the minted pre-gather TURN credential counts on the shared issuance total"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn pregather_returns_empty_and_counts_nothing_when_ineligible() {
    // Finalized room and v2 recipient: both gates return empty and move no
    // counter (the finalized case is what protects the late-join path from
    // double-minting — its fresh SessionPlan is the only issuance site there).
    let server =
        create_server_with_session_and_turn(mesh_config_no_static_ice(), enabled_turn()).await;
    let (v3_joiner, _rx_a) = register_client(&server).await;
    let (v2_joiner, _rx_b) = register_client(&server).await;
    server.set_client_protocol(&v3_joiner, v3_webrtc());
    // v2_joiner stays on the default v2 / relay-only protocol.

    let emitted_before = server.metrics.ice_pregather_emitted.load(Ordering::Relaxed);
    let creds_before = server
        .metrics
        .turn_credentials_issued
        .load(Ordering::Relaxed);

    let finalized_room = pregather_room("mesh-game", LobbyState::Finalized);
    assert!(server
        .pregather_ice_servers(&finalized_room, &v3_joiner)
        .is_empty());

    let waiting_room = pregather_room("mesh-game", LobbyState::Waiting);
    assert!(server
        .pregather_ice_servers(&waiting_room, &v2_joiner)
        .is_empty());

    assert_eq!(
        server.metrics.ice_pregather_emitted.load(Ordering::Relaxed),
        emitted_before
    );
    assert_eq!(
        server
            .metrics
            .turn_credentials_issued
            .load(Ordering::Relaxed),
        creds_before
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn pregather_eligible_but_nothing_configured_emits_nothing_and_counts_nothing() {
    // Eligible recipient, but the composition is empty (no static ICE, no STUN
    // urls, TURN disabled): the field is skipped on the wire, so this must NOT
    // count as an emission.
    let server = create_server_with_session_and_turn(mesh_config_no_static_ice(), turn_off()).await;
    let (joiner, _rx) = register_client(&server).await;
    server.set_client_protocol(&joiner, v3_webrtc());

    let emitted_before = server.metrics.ice_pregather_emitted.load(Ordering::Relaxed);
    let room = pregather_room("mesh-game", LobbyState::Waiting);
    assert!(server.pregather_ice_servers(&room, &joiner).is_empty());
    assert_eq!(
        server.metrics.ice_pregather_emitted.load(Ordering::Relaxed),
        emitted_before,
        "an empty (skipped-on-the-wire) list is not an emission"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn replan_prefers_electable_authority_over_earliest_joiner() {
    // Kills the authority-membership check in `replan_host_session`: when the
    // designated authority is electable (it can run the sticky session) but is
    // NOT the earliest joiner, host re-election must prefer the AUTHORITY, not
    // the earliest member. With the membership test inverted, the authority is
    // dropped from the preference and the earliest joiner is elected instead.
    let server = create_server_with_session(host_config()).await;
    let room_id = uuid::Uuid::new_v4();

    let (early, _early_rx) = register_client(&server).await;
    let (authority, _authority_rx) = register_client(&server).await;
    server.set_client_protocol(&early, v3_webrtc());
    server.set_client_protocol(&authority, v3_webrtc());
    publish_room_members(&server, &room_id, &[early, authority]).await;

    let mut early_member = v3_full(early, "Early");
    early_member.joined_at = base_time(); // earliest joiner
    let mut authority_member = v3_full(authority, "Authority");
    authority_member.joined_at = base_time() + jiff::SignedDuration::from_secs(100); // joined later
    authority_member.is_authority = true;

    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(PlayerId::new_v4()), // the former host has departed
    };
    server.active_session_plans.insert(room_id, stored);

    let room_event_guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;

    server
        .replan_host_session(
            &room_id,
            stored,
            Some(authority),
            vec![early_member, authority_member],
            room_event_guard,
        )
        .await;

    let replanned = server
        .active_session_plans
        .get(&room_id)
        .expect("the re-planned session is still stored");
    assert_eq!(
        replanned.host,
        Some(authority),
        "an electable authority is preferred as host even when it is not the \
         earliest joiner (the earliest joiner is {early})"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborted_replan_transaction_retains_the_wedged_entry_for_the_next_event() {
    // Issue #447: when a host-replan publication transaction resolves
    // `RoutingChanged` (a member's route disappeared between the caller's
    // snapshot and the commit), the sticky entry is neither rewritten nor
    // dropped — it stays pointed at the DEPARTED host until a single
    // subsequent departure event heals it. The entry must not be dropped (the
    // relay floor would be the only remaining repair) and must not be half
    // updated (no plans delivered, no re-plan counted).
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (member_b, mut member_b_rx) = register_client(&server).await;
    let (member_c, mut member_c_rx) = register_client(&server).await;
    for id in [&host, &member_b, &member_c] {
        server.set_client_protocol(id, v3_webrtc());
    }

    let room_id = finalized_db_room_with(&server, host, &[(member_b, "B"), (member_c, "C")]).await;
    publish_room_members(&server, &room_id, &[host, member_b, member_c]).await;
    let stored = ActiveSessionPlan {
        topology: Topology::Host,
        transport: Transport::WebRtc,
        host: Some(host),
    };
    server.active_session_plans.insert(room_id, stored);

    // The host departs; the departure re-plan is about to run over the
    // remaining members [B, C].
    server
        .database
        .remove_player_from_room(&room_id, &host)
        .await
        .expect("remove host");
    unpublish_room_member(&server, &host).await;
    let members = {
        let players = server
            .database
            .get_room_players(&room_id)
            .await
            .expect("room players");
        assert_eq!(players.len(), 2, "fixture premise: B and C remain");
        server.session_members_from(&players)
    };
    let replans_before = server
        .metrics
        .session_replans_emitted
        .load(Ordering::Relaxed);

    // B's route disappears inside the snapshot-to-commit window.
    unpublish_room_member(&server, &member_b).await;

    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    server
        .replan_host_session(&room_id, stored, None, members, guard)
        .await;

    // The transaction aborted: the entry is retained UNCHANGED (still naming
    // the departed host), no plan was emitted by the publication transaction,
    // and no re-plan was counted. (Peer traffic like `PlayerLeft` belongs to
    // the caller's leave flow, which this direct drive bypasses.)
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        }),
        "an aborted replan must retain the wedged entry for the next event"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before,
        "an aborted replan is not a re-plan event"
    );
    assert_silent(&mut member_b_rx).await;
    assert_silent(&mut member_c_rx).await;
    assert_silent(&mut host_rx).await;

    // One subsequent departure event heals the wedged entry in place. B's
    // route is restored first (a route loss can also heal), so the remaining
    // membership at C's departure is routable again.
    publish_room_members(&server, &room_id, &[member_b]).await;
    server
        .database
        .remove_player_from_room(&room_id, &member_c)
        .await
        .expect("remove member_c");
    unpublish_room_member(&server, &member_c).await;
    server
        .handle_session_member_departure(&room_id, &member_c)
        .await;

    let healed = expect_plan(&mut member_b_rx, "member_b").await;
    assert_eq!(healed.topology, Topology::Host, "topology is sticky");
    assert_eq!(healed.transport, Transport::WebRtc, "transport is sticky");
    assert_eq!(
        healed.host,
        Some(member_b),
        "the heal re-elects the only remaining capable member"
    );
    assert!(
        healed.peers.is_empty(),
        "a one-member star has no peers: {:?}",
        healed.peers
    );
    assert_eq!(
        server.active_session_plan(&room_id),
        Some(ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(member_b),
        }),
        "the single subsequent event rewrites the wedged entry"
    );
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        replans_before + 1,
        "the heal is one re-plan event"
    );
    assert_silent(&mut member_b_rx).await;
    assert_silent(&mut member_c_rx).await;
    assert_silent(&mut host_rx).await;
}

/// Raw legacy metadata must keep its wire value while selection retains only usable Direct endpoints.
#[tokio::test]
async fn session_member_projection_preserves_identity_capabilities_and_validates_raw_endpoints() {
    use crate::protocol::DirectEndpoint;
    let server = create_server_with_session(mesh_config()).await;
    let (id, _receiver) = register_client(&server).await;
    server.set_client_protocol(&id, v3_webrtc());
    for (raw, expected) in [
        (None, None),
        (
            Some(ConnectionInfo::Custom {
                data: serde_json::json!({"nested": ["x".repeat(65536)]}),
            }),
            None,
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "0.0.0.0".into(),
                port: 7777,
            }),
            None,
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "example.com".into(),
                port: 0,
            }),
            None,
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "192.0.2.10".into(),
                port: 7777,
            }),
            Some(DirectEndpoint {
                host: "192.0.2.10".into(),
                port: 7777,
            }),
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "game.example.com.".into(),
                port: 65535,
            }),
            Some(DirectEndpoint {
                host: "game.example.com.".into(),
                port: 65535,
            }),
        ),
        (
            Some(ConnectionInfo::Direct {
                host: "::1".into(),
                port: 7777,
            }),
            Some(DirectEndpoint {
                host: "::1".into(),
                port: 7777,
            }),
        ),
    ] {
        let mut player = player_info(id, "Player-未知", true);
        player.connection_info = raw.map(Box::new);
        let before = serde_json::to_value(&player).unwrap();
        let members = server.session_members_from(std::iter::once(&player));
        assert_eq!(members.len(), 1);
        let member = &members[0];
        assert_eq!(member.player_id, id);
        assert_eq!(member.player_name, player.name);
        assert!(member.is_authority);
        assert_eq!(Some(member.joined_at), player.connected_at);
        assert_eq!(member.direct_endpoint, expected);
        assert_eq!(
            member.capabilities,
            super::session_policy::SessionCapabilities::from(&v3_webrtc())
        );
        assert_eq!(serde_json::to_value(&player).unwrap(), before);
    }
    assert!(server.session_members_from(std::iter::empty()).is_empty());
}

#[tokio::test]
async fn reconnect_retry_refreshes_capabilities_without_copying_member_names() {
    let server = create_server_with_session(mesh_config()).await;
    let (id, _receiver) = register_client(&server).await;
    server.set_client_protocol(&id, v3_webrtc());
    let mut player = player_info(id, "Player-未知", true);
    player.connection_info = Some(Box::new(ConnectionInfo::Direct {
        host: "192.0.2.1".into(),
        port: 7777,
    }));
    let mut members = server.session_members_from(std::iter::once(&player));
    let member = &mut members[0];
    let name_pointer = member.player_name.as_ptr();
    let endpoint = member.direct_endpoint.clone();
    let joined_at = member.joined_at;
    for protocol in [
        NegotiatedProtocol::default(),
        v3_webrtc(),
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Direct],
            topologies: vec![Topology::Host],
        },
    ] {
        member.refresh_protocol(super::session_policy::SessionCapabilities::from(&protocol));
        assert_eq!(
            member.capabilities,
            super::session_policy::SessionCapabilities::from(&protocol)
        );
        assert_eq!(member.player_name.as_ptr(), name_pointer);
        assert_eq!(member.player_name, player.name);
        assert_eq!(member.player_id, player.id);
        assert!(member.is_authority);
        assert_eq!(member.joined_at, joined_at);
        assert_eq!(member.direct_endpoint, endpoint);
    }
}

#[tokio::test]
async fn compact_session_capabilities_preserve_every_negotiated_subset() {
    use super::session_policy::SessionCapabilities;
    let server = create_server_with_session(mesh_config()).await;
    let (id, _receiver) = register_client(&server).await;
    let expected_default = SessionCapabilities {
        version: crate::config::SERVER_MIN_PROTOCOL_VERSION,
        relay_transport: true,
        direct_transport: false,
        webrtc_transport: false,
        relay_topology: true,
        host_topology: false,
        mesh_topology: false,
    };
    assert_eq!(SessionCapabilities::default(), expected_default);
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    assert_eq!(
        server.session_capabilities(&PlayerId::new_v4()),
        expected_default
    );
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for transport_mask in 0_u8..8 {
            for topology_mask in 0_u8..8 {
                let protocol = NegotiatedProtocol {
                    version,
                    transports: transports
                        .iter()
                        .enumerate()
                        .filter_map(|(index, value)| {
                            (transport_mask & (1 << index) != 0).then_some(*value)
                        })
                        .collect(),
                    topologies: topologies
                        .iter()
                        .enumerate()
                        .filter_map(|(index, value)| {
                            (topology_mask & (1 << index) != 0).then_some(*value)
                        })
                        .collect(),
                };
                for duplicates in [false, true] {
                    let mut input = protocol.clone();
                    if duplicates {
                        input.transports.extend(protocol.transports.iter().rev());
                        input.topologies.extend(protocol.topologies.iter().rev());
                        input.transports.reverse();
                        input.topologies.reverse();
                    }
                    server.set_client_protocol(&id, input);
                    let projected = server.session_capabilities(&id);
                    assert_eq!(projected.version, version);
                    for value in transports {
                        assert_eq!(projected.supports_transport(value), protocol.transports.contains(&value),
                            "version={version} transport_mask={transport_mask} topology_mask={topology_mask} duplicates={duplicates}");
                    }
                    for value in topologies {
                        assert_eq!(projected.supports_topology(value), protocol.topologies.contains(&value),
                            "version={version} transport_mask={transport_mask} topology_mask={topology_mask} duplicates={duplicates}");
                    }
                    for topology in topologies {
                        for transport in transports {
                            let expected = version >= 3
                                && protocol.topologies.contains(&topology)
                                && protocol.transports.contains(&transport);
                            assert_eq!(
                                crate::session_capability::supports_session(projected, topology, transport),
                                expected,
                                "version={version} topology={topology:?} transport={transport:?} transport_mask={transport_mask} topology_mask={topology_mask} duplicates={duplicates}"
                            );
                        }
                    }
                }
            }
        }
    }
    server.disconnect_client(&id).await;
    assert_eq!(server.session_capabilities(&id), expected_default);
}

#[tokio::test]
async fn admission_protocol_projections_match_owned_snapshots_after_replacement_and_removal() {
    let server = create_server_with_session(SessionConfig::default()).await;
    let player = PlayerId::from_u128(1);
    let (sender, _receiver) = mpsc::channel(8);
    server.connect_client(player, sender).await;
    for version in [2, 3, 4] {
        for transports in [
            vec![],
            vec![Transport::Relay],
            vec![Transport::WebRtc, Transport::Direct, Transport::WebRtc],
            vec![Transport::Direct, Transport::WebRtc, Transport::Relay],
        ] {
            for topologies in [
                vec![],
                vec![Topology::Relay],
                vec![Topology::Mesh, Topology::Host, Topology::Mesh],
                vec![Topology::Host, Topology::Mesh, Topology::Relay],
            ] {
                let protocol = NegotiatedProtocol {
                    version,
                    transports: transports.clone(),
                    topologies,
                };
                server.set_client_protocol(&player, protocol.clone());
                assert_eq!(server.client_protocol_version(&player), protocol.version);
                for topology in [Topology::Relay, Topology::Host, Topology::Mesh] {
                    for transport in [Transport::Relay, Transport::Direct, Transport::WebRtc] {
                        let stored = ActiveSessionPlan {
                            topology,
                            transport,
                            host: None,
                        };
                        assert_eq!(
                            server.client_supports_sticky_plan(&player, &stored),
                            joiner_supports_sticky_plan(&protocol, &stored),
                            "version={version} topology={topology:?} transport={transport:?} protocol={protocol:?}"
                        );
                    }
                }
                let owned = server.client_protocol(&player);
                assert_eq!(owned.version, protocol.version);
                assert_eq!(owned.transports, protocol.transports);
                assert_eq!(owned.topologies, protocol.topologies);
            }
        }
    }
    server.disconnect_client(&player).await;
    assert_eq!(
        server.client_protocol_version(&player),
        NegotiatedProtocol::default().version
    );
    for topology in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for transport in [Transport::Relay, Transport::Direct, Transport::WebRtc] {
            let stored = ActiveSessionPlan {
                topology,
                transport,
                host: None,
            };
            assert_eq!(
                server.client_supports_sticky_plan(&player, &stored),
                joiner_supports_sticky_plan(&NegotiatedProtocol::default(), &stored)
            );
        }
    }
}

/// #1418: mesh cleanup retains admitted seats and survives storage failures.
#[tokio::test(start_paused = true)]
async fn mesh_departure_preserves_pending_members_errors_and_terminal_cleanup() {
    let server = create_server_with_session(mesh_config()).await;
    let (owner, mut owner_rx) = register_client(&server).await;
    let (pending, mut pending_rx) = register_client(&server).await;
    let room = finalized_db_room_with(&server, owner, &[(pending, "Pending")]).await;
    let stored = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    server.active_session_plans.insert(room, stored);
    publish_room_members(&server, &room, &[owner]).await;
    server
        .database
        .remove_player_from_room(&room, &owner)
        .await
        .unwrap();
    unpublish_room_member(&server, &owner).await;
    server.handle_session_member_departure(&room, &owner).await;
    assert_eq!(
        server.active_session_plan(&room),
        Some(stored),
        "unpublished stored seats retain the sticky mesh"
    );
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.fail_get_room_by_id_for_test(true);
    server.handle_session_member_departure(&room, &owner).await;
    assert_eq!(
        server.active_session_plan(&room),
        Some(stored),
        "a failed read cannot clear the plan"
    );
    database.fail_get_room_by_id_for_test(false);
    server
        .database
        .remove_player_from_room(&room, &pending)
        .await
        .unwrap();
    server
        .handle_session_member_departure(&room, &pending)
        .await;
    assert_eq!(
        server.active_session_plan(&room),
        None,
        "the last stored seat clears the plan"
    );
    server.active_session_plans.insert(room, stored);
    assert!(server.database.delete_room(&room).await.unwrap());
    server
        .handle_session_member_departure(&room, &pending)
        .await;
    assert_eq!(
        server.active_session_plan(&room),
        None,
        "a missing room clears stale state"
    );
    assert_silent(&mut owner_rx).await;
    assert_silent(&mut pending_rx).await;
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        0
    );
}

/// #1418: an anomalous pre-finalization sticky mesh remains unchanged.
#[tokio::test(start_paused = true)]
async fn mesh_departure_from_empty_non_finalized_room_keeps_sticky_state() {
    let server = create_server_with_session(mesh_config()).await;
    let (owner, mut receiver) = register_client(&server).await;
    let room = server
        .database
        .create_room(
            "mesh-game".into(),
            None,
            2,
            true,
            owner,
            "udp".into(),
            "region-a".into(),
            None,
        )
        .await
        .unwrap();
    let stored = ActiveSessionPlan {
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
    };
    server.active_session_plans.insert(room.id, stored);
    server
        .database
        .remove_player_from_room(&room.id, &owner)
        .await
        .unwrap();
    server
        .handle_session_member_departure(&room.id, &owner)
        .await;
    assert_eq!(server.active_session_plan(&room.id), Some(stored));
    assert_silent(&mut receiver).await;
}

/// A seated but unrouted host must not suppress guest-triggered failover.
#[tokio::test(start_paused = true)]
async fn guest_departure_replaces_a_stored_host_that_is_no_longer_routed() {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (successor, mut successor_rx) = register_client(&server).await;
    let (departing, mut departing_rx) = register_client(&server).await;
    for player in [host, successor, departing] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room =
        finalized_db_room_with(&server, host, &[(successor, "Next"), (departing, "Guest")]).await;
    publish_room_members(&server, &room, &[host, successor, departing]).await;
    server.active_session_plans.insert(
        room,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    server
        .database
        .remove_player_from_room(&room, &departing)
        .await
        .unwrap();
    unpublish_room_member(&server, &departing).await;
    unpublish_room_member(&server, &host).await;
    server
        .handle_session_member_departure(&room, &departing)
        .await;
    let plan = expect_plan(&mut successor_rx, "routed successor").await;
    assert_eq!(plan.host, Some(successor));
    assert!(plan.peers.is_empty());
    assert_eq!(
        server.active_session_plan(&room).unwrap().host,
        Some(successor)
    );
    assert_silent(&mut host_rx).await;
    assert_silent(&mut departing_rx).await;
}

/// Pin exact star fields and order for cached hosts and missing identities.
#[test]
fn shared_projection_preserves_star_order_endpoints_and_missing_recipients() {
    let host = PlayerId::from_u128(3);
    let guest = PlayerId::from_u128(1);
    let other = PlayerId::from_u128(2);
    for transport in [Transport::Direct, Transport::WebRtc] {
        for missing_host in [false, true] {
            let mut members = vec![
                v3_full(guest, "Guest雪"),
                v3_full(other, "Other😀"),
                v3_full(host, "Host"),
            ];
            if missing_host {
                members.pop();
            }
            let decision = SessionPlanDecision {
                generation: crate::protocol::SessionGeneration::new_v4(),
                topology: Topology::Host,
                transport,
                host: Some(host),
                members,
            };
            let projection = decision.projection();
            for member in &decision.members {
                let ice = vec![IceServer {
                    urls: vec![format!("stun:{}.example", member.player_id)],
                    username: None,
                    credential: None,
                }];
                let plan = projection.plan_for_member(member, ice.clone());
                assert_eq!(plan.generation, decision.generation);
                assert_eq!(plan.host, Some(host));
                assert_eq!(
                    serde_json::to_value(&plan.ice_servers).unwrap(),
                    serde_json::to_value(&ice).unwrap()
                );
                assert_eq!(
                    plan.direct_endpoint,
                    if transport == Transport::Direct && !missing_host {
                        Some(crate::protocol::DirectEndpoint {
                            host: "127.0.0.1".into(),
                            port: 7777,
                        })
                    } else {
                        None
                    }
                );
                let expected: Vec<_> = if missing_host {
                    vec![]
                } else if member.player_id == host {
                    vec![
                        (guest, "Guest雪", false, false),
                        (other, "Other😀", false, false),
                    ]
                } else {
                    vec![(host, "Host", true, true)]
                };
                assert_eq!(
                    plan.peers
                        .iter()
                        .map(|peer| (
                            peer.player_id,
                            peer.player_name.as_str(),
                            peer.is_authority,
                            peer.initiate
                        ))
                        .collect::<Vec<_>>(),
                    expected
                );
            }
            assert!(decision
                .plan_for(PlayerId::from_u128(99), vec![])
                .peers
                .is_empty());
        }
    }
}

/// Preserve exact peer storage, edge order, and capability filtering (#1443).
#[test]
fn shared_mesh_projection_preserves_filtered_edges_for_every_roster_shape() {
    // This quadratic roster probe took 482.5s under Miri at the 255-seat size.
    // Keep every shape and filtering path under Miri at the smaller sizes; the
    // native suite keeps the full 64- and 255-seat probes.
    let counts: &[u128] = if cfg!(miri) {
        &[0, 1, 2, 16]
    } else {
        &[0, 1, 2, 16, 64, 255]
    };
    for &count in counts {
        for mixed in [false, true] {
            let members = (1..=count)
                .map(|index| {
                    let mut member =
                        v3_full(PlayerId::from_u128(index), &format!("Player雪{index}"));
                    member.is_authority = index == 1;
                    if mixed && index % 3 == 0 {
                        member.capabilities.webrtc_transport = false;
                    }
                    member
                })
                .collect();
            let decision = SessionPlanDecision {
                generation: crate::protocol::SessionGeneration::new_v4(),
                topology: Topology::Mesh,
                transport: Transport::WebRtc,
                host: None,
                members,
            };
            let projection = decision.projection();
            for member in &decision.members {
                let plan = projection.plan_for_member(member, vec![]);
                let expected: Vec<_> = decision
                    .members
                    .iter()
                    .filter(|peer| {
                        member.capabilities.webrtc_transport
                            && peer.capabilities.webrtc_transport
                            && peer.player_id != member.player_id
                    })
                    .map(|peer| {
                        (
                            peer.player_id,
                            peer.player_name.as_str(),
                            peer.is_authority,
                            member.player_id < peer.player_id,
                        )
                    })
                    .collect();
                assert_eq!(
                    plan.peers.capacity(),
                    expected.len(),
                    "mesh peer storage must fit exactly: count={count}, mixed={mixed}",
                );
                assert_eq!(
                    plan.peers
                        .iter()
                        .map(|peer| (
                            peer.player_id,
                            peer.player_name.as_str(),
                            peer.is_authority,
                            peer.initiate,
                        ))
                        .collect::<Vec<_>>(),
                    expected,
                    "count={count}, mixed={mixed}, recipient={}",
                    member.player_id,
                );
                assert_eq!(plan.generation, decision.generation);
                assert_eq!(plan.topology, Topology::Mesh);
                assert_eq!(plan.transport, Transport::WebRtc);
                assert_eq!(plan.fallback, Transport::Relay);
                assert!(plan.host.is_none());
                assert!(plan.direct_endpoint.is_none());
            }
            assert!(decision.plan_for(PlayerId::nil(), vec![]).peers.is_empty());
        }
    }
}

/// Require a live empty receiver without accepting a disconnected queue.
fn assert_plan_queue_empty(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>) {
    let message = receiver.try_recv();
    assert!(
        matches!(message, Err(tokio::sync::mpsc::error::TryRecvError::Empty)),
        "unexpected queue result: {message:?}"
    );
}

/// Require maintenance to repair failed host changes without new membership actions.
#[tokio::test(start_paused = true)]
async fn maintenance_retries_failed_host_departure_without_another_membership_change() {
    for failure in [
        "read",
        "publication",
        "routing",
        "busy_detach",
        "busy_detach_batch",
        "busy_activity",
        "busy_abandoned_read",
    ] {
        let server = create_server_with_session(host_config()).await;
        let (host, mut host_rx) = register_client(&server).await;
        let (successor, mut successor_rx) = register_client(&server).await;
        for player in [host, successor] {
            server.set_client_protocol(&player, v3_webrtc());
        }
        let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
        publish_room_members(&server, &room, &[host, successor]).await;
        server.active_session_plans.insert(
            room,
            ActiveSessionPlan {
                topology: Topology::Host,
                transport: Transport::WebRtc,
                host: Some(host),
            },
        );
        server
            .database
            .remove_player_from_room(&room, &host)
            .await
            .unwrap();
        unpublish_room_member(&server, &host).await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        match failure {
            "read"
            | "busy_detach"
            | "busy_detach_batch"
            | "busy_activity"
            | "busy_abandoned_read" => database.fail_get_room_by_id_for_test(true),
            "publication" => server
                .message_coordinator
                .fail_room_transactions_for_test(true),
            "routing" => server
                .message_coordinator
                .fail_room_transactions_with_routing_changed_for_test(2),
            _ => unreachable!(),
        }
        server.handle_session_member_departure(&room, &host).await;
        assert_eq!(server.active_session_plan(&room).unwrap().host, Some(host));
        assert_plan_queue_empty(&mut successor_rx);
        assert_eq!(server.pending_session_replans.len(), 1);
        server.retry_pending_session_replans().await;
        assert_eq!(
            server.pending_session_replans.len(),
            1,
            "{failure}: failed retries remain pending"
        );
        assert_eq!(server.active_session_plan(&room).unwrap().host, Some(host));
        assert_plan_queue_empty(&mut successor_rx);
        database.fail_get_room_by_id_for_test(false);
        server
            .message_coordinator
            .fail_room_transactions_for_test(false);
        let mut busy_rooms = Vec::new();
        if matches!(failure, "busy_detach" | "busy_detach_batch") {
            let count = if failure == "busy_detach_batch" {
                32
            } else {
                1
            };
            for _ in 0..count {
                let player = PlayerId::new_v4();
                let room = server
                    .database
                    .create_room(
                        "busy-maintenance".into(),
                        None,
                        4,
                        false,
                        player,
                        "relay".into(),
                        "test".into(),
                        None,
                    )
                    .await
                    .unwrap()
                    .id;
                server
                    .pending_durable_player_detaches
                    .insert((room, player), None);
                busy_rooms.push((
                    room,
                    player,
                    server
                        .message_coordinator
                        .lock_room_event_mutation(&room)
                        .await,
                ));
            }
        }
        let busy_activity = if failure == "busy_activity" {
            let (player, receiver) = register_client(&server).await;
            let lifecycle = server.connection_manager.client_lifecycle(&player).unwrap();
            tokio::time::advance(server.config.ping_timeout + Duration::from_secs(1)).await;
            server.record_client_activity(&host);
            server.record_client_activity(&successor);
            Some((player, receiver, lifecycle))
        } else {
            None
        };
        let busy_activity_guard = if let Some((_, _, lifecycle)) = &busy_activity {
            Some(lifecycle.lock().await)
        } else {
            None
        };
        let abandoned_room = if failure == "busy_abandoned_read" {
            let creator = PlayerId::new_v4();
            let room = server
                .database
                .create_pending_room_classified(
                    "abandoned-maintenance".into(),
                    None,
                    4,
                    false,
                    creator,
                    "relay".into(),
                    "test".into(),
                    None,
                    None,
                )
                .await
                .unwrap();
            server
                .database
                .abandon_room(&room.id, &creator)
                .await
                .unwrap();
            database.pause_next_get_room_by_id_for_test();
            Some(room.id)
        } else {
            None
        };
        if abandoned_room.is_some() {
            assert_eq!(server.cleanup_abandoned_rooms().await, 0);
            timeout(
                Duration::from_secs(1),
                database.wait_for_paused_get_room_by_id_for_test(),
            )
            .await
            .expect("the abandoned-room read must hold the storage seam");
        }
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let maintenance_server = Arc::clone(&server);
        let maintenance = tokio::spawn(async move {
            maintenance_server
                .cleanup_task_until(async {
                    let _ = stopped.await;
                })
                .await;
        });
        let repaired = timeout(Duration::from_secs(1), successor_rx.recv()).await;
        stop.send(()).unwrap();
        timeout(Duration::from_secs(1), maintenance)
            .await
            .unwrap_or_else(|error| panic!("{failure}: maintenance must observe shutdown: {error}"))
            .unwrap();
        let message = repaired
            .unwrap_or_else(|error| {
                panic!("{failure}: maintenance must retry failed host election: {error}")
            })
            .unwrap();
        let ServerMessage::SessionPlan(plan) = message.as_ref() else {
            panic!("expected repaired plan: {message:?}");
        };
        assert_eq!(plan.host, Some(successor));
        assert_eq!(plan.topology, Topology::Host);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert!(plan.peers.is_empty());
        assert_eq!(
            server.active_session_plan(&room).unwrap().host,
            Some(successor)
        );
        assert_plan_queue_empty(&mut host_rx);
        assert_plan_queue_empty(&mut successor_rx);
        assert!(server.pending_session_replans.is_empty());
        let busy_count = busy_rooms.len();
        for (room, player, guard) in busy_rooms {
            assert!(server
                .pending_durable_player_detaches
                .contains_key(&(room, player)));
            drop(guard);
        }
        if busy_count > 0 {
            assert_eq!(
                server.cleanup_pending_durable_player_detaches().await,
                busy_count
            );
        }
        if let Some((player, _, _)) = &busy_activity {
            assert!(server.connection_manager.has_client(player));
        }
        drop(busy_activity_guard);
        if let Some((player, _, _)) = busy_activity {
            timeout(Duration::from_secs(1), async {
                while server.connection_manager.has_client(&player) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("activity teardown continues after maintenance");
        }
        if let Some(abandoned_room) = abandoned_room {
            assert!(server
                .database
                .pending_room_ids()
                .await
                .unwrap()
                .contains(&abandoned_room));
            database.release_paused_get_room_by_id_for_test();
            timeout(Duration::from_secs(1), async {
                while server.database.room_exists(&abandoned_room).await.unwrap() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the admitted abandoned-room read must finish after host recovery");
        }
        server.retry_pending_session_replans().await;
        assert_plan_queue_empty(&mut successor_rx);
    }
}

/// Retry a failed host departure on the next tick while unrelated housekeeping waits.
#[tokio::test(start_paused = true)]
async fn maintenance_retries_host_departure_while_room_gc_waits() {
    let server = create_server_with_configs(
        host_config(),
        turn_off(),
        ServerConfig {
            room_cleanup_interval: Duration::from_secs(1),
            ..ServerConfig::default()
        },
    )
    .await;
    let (host, _host_rx) = register_client(&server).await;
    let (successor, mut successor_rx) = register_client(&server).await;
    for player in [host, successor] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
    publish_room_members(&server, &room, &[host, successor]).await;
    server.active_session_plans.insert(
        room,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    let (gc_entered, release_gc) = database.pause_next_room_cleanup_lease_for_test();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let maintenance = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .cleanup_task_until(async {
                    let _ = stopped.await;
                })
                .await;
        }
    });
    timeout(Duration::from_secs(1), gc_entered)
        .await
        .expect("housekeeping reaches room GC")
        .unwrap();

    server
        .database
        .remove_player_from_room(&room, &host)
        .await
        .unwrap();
    unpublish_room_member(&server, &host).await;
    database.fail_get_room_by_id_for_test(true);
    server.handle_session_member_departure(&room, &host).await;
    assert!(server.pending_session_replans.contains_key(&room));
    assert_plan_queue_empty(&mut successor_rx);
    database.fail_get_room_by_id_for_test(false);

    let message = timeout(Duration::from_millis(1_500), successor_rx.recv()).await;
    release_gc.send(()).unwrap();
    stop.send(()).unwrap();
    maintenance.await.unwrap();
    let message = message
        .expect("host repair must run while room GC is waiting")
        .unwrap();
    let ServerMessage::SessionPlan(plan) = message.as_ref() else {
        panic!("expected repaired plan: {message:?}");
    };
    assert_eq!(plan.host, Some(successor));
    assert_eq!(plan.topology, Topology::Host);
    assert_eq!(plan.transport, Transport::WebRtc);
    assert!(plan.peers.is_empty());
    assert!(server.pending_session_replans.is_empty());
    assert_plan_queue_empty(&mut successor_rx);
}

/// Retain canceled preparation across room-lock and storage waits, then clear resolved rooms.
#[tokio::test(start_paused = true)]
async fn canceled_departure_repair_retries_and_deleted_rooms_release_pending_state() {
    for stage in ["room_gate", "storage"] {
        for deleted in [false, true] {
            let server = create_server_with_session(host_config()).await;
            let (host, _host_rx) = register_client(&server).await;
            let (successor, mut successor_rx) = register_client(&server).await;
            for player in [host, successor] {
                server.set_client_protocol(&player, v3_webrtc());
            }
            let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
            publish_room_members(&server, &room, &[successor]).await;
            server
                .database
                .remove_player_from_room(&room, &host)
                .await
                .unwrap();
            server.active_session_plans.insert(
                room,
                ActiveSessionPlan {
                    topology: Topology::Host,
                    transport: Transport::WebRtc,
                    host: Some(host),
                },
            );
            let database = server
                .database
                .as_any()
                .downcast_ref::<crate::database::InMemoryDatabase>()
                .unwrap();
            let held_room = if stage == "room_gate" {
                Some(
                    server
                        .message_coordinator
                        .lock_room_event_mutation(&room)
                        .await,
                )
            } else {
                None
            };
            let held_storage = if stage == "storage" {
                Some(database.hold_room_reads_for_test().await)
            } else {
                None
            };
            let mut departure = Box::pin(server.handle_session_member_departure(&room, &host));
            assert!(futures_util::poll!(departure.as_mut()).is_pending());
            assert_eq!(server.pending_session_replans.len(), 1);
            drop(departure);
            drop(held_storage);
            drop(held_room);
            if deleted {
                assert!(server.database.delete_room(&room).await.unwrap());
            }
            server.retry_pending_session_replans().await;
            assert!(server.pending_session_replans.is_empty());
            if deleted {
                assert!(server.active_session_plan(&room).is_none());
                assert_plan_queue_empty(&mut successor_rx);
            } else {
                let plan = expect_plan(&mut successor_rx, "successor after cancellation").await;
                assert_eq!(plan.host, Some(successor));
                assert!(plan.peers.is_empty());
                server.retry_pending_session_replans().await;
                assert_plan_queue_empty(&mut successor_rx);
            }
        }
    }
}

/// Repair an actual route change while host-plan reservations wait for capacity.
#[tokio::test(start_paused = true)]
async fn maintenance_repairs_real_routing_change_during_host_plan_reservation() {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (successor, mut successor_rx) = register_client(&server).await;
    let (slow, mut slow_rx) = register_client(&server).await;
    for player in [host, successor, slow] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = finalized_db_room_with(&server, host, &[(successor, "Next"), (slow, "Slow")]).await;
    publish_room_members(&server, &room, &[host, successor, slow]).await;
    server.active_session_plans.insert(
        room,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    server
        .database
        .remove_player_from_room(&room, &host)
        .await
        .unwrap();
    unpublish_room_member(&server, &host).await;
    for _ in 0..16 {
        server
            .message_coordinator
            .send_to_player(&slow, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    let repair_server = Arc::clone(&server);
    let repair = tokio::spawn(async move {
        repair_server
            .handle_session_member_departure(&room, &host)
            .await;
    });
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the actual plan must wait for queue capacity");
    unpublish_room_member(&server, &slow).await;
    assert!(matches!(
        slow_rx.recv().await.unwrap().as_ref(),
        ServerMessage::Pong
    ));
    timeout(Duration::from_secs(1), repair)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.active_session_plan(&room).unwrap().host, Some(host));
    assert_eq!(server.pending_session_replans.len(), 1);
    assert_plan_queue_empty(&mut successor_rx);
    server.retry_pending_session_replans().await;
    let plan = expect_plan(&mut successor_rx, "current routed successor").await;
    assert_eq!(plan.host, Some(successor));
    assert_eq!(plan.topology, Topology::Host);
    assert_eq!(plan.transport, Transport::WebRtc);
    assert!(plan.peers.is_empty());
    assert!(server.pending_session_replans.is_empty());
    assert_plan_queue_empty(&mut host_rx);
    for _ in 0..15 {
        let message = slow_rx
            .try_recv()
            .expect("every queued Pong remains present");
        assert!(matches!(message.as_ref(), ServerMessage::Pong));
    }
    assert_plan_queue_empty(&mut slow_rx);
    server.retry_pending_session_replans().await;
    assert_plan_queue_empty(&mut successor_rx);
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        1
    );
}

/// Publish one replacement generation when concurrent repair attempts race.
#[tokio::test(start_paused = true)]
async fn concurrent_departure_repairs_publish_one_current_generation() {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_rx) = register_client(&server).await;
    let (successor, mut successor_rx) = register_client(&server).await;
    for player in [host, successor] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
    publish_room_members(&server, &room, &[successor]).await;
    server
        .database
        .remove_player_from_room(&room, &host)
        .await
        .unwrap();
    server.active_session_plans.insert(
        room,
        ActiveSessionPlan {
            topology: Topology::Host,
            transport: Transport::WebRtc,
            host: Some(host),
        },
    );
    server
        .message_coordinator
        .fail_room_transactions_with_routing_changed_for_test(2);
    let mut repairs = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let server = Arc::clone(&server);
        repairs.spawn(async move {
            server.handle_session_member_departure(&room, &host).await;
        });
    }
    while let Some(result) = repairs.join_next().await {
        result.unwrap();
    }
    let plan = expect_plan(&mut successor_rx, "one concurrent repair").await;
    assert_eq!(plan.host, Some(successor));
    assert_eq!(
        server
            .metrics
            .session_replans_emitted
            .load(Ordering::Relaxed),
        1
    );
    assert!(server.pending_session_replans.is_empty());
    assert_plan_queue_empty(&mut host_rx);
    assert_plan_queue_empty(&mut successor_rx);
}

/// Each plan names the seats that its recipient can address with binary game
/// data: the other seats of the room that negotiated the same encoding.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_plan_lists_the_other_addressed_seats_with_the_same_encoding() {
    use crate::protocol::GameDataEncoding::{MessagePack, Rkyv};

    let server = create_server_with_session(mesh_config()).await;
    let room = RoomId::new_v4();
    let mut players = Vec::new();
    let mut receivers = Vec::new();
    for (format, addressed) in [
        (MessagePack, true),
        (MessagePack, true),
        (MessagePack, true),
        (Rkyv, true),
        (MessagePack, false),
    ] {
        let (player, receiver) = register_client(&server).await;
        server.set_client_protocol(&player, v3_webrtc());
        server.set_client_game_data_format(&player, format);
        server
            .connection_manager
            .set_addressed_binary(&player, addressed);
        players.push(player);
        receivers.push(receiver);
    }
    publish_room_members(&server, &room, &players).await;

    let decision = SessionPlanDecision {
        generation: crate::protocol::SessionGeneration::new_v4(),
        topology: Topology::Mesh,
        transport: Transport::WebRtc,
        host: None,
        members: players.iter().map(|id| v3_full(*id, "seat")).collect(),
    };
    let projection = decision
        .projection()
        .with_addressed_seats(&server.connection_manager, &room);
    for (recipient, expected) in [
        (0, Some(vec![1, 2])),
        (1, Some(vec![0, 2])),
        (2, Some(vec![0, 1])),
        (3, Some(vec![])),
        (4, None),
    ] {
        let expected = expected.map(|peers: Vec<usize>| {
            let mut peers: Vec<PlayerId> = peers.into_iter().map(|peer| players[peer]).collect();
            peers.sort_unstable();
            peers
        });
        let plan = projection.plan_for_member(&decision.members[recipient], Vec::new());
        let actual = plan
            .addressed_binary_peers
            .map(|peers| peers.iter().map(|peer| peer.player_id).collect());
        assert_eq!(actual, expected, "recipient {recipient}");
    }
}

fn active_plan(topology: Topology, host: Option<PlayerId>) -> ActiveSessionPlan {
    ActiveSessionPlan {
        topology,
        transport: Transport::WebRtc,
        host,
    }
}

/// #1889: each refused promotion sends one correlated reply to the requester,
/// tells the other player nothing, and leaves the session unchanged.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn each_refused_mesh_promotion_answers_the_requester_and_changes_nothing() {
    use crate::protocol::ErrorCode;

    let webrtc_off = SessionConfig {
        enable_webrtc: false,
        ..mesh_config()
    };
    for (case, config, code, reason) in [
        (
            "requester has no room",
            mesh_config(),
            ErrorCode::NotInRoom,
            "Not currently in a room",
        ),
        (
            "deleted room",
            mesh_config(),
            ErrorCode::RoomNotFound,
            "Room no longer exists",
        ),
        (
            "waiting room",
            mesh_config(),
            ErrorCode::InvalidRoomState,
            "The room must be finalized before it can be promoted",
        ),
        (
            "running host session",
            mesh_config(),
            ErrorCode::InvalidRoomState,
            "The room already runs a peer-to-peer session",
        ),
        (
            "host ceiling",
            host_config(),
            ErrorCode::InvalidRoomState,
            "This game's session ceiling does not allow mesh",
        ),
        (
            "WebRTC off",
            webrtc_off,
            ErrorCode::UnsupportedTransport,
            "WebRTC is disabled for this server",
        ),
        (
            "requester has no route",
            mesh_config(),
            ErrorCode::NotInRoom,
            "Not currently routed in the room",
        ),
        (
            "relay-only seat",
            mesh_config(),
            ErrorCode::RoomSessionIncompatible,
            "Every seated player must support mesh over WebRTC; incompatible: B",
        ),
    ] {
        let server = create_server_with_session(config).await;
        let (a, mut a_rx) = register_client(&server).await;
        let (b, mut b_rx) = register_client(&server).await;
        for player in [a, b] {
            server.set_client_protocol(&player, v3_webrtc());
        }
        let room = if case == "waiting room" {
            let owner = a;
            server
                .database
                .create_room(
                    "host-game".to_string(),
                    None,
                    2,
                    true,
                    owner,
                    "udp".to_string(),
                    "region-a".to_string(),
                    None,
                )
                .await
                .expect("create room")
                .id
        } else {
            finalized_db_room_with(&server, a, &[(b, "B")]).await
        };
        let mut before = None;
        match case {
            "requester has no room" => publish_room_members(&server, &room, &[b]).await,
            "requester has no route" => {
                publish_room_members(&server, &room, &[a, b]).await;
                // Remove the coordinator route and keep the room assignment.
                let delivery = server
                    .connection_manager
                    .client_delivery_handle(&a)
                    .expect("the requester is connected");
                server
                    .message_coordinator
                    .register_local_client(a, None, delivery)
                    .await
                    .expect("the route is removed");
                assert_eq!(server.get_client_room(&a).await, Some(room));
            }
            _ => publish_room_members(&server, &room, &[a, b]).await,
        }
        match case {
            "deleted room" => {
                assert!(server.database.delete_room(&room).await.expect("delete"));
            }
            "running host session" => {
                before = Some(active_plan(Topology::Host, Some(a)));
                server
                    .active_session_plans
                    .insert(room, active_plan(Topology::Host, Some(a)));
            }
            "relay-only seat" => server.set_client_protocol(&b, v3_relay_only()),
            _ => {}
        }

        let operation_id = uuid::Uuid::new_v4();
        server
            .handle_promote_to_mesh_from_lifecycle(&a, operation_id, None)
            .await;

        let expected = ServerMessage::room_operation_failed(operation_id, reason, Some(code));
        assert_eq!(
            serde_json::to_value(recv(&mut a_rx).await.as_ref()).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "{case}"
        );
        assert_plan_queue_empty(&mut a_rx);
        assert_plan_queue_empty(&mut b_rx);
        assert_eq!(server.active_session_plan(&room), before, "{case}");
        assert_eq!(
            server
                .metrics
                .session_replans_emitted
                .load(Ordering::Relaxed),
            0,
            "{case}"
        );
    }
}

/// #1889: an accepted promotion gives each seat one plan of the same new mesh
/// generation, stores it, and then answers the requester.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn an_accepted_mesh_promotion_publishes_one_generation_and_answers() {
    let server = create_server_with_session(mesh_config()).await;
    let (a, mut a_rx) = register_client(&server).await;
    let (b, mut b_rx) = register_client(&server).await;
    for player in [a, b] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = finalized_db_room_with(&server, a, &[(b, "B")]).await;
    publish_room_members(&server, &room, &[a, b]).await;

    let operation_id = uuid::Uuid::new_v4();
    server
        .handle_promote_to_mesh_from_lifecycle(&a, operation_id, None)
        .await;

    let plan = expect_plan(&mut a_rx, "requester").await;
    let peer_plan = expect_plan(&mut b_rx, "peer").await;
    for (plan, peer) in [(&plan, b), (&peer_plan, a)] {
        assert_eq!(plan.topology, Topology::Mesh);
        assert_eq!(plan.transport, Transport::WebRtc);
        assert_eq!(plan.peers.len(), 1);
        assert_eq!(plan.peers[0].player_id, peer);
    }
    assert_eq!(plan.generation, peer_plan.generation);
    assert!(matches!(
        recv(&mut a_rx).await.as_ref(),
        ServerMessage::RoomOperationResult { operation_id: id, result }
            if *id == operation_id && matches!(
                result.as_ref(),
                crate::protocol::RoomOperationResult::SessionPromoted { generation }
                    if *generation == plan.generation
            )
    ));
    assert_plan_queue_empty(&mut a_rx);
    assert_plan_queue_empty(&mut b_rx);
    assert_eq!(
        server.active_session_plan(&room),
        Some(active_plan(Topology::Mesh, None))
    );
}

/// #2165: a roster change during a promotion gets a new attempt. If the roster
/// never settles, or the publication fails for a different reason, the
/// requester gets a refusal and the session stays unchanged.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_mesh_promotion_tries_again_after_a_roster_change() {
    use crate::protocol::ErrorCode;

    for (changes, refusal) in [
        (1, None),
        (
            u32::MAX,
            Some((
                "The room roster changed before the mesh plan published; retry",
                ErrorCode::InvalidRoomState,
            )),
        ),
        (
            0,
            Some(("Failed to publish the mesh plan", ErrorCode::InternalError)),
        ),
    ] {
        let server = create_server_with_session(mesh_config()).await;
        let (a, mut a_rx) = register_client(&server).await;
        let (b, mut b_rx) = register_client(&server).await;
        for player in [a, b] {
            server.set_client_protocol(&player, v3_webrtc());
        }
        let room = finalized_db_room_with(&server, a, &[(b, "B")]).await;
        publish_room_members(&server, &room, &[a, b]).await;
        server
            .message_coordinator
            .fail_room_transactions_with_routing_changed_for_test(changes);
        server
            .message_coordinator
            .fail_room_transactions_for_test(changes == 0);

        let begin = tokio::time::Instant::now();
        let operation_id = uuid::Uuid::new_v4();
        server
            .handle_promote_to_mesh_from_lifecycle(&a, operation_id, None)
            .await;
        if changes == 0 {
            assert!(begin.elapsed().is_zero(), "only a roster change may wait");
        }

        let promoted = refusal.is_none();
        if let Some((reason, code)) = refusal {
            let expected = ServerMessage::room_operation_failed(operation_id, reason, Some(code));
            assert_eq!(
                serde_json::to_value(recv(&mut a_rx).await.as_ref()).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
        } else {
            let plan = expect_plan(&mut a_rx, "requester").await;
            let peer_plan = expect_plan(&mut b_rx, "peer").await;
            assert_eq!(plan.generation, peer_plan.generation);
            assert!(matches!(
                recv(&mut a_rx).await.as_ref(),
                ServerMessage::RoomOperationResult { result, .. } if matches!(
                    result.as_ref(),
                    crate::protocol::RoomOperationResult::SessionPromoted { generation }
                        if *generation == plan.generation
                )
            ));
        }
        assert_plan_queue_empty(&mut a_rx);
        assert_plan_queue_empty(&mut b_rx);
        assert_eq!(
            server.active_session_plan(&room),
            promoted.then_some(active_plan(Topology::Mesh, None))
        );
    }
}

/// A promotion that waited behind a connection replacement must not act for
/// the replacement.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_mesh_promotion_from_a_replaced_connection_changes_nothing() {
    let server = create_server_with_session(mesh_config()).await;
    let (a, _a_rx) = register_client(&server).await;
    let (b, mut b_rx) = register_client(&server).await;
    for player in [a, b] {
        server.set_client_protocol(&player, v3_webrtc());
    }
    let room = finalized_db_room_with(&server, a, &[(b, "B")]).await;
    publish_room_members(&server, &room, &[a, b]).await;

    let lifecycle = server.connection_manager.client_lifecycle(&a).unwrap();
    let held = lifecycle.lock().await;
    let references = Arc::strong_count(&lifecycle);
    let promotion = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_promote_to_mesh_from_lifecycle(&a, uuid::Uuid::new_v4(), None)
                .await;
        })
    };
    timeout(Duration::from_secs(1), async {
        while Arc::strong_count(&lifecycle) <= references {
            assert!(!promotion.is_finished(), "the promotion must wait");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the promotion captures the old connection");
    let (replacement, mut replacement_rx) = mpsc::channel(16);
    server
        .connection_manager
        .connect_test_client(a, replacement, next_addr())
        .await;
    server.set_client_protocol(&a, v3_webrtc());
    server.assign_client_to_room(&a, room).await;
    drop(held);
    promotion.await.expect("the promotion task finishes");

    assert_plan_queue_empty(&mut replacement_rx);
    assert_plan_queue_empty(&mut b_rx);
    assert!(server.active_session_plan(&room).is_none());
}

/// #1889: an incomplete promotion (concurrent leave or capability-downgrading
/// reconnect after the roster snapshot) publishes nothing and stores nothing.
#[tokio::test(start_paused = true)]
async fn incomplete_mesh_promotion_publishes_and_stores_nothing() {
    for disruption in ["leave", "downgrade"] {
        let server = create_server_with_session(mesh_config()).await;
        let (a, mut a_rx) = register_client(&server).await;
        let (b, mut b_rx) = register_client(&server).await;
        for player in [a, b] {
            server.set_client_protocol(&player, v3_webrtc());
        }
        let room = finalized_db_room_with(&server, a, &[(b, "B")]).await;
        publish_room_members(&server, &room, &[a, b]).await;
        let snapshot = server
            .database
            .get_room_session_selection_snapshot(&room)
            .await
            .expect("room snapshot")
            .expect("finalized room exists");
        let members = server.session_members_from_selection(snapshot.players);

        match disruption {
            "leave" => unpublish_room_member(&server, &b).await,
            "downgrade" => server.set_client_protocol(&b, v3_relay_only()),
            other => panic!("unknown disruption {other}"),
        }

        let guard = server
            .message_coordinator
            .lock_room_event_mutation(&room)
            .await;
        let result = server.publish_mesh_promotion(&room, members, guard).await;

        let expected = match disruption {
            "leave" => super::session_policy::MeshPromotionError::RoutingChanged,
            "downgrade" => super::session_policy::MeshPromotionError::Incompatible,
            other => panic!("unknown disruption {other}"),
        };
        assert_eq!(
            result,
            Err(expected),
            "{disruption}: incomplete publication must keep its rejection cause"
        );
        assert!(
            server.active_session_plan(&room).is_none(),
            "{disruption}: incomplete publication must not store a mesh plan"
        );
        assert_plan_queue_empty(&mut a_rx);
        assert_plan_queue_empty(&mut b_rx);
        assert_eq!(
            server
                .metrics
                .session_replans_emitted
                .load(Ordering::Relaxed),
            0,
            "{disruption}: an incomplete publication must not count a replan"
        );
    }
}

/// Keep a blocked room from holding maintenance or a healthy room's failover.
#[tokio::test(start_paused = true)]
async fn maintenance_host_repairs_bound_waits_and_preserve_other_rooms() {
    for blocking in ["room_gate", "queue"] {
        let server = create_server_with_session(host_config()).await;
        let mut rooms = Vec::new();
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        for _ in 0..2 {
            let (host, _host_rx) = register_client(&server).await;
            let (successor, receiver) = register_client(&server).await;
            for player in [host, successor] {
                server.set_client_protocol(&player, v3_webrtc());
            }
            let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
            publish_room_members(&server, &room, &[successor]).await;
            server
                .database
                .remove_player_from_room(&room, &host)
                .await
                .unwrap();
            server.active_session_plans.insert(
                room,
                ActiveSessionPlan {
                    topology: Topology::Host,
                    transport: Transport::WebRtc,
                    host: Some(host),
                },
            );
            database.fail_get_room_by_id_for_test(true);
            server.handle_session_member_departure(&room, &host).await;
            database.fail_get_room_by_id_for_test(false);
            rooms.push((room, successor, receiver));
        }
        let (blocked_room, blocked_successor, mut blocked_receiver) = rooms.remove(0);
        let (healthy_room, healthy_successor, mut healthy_receiver) = rooms.remove(0);
        let held_room = if blocking == "room_gate" {
            Some(
                server
                    .message_coordinator
                    .lock_room_event_mutation(&blocked_room)
                    .await,
            )
        } else {
            for _ in 0..16 {
                server
                    .message_coordinator
                    .send_to_player(&blocked_successor, Arc::new(ServerMessage::Pong))
                    .await
                    .unwrap();
            }
            None
        };
        let started = tokio::time::Instant::now();
        let completed = timeout(
            Duration::from_secs(2),
            server.retry_pending_session_replans(),
        )
        .await;
        let elapsed = started.elapsed();
        let healthy_message = healthy_receiver.try_recv();
        let blocked_message = blocked_receiver.try_recv();
        let blocked_pending = server.pending_session_replans.contains_key(&blocked_room);
        let healthy_pending = server.pending_session_replans.contains_key(&healthy_room);
        drop(held_room);
        completed.expect("one blocked room must not hold the maintenance sweep");
        assert!(elapsed <= Duration::from_secs(1));
        if blocking == "room_gate" {
            assert!(matches!(
                blocked_message,
                Err(mpsc::error::TryRecvError::Empty)
            ));
        } else {
            assert!(matches!(
                blocked_message.unwrap().as_ref(),
                ServerMessage::Pong
            ));
            for _ in 0..15 {
                let message = blocked_receiver.try_recv().unwrap();
                assert!(matches!(message.as_ref(), ServerMessage::Pong));
            }
            let plan = expect_plan(
                &mut blocked_receiver,
                "owned publication after worker cancellation",
            )
            .await;
            assert_eq!(plan.host, Some(blocked_successor));
        }
        assert!(blocked_pending);
        assert!(!healthy_pending);
        let message = healthy_message
            .expect("the independent room must repair while the first gate stays held");
        assert!(
            matches!(message.as_ref(), ServerMessage::SessionPlan(plan) if plan.host == Some(healthy_successor))
        );
        server.retry_pending_session_replans().await;
        if blocking == "room_gate" {
            let plan = expect_plan(&mut blocked_receiver, "released room").await;
            assert_eq!(plan.host, Some(blocked_successor));
        }
        assert!(server.pending_session_replans.is_empty());
        assert_plan_queue_empty(&mut blocked_receiver);
        assert_plan_queue_empty(&mut healthy_receiver);
    }
}

/// Rotate past blocked worker cohorts without losing any room's repair obligation.
#[tokio::test(start_paused = true)]
async fn maintenance_host_repairs_do_not_starve_rooms_beyond_the_worker_limit() {
    for placement in ["largest_id", "last_map_row"] {
        let server = create_server_with_session(host_config()).await;
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        let mut rooms = Vec::new();
        for _ in 0..=super::session_policy::SESSION_REPAIR_CONCURRENCY {
            let (host, _host_rx) = register_client(&server).await;
            let (successor, receiver) = register_client(&server).await;
            for player in [host, successor] {
                server.set_client_protocol(&player, v3_webrtc());
            }
            let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
            publish_room_members(&server, &room, &[successor]).await;
            server
                .database
                .remove_player_from_room(&room, &host)
                .await
                .unwrap();
            server.active_session_plans.insert(
                room,
                ActiveSessionPlan {
                    topology: Topology::Host,
                    transport: Transport::WebRtc,
                    host: Some(host),
                },
            );
            database.fail_get_room_by_id_for_test(true);
            server.handle_session_member_departure(&room, &host).await;
            database.fail_get_room_by_id_for_test(false);
            rooms.push((room, successor, receiver));
        }
        rooms.sort_unstable_by_key(|(room, _, _)| *room);
        let healthy_index = if placement == "largest_id" {
            rooms.len() - 1
        } else {
            let last_room = server
                .pending_session_replans
                .iter()
                .map(|entry| *entry.key())
                .last()
                .unwrap();
            rooms
                .iter()
                .position(|(room, _, _)| *room == last_room)
                .unwrap()
        };
        let (healthy_room, healthy_successor, mut healthy_receiver) =
            rooms.swap_remove(healthy_index);
        let mut held_rooms = Vec::new();
        for (room, _, _) in &rooms {
            held_rooms.push(
                server
                    .message_coordinator
                    .lock_room_event_mutation(room)
                    .await,
            );
        }
        for _ in 0..3 {
            server.retry_pending_session_replans().await;
        }
        let message = healthy_receiver.try_recv();
        let pending = server.pending_session_replans.contains_key(&healthy_room);
        drop(held_rooms);
        assert!(
            !pending,
            "the room beyond the first worker cohort must get a turn"
        );
        assert!(
            matches!(message.unwrap().as_ref(), ServerMessage::SessionPlan(plan) if plan.host == Some(healthy_successor))
        );
        server.retry_pending_session_replans().await;
        for (_, successor, mut receiver) in rooms {
            let plan = expect_plan(&mut receiver, "released worker cohort").await;
            assert_eq!(plan.host, Some(successor));
            assert_plan_queue_empty(&mut receiver);
        }
        assert!(server.pending_session_replans.is_empty());
        assert_plan_queue_empty(&mut healthy_receiver);
    }
}

/// #1550: The production finalization projection retains only usable Direct candidates.
#[test]
fn finalization_projection_does_not_retain_unused_direct_endpoints() {
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    let mut legacy = direct.clone();
    legacy.version = 2;
    let mut webrtc = direct.clone();
    webrtc.transports = vec![Transport::Relay, Transport::WebRtc];
    let mut mesh = direct.clone();
    mesh.topologies = vec![Topology::Relay, Topology::Mesh];
    let endpoint = crate::protocol::DirectEndpoint {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    let mut player = player_info(PlayerId::from_u128(1), "Host-雪", true);
    player.connected_at = Some(base_time());
    player.connection_info = Some(Box::new(ConnectionInfo::Direct {
        host: endpoint.host.clone(),
        port: endpoint.port,
    }));
    let original = serde_json::to_value(&player).unwrap();
    for (case, direct_enabled, protocol, expected_endpoint) in [
        ("deployment disabled", false, direct.clone(), None),
        ("legacy connection", true, legacy, None),
        ("WebRTC connection", true, webrtc, None),
        ("mesh connection", true, mesh, None),
        ("Direct host candidate", true, direct, Some(endpoint)),
    ] {
        let capabilities = super::session_policy::SessionCapabilities::from(&protocol);
        let member = SessionMember::from_finalized_player(&player, capabilities, direct_enabled);
        assert_eq!(member.direct_endpoint, expected_endpoint, "{case}");
        assert_eq!(member.player_id, player.id, "{case}");
        assert!(member.player_name.is_empty(), "names are deferred: {case}");
        assert_eq!(member.is_authority, player.is_authority, "{case}");
        assert_eq!(Some(member.joined_at), player.connected_at, "{case}");
        assert_eq!(member.capabilities, capabilities, "{case}");
        assert_eq!(serde_json::to_value(&player).unwrap(), original, "{case}");
    }
}

/// Keep the host fast path lifecycle-aware and omit unused endpoint projections.
#[tokio::test(start_paused = true)]
async fn departure_projection_observes_host_lifecycle_and_transport() {
    for transport in [Transport::WebRtc, Transport::Direct] {
        for finalized in [true, false] {
            for host_departed in [true, false] {
                let server = create_server_with_session(host_config()).await;
                let (host, _host_rx) = register_client(&server).await;
                let (peer, _peer_rx) = register_client(&server).await;
                for player in [host, peer] {
                    server.set_client_protocol(
                        &player,
                        NegotiatedProtocol {
                            transports: vec![
                                Transport::Relay,
                                Transport::WebRtc,
                                Transport::Direct,
                            ],
                            ..v3_webrtc()
                        },
                    );
                }
                let room = finalized_db_room_with(&server, host, &[(peer, "Peer")]).await;
                publish_room_members(&server, &room, &[host, peer]).await;
                server
                    .database
                    .update_player_connection_info(
                        &room,
                        &host,
                        ConnectionInfo::Direct {
                            host: "192.0.2.10".into(),
                            port: 7777,
                        },
                    )
                    .await
                    .unwrap();
                let database = server
                    .database
                    .as_any()
                    .downcast_ref::<crate::database::InMemoryDatabase>()
                    .unwrap();
                if !finalized {
                    database
                        .hold_room_reads_for_test()
                        .await
                        .get_mut(&room)
                        .unwrap()
                        .lobby_state = LobbyState::Waiting;
                }
                let stored = ActiveSessionPlan {
                    topology: Topology::Host,
                    transport,
                    host: Some(host),
                };
                server.active_session_plans.insert(room, stored);
                let before = database.session_direct_projection_reads_for_test();
                let host_reads = database.session_host_snapshot_reads_for_test();
                database.reset_get_room_by_id_calls_for_test();
                server
                    .handle_session_member_departure(
                        &room,
                        &if host_departed { host } else { peer },
                    )
                    .await;
                // #1550: the selected plan cannot reveal redundant reads or
                // copied-but-unused endpoints. A valid host needs one narrow
                // read; a changed lifecycle needs a second selection read.
                // Only host election needs owned Direct endpoints; the
                // readiness shortcut validates the borrowed endpoint.
                let expected_reads = if !host_departed && !finalized { 2 } else { 1 };
                assert_eq!(
                    database.get_room_by_id_calls_for_test(),
                    expected_reads,
                    "{transport:?}, finalized={finalized}, host_departed={host_departed}"
                );
                assert_eq!(
                    database.session_direct_projection_reads_for_test() - before,
                    if transport == Transport::Direct {
                        expected_reads - u32::from(!host_departed)
                    } else {
                        0
                    }
                );
                assert_eq!(
                    database.session_host_snapshot_reads_for_test() - host_reads,
                    u32::from(!host_departed)
                );
                assert_eq!(server.active_session_plan(&room), Some(stored));
                assert!(server.pending_session_replans.is_empty());
            }
        }
    }
}

/// Failed endpoint lookup must stop preparation before any broader read.
#[tokio::test(start_paused = true)]
async fn endpoint_lookup_failure_stops_refresh_preparation() {
    let server = create_server_with_session(host_config()).await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    let room = RoomId::new_v4();
    let player = PlayerId::new_v4();
    let guard = server
        .message_coordinator
        .lock_room_event_mutation(&room)
        .await;
    database.fail_get_room_by_id_for_test(true);
    database.reset_get_room_by_id_calls_for_test();
    assert_eq!(
        server
            .prepare_direct_endpoint_refresh(
                &room,
                &player,
                ConnectionInfo::Direct {
                    host: "192.0.2.10".into(),
                    port: 7777
                },
                ActiveSessionPlan {
                    topology: Topology::Host,
                    transport: Transport::Direct,
                    host: Some(player)
                },
                guard,
                &crate::coordination::ConnectionCloseSignal::detached(),
            )
            .await,
        Ok(false)
    );
    assert_eq!(database.get_room_by_id_calls_for_test(), 1);
}

/// The sweep must never start more room workers than its configured bound.
#[tokio::test(start_paused = true)]
async fn maintenance_repair_worker_limit_is_exact() {
    let server = create_server_with_session(host_config()).await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.fail_get_room_by_id_for_test(true);
    for _ in 0..=super::session_policy::SESSION_REPAIR_CONCURRENCY {
        let room = RoomId::new_v4();
        let player = PlayerId::new_v4();
        server.active_session_plans.insert(
            room,
            ActiveSessionPlan {
                topology: Topology::Host,
                transport: Transport::WebRtc,
                host: Some(player),
            },
        );
        server.handle_session_member_departure(&room, &player).await;
    }
    database.fail_get_room_by_id_for_test(false);
    let guard = database.hold_room_reads_for_test().await;
    database.reset_get_room_by_id_calls_for_test();
    let worker_server = Arc::clone(&server);
    let worker = tokio::spawn(async move { worker_server.retry_pending_session_replans().await });
    let limit = super::session_policy::SESSION_REPAIR_CONCURRENCY;
    for _ in 0..1000 {
        if database.get_room_by_id_calls_for_test() as usize >= limit {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        database.get_room_by_id_calls_for_test() as usize >= limit,
        "the initial worker cohort must start within the bounded wait"
    );
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        database.get_room_by_id_calls_for_test() as usize,
        super::session_policy::SESSION_REPAIR_CONCURRENCY
    );
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    drop(guard);
}

/// #1555: ordinary and duplicate-host metadata retain their route through storage.
#[tokio::test]
async fn metadata_route_fence_survives_cancellation_and_duplicate_direct_updates() {
    for direct_host in [false, true] {
        let server = create_server_with_session(SessionConfig {
            default_topology: Topology::Host,
            enable_webrtc: false,
            enable_direct: true,
            ..SessionConfig::default()
        })
        .await;
        let (host, mut host_rx) = register_client(&server).await;
        server.set_client_protocol(
            &host,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay, Transport::Direct],
                topologies: vec![Topology::Relay, Topology::Host],
            },
        );
        let room_id = finalized_db_room_with(&server, host, &[]).await;
        publish_room_members(&server, &room_id, &[host]).await;
        let endpoint = ConnectionInfo::Direct {
            host: "192.0.2.10".into(),
            port: 7777,
        };
        server
            .handle_provide_connection_info(&host, endpoint.clone())
            .await;
        if direct_host {
            let members = server.database.get_room_players(&room_id).await.unwrap();
            server
                .emit_session_plan(&room_id, &finalized("host-game", members, Some(host)))
                .await;
            let plan = expect_plan(&mut host_rx, "host").await;
            assert_eq!(plan.transport, Transport::Direct);
        }
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        database.pause_next_update_player_connection_info_for_test();
        let caller = {
            let server = server.clone();
            let endpoint = endpoint.clone();
            tokio::spawn(async move {
                server.handle_provide_connection_info(&host, endpoint).await;
            })
        };
        timeout(
            Duration::from_secs(1),
            database.wait_for_update_player_connection_info_for_test(),
        )
        .await
        .unwrap();
        let mut removal = Box::pin(server.message_coordinator.unregister_local_client(&host));
        assert!(
            futures_util::poll!(&mut removal).is_pending(),
            "direct_host={direct_host}"
        );
        let close = server.connection_manager.close_signal_for(&host).unwrap();
        assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(futures_util::poll!(&mut removal).is_pending());
        database.release_update_player_connection_info_for_test();
        timeout(Duration::from_secs(1), removal)
            .await
            .unwrap()
            .unwrap();
        let room = server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(&room.players[&host].connection_info).unwrap(),
            serde_json::to_value(Some(endpoint)).unwrap()
        );
        let trailing = host_rx.try_recv();
        assert!(matches!(trailing, Err(mpsc::error::TryRecvError::Empty)));
    }
}

/// #826: a Direct host's endpoint lookup must release the room on source close.
#[tokio::test(start_paused = true)]
async fn direct_endpoint_lookup_stops_on_sender_close() {
    let server = create_server_with_session(SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    })
    .await;
    let (host, mut host_rx) = register_client(&server).await;
    let (peer, mut peer_rx) = register_client(&server).await;
    let direct = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::Direct],
        topologies: vec![Topology::Relay, Topology::Host],
    };
    for player in [host, peer] {
        server.set_client_protocol(&player, direct.clone());
    }
    let room = finalized_db_room_with(&server, host, &[(peer, "Peer")]).await;
    publish_room_members(&server, &room, &[host, peer]).await;
    let initial = ConnectionInfo::Direct {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    server
        .handle_provide_connection_info(&host, initial.clone())
        .await;
    let members = server.database.get_room_players(&room).await.unwrap();
    server
        .emit_session_plan(&room, &finalized("host-game", members, Some(host)))
        .await;
    let old_plan = expect_plan(&mut peer_rx, "peer").await;
    let _ = expect_plan(&mut host_rx, "host").await;
    assert_eq!(old_plan.transport, Transport::Direct);
    assert_eq!(old_plan.host, Some(host));
    let initial_active_plan = server.active_session_plan(&room);

    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database.pause_next_get_room_by_id_for_test();
    let message = crate::protocol::ClientMessage::ProvideConnectionInfo {
        connection_info: ConnectionInfo::Direct {
            host: "192.0.2.20".into(),
            port: 8888,
        },
    };
    let dispatch = server.handle_client_message(&host, message);
    tokio::pin!(dispatch);
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_get_room_by_id_for_test(),
    )
    .await
    .expect("the host reached the endpoint lookup with the room guard");
    let close = server.connection_manager.close_signal_for(&host).unwrap();
    assert!(close.request_close(crate::coordination::CloseReason::SlowConsumer));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("closing the host must cancel the pending endpoint lookup");
    let next_publication = timeout(
        Duration::from_millis(10),
        server.message_coordinator.lock_room_event_mutation(&room),
    )
    .await
    .expect("pending endpoint lookup must release the room guard");
    let stored = server
        .database
        .get_room_by_id(&room)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.players[&host].connection_info,
        Some(Box::new(initial))
    );
    assert_eq!(server.active_session_plan(&room), initial_active_plan);
    let peer_tail = peer_rx.try_recv();
    assert!(matches!(peer_tail, Err(mpsc::error::TryRecvError::Empty)));
    let host_tail = host_rx.try_recv();
    assert!(matches!(host_tail, Err(mpsc::error::TryRecvError::Empty)));
    drop(next_publication);
}

/// #1555: route loss during a Direct endpoint lookup cannot reach the duplicate write.
#[tokio::test]
async fn duplicate_direct_endpoint_rechecks_route_after_its_storage_read() {
    let server = create_server_with_session(SessionConfig {
        default_topology: Topology::Host,
        enable_webrtc: false,
        enable_direct: true,
        ..SessionConfig::default()
    })
    .await;
    let (host, mut host_rx) = register_client(&server).await;
    server.set_client_protocol(
        &host,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::Direct],
            topologies: vec![Topology::Relay, Topology::Host],
        },
    );
    let room_id = finalized_db_room_with(&server, host, &[]).await;
    publish_room_members(&server, &room_id, &[host]).await;
    let endpoint = ConnectionInfo::Direct {
        host: "192.0.2.10".into(),
        port: 7777,
    };
    server
        .handle_provide_connection_info(&host, endpoint.clone())
        .await;
    let members = server.database.get_room_players(&room_id).await.unwrap();
    server
        .emit_session_plan(&room_id, &finalized("host-game", members, Some(host)))
        .await;
    let initial = expect_plan(&mut host_rx, "host").await;
    let before = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    let database = server
        .database
        .as_any()
        .downcast_ref::<crate::database::InMemoryDatabase>()
        .unwrap();
    database
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_hours(1))
        .await;
    let before_activity = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap()
        .last_activity;
    database.pause_next_get_room_by_id_for_test();
    let update = {
        let server = server.clone();
        tokio::spawn(async move {
            server.handle_provide_connection_info(&host, endpoint).await;
        })
    };
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_get_room_by_id_for_test(),
    )
    .await
    .unwrap();
    server
        .message_coordinator
        .unregister_local_client(&host)
        .await
        .unwrap();
    database.pause_next_update_player_connection_info_for_test();
    database.release_paused_get_room_by_id_for_test();
    timeout(Duration::from_secs(1), update)
        .await
        .expect("unrouted duplicate must finish without entering the paused metadata write")
        .unwrap();
    let after = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.last_activity, before_activity);
    assert_eq!(
        serde_json::to_value(&after.players[&host].connection_info).unwrap(),
        serde_json::to_value(&before.players[&host].connection_info).unwrap()
    );
    assert_eq!(
        server.active_session_plan(&room_id).unwrap().host,
        Some(host)
    );
    let trailing = host_rx.try_recv();
    assert!(matches!(trailing, Err(mpsc::error::TryRecvError::Empty)));
    assert_eq!(initial.transport, Transport::Direct);
}

/// #1567: A slow admitted host read must outlive its maintenance observer.
#[tokio::test(start_paused = true)]
async fn maintenance_host_repair_retains_slow_storage_after_observer_ends() {
    for canceled in [false, true] {
        let server = create_server_with_session(host_config()).await;
        let (host, _host_rx) = register_client(&server).await;
        let (successor, mut receiver) = register_client(&server).await;
        for player in [host, successor] {
            server.set_client_protocol(&player, v3_webrtc());
        }
        let room = finalized_db_room_with(&server, host, &[(successor, "Next")]).await;
        publish_room_members(&server, &room, &[successor]).await;
        server
            .database
            .remove_player_from_room(&room, &host)
            .await
            .unwrap();
        server.active_session_plans.insert(
            room,
            ActiveSessionPlan {
                topology: Topology::Host,
                transport: Transport::WebRtc,
                host: Some(host),
            },
        );
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        database.fail_get_room_by_id_for_test(true);
        server.handle_session_member_departure(&room, &host).await;
        database.fail_get_room_by_id_for_test(false);
        let held_storage = database.hold_room_reads_for_test().await;
        database.reset_get_room_by_id_calls_for_test();
        let observer = {
            let server = Arc::clone(&server);
            tokio::spawn(async move { server.retry_pending_session_replans().await })
        };
        for _ in 0..1000 {
            if database.get_room_by_id_calls_for_test() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(database.get_room_by_id_calls_for_test(), 1);
        if canceled {
            observer.abort();
            assert!(observer.await.unwrap_err().is_cancelled());
        } else {
            observer.await.unwrap();
        }
        server.retry_pending_session_replans().await;
        assert_eq!(
            database.get_room_by_id_calls_for_test(),
            1,
            "a repeated sweep must not duplicate the admitted read"
        );
        drop(held_storage);
        let plan = expect_plan(&mut receiver, "slow admitted repair after observer ends").await;
        assert_eq!(plan.host, Some(successor));
        assert_eq!(
            server.active_session_plan(&room).unwrap().host,
            Some(successor)
        );
        assert!(!server.pending_session_replans.contains_key(&room));
        server.retry_pending_session_replans().await;
        assert_plan_queue_empty(&mut receiver);
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn host_leave_panic_after_terminal_retains_session_recovery() {
    host_leave_panic_recovery_history(false).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn consecutive_departures_replace_pending_host_recovery() {
    host_leave_panic_recovery_history(true).await;
}

async fn host_leave_panic_recovery_history(consecutive_departure: bool) {
    let server = create_server_with_session(host_config()).await;
    let (host, mut host_receiver) = register_client(&server).await;
    let (survivor, mut survivor_receiver) = register_client(&server).await;
    let (peer, mut peer_receiver) = register_client(&server).await;
    for player in [&host, &survivor, &peer] {
        server.set_client_protocol(player, v3_webrtc());
    }
    let room_id =
        finalized_db_room_with(&server, host, &[(survivor, "survivor"), (peer, "peer")]).await;
    let players = server.database.get_room_players(&room_id).await.unwrap();
    let finalized = finalized("host-game", players, Some(host));
    emit_session_plan_for_published_members(&server, &room_id, &finalized).await;
    assert_eq!(
        expect_plan(&mut host_receiver, "host").await.host,
        Some(host)
    );
    assert_eq!(
        expect_plan(&mut survivor_receiver, "survivor").await.host,
        Some(host)
    );

    assert_eq!(
        expect_plan(&mut peer_receiver, "peer").await.host,
        Some(host)
    );

    server.panic_owned_room_operation_for_test(
        super::OwnedRoomOperationPanicPoint::LeaveAfterTerminal,
    );
    server.leave_room(&host).await;
    assert!(matches!(
        recv(&mut host_receiver).await.as_ref(),
        ServerMessage::RoomLeft
    ));
    assert!(
        matches!(recv(&mut survivor_receiver).await.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == host)
    );
    assert!(matches!(
        recv(&mut survivor_receiver).await.as_ref(),
        ServerMessage::AuthorityChanged {
            authority_player: None,
            ..
        }
    ));
    assert_eq!(server.get_client_room(&host).await, None);
    assert!(server
        .database
        .get_room_players(&room_id)
        .await
        .unwrap()
        .iter()
        .all(|player| player.id != host));

    assert_eq!(server.pending_session_replans.len(), 1);
    assert!(
        matches!(recv(&mut peer_receiver).await.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == host)
    );
    assert!(matches!(
        recv(&mut peer_receiver).await.as_ref(),
        ServerMessage::AuthorityChanged {
            authority_player: None,
            ..
        }
    ));

    if consecutive_departure {
        let database = server
            .database
            .as_any()
            .downcast_ref::<crate::database::InMemoryDatabase>()
            .unwrap();
        database.fail_get_room_by_id_for_test(true);
        server.retry_pending_session_replans().await;
        assert_eq!(
            server.pending_session_replans.len(),
            1,
            "failed host repair must retain its obligation"
        );
        assert_plan_queue_empty(&mut survivor_receiver);
        assert_plan_queue_empty(&mut peer_receiver);

        server.leave_room(&survivor).await;
        assert!(matches!(
            recv(&mut survivor_receiver).await.as_ref(),
            ServerMessage::RoomLeft
        ));
        assert!(
            matches!(recv(&mut peer_receiver).await.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == survivor)
        );
        assert_eq!(server.get_client_room(&survivor).await, None);
        assert_eq!(
            server.pending_session_replans.len(),
            1,
            "the later departure must retain the room's current repair"
        );
        assert_eq!(
            server.active_session_plan(&room_id).unwrap().host,
            Some(host),
            "no repair succeeds while storage reads fail"
        );
        assert_plan_queue_empty(&mut peer_receiver);

        database.fail_get_room_by_id_for_test(false);
        server.retry_pending_session_replans().await;
        let repaired = expect_plan(
            &mut peer_receiver,
            "last member after consecutive departures",
        )
        .await;
        assert_eq!(repaired.topology, Topology::Host);
        assert_eq!(repaired.transport, Transport::WebRtc);
        assert_eq!(repaired.host, Some(peer));
        assert!(repaired.peers.is_empty());
        assert_eq!(
            server.active_session_plan(&room_id).unwrap().host,
            Some(peer)
        );
        assert!(
            server.pending_session_replans.is_empty(),
            "the successful sweep must clear the latest departure revision"
        );
        server.retry_pending_session_replans().await;
        assert_plan_queue_empty(&mut host_receiver);
        assert_plan_queue_empty(&mut survivor_receiver);
        assert_plan_queue_empty(&mut peer_receiver);
        return;
    }

    server.retry_pending_session_replans().await;
    let repaired = expect_plan(&mut survivor_receiver, "survivor after host panic").await;
    assert_eq!(repaired.topology, Topology::Host);
    assert_eq!(repaired.transport, Transport::WebRtc);
    assert_eq!(repaired.host, Some(survivor));
    assert_eq!(repaired.peers.len(), 1);
    assert_eq!(repaired.peers[0].player_id, peer);
    assert!(!repaired.peers[0].initiate);
    let peer_plan = expect_plan(&mut peer_receiver, "peer after host panic").await;
    assert_eq!(peer_plan.host, Some(survivor));
    assert_eq!(peer_plan.topology, Topology::Host);
    assert_eq!(peer_plan.transport, Transport::WebRtc);
    assert_eq!(peer_plan.peers.len(), 1);
    assert_eq!(peer_plan.peers[0].player_id, survivor);
    assert!(peer_plan.peers[0].initiate);
    assert_eq!(
        server.active_session_plan(&room_id).unwrap().host,
        Some(survivor)
    );
    assert!(server.pending_session_replans.is_empty());
    assert_silent(&mut host_receiver).await;
    server.retry_pending_session_replans().await;
    assert_silent(&mut survivor_receiver).await;
    assert_silent(&mut peer_receiver).await;
}

/// #826: absent join times must not turn roster order into host priority.
#[tokio::test]
async fn missing_join_times_keep_host_election_stable_across_snapshot_paths() {
    let server = create_server_with_session(host_config()).await;
    let first = PlayerId::from_u128(1);
    let second = PlayerId::from_u128(2);
    for player in [first, second] {
        let (sender, _receiver) = mpsc::channel(16);
        server.connect_client(player, sender).await;
        server.set_client_protocol(&player, v3_webrtc());
    }
    for known_time in [None, Some(base_time()), Some(jiff::Timestamp::MAX)] {
        for reverse in [true, false] {
            let mut first_player = player_info(first, "First", false);
            first_player.connected_at = known_time;
            let mut second_player = player_info(second, "Second", false);
            second_player.connected_at = None;
            let mut players = vec![first_player, second_player];
            if reverse {
                players.reverse();
            }
            let capabilities = super::session_policy::SessionCapabilities::from(&v3_webrtc());
            let projections = [
                server.session_members_from(&players),
                server.session_members_from_selection(
                    players.iter().map(crate::database::SessionPlayer::from),
                ),
                players
                    .iter()
                    .map(|player| SessionMember::from_finalized_player(player, capabilities, false))
                    .collect(),
            ];
            for members in projections {
                assert_eq!(
                    elect_host(None, &members),
                    Some(first),
                    "known={known_time:?} reverse={reverse}"
                );
                assert_eq!(elect_host(Some(second), &members), Some(second));
                assert_eq!(
                    members
                        .iter()
                        .find(|member| member.player_id == second)
                        .unwrap()
                        .joined_at,
                    jiff::Timestamp::MAX,
                    "unknown timestamps have one stable, last-place key"
                );
            }
        }
    }
}

/// Stored members with unknown join times must receive one executable host plan.
#[tokio::test]
async fn stored_unknown_join_times_finalize_and_relay_both_signal_directions() {
    for transport in [Transport::WebRtc, Transport::Direct] {
        for reverse in [false, true] {
            let server = create_server_with_session(crate::config::SessionConfig {
                enable_webrtc: transport == Transport::WebRtc,
                enable_direct: transport == Transport::Direct,
                ..host_config()
            })
            .await;
            let first = PlayerId::from_u128(1);
            let second = PlayerId::from_u128(2);
            let mut receivers = Vec::new();
            for player in [first, second] {
                let (sender, receiver) = mpsc::channel(32);
                receivers.push(receiver);
                server.connect_client(player, sender).await;
                let mut protocol = v3_webrtc();
                protocol.transports.push(Transport::Direct);
                server.set_client_protocol(&player, protocol);
            }
            let creator = PlayerId::from_u128(3);
            let room = server
                .database
                .create_room(
                    "host-game".into(),
                    None,
                    3,
                    false,
                    creator,
                    "udp".into(),
                    "region-a".into(),
                    None,
                )
                .await
                .unwrap();
            server
                .database
                .remove_player_from_room(&room.id, &creator)
                .await
                .unwrap();
            let mut members = [first, second];
            if reverse {
                members.reverse();
            }
            for player in members {
                let mut info = player_info(player, "Unknown-time", false);
                info.connected_at = None;
                info.is_ready = false;
                info.connection_info = Some(Box::new(ConnectionInfo::Direct {
                    host: format!("192.0.2.{}", player.as_u128()),
                    port: 7777,
                }));
                assert!(server
                    .database
                    .add_player_to_room(&room.id, info)
                    .await
                    .unwrap());
            }
            publish_room_members(&server, &room.id, &members).await;
            server
                .database
                .transition_room_to_lobby(&room.id)
                .await
                .unwrap();
            for player in members {
                server.handle_player_ready(&player).await;
            }
            for receiver in &mut receivers {
                loop {
                    let result = receiver.try_recv();
                    match result {
                        Ok(message) => assert!(matches!(
                            message.as_ref(),
                            ServerMessage::LobbyStateChanged { .. }
                        )),
                        Err(error) => {
                            assert_eq!(error, mpsc::error::TryRecvError::Empty);
                            break;
                        }
                    }
                }
            }
            server.handle_start_game(&first).await;
            let mut generation = None;
            for (index, receiver) in receivers.iter_mut().enumerate() {
                assert!(matches!(
                    recv(receiver).await.as_ref(),
                    ServerMessage::GameStarting { .. }
                ));
                let plan = expect_plan(receiver, "unknown-time finalization").await;
                assert_eq!(plan.topology, Topology::Host);
                assert_eq!(plan.transport, transport);
                assert_eq!(
                    plan.direct_endpoint,
                    (transport == Transport::Direct).then(|| crate::protocol::DirectEndpoint {
                        host: "192.0.2.1".into(),
                        port: 7777
                    })
                );
                assert_eq!(plan.host, Some(first));
                assert_eq!(plan.peers.len(), 1);
                assert_eq!(
                    plan.peers[0].player_id,
                    if index == 0 { second } else { first }
                );
                assert_eq!(plan.peers[0].initiate, index == 1);
                assert_eq!(*generation.get_or_insert(plan.generation), plan.generation);
            }
            let generation = generation.unwrap();
            if transport == Transport::WebRtc {
                for (from, to, receiver_index) in [(first, second, 1), (second, first, 0)] {
                    let signal = serde_json::json!({"Offer": format!("{from}-to-{to}")});
                    server
                        .handle_signal_in_generation(&from, to, generation, signal.clone())
                        .await;
                    assert!(
                        matches!(recv(&mut receivers[receiver_index]).await.as_ref(),
                ServerMessage::Signal { from: actual_from, generation: actual_generation, signal: actual_signal }
                    if *actual_from == from && *actual_generation == generation && *actual_signal == signal)
                    );
                }
            }
            for receiver in &mut receivers {
                assert_plan_queue_empty(receiver);
            }
        }
    }
}

/// Exercise the production start builder, not the isolated emit test harness.
#[tokio::test]
async fn start_publication_preserves_named_peers_and_endpoint_selection() {
    for desired in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for enable_direct in [false, true] {
            for enable_webrtc in [false, true] {
                for direct_capable in [false, true] {
                    for endpoint_owner in [None, Some(0), Some(1)] {
                        let server = create_server_with_session(SessionConfig {
                            default_topology: desired,
                            enable_direct,
                            enable_webrtc,
                            ..SessionConfig::default()
                        })
                        .await;
                        let ids = [PlayerId::from_u128(1), PlayerId::from_u128(2)];
                        let names = ["Host-雪", "Guest-観客"];
                        let mut players = Vec::new();
                        for (index, id) in ids.into_iter().enumerate() {
                            let (sender, _receiver) = mpsc::channel(16);
                            server.connect_client(id, sender).await;
                            let mut protocol = v3_webrtc();
                            if direct_capable {
                                protocol.transports.push(Transport::Direct);
                            }
                            server.set_client_protocol(&id, protocol);
                            let mut player = player_info(id, names[index], index == 0);
                            player.connection_info = Some(Box::new(ConnectionInfo::Direct {
                                host: if endpoint_owner == Some(index) {
                                    "192.0.2.17".into()
                                } else {
                                    "0.0.0.0".into()
                                },
                                port: 7777,
                            }));
                            players.push(player);
                        }
                        let expected = if desired != Topology::Relay && enable_webrtc {
                            (desired, Transport::WebRtc)
                        } else if desired != Topology::Relay
                            && enable_direct
                            && direct_capable
                            && endpoint_owner.is_some()
                        {
                            (Topology::Host, Transport::Direct)
                        } else {
                            (Topology::Relay, Transport::Relay)
                        };
                        let host = match expected {
                            (Topology::Host, Transport::Direct) => endpoint_owner.map(|i| ids[i]),
                            (Topology::Host, Transport::WebRtc) => Some(ids[0]),
                            _ => None,
                        };
                        let room_id = RoomId::new_v4();
                        let starting = Arc::new(ServerMessage::GameStarting {
                            peer_connections: Vec::new(),
                        });
                        let publication = (server.start_game_publisher(room_id).builder())(
                            &finalized("boundary-game", players, Some(ids[0])),
                            Arc::clone(&starting),
                        );
                        assert_eq!(publication.recipient_messages.len(), 2);
                        let mut generation = None;
                        for (index, batch) in publication.recipient_messages.iter().enumerate() {
                            assert_eq!(batch.player_id, ids[index]);
                            assert_eq!(batch.first_phase, 0);
                            assert_eq!(batch.messages.len(), 2);
                            assert!(Arc::ptr_eq(&batch.messages[0], &starting));
                            let ServerMessage::SessionPlan(plan) = batch.messages[1].as_ref()
                            else {
                                panic!("expected tailored SessionPlan");
                            };
                            assert_eq!((plan.topology, plan.transport), expected);
                            assert_eq!(plan.host, host);
                            assert_eq!(*generation.get_or_insert(plan.generation), plan.generation);
                            assert_eq!(
                                plan.direct_endpoint,
                                (expected.1 == Transport::Direct).then(|| {
                                    crate::protocol::DirectEndpoint {
                                        host: "192.0.2.17".into(),
                                        port: 7777,
                                    }
                                })
                            );
                            if expected.0 == Topology::Relay {
                                assert!(plan.peers.is_empty());
                            } else {
                                assert_eq!(plan.peers.len(), 1);
                                assert_eq!(plan.peers[0].player_id, ids[1 - index]);
                                assert_eq!(plan.peers[0].player_name, names[1 - index]);
                                assert_eq!(
                                    plan.peers[0].initiate,
                                    if expected.0 == Topology::Mesh {
                                        index == 0
                                    } else {
                                        Some(ids[index]) != host
                                    }
                                );
                            }
                        }
                        (publication.after_game_starting)();
                        assert_eq!(
                            server.active_session_plan(&room_id),
                            (expected.0 != Topology::Relay).then_some(ActiveSessionPlan {
                                topology: expected.0,
                                transport: expected.1,
                                host,
                            })
                        );
                    }
                }
            }
        }
    }
}
