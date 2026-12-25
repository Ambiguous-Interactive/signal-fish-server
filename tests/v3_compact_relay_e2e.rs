//! Compact game data over real sockets (#2049): negotiation behind
//! `protocol.enable_compact_game_data`, mixed rooms, sender-index
//! announcements, reconnects and refusals.

mod test_helpers;

use futures_util::{SinkExt, StreamExt};
use signal_fish_server::protocol::compact::{
    decode_compact_server_frame, encode_compact_client_frame, CompactClientFrame, CompactDelivery,
    CompactServerFrame,
};
use signal_fish_server::protocol::{
    decode_v3_binary_game_data, ClientMessage, DeliveryClass, ErrorCode, GameDataEncoding,
    PlayerId, RoomId, ServerMessage, ADDRESSED_BINARY_GAME_DATA_CAPABILITY,
    COMPACT_GAME_DATA_CAPABILITY,
};
use signal_fish_server::server::ServerConfig;
use signal_fish_server::websocket::create_router;
use std::collections::BTreeMap;
use std::time::Duration;
use test_helpers::{
    create_test_server_with_config, test_protocol_config, test_server_config, RunningTestServer,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const QUIET_WINDOW: Duration = Duration::from_millis(250);
const MESSAGE_PACK_X1: [u8; 4] = [0x81, 0xa1, 0x78, 0x01];
const MESSAGE_PACK_Y2: [u8; 4] = [0x81, 0xa1, 0x79, 0x02];

#[derive(Debug, Clone, Copy)]
struct Profile {
    version: u16,
    format: GameDataEncoding,
    compact: bool,
    addressed: bool,
}

impl Profile {
    const fn new(version: u16, format: GameDataEncoding, compact: bool) -> Self {
        Self {
            version,
            format,
            compact,
            addressed: false,
        }
    }

    const fn addressed(self) -> Self {
        Self {
            addressed: true,
            ..self
        }
    }
}

/// One received frame: a text frame with its exact text, or binary bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Frame {
    Text(String),
    Binary(Vec<u8>),
}

impl Frame {
    fn message(&self) -> Option<ServerMessage> {
        match self {
            Self::Text(text) => Some(serde_json::from_str(text).expect("valid ServerMessage")),
            Self::Binary(_) => None,
        }
    }
}

struct Client {
    ws: WsStream,
    id: PlayerId,
    room_id: RoomId,
    profile: Profile,
    capabilities: Vec<String>,
    reconnection_token: Option<String>,
    /// Sender index → player, built from announcements (compact only).
    indexes: BTreeMap<u32, PlayerId>,
}

async fn start_with(server_config: ServerConfig, enable_compact: bool) -> RunningTestServer {
    let mut protocol = test_protocol_config();
    protocol.enable_compact_game_data = enable_compact;
    // Codec frames are compact frames: codecs (on by default, #2051) go
    // off with compact, as the loader does for an unset codec switch.
    protocol.enable_game_data_codecs = enable_compact;
    let server = create_test_server_with_config(server_config, protocol).await;
    let router = axum::Router::new().nest(
        "/v2",
        create_router("http://localhost:3000").with_state(server.clone()),
    );
    RunningTestServer::spawn(server, router).await
}

async fn start(enable_compact: bool) -> RunningTestServer {
    start_with(test_server_config(), enable_compact).await
}

async fn next_frame(ws: &mut WsStream, context: &str) -> Frame {
    loop {
        let message = tokio::time::timeout(FRAME_TIMEOUT, ws.next())
            .await
            .unwrap_or_else(|_| panic!("{context}: timeout"))
            .unwrap_or_else(|| panic!("{context}: connection closed"))
            .unwrap_or_else(|error| panic!("{context}: socket error {error}"));
        match message {
            Message::Text(text) => return Frame::Text(text.to_string()),
            Message::Binary(bytes) => return Frame::Binary(bytes.to_vec()),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("{context}: unexpected frame {other:?}"),
        }
    }
}

async fn send_text(ws: &mut WsStream, message: &ClientMessage) {
    let json = serde_json::to_string(message).expect("serialize ClientMessage");
    ws.send(Message::Text(json.into()))
        .await
        .expect("send text");
}

async fn send_compact(ws: &mut WsStream, frame: CompactClientFrame<'_>) {
    let mut wire = Vec::new();
    encode_compact_client_frame(&frame, &mut wire).expect("encode compact frame");
    ws.send(Message::Binary(wire.into()))
        .await
        .expect("send compact");
}

async fn authenticate(addr: std::net::SocketAddr, profile: Profile) -> (WsStream, Vec<String>) {
    let (mut ws, _) =
        tokio::time::timeout(FRAME_TIMEOUT, connect_async(format!("ws://{addr}/v2/ws")))
            .await
            .expect("connect timeout")
            .expect("connect");
    let mut requested = Vec::new();
    if profile.compact {
        requested.push(COMPACT_GAME_DATA_CAPABILITY.to_string());
    }
    if profile.addressed {
        requested.push(ADDRESSED_BINARY_GAME_DATA_CAPABILITY.to_string());
    }
    send_text(
        &mut ws,
        &ClientMessage::Authenticate {
            app_id: "compact-e2e-app".into(),
            connect_token: None,
            sdk_version: Some("1.0.0".into()),
            platform: Some("test".into()),
            game_data_format: Some(profile.format),
            protocol_version: Some(profile.version),
            supported_transports: None,
            supported_topologies: None,
            requested_capabilities: (!requested.is_empty()).then_some(requested),
            game_data_codecs: None,
        },
    )
    .await;
    let first = next_frame(&mut ws, "Authenticated").await.message();
    assert!(
        matches!(first, Some(ServerMessage::Authenticated { .. })),
        "expected Authenticated, got {first:?}"
    );
    let info = next_frame(&mut ws, "ProtocolInfo").await;
    let Some(ServerMessage::ProtocolInfo(payload)) = info.message() else {
        panic!("expected ProtocolInfo, got {info:?}");
    };
    (ws, payload.capabilities)
}

