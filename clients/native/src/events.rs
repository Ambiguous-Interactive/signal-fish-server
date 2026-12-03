//! Machine-readable event stream (the client's primary output contract).
//!
//! stdout carries exactly one JSON object per line (JSONL), each with a stable
//! snake_case `"event"` tag. Harnesses and scripts consume this stream;
//! human-oriented logging goes exclusively to stderr via `tracing`. Every event
//! is emitted from the single orchestrator task, so lines never interleave and
//! per-client ordering is causal.

use serde::Serialize;
use signal_fish_server::protocol::{
    DeliveryClass, DeliveryReportPayload, ErrorCode, LobbyState, PlayerId, ReplayStatus, RoomId,
    RoomOperationId, SenderWatermark, SessionGeneration, Topology, Transport,
};

/// One JSONL stdout event. Variant names serialize as the snake_case `event`
/// tag (e.g. `P2pPairConnected` -> `"p2p_pair_connected"`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// WebSocket connection to the server established. Carries the run's
    /// runtime configuration so starved-runtime harnesses can assert the
    /// intended fault-injection shape was actually in effect: `runtime` is the
    /// `--runtime` token (`multi`/`current`) and `tick_stall_ms` the
    /// `--tick-stall-ms` value (0 = no stall).
    Connected { runtime: String, tick_stall_ms: u64 },
    /// Server accepted `Authenticate`.
    Authenticated,
    /// Negotiation result echoed by the server (v2 connections report 2).
    ProtocolInfo { negotiated_version: u16 },
    /// This client created the room; the harness scrapes `room_code` to start joiners.
    RoomCreated { room_code: String },
    /// This client is seated in the room (creators emit `room_created` first).
    /// `lobby_state` is the room's state at entry (`waiting`/`lobby`/
    /// `finalized`); `finalized` marks a late join into a running session.
    RoomJoined {
        room_id: RoomId,
        player_id: PlayerId,
        lobby_state: LobbyState,
    },
    /// A harness restore has dropped the previous physical socket.
    ReconnectStarted { attempt: usize },
    /// The authoritative room snapshot replaced the previous local state.
    /// Tokens remain private; successful harness restores require rotation.
    Reconnected {
        attempt: usize,
        player_id: PlayerId,
        lobby_state: LobbyState,
        current_players: Vec<PlayerId>,
        sender_watermarks: Vec<SenderWatermark>,
        replay: Option<ReplayStatus>,
        token_rotated: bool,
    },
    /// Another player joined the room.
    PeerJoined {
        player_id: PlayerId,
        #[serde(skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
    },
    /// Another player left the room.
    PlayerLeft {
        player_id: PlayerId,
        #[serde(skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_seq: Option<u64>,
    },
    /// Lobby finalized; `is_authority` is this client's own flag from `GameStarting`.
    GameStarting { is_authority: bool },
    /// The per-recipient v3 session directive (peers list this recipient's pairings).
    SessionPlan {
        /// Opaque wire generation shared by this authoritative publication.
        generation: SessionGeneration,
        topology: Topology,
        transport: Transport,
        host: Option<PlayerId>,
        peers: Vec<PlanPeer>,
        ice_servers_count: usize,
        fallback: Transport,
    },
    /// Late-join pairing delta for an already-running session.
    NewPeer {
        peer_id: PlayerId,
        you_initiate: bool,
    },
    /// A harness-triggered relay-to-mesh promotion request was sent.
    MeshPromotionRequested { operation_id: RoomOperationId },
    /// The server accepted the promotion with a fresh signaling generation.
    /// A matching `SessionPlan` may already be recorded before this event.
    MeshPromotionAccepted { generation: SessionGeneration },
    /// The server refused the promotion; the request did not change the plan.
    /// Do not infer the current topology from this event.
    MeshPromotionRefused {
        reason: String,
        error_code: Option<ErrorCode>,
    },
    /// A harness-controlled P2P gate opened and released this many planned
    /// pair directives. Production runs omit the gate and this event.
    P2pGateReleased { pending_pairs: usize },
    /// An outbound `Signal` envelope was relayed toward `to`.
    SignalSent { to: PlayerId, kind: SignalKind },
    /// An inbound `Signal` envelope arrived from `from`.
    SignalReceived { from: PlayerId, kind: SignalKind },
    /// A configured ICE fault discarded this peer's inbound candidate after
    /// the signaling envelope was observed.
    IceCandidateDropped { from: PlayerId },
    /// A gathered local ICE candidate was advertised to `peer`, reported after
    /// the relay succeeded so the stream describes what the remote side can
    /// actually see. `candidate_type` is `host`/`srflx`/`prflx`/`relay` and
    /// `protocol` is `udp`/`tcp`.
    ///
    /// Harnesses assert on the advertised *set*: that a relay-only session
    /// gathered a relay candidate at all, and that an `--ip-family` run
    /// advertised no address of the other family. Without it, a session that
    /// gathers nothing reports only "no candidate pairs", with nothing naming
    /// the cause (issues #275, #276).
    LocalCandidate {
        peer: PlayerId,
        candidate_type: String,
        address: String,
        port: u16,
        protocol: String,
    },
    /// RTCPeerConnection state transition (`new`/`connecting`/`connected`/...).
    PcState {
        peer: PlayerId,
        generation: u64,
        state: String,
    },
    /// One data channel reached the open state.
    ChannelOpen {
        peer: PlayerId,
        generation: u64,
        label: String,
    },
    /// A required data channel started closing, closed, or became unreadable.
    ChannelClosed {
        peer: PlayerId,
        generation: u64,
        label: String,
        /// Absent for the synthetic close following a typed receive refusal.
        #[serde(skip_serializing_if = "Option::is_none")]
        observation: Option<crate::engine::ChannelCloseReason>,
    },
    /// A receive limit refused input. Emitted before link teardown.
    ChannelReceiveRejected {
        peer: PlayerId,
        generation: u64,
        label: String,
        failure: crate::engine::ChannelReceiveFailure,
    },
    /// An `--exchange` message was sent over an open channel.
    ChannelMessageSent {
        peer: PlayerId,
        label: String,
        text: String,
    },
    /// A data-channel text message was received.
    ChannelMessage {
        peer: PlayerId,
        generation: u64,
        label: String,
        text: String,
    },
    /// Exact Godot-profile binary packet, encoded with standard base64.
    ChannelBinaryMessage {
        peer: PlayerId,
        generation: u64,
        label: String,
        data_base64: String,
    },
    /// All channels required by the selected profile are open toward `peer`.
    P2pPairConnected { peer: PlayerId },
    /// Required channels reopened for a retained logical pair, after PairRetry or
    /// an authoritative plan replacement, including after the P2P deadline.
    P2pPairReconnected { peer: PlayerId },
    /// Actual candidate types and addresses of the nominated ICE transport pair.
    /// Consumers must reject missing or `null` addresses when verifying the
    /// negotiated address family.
    SelectedCandidatePair {
        peer: PlayerId,
        local_candidate_type: String,
        remote_candidate_type: String,
        local_candidate_address: Option<String>,
        remote_candidate_address: Option<String>,
    },
    /// Every planned pair is open and local ICE gathering is complete, but
    /// `--exchange-release-file` still holds the exact application exchange.
    ExchangeReady,
    /// Every planned pair has sent and received its exact reliable exchange;
    /// an optional harness gate still holds the unreliable half.
    ExchangeReliableReady,
    /// An overall `TransportStatus` state change was sent (transport-fallback contract).
    TransportStatusSent {
        transport: Transport,
        connected: bool,
    },
    /// A same-room peer's reported transport state changed (server fan-out).
    PeerTransportStatus {
        peer: PlayerId,
        transport: Transport,
        connected: bool,
    },
    /// The `--relay-payload` GameData message was sent over the relay floor.
    GameDataSent,
    /// A relayed GameData payload arrived over the WebSocket (the floor).
    GameDataReceived {
        from: PlayerId,
        payload: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        class: Option<DeliveryClass>,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<u32>,
    },
    /// A validated v3 delivery-accountability update, in causal wire order.
    DeliveryReport { report: DeliveryReportPayload },
    /// The P2P window resolved with zero connected pairs; relay carries the session.
    FallbackEngaged,
    /// Every flag-driven success criterion currently holds. When a harness
    /// supplied `--success-release-file`, the client remains live until that
    /// file appears.
    SuccessCriteriaMet,
    /// A non-fatal or fatal error (fatal errors are followed by `exiting`).
    Error { message: String },
    /// Final event before process exit with the given code.
    Exiting { code: i32 },
}

