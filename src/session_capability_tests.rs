use std::cell::RefCell;

use super::{all_support, NegotiatedProtocol, SessionCapabilities, Topology, Transport};

/// #1464: every rejection preserves state; accepted reports belong to the current generation.
#[test]
fn transport_status_update_matches_negotiation_and_membership_contract() {
    use super::{update_transport_status, TransportStatusUpdate};

    let current = uuid::Uuid::nil();
    let previous = uuid::Uuid::from_u128(u128::MAX);
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let mut prior_states = vec![None];
    for generation in [current, previous] {
        for transport in transports {
            for connected in [false, true] {
                prior_states.push(Some((generation, transport, connected)));
            }
        }
    }
    for version in [0, 2, 3, 4, u16::MAX] {
        for mask in 0_u8..8 {
            let protocol = NegotiatedProtocol {
                version,
                transports: transports
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .flat_map(|(_, transport)| [*transport, *transport])
                    .collect(),
                // Transport reports do not require a negotiated topology.
                topologies: vec![],
            };
            for (index, transport) in transports.into_iter().enumerate() {
                for connected in [false, true] {
                    for &prior in &prior_states {
                        let accepted = version >= 3 && mask & (1 << index) != 0;
                        let report = Some((current, transport, connected));
                        let expected_outcome = match (version >= 3, accepted, prior == report) {
                            (false, _, _) => TransportStatusUpdate::UnsupportedProtocolVersion,
                            (true, false, _) => TransportStatusUpdate::UnsupportedTransport,
                            (true, true, true) => TransportStatusUpdate::Duplicate,
                            (true, true, false) => TransportStatusUpdate::Changed,
                        };
                        let expected_state = if accepted { report } else { prior };
                        let mut state = prior;
                        let outcome = update_transport_status(
                            &protocol, current, &mut state, transport, connected,
                        );
                        assert_eq!(
                            (outcome, state),
                            (expected_outcome, expected_state),
                            "version={version} mask={mask} prior={prior:?} transport={transport:?} connected={connected}"
                        );
                        let repeated = update_transport_status(
                            &protocol, current, &mut state, transport, connected,
                        );
                        assert_eq!(
                            (repeated, state),
                            (
                                if accepted {
                                    TransportStatusUpdate::Duplicate
                                } else {
                                    expected_outcome
                                },
                                expected_state
                            ),
                            "repeat version={version} mask={mask} prior={prior:?} transport={transport:?} connected={connected}"
                        );
                    }
                }
            }
        }
    }
}

/// The server floor and both live default representations retain the v2 contract.
#[test]
fn negotiated_and_compact_defaults_keep_v2_relay_floor() {
    assert_eq!(crate::protocol_core::SERVER_MIN_PROTOCOL_VERSION, 2);
    let profile = NegotiatedProtocol::default();
    assert_eq!(profile.version, 2);
    assert_eq!(profile.transports, vec![Transport::Relay]);
    assert_eq!(profile.topologies, vec![Topology::Relay]);
    let compact = SessionCapabilities::default();
    assert_eq!(SessionCapabilities::from(&profile), compact);
    for topology in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for transport in [Transport::Relay, Transport::Direct, Transport::WebRtc] {
            assert!(!super::supports_session(compact, topology, transport));
        }
    }
}

/// Check that aggregation reads no members after the first rejection.
#[test]
fn concrete_aggregation_reads_members_once_until_first_rejection() {
    for (members, expected, visited) in [
        (vec![], false, vec![]),
        (vec![3, u16::MAX], true, vec![3, u16::MAX]),
        (vec![3, 2, u16::MAX], false, vec![3, 2]),
        (vec![2, 3], false, vec![2]),
    ] {
        let reads = RefCell::new(Vec::new());
        let actual = all_support(
            &members,
            |version| {
                reads.borrow_mut().push(*version);
                SessionCapabilities {
                    version: *version,
                    relay_transport: false,
                    direct_transport: false,
                    webrtc_transport: true,
                    relay_topology: false,
                    host_topology: false,
                    mesh_topology: true,
                }
            },
            Topology::Mesh,
            Transport::WebRtc,
        );
        assert_eq!(actual, expected, "members={members:?}");
        assert_eq!(*reads.borrow(), visited, "members={members:?}");
    }
}