async fn join(addr: std::net::SocketAddr, profile: Profile, room_code: &str, name: &str) -> Client {
    let (mut ws, capabilities) = authenticate(addr, profile).await;
    send_text(
        &mut ws,
        &ClientMessage::JoinRoom {
            game_name: "compact_e2e".into(),
            room_code: Some(room_code.into()),
            player_name: name.into(),
            max_players: Some(8),
            supports_authority: Some(false),
            relay_transport: None,
            password: None,
            join_only: None,
        },
    )
    .await;
    loop {
        let frame = next_frame(&mut ws, "RoomJoined").await;
        let Frame::Text(text) = &frame else {
            panic!("{name}: binary frame before RoomJoined");
        };
        let message = frame.message();
        if let Some(ServerMessage::RoomJoinFailed { reason, .. }) = &message {
            panic!("{name}: join failed: {reason}");
        }
        if let Some(ServerMessage::RoomJoined(joined)) = message {
            assert_eq!(
                text.contains("sender_index"),
                profile.compact
                    && capabilities
                        .iter()
                        .any(|c| c == COMPACT_GAME_DATA_CAPABILITY),
                "{name}: RoomJoined sender_index presence: {text}"
            );
            let mut indexes = BTreeMap::new();
            for player in &joined.current_players {
                if let Some(index) = player.sender_index {
                    assert!(
                        indexes.insert(index, player.id).is_none(),
                        "duplicate index"
                    );
                }
            }
            return Client {
                ws,
                id: joined.player_id,
                room_id: joined.room_id,
                profile,
                capabilities,
                reconnection_token: joined.reconnection_token,
                indexes,
            };
        }
    }
}

impl Client {
    fn negotiated_compact(&self) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability == COMPACT_GAME_DATA_CAPABILITY)
    }

    /// The next game-data frame. Lifecycle text frames on the way update the
    /// index table and must carry `sender_index` only for a compact client.
    async fn next_game_data(&mut self, context: &str) -> Frame {
        loop {
            let frame = next_frame(&mut self.ws, context).await;
            let Frame::Text(text) = &frame else {
                return frame;
            };
            let message = frame.message().expect("text message");
            match message {
                ServerMessage::GameData { .. } => return frame,
                ServerMessage::PlayerJoined { player } => {
                    self.check_announcement(text, player.sender_index, context);
                    if let Some(index) = player.sender_index {
                        self.indexes.insert(index, player.id);
                    }
                }
                ServerMessage::PlayerReconnected {
                    player_id,
                    sender_index,
                    ..
                } => {
                    self.check_announcement(text, sender_index, context);
                    if let Some(index) = sender_index {
                        self.indexes.insert(index, player_id);
                    }
                }
                ServerMessage::Error { message, .. } => {
                    panic!("{context}: unexpected error {message}")
                }
                _ => {}
            }
        }
    }

    /// Read the `PlayerJoined` announcements of `count` later joiners.
    async fn await_joins(&mut self, count: usize) {
        for _ in 0..count {
            loop {
                let frame = next_frame(&mut self.ws, "PlayerJoined").await;
                let Frame::Text(text) = &frame else {
                    panic!("binary frame before the joins completed");
                };
                if let Some(ServerMessage::PlayerJoined { player }) = frame.message() {
                    self.check_announcement(text, player.sender_index, "PlayerJoined");
                    if let Some(index) = player.sender_index {
                        self.indexes.insert(index, player.id);
                    }
                    break;
                }
            }
        }
    }

    /// The first text message that `pick` accepts, with its exact text.
    async fn await_message<T>(
        &mut self,
        context: &str,
        mut pick: impl FnMut(&str, ServerMessage) -> Option<T>,
    ) -> T {
        loop {
            let frame = next_frame(&mut self.ws, context).await;
            let Frame::Text(text) = &frame else {
                panic!("{context}: unexpected binary frame");
            };
            if let Some(value) = pick(text, frame.message().expect("text message")) {
                return value;
            }
        }
    }

    fn check_announcement(&self, text: &str, index: Option<u32>, context: &str) {
        let compact = self.negotiated_compact();
        assert_eq!(index.is_some(), compact, "{context}: {text}");
        assert_eq!(text.contains("sender_index"), compact, "{context}: {text}");
    }

    async fn next_error(&mut self, context: &str) -> (String, Option<ErrorCode>) {
        loop {
            let frame = next_frame(&mut self.ws, context).await;
            if let Some(ServerMessage::Error {
                message,
                error_code,
            }) = frame.message()
            {
                return (message, error_code);
            }
            assert!(
                matches!(frame, Frame::Text(_)),
                "{context}: game data instead of an error: {frame:?}"
            );
        }
    }

    fn index_of(&self, player: PlayerId) -> u32 {
        self.indexes
            .iter()
            .find_map(|(index, owner)| (*owner == player).then_some(*index))
            .unwrap_or_else(|| panic!("no announced index for {player}"))
    }

    async fn assert_quiet(&mut self, context: &str) {
        let silence = tokio::time::timeout(QUIET_WINDOW, self.ws.next()).await;
        assert!(silence.is_err(), "{context}: unexpected frame {silence:?}");
    }
}