/// Peer entry inside a [`Event::SessionPlan`] event.
#[derive(Debug, Clone, Serialize)]
pub struct PlanPeer {
    pub player_id: PlayerId,
    pub initiate: bool,
}

/// Classification of an opaque matchbox-shaped signal payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Offer,
    Answer,
    IceCandidate,
    /// Reference-client coordination for rebuilding an incomplete pair.
    PairRetry,
    /// Anything not matching the matchbox `PeerSignal` convention.
    Other,
}

impl SignalKind {
    /// Classify an opaque signal value by its single matchbox-convention key.
    pub fn classify(signal: &serde_json::Value) -> Self {
        let Some(object) = signal.as_object() else {
            return Self::Other;
        };
        if object.len() != 1 {
            return Self::Other;
        }
        match object.keys().next().map(String::as_str) {
            Some("Offer") => Self::Offer,
            Some("Answer") => Self::Answer,
            Some("IceCandidate") => Self::IceCandidate,
            Some("PairRetry") => Self::PairRetry,
            _ => Self::Other,
        }
    }
}

/// Queue one event line for the bounded process writer.
///
/// The writer preserves causal order. Queue overload or write failure ends
/// the client run with connection error 3. Callers must keep stdout drained.
pub fn emit(event: &Event) {
    crate::event_output::stdout().emit(event);
}

