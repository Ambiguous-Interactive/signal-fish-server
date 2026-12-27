use super::*;

/// #1464: compare actual edges to an independent adjacency-list oracle.
#[test]
#[cfg_attr(miri, ignore)]
fn peer_edges_match_protocol_graph_for_both_capability_sets() {
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let ids = [Uuid::nil(), Uuid::from_u128(u128::MAX)];
    let outsider = Uuid::from_u128(1);
    let profiles: Vec<_> = (0_u8..64)
        .map(|mask| (3, mask))
        .chain([(0, 63), (2, 63), (u16::MAX, 63)])
        .collect();
    let member = |player_id, version, mask: u8| SessionMember {
        player_id,
        player_name: "peer".into(),
        is_authority: false,
        joined_at: jiff::Timestamp::UNIX_EPOCH,
        direct_endpoint: None,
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
    for (rv, rm) in profiles.iter().copied() {
        for (pv, pm) in profiles.iter().copied() {
            for recipient_id in ids {
                for peer_id in ids {
                    let recipient = member(recipient_id, rv, rm);
                    let peer = member(peer_id, pv, pm);
                    for (ti, topology) in topologies.into_iter().enumerate() {
                        for (pi, transport) in transports.into_iter().enumerate() {
                            for host in [None, Some(ids[0]), Some(ids[1]), Some(outsider)] {
                                let edges = match topology {
                                    Topology::Relay => vec![],
                                    Topology::Mesh => vec![(ids[0], ids[1]), (ids[1], ids[0])],
                                    Topology::Host => ids
                                        .iter()
                                        .copied()
                                        .flat_map(|a| {
                                            ids.iter().copied().filter_map(move |b| {
                                                (a != b && (Some(a) == host || Some(b) == host))
                                                    .then_some((a, b))
                                            })
                                        })
                                        .collect(),
                                };
                                let supported = |version, mask: u8| {
                                    version >= 3
                                        && mask & (1 << (ti + 3)) != 0
                                        && mask & (1 << pi) != 0
                                };
                                let expected = (edges.contains(&(recipient_id, peer_id))
                                    && supported(rv, rm)
                                    && supported(pv, pm))
                                .then_some(if topology == Topology::Mesh {
                                    recipient_id.as_u128() < peer_id.as_u128()
                                } else {
                                    Some(peer_id) == host
                                });
                                assert_eq!(peer_initiate(&recipient, &peer, topology, transport, host), expected,
                                    "recipient={recipient_id}/{rv}/{rm}, peer={peer_id}/{pv}/{pm}, topology={topology:?}, transport={transport:?}, host={host:?}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Finalization reads Direct endpoints only when `Host + Direct` is the one
/// upgrade that is left (#1550).
#[test]
fn a_direct_endpoint_decides_only_when_no_other_upgrade_fits() {
    let member = |webrtc, direct| SessionMember {
        player_id: Uuid::from_u128(1),
        player_name: String::new(),
        is_authority: false,
        joined_at: jiff::Timestamp::UNIX_EPOCH,
        direct_endpoint: None,
        capabilities: SessionCapabilities {
            version: 3,
            relay_transport: true,
            direct_transport: direct,
            webrtc_transport: webrtc,
            relay_topology: true,
            host_topology: true,
            mesh_topology: true,
        },
    };
    let direct_only = [member(false, true), member(false, true)];
    let both = [member(true, true), member(true, true)];
    let one_without_direct = [member(false, true), member(false, false)];
    for (case, members, desired, direct, webrtc, expected) in [
        (
            "host ceiling",
            &direct_only,
            Topology::Host,
            true,
            true,
            true,
        ),
        (
            "mesh ceiling",
            &direct_only,
            Topology::Mesh,
            true,
            true,
            true,
        ),
        ("WebRTC is off", &both, Topology::Host, true, false, true),
        (
            "Direct is off",
            &direct_only,
            Topology::Host,
            false,
            true,
            false,
        ),
        (
            "relay ceiling",
            &direct_only,
            Topology::Relay,
            true,
            true,
            false,
        ),
        ("WebRTC fits", &both, Topology::Host, true, true, false),
        (
            "one member lacks Direct",
            &one_without_direct,
            Topology::Host,
            true,
            true,
            false,
        ),
    ] {
        assert_eq!(
            direct_endpoint_decides(members, desired, direct, webrtc),
            expected,
            "{case}"
        );
    }
    assert!(!direct_endpoint_decides(&[], Topology::Host, true, true));
}

/// #1464: authority, version, both axes and Direct readiness use an independent set oracle.
#[test]
#[cfg_attr(miri, ignore)]
fn eligible_host_election_matches_capability_and_endpoint_oracle() {
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for mask in 0_u8..64 {
            for has_endpoint in [false, true] {
                let profile = SessionCapabilities {
                    version,
                    relay_transport: mask & 1 != 0,
                    direct_transport: mask & 2 != 0,
                    webrtc_transport: mask & 4 != 0,
                    relay_topology: mask & 8 != 0,
                    host_topology: mask & 16 != 0,
                    mesh_topology: mask & 32 != 0,
                };
                let member = SessionMember {
                    player_id: Uuid::from_u128(1),
                    player_name: String::new(),
                    is_authority: false,
                    joined_at: jiff::Timestamp::UNIX_EPOCH,
                    direct_endpoint: has_endpoint.then(|| DirectEndpoint {
                        host: "127.0.0.1".into(),
                        port: 1,
                    }),
                    capabilities: profile,
                };
                for (topology_index, topology) in topologies.into_iter().enumerate() {
                    for (transport_index, transport) in transports.into_iter().enumerate() {
                        let eligible = version >= 3
                            && mask & (1 << (topology_index + 3)) != 0
                            && mask & (1 << transport_index) != 0
                            && (transport != Transport::Direct || has_endpoint);
                        let expected = eligible.then_some(member.player_id);
                        for authority in [None, Some(member.player_id), Some(Uuid::max())] {
                            assert_eq!(
                                elect_eligible_host(
                                    authority,
                                    std::slice::from_ref(&member),
                                    topology,
                                    transport,
                                ),
                                expected,
                                "version={version}, mask={mask}, endpoint={has_endpoint}, pair=({topology:?}, {transport:?}), authority={authority:?}",
                            );
                            assert_eq!(
                                elect_eligible_host(authority, &[], topology, transport),
                                None,
                                "empty pair=({topology:?}, {transport:?}), authority={authority:?}",
                            );
                        }
                    }
                }
            }
        }
    }
}

/// #1464: ineligible authority cannot displace the least eligible timestamp/UUID.
#[test]
fn eligible_host_election_filters_before_authority_and_minimum_selection() {
    let complete = SessionCapabilities {
        version: 3,
        relay_transport: true,
        direct_transport: true,
        webrtc_transport: true,
        relay_topology: true,
        host_topology: true,
        mesh_topology: true,
    };
    let member = |identity, seconds, capabilities, has_endpoint: bool| SessionMember {
        player_id: Uuid::from_u128(identity),
        player_name: String::new(),
        is_authority: identity == 1,
        joined_at: jiff::Timestamp::new(seconds, 0).unwrap(),
        direct_endpoint: has_endpoint.then(|| DirectEndpoint {
            host: "127.0.0.1".into(),
            port: 1,
        }),
        capabilities,
    };
    for (label, rejected) in [
        (
            "old protocol",
            member(
                1,
                -1,
                SessionCapabilities {
                    version: 2,
                    ..complete
                },
                true,
            ),
        ),
        (
            "missing topology",
            member(
                1,
                -1,
                SessionCapabilities {
                    host_topology: false,
                    ..complete
                },
                true,
            ),
        ),
        (
            "missing transport",
            member(
                1,
                -1,
                SessionCapabilities {
                    direct_transport: false,
                    ..complete
                },
                true,
            ),
        ),
        ("missing endpoint", member(1, -1, complete, false)),
    ] {
        let mut members = [
            rejected,
            member(3, 1, complete, true),
            member(4, 0, complete, true),
            member(2, 0, complete, true),
        ];
        for _ in 0..members.len() {
            for authority in [None, Some(Uuid::from_u128(1)), Some(Uuid::max())] {
                assert_eq!(
                    elect_eligible_host(authority, &members, Topology::Host, Transport::Direct),
                    Some(Uuid::from_u128(2)),
                    "case={label}, authority={authority:?}, members={members:?}",
                );
            }
            assert_eq!(
                elect_eligible_host(
                    Some(Uuid::from_u128(3)),
                    &members,
                    Topology::Host,
                    Transport::Direct
                ),
                Some(Uuid::from_u128(3)),
                "eligible authority: case={label}, members={members:?}",
            );
            members.rotate_left(1);
        }
    }
}

/// #1464: the extracted election must select the protocol minimum, including timestamp boundaries.
#[test]
#[cfg_attr(miri, ignore)]
fn host_election_matches_authority_and_independent_sorted_order() {
    let instants = [
        jiff::Timestamp::MIN,
        jiff::Timestamp::new(-1, 999_999_999).unwrap(),
        jiff::Timestamp::UNIX_EPOCH,
        jiff::Timestamp::new(0, 1).unwrap(),
        jiff::Timestamp::new(1_483_228_799, 999_999_999).unwrap(),
        jiff::Timestamp::new(1_483_228_799, 0).unwrap(),
        jiff::Timestamp::new(1_483_228_800, 0).unwrap(),
        jiff::Timestamp::MAX,
    ];
    let identities = [Uuid::nil(), Uuid::from_u128(1 << 120), Uuid::max()];
    let candidates: Vec<_> = instants
        .into_iter()
        .flat_map(|joined_at| {
            identities.into_iter().map(move |player_id| SessionMember {
                player_id,
                player_name: String::new(),
                is_authority: true,
                joined_at,
                direct_endpoint: None,
                capabilities: SessionCapabilities::default(),
            })
        })
        .collect();
    let absent = Uuid::from_u128(123);
    for authority in [None, Some(absent)] {
        assert_eq!(elect_host(authority, &[]), None);
    }
    for first in &candidates {
        for second in &candidates {
            for third in &candidates {
                let members = [first.clone(), second.clone(), third.clone()];
                let mut sorted = [&members[0], &members[1], &members[2]];
                sorted.sort_by_key(|member| (member.joined_at, member.player_id));
                for authority in [
                    None,
                    Some(first.player_id),
                    Some(third.player_id),
                    Some(absent),
                ] {
                    let expected = authority
                        .filter(|id| members.iter().any(|member| member.player_id == *id))
                        .or(Some(sorted[0].player_id));
                    assert_eq!(
                        elect_host(authority, &members),
                        expected,
                        "authority={authority:?}, members={members:?}"
                    );
                    assert_eq!(
                        elect_host(authority, members.iter().rev()),
                        expected,
                        "reverse order: authority={authority:?}, members={members:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn host_election_reads_every_uuid_byte_after_timestamp_ties() {
    for position in 0..16 {
        for byte in [0_u8, 1, 127, 128, 254] {
            let mut lower = [0xff; 16];
            let mut higher = [0; 16];
            lower[..position].fill(0x7f);
            higher[..position].fill(0x7f);
            lower[position] = byte;
            higher[position] = byte + 1;
            let first = SessionMember {
                player_id: Uuid::from_bytes(higher),
                player_name: String::new(),
                is_authority: false,
                joined_at: jiff::Timestamp::UNIX_EPOCH,
                direct_endpoint: None,
                capabilities: SessionCapabilities::default(),
            };
            let second = SessionMember {
                player_id: Uuid::from_bytes(lower),
                ..first.clone()
            };
            let members = [first, second];
            assert_eq!(
                elect_host(None, &members),
                Some(Uuid::from_bytes(lower)),
                "byte={position}, value={byte}"
            );
        }
    }
}

#[test]
fn host_election_preserves_calendar_order_across_year_and_leap_boundaries() {
    for (year, month, day) in [
        (-400, 2, 28),
        (-1, 12, 31),
        (0, 2, 28),
        (1999, 12, 31),
        (2000, 2, 28),
    ] {
        let date = jiff::civil::date(year, month, day);
        let earlier = date
            .at(23, 59, 59, 999_999_999)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp();
        let later = date
            .tomorrow()
            .unwrap()
            .at(0, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp();
        let old = SessionMember {
            player_id: Uuid::max(),
            player_name: String::new(),
            is_authority: false,
            joined_at: earlier,
            direct_endpoint: None,
            capabilities: SessionCapabilities::default(),
        };
        let new = SessionMember {
            player_id: Uuid::nil(),
            joined_at: later,
            ..old.clone()
        };
        assert_eq!(
            elect_host(None, &[new, old]),
            Some(Uuid::max()),
            "calendar boundary={date}"
        );
    }
}

/// #1464: endpoints alone cannot make a Direct rung executable.
#[test]
fn executable_rungs_require_a_capable_direct_host_in_any_position() {
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let unready = SessionMember {
        player_id: Uuid::nil(),
        player_name: String::new(),
        is_authority: false,
        joined_at: jiff::Timestamp::UNIX_EPOCH,
        direct_endpoint: None,
        capabilities: SessionCapabilities::default(),
    };
    let endpoint = DirectEndpoint {
        host: "127.0.0.1".into(),
        port: 9000,
    };
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for mask in 0u8..64 {
            for has_endpoint in [false, true] {
                let candidate = SessionMember {
                    capabilities: SessionCapabilities {
                        version,
                        relay_transport: mask & 1 != 0,
                        direct_transport: mask & 2 != 0,
                        webrtc_transport: mask & 4 != 0,
                        relay_topology: mask & 8 != 0,
                        host_topology: mask & 16 != 0,
                        mesh_topology: mask & 32 != 0,
                    },
                    direct_endpoint: has_endpoint.then(|| endpoint.clone()),
                    ..unready.clone()
                };
                for (index, topology) in topologies.iter().copied().enumerate() {
                    for transport in transports {
                        let eligible = version >= 3
                            && mask & 2 != 0
                            && mask & (1 << (index + 3)) != 0
                            && has_endpoint;
                        for (members, direct_ready) in [
                            (vec![], false),
                            (vec![unready.clone()], false),
                            (vec![candidate.clone()], eligible),
                            (vec![unready.clone(), candidate.clone()], eligible),
                            (vec![candidate.clone(), unready.clone()], eligible),
                            (vec![candidate.clone(), candidate.clone()], eligible),
                        ] {
                            assert_eq!(rung_is_executable(&members, topology, transport),
                                transport != Transport::Direct || direct_ready,
                                "version={version} mask={mask} endpoint={has_endpoint} topology={topology:?} transport={transport:?} members={members:?}");
                        }
                    }
                }
            }
        }
    }
}

/// Independent ADR-0001 oracle: literal legal pairs, explicit ceiling cases,
/// and direct field reads avoid inheriting production ladder or gate errors.
fn expected_session_pair(
    members: &[SessionMember],
    desired: Topology,
    direct_enabled: bool,
    webrtc_enabled: bool,
) -> (Topology, Transport) {
    [
        (Topology::Mesh, Transport::WebRtc),
        (Topology::Host, Transport::WebRtc),
        (Topology::Host, Transport::Direct),
    ]
    .into_iter()
    .find(|&(topology, transport)| {
        let allowed = match desired {
            Topology::Relay => false,
            Topology::Host => topology == Topology::Host,
            Topology::Mesh => true,
        };
        let enabled = match transport {
            Transport::WebRtc => webrtc_enabled,
            Transport::Direct => direct_enabled,
            Transport::Relay => unreachable!("The upgrade oracle has no relay rung"),
        };
        allowed
            && enabled
            && !members.is_empty()
            && members.iter().all(|member| {
                let caps = member.capabilities;
                caps.version >= 3
                    && match topology {
                        Topology::Host => caps.host_topology,
                        Topology::Mesh => caps.mesh_topology,
                        Topology::Relay => false,
                    }
                    && match transport {
                        Transport::WebRtc => caps.webrtc_transport,
                        Transport::Direct => caps.direct_transport,
                        Transport::Relay => false,
                    }
            })
            && (transport == Transport::WebRtc
                || members
                    .iter()
                    .any(|member| member.direct_endpoint.is_some()))
    })
    .unwrap_or((Topology::Relay, Transport::Relay))
}

/// #1464: the whole production pair selector must enforce the ADR waterfall.
#[test]
fn session_pair_matches_protocol_for_capabilities_ceiling_and_switches() {
    let legacy = SessionMember {
        player_id: Uuid::nil(),
        player_name: String::new(),
        is_authority: false,
        joined_at: jiff::Timestamp::UNIX_EPOCH,
        direct_endpoint: None,
        capabilities: SessionCapabilities::default(),
    };
    let full = SessionMember {
        player_id: Uuid::from_u128(1),
        capabilities: SessionCapabilities {
            version: 3,
            relay_transport: true,
            direct_transport: true,
            webrtc_transport: true,
            relay_topology: true,
            host_topology: true,
            mesh_topology: true,
        },
        ..legacy.clone()
    };
    let endpoint = DirectEndpoint {
        host: "127.0.0.1".into(),
        port: 9000,
    };
    let ready = SessionMember {
        direct_endpoint: Some(endpoint.clone()),
        ..full.clone()
    };
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for mask in 0u8..64 {
            for has_endpoint in [false, true] {
                let candidate = SessionMember {
                    player_id: Uuid::from_u128(2),
                    capabilities: SessionCapabilities {
                        version,
                        relay_transport: mask & 1 != 0,
                        direct_transport: mask & 2 != 0,
                        webrtc_transport: mask & 4 != 0,
                        relay_topology: mask & 8 != 0,
                        host_topology: mask & 16 != 0,
                        mesh_topology: mask & 32 != 0,
                    },
                    direct_endpoint: has_endpoint.then(|| endpoint.clone()),
                    ..legacy.clone()
                };
                for members in [
                    vec![],
                    vec![candidate.clone()],
                    vec![full.clone(), candidate.clone()],
                    vec![candidate.clone(), full.clone()],
                    vec![ready.clone(), candidate.clone()],
                    vec![candidate.clone(), ready.clone()],
                    vec![candidate.clone(), candidate.clone()],
                    vec![legacy.clone(), candidate.clone()],
                    vec![candidate.clone(), legacy.clone()],
                ] {
                    for desired in [Topology::Relay, Topology::Host, Topology::Mesh] {
                        for direct in [false, true] {
                            for webrtc in [false, true] {
                                assert_eq!(
                                    select_session_pair(&members, desired, direct, webrtc),
                                    expected_session_pair(&members, desired, direct, webrtc),
                                    "version={version} mask={mask} endpoint={has_endpoint} \
                                     desired={desired:?} direct={direct} webrtc={webrtc} \
                                     members={members:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