/// The decoded compact broadcast, with the sender resolved by index.
#[derive(Debug, PartialEq, Eq)]
struct Compact {
    from: PlayerId,
    encoding: GameDataEncoding,
    delivery: CompactDelivery,
    seq: u64,
    payload: Vec<u8>,
}

fn compact(client: &Client, frame: &Frame, context: &str) -> Compact {
    let Frame::Binary(wire) = frame else {
        panic!("{context}: expected a compact frame, got {frame:?}");
    };
    match decode_compact_server_frame(wire).expect("valid compact frame") {
        CompactServerFrame::Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            codec: None,
            payload,
        } => Compact {
            from: *client
                .indexes
                .get(&sender_index)
                .unwrap_or_else(|| panic!("{context}: unannounced index {sender_index}")),
            encoding,
            delivery,
            seq,
            payload: payload.to_vec(),
        },
        other => panic!("{context}: expected a broadcast, got {other:?}"),
    }
}

/// `(from, data, seq, class, key)` of a text `GameData` frame.
fn text_game_data(
    frame: &Frame,
    context: &str,
) -> (
    PlayerId,
    serde_json::Value,
    Option<u64>,
    Option<DeliveryClass>,
    Option<u32>,
) {
    match frame.message() {
        Some(ServerMessage::GameData {
            from_player,
            data,
            seq,
            class,
            key,
            ..
        }) => (from_player, data, seq, class, key),
        other => panic!("{context}: expected text GameData, got {other:?}"),
    }
}