#[cfg(test)]
mod tests {
    use signal_fish_server::protocol::{
        DeliveryCountersByClass, DeliveryGap, DeliveryGapReason, VolatileDeliveryCounters,
    };

    use super::*;
    use serde_json::json;

    #[test]
    fn channel_close_output_distinguishes_observations_from_receive_refusal() {
        use crate::engine::ChannelCloseReason;
        for (reason, name) in [
            (ChannelCloseReason::CallbackError, "callback_error"),
            (ChannelCloseReason::CallbackClosing, "callback_closing"),
            (ChannelCloseReason::CallbackClosed, "callback_closed"),
            (ChannelCloseReason::StreamEnded, "stream_ended"),
            (ChannelCloseReason::ObservedClosing, "observed_closing"),
            (ChannelCloseReason::ObservedClosed, "observed_closed"),
            (ChannelCloseReason::StateUnavailable, "state_unavailable"),
        ] {
            let event = Event::ChannelClosed {
                peer: PlayerId::nil(),
                generation: 7,
                label: "ordered".into(),
                observation: Some(reason),
            };
            assert_eq!(
                serde_json::to_value(event).unwrap(),
                json!({
                    "event":"channel_closed", "peer":PlayerId::nil(), "generation":7,
                    "label":"ordered", "observation":name,
                })
            );
        }
        let event = Event::ChannelClosed {
            peer: PlayerId::nil(),
            generation: 8,
            label: "reliable".into(),
            observation: None,
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({
                "event":"channel_closed", "peer":PlayerId::nil(), "generation":8, "label":"reliable",
            })
        );
    }

    #[test]
    fn receive_rejection_event_preserves_failure_and_physical_generation() {
        use crate::engine::{ChannelReceiveFailure, ReceiveRejection};

        for (reason, name) in [
            (ReceiveRejection::MessageBytes, "message_bytes"),
            (ReceiveRejection::PendingMessages, "pending_messages"),
            (ReceiveRejection::PendingBytes, "pending_bytes"),
        ] {
            let peer = PlayerId::from_u128(0x1264);
            let event = Event::ChannelReceiveRejected {
                peer,
                generation: 7,
                label: "reliable".into(),
                failure: ChannelReceiveFailure {
                    reason,
                    message_bytes: 8192,
                    pending_messages: 128,
                    pending_bytes: 1024 * 1024,
                },
            };
            assert_eq!(
                serde_json::to_value(event).unwrap(),
                json!({
                    "event": "channel_receive_rejected",
                    "peer": peer,
                    "generation": 7,
                    "label": "reliable",
                    "failure": {
                        "reason": name,
                        "message_bytes": 8192,
                        "pending_messages": 128,
                        "pending_bytes": 1024 * 1024,
                    },
                })
            );
        }
    }

