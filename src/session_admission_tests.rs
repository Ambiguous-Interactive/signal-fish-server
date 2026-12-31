use super::*;
use crate::server::NegotiatedProtocol;

#[test]
fn pregather_covers_every_executable_webrtc_fallback() {
    for desired in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for mask in 0_u8..8 {
            let profile = NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::WebRtc],
                topologies: [Topology::Relay, Topology::Host, Topology::Mesh]
                    .into_iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, topology)| topology)
                    .collect(),
            };
            let members = [SessionMember {
                player_id: Uuid::from_u128(1),
                player_name: "peer".into(),
                is_authority: false,
                joined_at: jiff::Timestamp::UNIX_EPOCH,
                direct_endpoint: None,
                capabilities: crate::session_capability::SessionCapabilities::from(&profile),
            }];
            let selected = finalize_session_plan(None, members.as_slice(), desired, false, true);
            assert_eq!(
                ice_pregather_eligible(true, true, desired, false, &profile),
                selected.transport == Transport::WebRtc,
                "desired={desired:?} topology_mask={mask} selected={selected:?}"
            );
        }
    }
}

/// #1464: compare the complete plan with the ADR table and sorted candidates.
#[test]
#[cfg_attr(miri, ignore)]
fn finalized_plan_matches_protocol_and_sorted_host_oracle() {
    use crate::session_capability::SessionCapabilities;
    use crate::session_member::DirectEndpoint;

    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let capability = |version, mask: u8| SessionCapabilities {
        version,
        relay_transport: mask & 1 != 0,
        direct_transport: mask & 2 != 0,
        webrtc_transport: mask & 4 != 0,
        relay_topology: mask & 8 != 0,
        host_topology: mask & 16 != 0,
        mesh_topology: mask & 32 != 0,
    };
    let supports = |member: &SessionMember, topology, transport| {
        let c = member.capabilities;
        c.version >= 3
            && match topology {
                Topology::Relay => c.relay_topology,
                Topology::Host => c.host_topology,
                Topology::Mesh => c.mesh_topology,
            }
            && match transport {
                Transport::Relay => c.relay_transport,
                Transport::Direct => c.direct_transport,
                Transport::WebRtc => c.webrtc_transport,
            }
    };
    for version in [0, 2, 3, 4, u16::MAX] {
        for mask in 0_u8..64 {
            for endpoint in [false, true] {
                let candidate = SessionMember {
                    player_id: second,
                    player_name: "candidate".into(),
                    is_authority: true,
                    joined_at: jiff::Timestamp::UNIX_EPOCH,
                    direct_endpoint: endpoint.then(|| DirectEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9000,
                    }),
                    capabilities: capability(version, mask),
                };
                let ready = SessionMember {
                    player_id: first,
                    player_name: "ready".into(),
                    is_authority: false,
                    direct_endpoint: Some(DirectEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9001,
                    }),
                    capabilities: capability(3, 63),
                    ..candidate.clone()
                };
                for members in [
                    vec![],
                    vec![candidate.clone()],
                    vec![candidate.clone(), ready.clone()],
                    vec![ready, candidate.clone()],
                ] {
                    for desired in [Topology::Relay, Topology::Host, Topology::Mesh] {
                        for direct in [false, true] {
                            for webrtc in [false, true] {
                                for authority in
                                    [None, Some(first), Some(second), Some(Uuid::nil())]
                                {
                                    let rank = |topology| match topology {
                                        Topology::Relay => 0,
                                        Topology::Host => 1,
                                        Topology::Mesh => 2,
                                    };
                                    let (topology, transport) = [
                                        (Topology::Mesh, Transport::WebRtc),
                                        (Topology::Host, Transport::WebRtc),
                                        (Topology::Host, Transport::Direct),
                                    ]
                                    .into_iter()
                                    .find(|&(topology, transport)| {
                                        !members.is_empty()
                                            && rank(topology) <= rank(desired)
                                            && match transport {
                                                Transport::Direct => direct,
                                                Transport::WebRtc => webrtc,
                                                Transport::Relay => true,
                                            }
                                            && members
                                                .iter()
                                                .all(|m| supports(m, topology, transport))
                                            && (transport != Transport::Direct
                                                || members.iter().any(|m| {
                                                    supports(m, topology, transport)
                                                        && m.direct_endpoint.is_some()
                                                }))
                                    })
                                    .unwrap_or((Topology::Relay, Transport::Relay));
                                    let mut eligible: Vec<_> = members
                                        .iter()
                                        .filter(|m| {
                                            supports(m, topology, transport)
                                                && (transport != Transport::Direct
                                                    || m.direct_endpoint.is_some())
                                        })
                                        .collect();
                                    eligible.sort_by_key(|m| (m.joined_at, m.player_id));
                                    let host = if topology == Topology::Host {
                                        authority
                                            .filter(|id| {
                                                eligible.iter().any(|m| m.player_id == *id)
                                            })
                                            .or_else(|| eligible.first().map(|m| m.player_id))
                                    } else {
                                        None
                                    };
                                    assert_eq!(
                                            finalize_session_plan(authority, members.as_slice(), desired, direct, webrtc),
                                            ActiveSessionPlan { topology, transport, host },
                                            "version={version} mask={mask} endpoint={endpoint} desired={desired:?} direct={direct} webrtc={webrtc} authority={authority:?} members={members:?}"
                                        );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// #1464: independent protocol oracle covers every branch and stored pair.
#[test]
#[cfg_attr(miri, ignore)]
fn membership_resolution_matches_sticky_state_oracle() {
    use crate::session_capability::SessionCapabilities;
    use crate::session_member::DirectEndpoint;

    let axes = [Topology::Relay, Topology::Host, Topology::Mesh];
    let paths = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let ids = [Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)];
    let relay = ActiveSessionPlan {
        topology: Topology::Relay,
        transport: Transport::Relay,
        host: None,
    };
    for version in [0, 2, 3, 4, u16::MAX] {
        for mask in 0_u8..64 {
            for endpoint in [false, true] {
                let candidate = SessionMember {
                    player_id: ids[0],
                    player_name: String::new(),
                    is_authority: false,
                    joined_at: jiff::Timestamp::UNIX_EPOCH,
                    direct_endpoint: endpoint.then(|| DirectEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9000,
                    }),
                    capabilities: SessionCapabilities {
                        version,
                        relay_transport: mask & 1 != 0,
                        direct_transport: mask & 2 != 0,
                        webrtc_transport: mask & 4 != 0,
                        relay_topology: mask & 8 != 0,
                        host_topology: mask & 16 != 0,
                        mesh_topology: mask & 32 != 0,
                    },
                };
                let capable = SessionMember {
                    player_id: ids[1],
                    joined_at: jiff::Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_secs(1),
                    direct_endpoint: Some(DirectEndpoint {
                        host: "127.0.0.1".into(),
                        port: 9001,
                    }),
                    capabilities: SessionCapabilities {
                        version: 3,
                        relay_transport: true,
                        direct_transport: true,
                        webrtc_transport: true,
                        relay_topology: true,
                        host_topology: true,
                        mesh_topology: true,
                    },
                    ..candidate.clone()
                };
                for members in [
                    vec![],
                    vec![candidate.clone()],
                    vec![candidate.clone(), capable.clone()],
                    vec![capable, candidate.clone()],
                ] {
                    for (ti, topology) in axes.into_iter().enumerate() {
                        for (pi, transport) in paths.into_iter().enumerate() {
                            let eligible = |member: &&SessionMember| {
                                member.player_id == ids[1]
                                    || (version >= 3
                                        && mask & (1 << (ti + 3)) != 0
                                        && mask & (1 << pi) != 0
                                        && (transport != Transport::Direct || endpoint))
                            };
                            for host in [None, Some(ids[0]), Some(ids[1]), Some(ids[2])] {
                                for authority in [None, Some(ids[0]), Some(ids[1]), Some(ids[2])] {
                                    for stored in [
                                        None,
                                        Some(ActiveSessionPlan {
                                            topology,
                                            transport,
                                            host,
                                        }),
                                    ] {
                                        let mut candidates: Vec<_> =
                                            members.iter().filter(eligible).collect();
                                        candidates.sort_by_key(|member| {
                                            (
                                                Some(member.player_id) != authority,
                                                member.joined_at,
                                                member.player_id,
                                            )
                                        });
                                        let valid = topology != Topology::Host
                                            || candidates
                                                .iter()
                                                .any(|member| Some(member.player_id) == host);
                                        let expected = match stored {
                                            None => MembershipPlan {
                                                plan: relay,
                                                active_plan_update: None,
                                                is_replan: false,
                                            },
                                            Some(plan) if valid => MembershipPlan {
                                                plan,
                                                active_plan_update: None,
                                                is_replan: false,
                                            },
                                            Some(plan) => match candidates.first() {
                                                Some(member) => {
                                                    let updated = ActiveSessionPlan {
                                                        host: Some(member.player_id),
                                                        ..plan
                                                    };
                                                    MembershipPlan {
                                                        plan: updated,
                                                        active_plan_update: Some(Some(updated)),
                                                        is_replan: true,
                                                    }
                                                }
                                                None => MembershipPlan {
                                                    plan: relay,
                                                    active_plan_update: Some(None),
                                                    is_replan: false,
                                                },
                                            },
                                        };
                                        assert_eq!(resolve_membership_plan(stored, authority, members.as_slice()), expected,
                                                "version={version}, mask={mask}, endpoint={endpoint}, stored={stored:?}, authority={authority:?}, members={members:?}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// #1464: a capable bystander cannot make a missing or incapable host valid.
#[test]
fn host_validity_requires_saved_identity_capabilities_and_direct_endpoint() {
    use crate::session_capability::SessionCapabilities;
    use crate::session_member::DirectEndpoint;

    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let host_id = Uuid::nil();
    let other_id = Uuid::from_u128(u128::MAX);
    let member = |player_id, capabilities, has_endpoint| SessionMember {
        player_id,
        player_name: String::new(),
        is_authority: false,
        joined_at: jiff::Timestamp::UNIX_EPOCH,
        direct_endpoint: if has_endpoint {
            Some(DirectEndpoint {
                host: "127.0.0.1".into(),
                port: 9000,
            })
        } else {
            None
        },
        capabilities,
    };
    let bystander = member(
        other_id,
        SessionCapabilities {
            version: u16::MAX,
            relay_transport: true,
            direct_transport: true,
            webrtc_transport: true,
            relay_topology: true,
            host_topology: true,
            mesh_topology: true,
        },
        true,
    );
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for mask in 0u8..64 {
            for has_endpoint in [false, true] {
                let candidate = member(
                    host_id,
                    SessionCapabilities {
                        version,
                        relay_transport: mask & 1 != 0,
                        direct_transport: mask & 2 != 0,
                        webrtc_transport: mask & 4 != 0,
                        relay_topology: mask & 8 != 0,
                        host_topology: mask & 16 != 0,
                        mesh_topology: mask & 32 != 0,
                    },
                    has_endpoint,
                );
                for topology in topologies {
                    for (index, transport) in transports.iter().copied().enumerate() {
                        let eligible = version >= 3
                            && mask & 16 != 0
                            && mask & (1 << index) != 0
                            && (transport != Transport::Direct || has_endpoint);
                        for host in [None, Some(host_id), Some(other_id)] {
                            let stored = ActiveSessionPlan {
                                topology,
                                transport,
                                host,
                            };
                            let cases = [
                                (vec![], false),
                                (vec![candidate.clone()], host == Some(host_id) && eligible),
                                (vec![bystander.clone()], host == Some(other_id)),
                                (
                                    vec![candidate.clone(), bystander.clone()],
                                    host == Some(other_id) || (host == Some(host_id) && eligible),
                                ),
                                (
                                    vec![bystander.clone(), candidate.clone()],
                                    host == Some(other_id) || (host == Some(host_id) && eligible),
                                ),
                            ];
                            for (members, has_host) in cases {
                                assert_eq!(stored.host_invalid(&members),
                                        topology == Topology::Host && !has_host,
                                        "stored={stored:?} version={version} mask={mask} endpoint={has_endpoint} members={members:?}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// #1464: check stored axes and host independence against an independent set oracle.
#[test]
fn admission_requires_version_and_exact_stored_axes_for_every_subset() {
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for mask in 0u8..64 {
            let profile = NegotiatedProtocol {
                version,
                transports: transports
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, transport)| *transport)
                    .collect(),
                topologies: topologies
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << (index + 3)) != 0)
                    .map(|(_, topology)| *topology)
                    .collect(),
            };
            for (topology_index, topology) in topologies.iter().enumerate() {
                for (transport_index, transport) in transports.iter().enumerate() {
                    let expected = version >= 3
                        && mask & (1 << (topology_index + 3)) != 0
                        && mask & (1 << transport_index) != 0;
                    for host in [None, Some(Uuid::nil()), Some(Uuid::from_u128(u128::MAX))] {
                        let stored = ActiveSessionPlan {
                            topology: *topology,
                            transport: *transport,
                            host,
                        };
                        assert_eq!(
                            joiner_supports_sticky_plan(&profile, &stored),
                            expected,
                            "version={version} mask={mask} stored={stored:?}"
                        );
                    }
                }
            }
        }
    }
}