/// #2049: every source reaches every cohort of a mixed room in that
/// cohort's own shape. Compact recipients get compact frames; v2, v3 JSON
/// and v3 binary-map recipients get their existing frames.
#[tokio::test]
async fn mixed_room_relays_every_source_to_every_cohort() {
    let server = start(true).await;
    let addr = server.addr();
    let json = GameDataEncoding::Json;
    let pack = GameDataEncoding::MessagePack;
    let mut clients = Vec::new();
    for (name, profile) in [
        ("v2json", Profile::new(2, json, false)),
        ("v3json", Profile::new(3, json, false)),
        ("v3pack", Profile::new(3, pack, false)),
        ("cjson", Profile::new(3, json, true)),
        ("cpack", Profile::new(3, pack, true)),
        // A v2 client that asks for compact frames does not get them.
        ("v2ask", Profile::new(2, json, true)),
    ] {
        let client = join(addr, profile, "CMIX", name).await;
        assert_eq!(
            client.negotiated_compact(),
            profile.compact && profile.version == 3,
            "{name}: capability echo"
        );
        clients.push(client);
    }
    // Read the PlayerJoined announcements of later joiners.
    let count = clients.len();
    for (position, client) in clients.iter_mut().enumerate() {
        client.await_joins(count - position - 1).await;
    }
    let ids: Vec<PlayerId> = clients.iter().map(|client| client.id).collect();
    let [v2json, v3json, v3pack, cjson, cpack, v2ask] = [0, 1, 2, 3, 4, 5];
    for compact_client in [cjson, cpack] {
        let known: Vec<PlayerId> = clients[compact_client].indexes.values().copied().collect();
        assert_eq!(known, ids, "indexes follow the join order");
    }
    let x1 = serde_json::json!({"x": 1});

    // 1. A compact JSON sender, `latest` with key 7.
    send_compact(
        &mut clients[cjson].ws,
        CompactClientFrame::Broadcast {
            encoding: json,
            delivery: CompactDelivery::Latest { key: 7 },
            payload: br#"{"x":1}"#,
            codec: None,
        },
    )
    .await;
    for recipient in [v2json, v3json, v3pack, cpack, v2ask] {
        let frame = clients[recipient].next_game_data("source 1").await;
        if recipient == cpack {
            assert_eq!(
                compact(&clients[recipient], &frame, "source 1"),
                Compact {
                    from: ids[cjson],
                    encoding: json,
                    delivery: CompactDelivery::Latest { key: 7 },
                    seq: 1,
                    payload: br#"{"x":1}"#.to_vec(),
                }
            );
        } else if clients[recipient].profile.version == 2 {
            assert_eq!(
                text_game_data(&frame, "source 1"),
                (ids[cjson], x1.clone(), None, None, None)
            );
        } else {
            assert_eq!(
                text_game_data(&frame, "source 1"),
                (
                    ids[cjson],
                    x1.clone(),
                    Some(1),
                    Some(DeliveryClass::Latest),
                    Some(7)
                )
            );
        }
    }

    // 2. A compact MessagePack sender, `latest` with key 3.
    send_compact(
        &mut clients[cpack].ws,
        CompactClientFrame::Broadcast {
            encoding: pack,
            delivery: CompactDelivery::Latest { key: 3 },
            payload: &MESSAGE_PACK_X1,
            codec: None,
        },
    )
    .await;
    for recipient in [v2json, v3json, v3pack, cjson, v2ask] {
        let frame = clients[recipient].next_game_data("source 2").await;
        match recipient {
            r if r == cjson => assert_eq!(
                compact(&clients[recipient], &frame, "source 2"),
                Compact {
                    from: ids[cpack],
                    encoding: json,
                    delivery: CompactDelivery::Latest { key: 3 },
                    seq: 1,
                    payload: br#"{"x":1}"#.to_vec(),
                }
            ),
            r if r == v3pack => {
                let Frame::Binary(wire) = &frame else {
                    panic!("v3 binary map expected, got {frame:?}");
                };
                let decoded = decode_v3_binary_game_data(wire).expect("v3 map");
                assert_eq!(
                    (decoded.from_player, decoded.payload, decoded.seq),
                    (ids[cpack], MESSAGE_PACK_X1.to_vec(), 1)
                );
            }
            r if r == v3json => assert_eq!(
                text_game_data(&frame, "source 2"),
                (
                    ids[cpack],
                    x1.clone(),
                    Some(1),
                    Some(DeliveryClass::Latest),
                    Some(3)
                ),
                "the v3 JSON fallback echoes the class and key"
            ),
            _ => assert_eq!(
                text_game_data(&frame, "source 2"),
                (ids[cpack], x1.clone(), None, None, None)
            ),
        }
    }

    // 3. A legacy v3 binary sender: reliable everywhere.
    clients[v3pack]
        .ws
        .send(Message::Binary(MESSAGE_PACK_Y2.to_vec().into()))
        .await
        .expect("send legacy binary");
    for recipient in [v2json, v3json, cjson, cpack, v2ask] {
        let frame = clients[recipient].next_game_data("source 3").await;
        if recipient == cpack || recipient == cjson {
            let expected = if recipient == cpack {
                (pack, MESSAGE_PACK_Y2.to_vec())
            } else {
                (json, br#"{"y":2}"#.to_vec())
            };
            assert_eq!(
                compact(&clients[recipient], &frame, "source 3"),
                Compact {
                    from: ids[v3pack],
                    encoding: expected.0,
                    delivery: CompactDelivery::Reliable,
                    seq: 1,
                    payload: expected.1,
                }
            );
        } else {
            assert_eq!(text_game_data(&frame, "source 3").0, ids[v3pack]);
        }
    }

    // 4. A v3 JSON text sender, `volatile`.
    send_text(
        &mut clients[v3json].ws,
        &ClientMessage::GameData {
            data: serde_json::json!({"z": 3}),
            class: Some(DeliveryClass::Volatile),
            key: None,
        },
    )
    .await;
    for recipient in [v2json, v3pack, cjson, cpack, v2ask] {
        let frame = clients[recipient].next_game_data("source 4").await;
        if recipient == cpack || recipient == cjson {
            assert_eq!(
                compact(&clients[recipient], &frame, "source 4"),
                Compact {
                    from: ids[v3json],
                    encoding: json,
                    delivery: CompactDelivery::Volatile,
                    seq: 1,
                    payload: br#"{"z":3}"#.to_vec(),
                }
            );
        } else {
            assert_eq!(text_game_data(&frame, "source 4").0, ids[v3json]);
        }
    }

    // 5. A compact client can still send text GameData.
    send_text(
        &mut clients[cjson].ws,
        &ClientMessage::GameData {
            data: serde_json::json!({"t": 5}),
            class: None,
            key: None,
        },
    )
    .await;
    for recipient in [v2json, v3json, v3pack, cpack, v2ask] {
        let frame = clients[recipient].next_game_data("source 5").await;
        if recipient == cpack {
            assert_eq!(
                compact(&clients[recipient], &frame, "source 5"),
                Compact {
                    from: ids[cjson],
                    encoding: json,
                    delivery: CompactDelivery::Reliable,
                    seq: 2,
                    payload: br#"{"t":5}"#.to_vec(),
                },
                "the text frame shares the sender's sequence"
            );
        } else {
            assert_eq!(text_game_data(&frame, "source 5").0, ids[cjson]);
        }
    }

    for client in &mut clients {
        client.assert_quiet("after the relays").await;
    }
    drop(clients);
    server.shutdown().await;
}

/// #2049: the server refuses each bad compact frame with `INVALID_INPUT`
/// and keeps the connection open.
#[tokio::test]
async fn bad_compact_frames_are_refused_with_invalid_input() {
    let server = start(true).await;
    let addr = server.addr();
    let json = GameDataEncoding::Json;
    let pack = GameDataEncoding::MessagePack;
    let mut sender = join(
        addr,
        Profile::new(3, pack, true).addressed(),
        "CBAD",
        "pack",
    )
    .await;
    let mut json_sender = join(
        addr,
        Profile::new(3, json, true).addressed(),
        "CBAD",
        "json",
    )
    .await;
    let mut observer = join(addr, Profile::new(3, pack, true), "CBAD", "observer").await;
    sender.await_joins(2).await;
    json_sender.await_joins(1).await;
    let own_index = sender.index_of(sender.id);
    let json_index = sender.index_of(json_sender.id);
    let observer_index = sender.index_of(observer.id);

    let encode = |frame: CompactClientFrame<'_>| {
        let mut wire = Vec::new();
        encode_compact_client_frame(&frame, &mut wire).expect("encode");
        wire
    };
    let refusals: Vec<(&str, Vec<u8>)> = vec![
        ("reserved bit", vec![0x84, 1]),
        ("reserved kind", vec![0x24, 1]),
        ("class 11", vec![0x07, 1]),
        ("addressed latest", vec![0x15, 0x00, 1]),
        ("truncated key", vec![0x05, 0x80]),
        (
            "enc mismatch",
            encode(CompactClientFrame::Broadcast {
                encoding: json,
                delivery: CompactDelivery::Reliable,
                payload: b"{}",
                codec: None,
            }),
        ),
        (
            "unknown target",
            encode(CompactClientFrame::Addressed {
                encoding: pack,
                target_index: 999,
                payload: &MESSAGE_PACK_X1,
                codec: None,
            }),
        ),
        (
            "own index",
            encode(CompactClientFrame::Addressed {
                encoding: pack,
                target_index: own_index,
                payload: &MESSAGE_PACK_X1,
                codec: None,
            }),
        ),
        (
            "JSON-format target with another format",
            encode(CompactClientFrame::Addressed {
                encoding: pack,
                target_index: json_index,
                payload: &MESSAGE_PACK_X1,
                codec: None,
            }),
        ),
        (
            "target without addressed capability",
            encode(CompactClientFrame::Addressed {
                encoding: pack,
                target_index: observer_index,
                payload: &MESSAGE_PACK_X1,
                codec: None,
            }),
        ),
    ];
    for (case, wire) in refusals {
        sender
            .ws
            .send(Message::Binary(wire.into()))
            .await
            .expect("send");
        let (message, code) = sender.next_error(case).await;
        assert_eq!(code, Some(ErrorCode::InvalidInput), "{case}: {message}");
    }

    for (case, payload) in [
        ("repeated key", br#"{"a":1,"a":2}"#.as_slice()),
        ("not JSON", b"{".as_slice()),
        ("not UTF-8", [0xff, 0xfe].as_slice()),
        ("two values", b"1 2".as_slice()),
    ] {
        send_compact(
            &mut json_sender.ws,
            CompactClientFrame::Broadcast {
                encoding: json,
                delivery: CompactDelivery::Volatile,
                payload,
                codec: None,
            },
        )
        .await;
        let (message, code) = json_sender.next_error(case).await;
        assert_eq!(code, Some(ErrorCode::InvalidInput), "{case}: {message}");
    }
    send_compact(
        &mut json_sender.ws,
        CompactClientFrame::Broadcast {
            encoding: pack,
            delivery: CompactDelivery::Reliable,
            payload: &MESSAGE_PACK_X1,
            codec: None,
        },
    )
    .await;
    assert_eq!(
        json_sender.next_error("enc mismatch on JSON").await.1,
        Some(ErrorCode::InvalidInput)
    );

    // No refused frame reached the observer, and the sockets stay open: a
    // valid frame still relays.
    send_compact(
        &mut sender.ws,
        CompactClientFrame::Broadcast {
            encoding: pack,
            delivery: CompactDelivery::Reliable,
            payload: &MESSAGE_PACK_X1,
            codec: None,
        },
    )
    .await;
    let frame = observer.next_game_data("valid after refusals").await;
    assert_eq!(
        compact(&observer, &frame, "valid after refusals"),
        Compact {
            from: sender.id,
            encoding: pack,
            delivery: CompactDelivery::Reliable,
            seq: 1,
            payload: MESSAGE_PACK_X1.to_vec(),
        }
    );
    drop((sender, json_sender, observer));
    server.shutdown().await;
}

/// #2049: a reconnect is a new incarnation with a new sender index. Peers
/// learn it from `PlayerReconnected`, the reconnector from its `Reconnected`
/// snapshot, and the old index no longer resolves as a target.
#[tokio::test]
async fn reconnect_announces_a_new_index_and_retires_the_old_one() {
    let server = start(true).await;
    let addr = server.addr();
    let pack = GameDataEncoding::MessagePack;
    let profile = Profile::new(3, pack, true).addressed();
    let mut a = join(addr, profile, "CREC", "a").await;
    let b = join(addr, profile, "CREC", "b").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);
    let old_b = a.index_of(b.id);
    let (b_id, room_id) = (b.id, b.room_id);
    let token = b.reconnection_token.clone().expect("reconnection token");
    drop(b);
    a.await_message("PlayerLeft", |_, message| match message {
        ServerMessage::PlayerLeft { player_id, .. } if player_id == b_id => Some(()),
        _ => None,
    })
    .await;

    let (mut ws, capabilities) = authenticate(addr, profile).await;
    send_text(
        &mut ws,
        &ClientMessage::Reconnect {
            player_id: b_id,
            room_id,
            auth_token: token,
        },
    )
    .await;
    let mut b = Client {
        ws,
        id: b_id,
        room_id,
        profile,
        capabilities,
        reconnection_token: None,
        indexes: BTreeMap::new(),
    };
    let payload = b
        .await_message("Reconnected", |_, message| match message {
            ServerMessage::Reconnected(payload) => Some(payload),
            ServerMessage::ReconnectionFailed { reason, .. } => {
                panic!("reconnect failed: {reason}")
            }
            _ => None,
        })
        .await;
    for player in &payload.current_players {
        let index = player.sender_index.expect("the snapshot names every index");
        b.indexes.insert(index, player.id);
    }
    for event in &payload.missed_events {
        if let ServerMessage::PlayerJoined { player } = event {
            assert_eq!(player.sender_index, None, "replay carries no index");
        }
    }
    let new_b = b.index_of(b_id);
    assert!(new_b > old_b, "a reconnect never reuses an index");
    assert_eq!(b.index_of(a.id), a_index, "a peer keeps its index");

    let announced = a
        .await_message("PlayerReconnected", |text, message| match message {
            ServerMessage::PlayerReconnected {
                player_id,
                sender_index,
                player,
                ..
            } if player_id == b_id => {
                assert!(text.contains("sender_index"), "{text}");
                if let Some(player) = player {
                    assert_eq!(player.sender_index, sender_index);
                }
                Some(sender_index)
            }
            _ => None,
        })
        .await;
    assert_eq!(announced, Some(new_b));
    a.indexes.insert(new_b, b_id);

    // The old index is retired: an addressed frame to it is refused.
    send_compact(
        &mut a.ws,
        CompactClientFrame::Addressed {
            encoding: pack,
            target_index: old_b,
            payload: &MESSAGE_PACK_X1,
            codec: None,
        },
    )
    .await;
    assert_eq!(
        a.next_error("retired index").await.1,
        Some(ErrorCode::InvalidInput)
    );
    send_compact(
        &mut a.ws,
        CompactClientFrame::Addressed {
            encoding: pack,
            target_index: new_b,
            payload: &MESSAGE_PACK_X1,
            codec: None,
        },
    )
    .await;
    let frame = b.next_game_data("addressed to the new index").await;
    let Frame::Binary(wire) = &frame else {
        panic!("expected a compact addressed frame, got {frame:?}");
    };
    match decode_compact_server_frame(wire).expect("compact frame") {
        CompactServerFrame::Addressed {
            encoding,
            sender_index,
            payload,
            ..
        } => {
            assert_eq!(encoding, pack);
            assert_eq!(sender_index, a_index);
            assert_eq!(payload, MESSAGE_PACK_X1);
        }
        other => panic!("expected an addressed frame, got {other:?}"),
    }

    // The new incarnation's frames carry the new index from seq 1.
    send_compact(
        &mut b.ws,
        CompactClientFrame::Broadcast {
            encoding: pack,
            delivery: CompactDelivery::Volatile,
            payload: &MESSAGE_PACK_Y2,
            codec: None,
        },
    )
    .await;
    let frame = a.next_game_data("new incarnation").await;
    // `a` maps both indexes to `b`, so check the raw index: a stale stamp with
    // the old index must fail here.
    let Frame::Binary(wire) = &frame else {
        panic!("expected a compact broadcast, got {frame:?}");
    };
    match decode_compact_server_frame(wire).expect("compact frame") {
        CompactServerFrame::Broadcast { sender_index, .. } => assert_eq!(sender_index, new_b),
        other => panic!("expected a broadcast frame, got {other:?}"),
    }
    assert_eq!(
        compact(&a, &frame, "new incarnation"),
        Compact {
            from: b_id,
            encoding: pack,
            delivery: CompactDelivery::Volatile,
            seq: 1,
            payload: MESSAGE_PACK_Y2.to_vec(),
        }
    );
    drop((a, b));
    server.shutdown().await;
}