    #[test]
    fn binary_channel_event_preserves_the_base64_packet_contract() {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;
        let peer = PlayerId::from_u128(0x1240);
        for bytes in [vec![], (0..=255).collect(), vec![0xff; 65_536]] {
            let value = serde_json::to_value(Event::ChannelBinaryMessage {
                peer,
                generation: 7,
                label: "ordered".into(),
                data_base64: STANDARD.encode(&bytes),
            })
            .unwrap();
            assert_eq!(value["event"], "channel_binary_message");
            assert_eq!(value["generation"], 7);
            assert_eq!(value["peer"], peer.to_string());
            assert_eq!(value["label"], "ordered");
            assert_eq!(
                STANDARD
                    .decode(value["data_base64"].as_str().unwrap())
                    .unwrap(),
                bytes
            );
            assert!(value.get("text").is_none());
        }
    }

    #[test]
    fn event_tags_are_snake_case() {
        let cases: Vec<(Event, &str)> = vec![
            (
                Event::Connected {
                    runtime: "multi".to_string(),
                    tick_stall_ms: 0,
                },
                "connected",
            ),
            (
                Event::ProtocolInfo {
                    negotiated_version: 3,
                },
                "protocol_info",
            ),
            (
                Event::P2pPairConnected {
                    peer: PlayerId::nil(),
                },
                "p2p_pair_connected",
            ),
            (
                Event::P2pPairReconnected {
                    peer: PlayerId::nil(),
                },
                "p2p_pair_reconnected",
            ),
            (
                Event::ChannelClosed {
                    peer: PlayerId::nil(),
                    generation: 7,
                    observation: Some(crate::engine::ChannelCloseReason::CallbackClosed),
                    label: "reliable".to_string(),
                },
                "channel_closed",
            ),
            (
                Event::SelectedCandidatePair {
                    peer: PlayerId::nil(),
                    local_candidate_type: "relay".to_string(),
                    remote_candidate_type: "relay".to_string(),
                    local_candidate_address: None,
                    remote_candidate_address: None,
                },
                "selected_candidate_pair",
            ),
            (
                Event::TransportStatusSent {
                    transport: Transport::WebRtc,
                    connected: true,
                },
                "transport_status_sent",
            ),
            (
                Event::LocalCandidate {
                    peer: PlayerId::nil(),
                    candidate_type: "relay".to_string(),
                    address: "10.254.124.2".to_string(),
                    port: 49160,
                    protocol: "udp".to_string(),
                },
                "local_candidate",
            ),
            (Event::GameDataSent, "game_data_sent"),
            (
                Event::DeliveryReport {
                    report: DeliveryReportPayload::default(),
                },
                "delivery_report",
            ),
            (Event::FallbackEngaged, "fallback_engaged"),
            (Event::ExchangeReady, "exchange_ready"),
            (Event::ExchangeReliableReady, "exchange_reliable_ready"),
            (Event::SuccessCriteriaMet, "success_criteria_met"),
            (Event::Exiting { code: 0 }, "exiting"),
        ];
        for (event, expected_tag) in cases {
            let value = serde_json::to_value(&event).expect("event serializes");
            assert_eq!(
                value.get("event").and_then(|tag| tag.as_str()),
                Some(expected_tag),
                "tag for {event:?}"
            );
        }
    }