/// Drop `client`, wait until every observer sees it leave, and reconnect it
/// on a new socket with the same profile. Returns the new client and the exact
/// `Reconnected` text with its payload.
async fn reconnect(
    addr: std::net::SocketAddr,
    client: Client,
    observers: &mut [&mut Client],
) -> (
    Client,
    String,
    Box<signal_fish_server::protocol::ReconnectedPayload>,
) {
    let (id, room_id, profile) = (client.id, client.room_id, client.profile);
    let token = client
        .reconnection_token
        .clone()
        .expect("reconnection token");
    drop(client);
    for observer in observers.iter_mut() {
        observer
            .await_message("PlayerLeft", |_, message| match message {
                ServerMessage::PlayerLeft { player_id, .. } if player_id == id => Some(()),
                _ => None,
            })
            .await;
    }
    let (mut ws, capabilities) = authenticate(addr, profile).await;
    send_text(
        &mut ws,
        &ClientMessage::Reconnect {
            player_id: id,
            room_id,
            auth_token: token,
        },
    )
    .await;
    let mut client = Client {
        ws,
        id,
        room_id,
        profile,
        capabilities,
        reconnection_token: None,
        indexes: BTreeMap::new(),
    };
    let (text, payload) = client
        .await_message("Reconnected", |text, message| match message {
            ServerMessage::Reconnected(payload) => Some((text.to_string(), payload)),
            ServerMessage::ReconnectionFailed { reason, .. } => {
                panic!("reconnect failed: {reason}")
            }
            _ => None,
        })
        .await;
    (client, text, payload)
}

/// Every observer reads `id`'s `PlayerReconnected` with a sender index only
/// when the observer negotiated compact frames.
async fn check_reconnected_announcements(observers: &mut [&mut Client], id: PlayerId) {
    for observer in observers.iter_mut() {
        let (text, sender_index, snapshot_index) = observer
            .await_message("PlayerReconnected", |text, message| match message {
                ServerMessage::PlayerReconnected {
                    player_id,
                    sender_index,
                    player,
                    ..
                } if player_id == id => Some((
                    text.to_string(),
                    sender_index,
                    player.and_then(|player| player.sender_index),
                )),
                _ => None,
            })
            .await;
        observer.check_announcement(&text, sender_index, "PlayerReconnected");
        if observer.negotiated_compact() {
            assert_eq!(snapshot_index, sender_index, "{text}");
        }
    }
}

/// Join `room_code` as a spectator and return the exact `SpectatorJoined`
/// text with its payload.
async fn spectate(
    addr: std::net::SocketAddr,
    profile: Profile,
    room_code: &str,
) -> (
    String,
    Box<signal_fish_server::protocol::SpectatorJoinedPayload>,
    bool,
) {
    let (mut ws, capabilities) = authenticate(addr, profile).await;
    send_text(
        &mut ws,
        &ClientMessage::JoinAsSpectator {
            game_name: "compact_e2e".into(),
            room_code: room_code.into(),
            spectator_name: "watcher".into(),
            password: None,
        },
    )
    .await;
    loop {
        let frame = next_frame(&mut ws, "SpectatorJoined").await;
        let Frame::Text(text) = &frame else {
            panic!("binary frame before SpectatorJoined");
        };
        if let Some(ServerMessage::SpectatorJoined(payload)) = frame.message() {
            let compact = capabilities
                .iter()
                .any(|capability| capability == COMPACT_GAME_DATA_CAPABILITY);
            return (text.clone(), payload, compact);
        }
    }
}