    #[test]
    fn game_data_event_preserves_v3_accountability_metadata_without_changing_v2_shape() {
        let from = PlayerId::new_v4();
        let v3 = serde_json::to_value(Event::GameDataReceived {
            from,
            payload: serde_json::json!({ "frame": 7 }),
            seq: Some(19),
            epoch: Some(3),
            class: Some(DeliveryClass::Latest),
            key: Some(41),
        })
        .expect("event serializes");
        assert_eq!(
            v3,
            serde_json::json!({
                "event": "game_data_received",
                "from": from,
                "payload": { "frame": 7 },
                "seq": 19,
                "epoch": 3,
                "class": "latest",
                "key": 41
            })
        );

        let v2 = serde_json::to_value(Event::GameDataReceived {
            from,
            payload: serde_json::json!({ "frame": 7 }),
            seq: None,
            epoch: None,
            class: None,
            key: None,
        })
        .expect("event serializes");
        assert_eq!(
            v2,
            serde_json::json!({
                "event": "game_data_received",
                "from": from,
                "payload": { "frame": 7 }
            }),
            "absent v3 metadata must stay absent rather than serializing as null"
        );
    }

    #[test]
    fn lifecycle_events_preserve_optional_v3_epoch_and_terminal_watermark() {
        let player_id = PlayerId::new_v4();
        let joined = serde_json::to_value(Event::PeerJoined {
            player_id,
            epoch: Some(4),
        })
        .expect("event serializes");
        assert_eq!(joined["epoch"], 4);
        let left = serde_json::to_value(Event::PlayerLeft {
            player_id,
            epoch: Some(4),
            final_seq: Some(19),
        })
        .expect("event serializes");
        assert_eq!(left["epoch"], 4);
        assert_eq!(left["final_seq"], 19);

        let legacy = serde_json::to_value(Event::PlayerLeft {
            player_id,
            epoch: None,
            final_seq: None,
        })
        .expect("event serializes");
        assert!(legacy.get("epoch").is_none());
        assert!(legacy.get("final_seq").is_none());
    }

    #[test]
    fn delivery_report_event_preserves_exact_ranges_and_counter_shape() {
        let from = PlayerId::new_v4();
        let report = DeliveryReportPayload {
            per_class: DeliveryCountersByClass {
                volatile: VolatileDeliveryCounters {
                    dropped: 2,
                    ..VolatileDeliveryCounters::default()
                },
                ..DeliveryCountersByClass::default()
            },
            gaps: vec![DeliveryGap {
                from_player: from,
                epoch: 4,
                from_seq: 8,
                to_seq: 9,
                reason: DeliveryGapReason::VolatileDropped,
            }],
        };
        let value =
            serde_json::to_value(Event::DeliveryReport { report }).expect("event serializes");
        assert_eq!(value["event"], "delivery_report");
        assert_eq!(value["report"]["per_class"]["volatile"]["dropped"], 2);
        assert_eq!(value["report"]["gaps"][0]["from_player"], from.to_string());
        assert_eq!(value["report"]["gaps"][0]["epoch"], 4);
        assert_eq!(value["report"]["gaps"][0]["from_seq"], 8);
        assert_eq!(value["report"]["gaps"][0]["to_seq"], 9);
        assert_eq!(value["report"]["gaps"][0]["reason"], "volatile_dropped");
    }

    #[test]
    fn connected_event_carries_runtime_configuration() {
        let event = Event::Connected {
            runtime: "current".to_string(),
            tick_stall_ms: 750,
        };
        let value = serde_json::to_value(&event).expect("event serializes");
        assert_eq!(value["event"], "connected");
        // The starved-runtime harness keys on these exact fields.
        assert_eq!(value["runtime"], "current");
        assert_eq!(value["tick_stall_ms"], 750);
    }

    #[test]
    fn room_joined_event_carries_lobby_state_tokens() {
        let event = Event::RoomJoined {
            room_id: RoomId::nil(),
            player_id: PlayerId::nil(),
            lobby_state: LobbyState::Finalized,
        };
        let value = serde_json::to_value(&event).expect("event serializes");
        assert_eq!(value["event"], "room_joined");
        // Late-join harnesses key on this exact token (snake_case serde).
        assert_eq!(value["lobby_state"], "finalized");
        assert_eq!(
            serde_json::to_value(LobbyState::Waiting).expect("serializes"),
            serde_json::json!("waiting")
        );
        assert_eq!(
            serde_json::to_value(LobbyState::Lobby).expect("serializes"),
            serde_json::json!("lobby")
        );
    }