/// In a mixed room, the lifecycle messages that name members carry sender
/// indexes only to compact recipients: `PlayerJoined` and `RoomJoined` (see
/// also the mixed relay test), `PlayerReconnected`, `Reconnected`, and
/// `SpectatorJoined`. A v2 client that asks for compact frames is not
/// compact.
#[tokio::test]
async fn lifecycle_messages_carry_indexes_only_to_compact_recipients() {
    let server = start(true).await;
    let addr = server.addr();
    let (json, pack) = (GameDataEncoding::Json, GameDataEncoding::MessagePack);
    let room = "CLIF";
    let mut compact_member = join(addr, Profile::new(3, pack, true), room, "compact").await;
    let mut v3_member = join(addr, Profile::new(3, pack, false), room, "v3").await;
    let mut v2_member = join(addr, Profile::new(2, json, true), room, "v2").await;
    compact_member.await_joins(2).await;
    v3_member.await_joins(1).await;
    assert!(compact_member.negotiated_compact());
    assert!(!v3_member.negotiated_compact() && !v2_member.negotiated_compact());

    // A non-compact member reconnects: its own snapshot has no index, and
    // only the compact observer reads the new index.
    let v3_id = v3_member.id;
    let (mut v3_member, text, payload) =
        reconnect(addr, v3_member, &mut [&mut compact_member, &mut v2_member]).await;
    assert!(!text.contains("sender_index"), "{text}");
    assert!(payload
        .current_players
        .iter()
        .all(|player| player.sender_index.is_none()));
    check_reconnected_announcements(&mut [&mut compact_member, &mut v2_member], v3_id).await;

    // The compact member reconnects: its own snapshot names every index,
    // and no observer reads one.
    let compact_id = compact_member.id;
    let (compact_member, text, payload) =
        reconnect(addr, compact_member, &mut [&mut v3_member, &mut v2_member]).await;
    assert!(text.contains("sender_index"), "{text}");
    assert!(payload
        .current_players
        .iter()
        .all(|player| player.sender_index.is_some()));
    check_reconnected_announcements(&mut [&mut v3_member, &mut v2_member], compact_id).await;

    // Spectator snapshots follow the spectator's own framing.
    for profile in [
        Profile::new(3, pack, true),
        Profile::new(3, json, true),
        Profile::new(3, pack, false),
        Profile::new(2, json, true),
    ] {
        let (text, payload, compact) = spectate(addr, profile, room).await;
        assert_eq!(compact, profile.version >= 3 && profile.compact);
        assert_eq!(
            text.contains("sender_index"),
            compact,
            "{profile:?}: {text}"
        );
        assert!(payload
            .current_players
            .iter()
            .all(|player| player.sender_index.is_some() == compact));
    }
    drop((compact_member, v3_member, v2_member));
    server.shutdown().await;
}