    #[test]
    fn session_plan_event_carries_wire_tokens() {
        let event = Event::SessionPlan {
            generation: SessionGeneration::new_v4(),
            topology: Topology::Mesh,
            transport: Transport::WebRtc,
            host: None,
            peers: vec![PlanPeer {
                player_id: PlayerId::nil(),
                initiate: true,
            }],
            ice_servers_count: 1,
            fallback: Transport::Relay,
        };
        let value = serde_json::to_value(&event).expect("event serializes");
        assert_eq!(value["topology"], "mesh");
        assert_eq!(value["transport"], "webrtc");
        assert_eq!(value["fallback"], "relay");
        assert_eq!(value["host"], serde_json::Value::Null);
        assert_eq!(value["peers"][0]["initiate"], true);
        assert_eq!(value["ice_servers_count"], 1);
    }

    #[test]
    fn selected_candidate_pair_event_carries_addresses_for_family_assertions() {
        let peer = PlayerId::new_v4();
        let value = serde_json::to_value(Event::SelectedCandidatePair {
            peer,
            local_candidate_type: "host".to_string(),
            remote_candidate_type: "host".to_string(),
            local_candidate_address: Some("::1".to_string()),
            remote_candidate_address: Some("::1".to_string()),
        })
        .expect("event serializes");
        assert_eq!(value["event"], "selected_candidate_pair");
        assert_eq!(value["peer"], peer.to_string());
        assert_eq!(value["local_candidate_address"], "::1");
        assert_eq!(value["remote_candidate_address"], "::1");

        // A redacted or absent address is reported as null, never as a
        // plausible-looking empty string a harness could mistake for a pass.
        let redacted = serde_json::to_value(Event::SelectedCandidatePair {
            peer,
            local_candidate_type: "relay".to_string(),
            remote_candidate_type: "relay".to_string(),
            local_candidate_address: None,
            remote_candidate_address: None,
        })
        .expect("event serializes");
        assert_eq!(redacted["local_candidate_address"], serde_json::Value::Null);
        assert_eq!(
            redacted["remote_candidate_address"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn local_candidate_event_carries_the_advertised_type_and_address() {
        let peer = PlayerId::new_v4();
        let value = serde_json::to_value(Event::LocalCandidate {
            peer,
            candidate_type: "relay".to_string(),
            address: "10.254.124.2".to_string(),
            port: 49160,
            protocol: "udp".to_string(),
        })
        .expect("event serializes");
        assert_eq!(value["event"], "local_candidate");
        assert_eq!(value["peer"], peer.to_string());
        // The harness reads exactly these keys to decide whether a relay-only
        // session gathered a relay candidate, and whether an --ip-family run
        // advertised anything of the other family.
        assert_eq!(value["candidate_type"], "relay");
        assert_eq!(value["address"], "10.254.124.2");
        assert_eq!(value["port"], 49160);
        assert_eq!(value["protocol"], "udp");
    }

    #[test]
    fn signal_kind_classification_covers_convention_and_garbage() {
        assert_eq!(
            SignalKind::classify(&json!({"Offer": "sdp"})),
            SignalKind::Offer
        );
        assert_eq!(
            SignalKind::classify(&json!({"Answer": "sdp"})),
            SignalKind::Answer
        );
        assert_eq!(
            SignalKind::classify(&json!({"IceCandidate": "x"})),
            SignalKind::IceCandidate
        );
        assert_eq!(
            SignalKind::classify(&json!({"PairRetry": 1})),
            SignalKind::PairRetry
        );
        assert_eq!(SignalKind::classify(&json!("Offer")), SignalKind::Other);
        assert_eq!(
            SignalKind::classify(&json!({"Offer": "a", "Answer": "b"})),
            SignalKind::Other
        );
        assert_eq!(SignalKind::classify(&json!({})), SignalKind::Other);
    }

    #[test]
    fn candidate_drop_event_names_the_faulted_sender() {
        let from = PlayerId::new_v4();
        let value = serde_json::to_value(Event::IceCandidateDropped { from })
            .expect("event serialization succeeds");
        assert_eq!(value["event"], "ice_candidate_dropped");
        assert_eq!(value["from"], from.to_string());
    }
}