/// The frames one scenario delivers to each client, with player ids
/// replaced by their join position.
async fn transcript(enable_compact: bool, request_compact: bool) -> Vec<Vec<Frame>> {
    let server = start(enable_compact).await;
    let addr = server.addr();
    let mut clients = Vec::new();
    for (name, version, format) in [
        ("a", 3, GameDataEncoding::Json),
        ("b", 3, GameDataEncoding::MessagePack),
        ("c", 2, GameDataEncoding::Json),
    ] {
        let profile = Profile::new(version, format, request_compact);
        let client = join(addr, profile, "CSAM", name).await;
        assert!(!client.negotiated_compact(), "{name}: no compact echo");
        clients.push(client);
    }
    let ids: Vec<PlayerId> = clients.iter().map(|client| client.id).collect();
    let mut transcripts: Vec<Vec<Frame>> = clients
        .iter()
        .map(|client| vec![Frame::Text(client.capabilities.join(","))])
        .collect();
    let count = clients.len();
    for (position, client) in clients.iter_mut().enumerate() {
        for _ in position + 1..count {
            let text = client
                .await_message("PlayerJoined", |text, message| {
                    matches!(message, ServerMessage::PlayerJoined { .. }).then(|| text.to_string())
                })
                .await;
            // v2 snapshots carry a wall-clock join time; compare v3 only.
            if client.profile.version == 3 {
                transcripts[position].push(Frame::Text(text));
            }
        }
    }
    send_text(
        &mut clients[0].ws,
        &ClientMessage::GameData {
            data: serde_json::json!({"a": 1}),
            class: Some(DeliveryClass::Latest),
            key: Some(1),
        },
    )
    .await;
    clients[1]
        .ws
        .send(Message::Binary(MESSAGE_PACK_X1.to_vec().into()))
        .await
        .expect("send binary");
    send_text(
        &mut clients[2].ws,
        &ClientMessage::GameData {
            data: serde_json::json!({"c": 3}),
            class: None,
            key: None,
        },
    )
    .await;
    for (position, client) in clients.iter_mut().enumerate() {
        let mut frames = Vec::new();
        for _ in 0..count - 1 {
            frames.push(normalize(client.next_game_data("transcript").await, &ids));
        }
        // Delivery order across senders is not fixed; sort for comparison.
        frames.sort_by_key(|frame| format!("{frame:?}"));
        transcripts[position].extend(frames);
    }
    for client in &mut clients {
        client.assert_quiet("transcript end").await;
    }
    drop(clients);
    server.shutdown().await;
    transcripts
        .into_iter()
        .map(|frames| {
            frames
                .into_iter()
                .map(|frame| normalize(frame, &ids))
                .collect()
        })
        .collect()
}

fn normalize(frame: Frame, ids: &[PlayerId]) -> Frame {
    match frame {
        Frame::Text(mut text) => {
            for (position, id) in ids.iter().enumerate() {
                text = text.replace(&id.to_string(), &format!("<player {position}>"));
            }
            Frame::Text(text)
        }
        Frame::Binary(mut bytes) => {
            for (position, id) in ids.iter().enumerate() {
                let needle = id.as_bytes();
                let mut replacement = [0xee_u8; 16];
                replacement[15] = u8::try_from(position).expect("small room");
                let mut start = 0;
                while let Some(offset) = bytes[start..]
                    .windows(needle.len())
                    .position(|window| window == needle)
                {
                    let at = start + offset;
                    bytes[at..at + needle.len()].copy_from_slice(&replacement);
                    start = at + needle.len();
                }
            }
            Frame::Binary(bytes)
        }
    }
}

/// #2049: with the switch off, or with the switch on and no request, every
/// client gets the same bytes as before the feature.
#[tokio::test]
async fn switch_off_or_no_request_keeps_every_frame_byte_identical() {
    let baseline = transcript(false, false).await;
    assert_eq!(
        transcript(false, true).await,
        baseline,
        "switch off, compact requested"
    );
    assert_eq!(
        transcript(true, false).await,
        baseline,
        "switch on, compact not requested"
    );
}

/// #2170: a compact JSON frame over the effective JSON cap is refused with
/// `MESSAGE_TOO_LARGE` and relays nothing. Without
/// `security.max_game_data_bytes`, the effective cap is
/// `security.max_message_size`; a payload exactly at the cap still relays
/// byte for byte.
#[tokio::test]
async fn compact_json_over_the_effective_cap_is_refused() {
    let mut config = test_server_config();
    let cap = 512;
    config.max_message_size = cap;
    config.max_signal_bytes = cap;
    config.max_connection_info_bytes = cap;
    config.max_game_data_bytes = None;
    let server = start_with(config, true).await;
    let addr = server.addr();
    let profile = Profile::new(3, GameDataEncoding::Json, true);
    let mut sender = join(addr, profile, "CCAP", "sender").await;
    let mut peer = join(addr, profile, "CCAP", "peer").await;
    sender.await_joins(1).await;

    let payload_of_len = |len: usize| -> Vec<u8> {
        let prefix = b"{\"d\":\"";
        let suffix = b"\"}";
        let mut payload = Vec::with_capacity(len);
        payload.extend_from_slice(prefix);
        payload.resize(len - suffix.len(), b'x');
        payload.extend_from_slice(suffix);
        assert_eq!(payload.len(), len);
        payload
    };
    let at_cap = payload_of_len(cap);
    send_compact(
        &mut sender.ws,
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: &at_cap,
            codec: None,
        },
    )
    .await;
    let frame = peer.next_game_data("at the cap").await;
    assert_eq!(
        compact(&peer, &frame, "at the cap"),
        Compact {
            from: sender.id,
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            seq: 1,
            payload: at_cap.clone(),
        }
    );

    let over_cap = payload_of_len(cap + 1);
    send_compact(
        &mut sender.ws,
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: &over_cap,
            codec: None,
        },
    )
    .await;
    peer.assert_quiet("over the cap").await;
    let (message, code) = sender.next_error("over the cap").await;
    assert_eq!(code, Some(ErrorCode::MessageTooLarge), "{message}");

    send_compact(
        &mut sender.ws,
        CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            payload: &at_cap,
            codec: None,
        },
    )
    .await;
    let frame = peer.next_game_data("after the refusal").await;
    assert_eq!(
        compact(&peer, &frame, "after the refusal"),
        Compact {
            from: sender.id,
            encoding: GameDataEncoding::Json,
            delivery: CompactDelivery::Reliable,
            seq: 2,
            payload: at_cap,
        }
    );
    drop((sender, peer));
    server.shutdown().await;
}
