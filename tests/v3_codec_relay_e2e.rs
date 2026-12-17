//! Game-data codec frames over real sockets (#2057): negotiation behind
//! `protocol.enable_game_data_codecs`, the stream barrier, reconnects,
//! capability and format filtering, spectators, resync and refusals.
//!
//! The codec bodies are opaque bytes. The server never decodes them, so
//! these tests need no zstd library.

mod test_helpers;

use futures_util::{SinkExt, StreamExt};
use signal_fish_server::metrics::{CodecResyncOutcome, CodecWithholdReason, GameDataCodecMetrics};
use signal_fish_server::protocol::compact::{
    decode_compact_server_frame, encode_compact_client_frame, CompactClientFrame,
    CompactCodecSection, CompactDelivery, CompactServerFrame, GameDataCodec, GameDataCodecSet,
};
use signal_fish_server::protocol::{
    decode_v3_binary_game_data, ClientMessage, DeliveryGapReason, ErrorCode, GameDataEncoding,
    GameDataLimitPayload, PlayerId, PlayerInfo, RoomId, ServerMessage,
    COMPACT_GAME_DATA_CAPABILITY, GAME_DATA_CODECS_CAPABILITY,
};
use signal_fish_server::server::EnhancedGameServer;
use signal_fish_server::websocket::create_router;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use test_helpers::{
    create_test_server_with_config, test_protocol_config, test_server_config, RunningTestServer,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const QUIET_WINDOW: Duration = Duration::from_millis(250);
const PACK: GameDataEncoding = GameDataEncoding::MessagePack;
/// MessagePack `{"x":1}`: the plain (non-codec) payload.
const MESSAGE_PACK_X1: [u8; 4] = [0x81, 0xa1, 0x78, 0x01];
const ALL_CODECS: &[u8] = &[0, 1];

#[derive(Debug, Clone)]
struct Profile {
    version: u16,
    format: GameDataEncoding,
    compact: bool,
    /// Whether `requested_capabilities` has the `game_data_codecs` token.
    codec_token: bool,
    /// Ids for `Authenticate.game_data_codecs`.
    codecs: Option<Vec<u8>>,
}

impl Profile {
    fn new(version: u16, format: GameDataEncoding, compact: bool) -> Self {
        Self {
            version,
            format,
            compact,
            codec_token: false,
            codecs: None,
        }
    }

    fn codec(format: GameDataEncoding, ids: &[u8]) -> Self {
        Self {
            codec_token: true,
            codecs: Some(ids.to_vec()),
            ..Self::new(3, format, true)
        }
    }
}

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
    reconnection_token: Option<String>,
    /// Room index → member, from snapshots and announcements.
    indexes: BTreeMap<u32, PlayerId>,
}

struct Server {
    running: RunningTestServer,
    server: Arc<EnhancedGameServer>,
}

impl Server {
    fn addr(&self) -> std::net::SocketAddr {
        self.running.addr()
    }

    async fn codec_metrics(&self) -> GameDataCodecMetrics {
        self.server
            .metrics()
            .snapshot()
            .await
            .connections
            .game_data_codecs
    }

    async fn shutdown(self) {
        self.running.shutdown().await;
    }
}

async fn start(enable_codecs: bool) -> Server {
    let mut protocol = test_protocol_config();
    protocol.enable_compact_game_data = true;
    protocol.enable_game_data_codecs = enable_codecs;
    let server = create_test_server_with_config(test_server_config(), protocol).await;
    let router = axum::Router::new().nest(
        "/v2",
        create_router("http://localhost:3000").with_state(server.clone()),
    );
    Server {
        running: RunningTestServer::spawn(server.clone(), router).await,
        server,
    }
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
    send_raw(ws, wire).await;
}

async fn send_raw(ws: &mut WsStream, wire: Vec<u8>) {
    ws.send(Message::Binary(wire.into()))
        .await
        .expect("send binary");
}

/// The `ProtocolInfo` capabilities and its exact text.
async fn authenticate(
    addr: std::net::SocketAddr,
    profile: &Profile,
) -> (WsStream, Vec<String>, String) {
    let (mut ws, _) =
        tokio::time::timeout(FRAME_TIMEOUT, connect_async(format!("ws://{addr}/v2/ws")))
            .await
            .expect("connect timeout")
            .expect("connect");
    let mut requested = Vec::new();
    if profile.compact {
        requested.push(COMPACT_GAME_DATA_CAPABILITY.to_string());
    }
    if profile.codec_token {
        requested.push(GAME_DATA_CODECS_CAPABILITY.to_string());
    }
    send_text(
        &mut ws,
        &ClientMessage::Authenticate {
            app_id: "codec-e2e-app".into(),
            connect_token: None,
            sdk_version: Some("1.0.0".into()),
            platform: Some("test".into()),
            game_data_format: Some(profile.format),
            protocol_version: Some(profile.version),
            supported_transports: None,
            supported_topologies: None,
            requested_capabilities: (!requested.is_empty()).then_some(requested),
            game_data_codecs: profile.codecs.clone(),
        },
    )
    .await;
    let first = next_frame(&mut ws, "Authenticated").await.message();
    assert!(
        matches!(first, Some(ServerMessage::Authenticated { .. })),
        "expected Authenticated, got {first:?}"
    );
    let info = next_frame(&mut ws, "ProtocolInfo").await;
    let Frame::Text(text) = info.clone() else {
        panic!("expected a text ProtocolInfo");
    };
    let Some(ServerMessage::ProtocolInfo(payload)) = info.message() else {
        panic!("expected ProtocolInfo, got {info:?}");
    };
    (ws, payload.capabilities, text)
}

fn negotiated_codecs(profile: &Profile, capabilities: &[String]) -> bool {
    let negotiated = capabilities
        .iter()
        .any(|capability| capability == GAME_DATA_CODECS_CAPABILITY);
    assert_eq!(
        negotiated,
        profile.codec_token
            && profile
                .codecs
                .as_ref()
                .is_some_and(|ids| !GameDataCodecSet::from_ids(ids).is_empty()),
        "codec negotiation for {profile:?}"
    );
    negotiated
}

async fn join(addr: std::net::SocketAddr, profile: Profile, room_code: &str, name: &str) -> Client {
    let (mut ws, capabilities, _) = authenticate(addr, &profile).await;
    let codecs = negotiated_codecs(&profile, &capabilities);
    send_text(
        &mut ws,
        &ClientMessage::JoinRoom {
            game_name: "codec_e2e".into(),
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
            // Only a codec recipient reads each member's codec profile.
            assert_eq!(text.contains("game_data_codecs"), codecs, "{name}: {text}");
            assert_eq!(text.contains("game_data_format"), codecs, "{name}: {text}");
            let mut indexes = BTreeMap::new();
            for player in &joined.current_players {
                if let Some(index) = player.sender_index {
                    indexes.insert(index, player.id);
                }
                if codecs {
                    assert!(player.game_data_codecs.is_some(), "{name}: {text}");
                    assert!(player.game_data_format.is_some(), "{name}: {text}");
                }
            }
            return Client {
                ws,
                id: joined.player_id,
                room_id: joined.room_id,
                profile,
                reconnection_token: joined.reconnection_token,
                indexes,
            };
        }
    }
}

async fn spectate(
    addr: std::net::SocketAddr,
    profile: Profile,
    room_code: &str,
    name: &str,
) -> Client {
    let (mut ws, capabilities, _) = authenticate(addr, &profile).await;
    let codecs = negotiated_codecs(&profile, &capabilities);
    send_text(
        &mut ws,
        &ClientMessage::JoinAsSpectator {
            game_name: "codec_e2e".into(),
            room_code: room_code.into(),
            spectator_name: name.into(),
            password: None,
        },
    )
    .await;
    loop {
        let frame = next_frame(&mut ws, "SpectatorJoined").await;
        let Frame::Text(text) = &frame else {
            panic!("{name}: binary frame before SpectatorJoined");
        };
        if let Some(ServerMessage::SpectatorJoined(joined)) = frame.message() {
            assert_eq!(text.contains("game_data_codecs"), codecs, "{name}: {text}");
            let mut indexes = BTreeMap::new();
            for player in &joined.current_players {
                if let Some(index) = player.sender_index {
                    indexes.insert(index, player.id);
                }
            }
            for spectator in &joined.current_spectators {
                if let Some(index) = spectator.sender_index {
                    indexes.insert(index, spectator.id);
                }
            }
            return Client {
                ws,
                id: joined.spectator_id,
                room_id: joined.room_id,
                profile,
                reconnection_token: None,
                indexes,
            };
        }
    }
}

/// One decoded compact broadcast.
#[derive(Debug, PartialEq, Eq)]
struct Broadcast {
    encoding: GameDataEncoding,
    delivery: CompactDelivery,
    sender_index: u32,
    seq: u64,
    codec: Option<CompactCodecSection>,
    payload: Vec<u8>,
}

impl Client {
    fn index_of(&self, member: PlayerId) -> u32 {
        self.indexes
            .iter()
            .find_map(|(index, owner)| (*owner == member).then_some(*index))
            .unwrap_or_else(|| panic!("no announced index for {member}"))
    }

    /// The highest member index this client knows: the basis of its next
    /// stream reset.
    fn highest_index(&self) -> u32 {
        *self.indexes.keys().next_back().expect("at least one index")
    }

    /// Record the indexes of a lifecycle announcement.
    fn learn(&mut self, message: &ServerMessage) {
        match message {
            ServerMessage::PlayerJoined { player } => {
                if let Some(index) = player.sender_index {
                    self.indexes.insert(index, player.id);
                }
            }
            ServerMessage::PlayerReconnected {
                player_id,
                sender_index: Some(index),
                ..
            } => {
                self.indexes.insert(*index, *player_id);
            }
            ServerMessage::NewSpectatorJoined { spectator, .. } => {
                if let Some(index) = spectator.sender_index {
                    self.indexes.insert(index, spectator.id);
                }
            }
            _ => {}
        }
    }

    /// The text messages before the next binary frame, and that frame.
    async fn until_binary(&mut self, context: &str) -> (Vec<ServerMessage>, Vec<u8>) {
        let mut texts = Vec::new();
        loop {
            match next_frame(&mut self.ws, context).await {
                Frame::Binary(wire) => return (texts, wire),
                frame @ Frame::Text(_) => {
                    let message = frame.message().expect("text message");
                    self.learn(&message);
                    texts.push(message);
                }
            }
        }
    }

    /// The next compact broadcast. No error may come before it.
    async fn next_broadcast(&mut self, context: &str) -> Broadcast {
        let (texts, wire) = self.until_binary(context).await;
        for message in &texts {
            assert!(
                !matches!(
                    message,
                    ServerMessage::Error { .. } | ServerMessage::DeliveryReport(_)
                ),
                "{context}: unexpected {message:?}"
            );
        }
        decode_broadcast(&wire, context)
    }

    /// The first text message that `pick` accepts, with its exact text.
    async fn await_message<T>(
        &mut self,
        context: &str,
        mut pick: impl FnMut(&str, &ServerMessage) -> Option<T>,
    ) -> T {
        loop {
            let frame = next_frame(&mut self.ws, context).await;
            let Frame::Text(text) = &frame else {
                panic!("{context}: unexpected binary frame");
            };
            let message = frame.message().expect("text message");
            self.learn(&message);
            if let Some(value) = pick(text, &message) {
                return value;
            }
        }
    }

    /// Read `count` later `PlayerJoined` announcements.
    async fn await_joins(&mut self, count: usize) {
        for _ in 0..count {
            self.await_message("PlayerJoined", |_, message| {
                matches!(message, ServerMessage::PlayerJoined { .. }).then_some(())
            })
            .await;
        }
    }

    async fn next_error(&mut self, context: &str) -> (String, Option<ErrorCode>) {
        self.await_message(context, |_, message| match message {
            ServerMessage::Error {
                message,
                error_code,
            } => Some((message.clone(), error_code.clone())),
            _ => None,
        })
        .await
    }

    async fn assert_quiet(&mut self, context: &str) {
        let silence = tokio::time::timeout(QUIET_WINDOW, self.ws.next()).await;
        assert!(silence.is_err(), "{context}: unexpected frame {silence:?}");
    }

    async fn send_codec(&mut self, section: CompactCodecSection, payload: &[u8]) {
        send_compact(
            &mut self.ws,
            CompactClientFrame::Broadcast {
                encoding: self.profile.format,
                delivery: CompactDelivery::Reliable,
                codec: Some(section),
                payload,
            },
        )
        .await;
    }

    async fn send_reset(&mut self, basis: u32, payload: &[u8]) {
        self.send_codec(
            CompactCodecSection::reset(GameDataCodec::ZstdStream, basis),
            payload,
        )
        .await;
    }

    async fn send_follow_on(&mut self, payload: &[u8]) {
        self.send_codec(CompactCodecSection::new(GameDataCodec::ZstdStream), payload)
            .await;
    }
}

fn decode_broadcast(wire: &[u8], context: &str) -> Broadcast {
    match decode_compact_server_frame(wire).expect("valid compact frame") {
        CompactServerFrame::Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            codec,
            payload,
        } => Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            codec,
            payload: payload.to_vec(),
        },
        other => panic!("{context}: expected a broadcast, got {other:?}"),
    }
}

fn stream_frame(sender_index: u32, seq: u64, basis: Option<u32>, payload: &[u8]) -> Broadcast {
    Broadcast {
        encoding: PACK,
        delivery: CompactDelivery::Reliable,
        sender_index,
        seq,
        codec: Some(CompactCodecSection {
            codec: GameDataCodec::ZstdStream,
            reset_basis: basis,
            batch: false,
        }),
        payload: payload.to_vec(),
    }
}

/// Assert that the texts report exactly the omitted `seqs` of `from` as an
/// `unsupported_format` gap.
fn assert_withheld(texts: &[ServerMessage], from: PlayerId, seqs: std::ops::RangeInclusive<u64>) {
    let gaps: Vec<_> = texts
        .iter()
        .filter_map(|message| match message {
            ServerMessage::DeliveryReport(report) => Some(report.gaps.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(gaps.len(), 1, "one withheld range: {texts:?}");
    let gap = &gaps[0];
    assert_eq!(gap.from_player, from, "{texts:?}");
    assert_eq!((gap.from_seq, gap.to_seq), (*seqs.start(), *seqs.end()));
    assert_eq!(gap.reason, DeliveryGapReason::UnsupportedFormat);
    assert!(
        texts.iter().any(|message| matches!(
            message,
            ServerMessage::Error {
                error_code: Some(ErrorCode::UnsupportedGameDataFormat),
                ..
            }
        )),
        "the advisory names the withheld data: {texts:?}"
    );
}

/// Wait for the advisory of a withheld codec frame. The reports before it
/// must name exactly `seq` of `from` as an `unsupported_format` gap.
async fn await_withheld_notice(client: &mut Client, from: PlayerId, seq: u64, context: &str) {
    let mut texts = Vec::new();
    client
        .await_message(context, |_, message| {
            texts.push(message.clone());
            matches!(
                message,
                ServerMessage::Error {
                    error_code: Some(ErrorCode::UnsupportedGameDataFormat),
                    ..
                }
            )
            .then_some(())
        })
        .await;
    assert_withheld(&texts, from, seq..=seq);
}

/// A codec payload with a recognizable last byte.
fn body(tag: u8) -> Vec<u8> {
    vec![0x28, 0xb5, 0x2f, 0xfd, tag]
}

// ---------------------------------------------------------------------------
// Barrier
// ---------------------------------------------------------------------------

#[tokio::test]
async fn later_joiner_waits_for_the_next_reset() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CBAR", "a").await;
    let mut b = join(addr, profile.clone(), "CBAR", "b").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);

    // A starts a stream for the members it knows.
    let basis = a.highest_index();
    a.send_reset(basis, &body(1)).await;
    a.send_follow_on(&body(2)).await;
    assert_eq!(
        b.next_broadcast("reset").await,
        stream_frame(a_index, 1, Some(basis), &body(1))
    );
    assert_eq!(
        b.next_broadcast("follow-on").await,
        stream_frame(a_index, 2, None, &body(2))
    );

    // C joins after the reset: its index is above the basis.
    let mut c = join(addr, profile.clone(), "CBAR", "c").await;
    let c_index = c.index_of(c.id);
    assert!(c_index > basis);
    let announced = a
        .await_message("PlayerJoined", |text, message| match message {
            ServerMessage::PlayerJoined { player } if player.id == c.id => {
                assert!(text.contains(r#""game_data_codecs":[0,1]"#), "{text}");
                assert!(
                    text.contains(r#""game_data_format":"message_pack""#),
                    "{text}"
                );
                Some(player.sender_index)
            }
            _ => None,
        })
        .await;
    assert_eq!(announced, Some(c_index));
    b.await_joins(1).await;

    // The old stream: B gets it, C does not.
    a.send_follow_on(&body(3)).await;
    assert_eq!(
        b.next_broadcast("old stream").await,
        stream_frame(a_index, 3, None, &body(3))
    );
    // A new reset that covers C, and what follows it.
    a.send_reset(c_index, &body(4)).await;
    a.send_follow_on(&body(5)).await;
    let (texts, wire) = c.until_binary("after the new reset").await;
    assert_withheld(&texts, a.id, 3..=3);
    assert_eq!(
        decode_broadcast(&wire, "new reset"),
        stream_frame(a_index, 4, Some(c_index), &body(4))
    );
    assert_eq!(
        c.next_broadcast("new stream").await,
        stream_frame(a_index, 5, None, &body(5))
    );
    for (seq, basis) in [(4u8, Some(c_index)), (5, None)] {
        assert_eq!(
            b.next_broadcast("new stream").await,
            stream_frame(a_index, u64::from(seq), basis, &body(seq))
        );
    }

    // A stateless codec frame needs no reset.
    c.send_codec(CompactCodecSection::new(GameDataCodec::Zstd), &body(6))
        .await;
    let frame = a.next_broadcast("zstd").await;
    assert_eq!(
        frame.codec,
        Some(CompactCodecSection::new(GameDataCodec::Zstd))
    );
    assert_eq!(frame.sender_index, c_index);

    let metrics = server.codec_metrics().await;
    assert_eq!(metrics.relayed(GameDataCodec::ZstdStream), 5);
    assert_eq!(metrics.relayed(GameDataCodec::Zstd), 1);
    assert_eq!(metrics.withheld(CodecWithholdReason::Barrier), 1);
    assert_eq!(metrics.withheld(CodecWithholdReason::Codec), 0);
    drop((a, b, c));
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Reconnect
// ---------------------------------------------------------------------------

async fn reconnect(addr: std::net::SocketAddr, old: Client) -> Client {
    let token = old.reconnection_token.clone().expect("reconnection token");
    let (id, room_id, profile) = (old.id, old.room_id, old.profile.clone());
    drop(old);
    let (mut ws, _, _) = authenticate(addr, &profile).await;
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
        reconnection_token: None,
        indexes: BTreeMap::new(),
    };
    let payload = client
        .await_message("Reconnected", |text, message| match message {
            ServerMessage::Reconnected(payload) => {
                assert!(text.contains("game_data_codecs"), "{text}");
                Some(payload.clone())
            }
            ServerMessage::ReconnectionFailed { reason, .. } => {
                panic!("reconnect failed: {reason}")
            }
            _ => None,
        })
        .await;
    for player in &payload.current_players {
        let index = player.sender_index.expect("the snapshot names every index");
        assert_eq!(
            player.game_data_codecs,
            Some(GameDataCodecSet::all()),
            "the snapshot names every codec profile"
        );
        client.indexes.insert(index, player.id);
    }
    client.reconnection_token = payload.reconnection_token.clone();
    client
}

/// Wait for both announcements of `member`'s reconnect, in either order: the
/// old seat's `PlayerLeft` and the `PlayerReconnected` with the new index. A
/// takeover can announce the reconnect before the old seat leaves.
/// A codec recipient reads the member's codec ids and format on
/// `PlayerReconnected.player` (docs/protocol.md, "Room indexes").
fn assert_reconnected_player(player: Option<&PlayerInfo>) {
    let player = player.expect("a codec recipient gets PlayerReconnected.player");
    assert_eq!(player.game_data_codecs, Some(GameDataCodecSet::all()));
    assert_eq!(player.game_data_format, Some(PACK));
}

async fn await_left_and_reconnected(client: &mut Client, member: PlayerId) -> u32 {
    let (mut left, mut reconnected) = (false, None);
    while !left || reconnected.is_none() {
        client
            .await_message(
                "PlayerLeft and PlayerReconnected",
                |_, message| match message {
                    ServerMessage::PlayerLeft { player_id, .. } if *player_id == member => {
                        left = true;
                        Some(())
                    }
                    ServerMessage::PlayerReconnected {
                        player_id,
                        sender_index,
                        player,
                        ..
                    } if *player_id == member => {
                        assert_reconnected_player(player.as_deref());
                        reconnected =
                            Some(sender_index.expect("PlayerReconnected names the index"));
                        Some(())
                    }
                    _ => None,
                },
            )
            .await;
    }
    reconnected.expect("the loop ends after PlayerReconnected")
}

async fn await_reconnected(client: &mut Client, member: PlayerId) -> u32 {
    client
        .await_message("PlayerReconnected", |_, message| match message {
            ServerMessage::PlayerReconnected {
                player_id,
                sender_index,
                player,
                ..
            } if *player_id == member => {
                assert_reconnected_player(player.as_deref());
                *sender_index
            }
            _ => None,
        })
        .await
}

#[tokio::test]
async fn reconnect_starts_a_new_incarnation_on_both_sides() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CREC", "a").await;
    let b = join(addr, profile.clone(), "CREC", "b").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);
    let b_id = b.id;

    // A recipient that reconnects is a new member above the old basis.
    let basis = a.highest_index();
    a.send_reset(basis, &body(1)).await;
    let mut b = b;
    assert_eq!(
        b.next_broadcast("reset").await,
        stream_frame(a_index, 1, Some(basis), &body(1))
    );
    let mut b = reconnect(addr, b).await;
    let new_b = await_left_and_reconnected(&mut a, b_id).await;
    assert!(new_b > basis, "a reconnect takes a new index");
    assert_eq!(b.index_of(b_id), new_b);

    a.send_follow_on(&body(2)).await;
    a.send_reset(new_b, &body(3)).await;
    let (texts, wire) = b.until_binary("after the reconnect").await;
    assert_withheld(&texts, a.id, 2..=2);
    assert_eq!(
        decode_broadcast(&wire, "reset for the reconnect"),
        stream_frame(a_index, 3, Some(new_b), &body(3))
    );

    // A sender that reconnects has no stream: its first stateful frame must
    // be a reset.
    let mut a = reconnect(addr, a).await;
    let new_a = await_reconnected(&mut b, a.id).await;
    a.send_follow_on(&body(4)).await;
    let (message, code) = a.next_error("follow-on after a reconnect").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput), "{message}");
    assert!(message.contains("reset"), "{message}");
    let basis = a.highest_index();
    assert_eq!(basis, new_a, "the reconnect took the highest index");
    a.send_reset(basis, &body(5)).await;
    assert_eq!(
        b.next_broadcast("reset after the sender's reconnect").await,
        stream_frame(new_a, 1, Some(basis), &body(5))
    );
    drop((a, b));
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Capability and format filtering
// ---------------------------------------------------------------------------

/// The first game-data frame and its `seq`, if the frame has one. Withheld
/// codec frames before it are reported, never delivered.
async fn first_game_data_seq(
    client: &mut Client,
    context: &str,
) -> (Option<u64>, Vec<ServerMessage>) {
    let mut texts = Vec::new();
    loop {
        match next_frame(&mut client.ws, context).await {
            Frame::Binary(wire) => {
                let seq = if client.profile.compact {
                    let frame = decode_broadcast(&wire, context);
                    assert_eq!(frame.codec, None, "{context}: a codec frame leaked");
                    frame.seq
                } else {
                    decode_v3_binary_game_data(&wire)
                        .expect("v3 binary game data")
                        .seq
                };
                return (Some(seq), texts);
            }
            frame @ Frame::Text(_) => match frame.message().expect("text message") {
                ServerMessage::GameData { seq, data, .. } => {
                    assert_eq!(data, serde_json::json!({"x": 1}), "{context}");
                    return (seq, texts);
                }
                other => texts.push(other),
            },
        }
    }
}

#[tokio::test]
async fn codec_frames_reach_only_codec_recipients_of_their_format() {
    let server = start(true).await;
    let addr = server.addr();
    let json = GameDataEncoding::Json;
    let mut sender = join(addr, Profile::codec(PACK, ALL_CODECS), "CFLT", "sender").await;
    let mut withheld = Vec::new();
    for (name, profile, reason) in [
        (
            "v2",
            Profile::new(2, json, false),
            CodecWithholdReason::Codec,
        ),
        (
            "v3 json",
            Profile::new(3, json, false),
            CodecWithholdReason::Codec,
        ),
        (
            "v3 binary map",
            Profile::new(3, PACK, false),
            CodecWithholdReason::Codec,
        ),
        (
            "compact",
            Profile::new(3, PACK, true),
            CodecWithholdReason::Codec,
        ),
        (
            "stream only",
            Profile::codec(PACK, &[1]),
            CodecWithholdReason::Codec,
        ),
        (
            "codec json",
            Profile::codec(json, ALL_CODECS),
            CodecWithholdReason::Format,
        ),
    ] {
        withheld.push((name, join(addr, profile, "CFLT", name).await, reason));
    }
    let mut receiver = join(addr, Profile::codec(PACK, ALL_CODECS), "CFLT", "receiver").await;
    sender.await_joins(withheld.len() + 1).await;
    let sender_index = sender.index_of(sender.id);

    sender
        .send_codec(CompactCodecSection::new(GameDataCodec::Zstd), &body(1))
        .await;
    send_compact(
        &mut sender.ws,
        CompactClientFrame::Broadcast {
            encoding: PACK,
            delivery: CompactDelivery::Reliable,
            codec: None,
            payload: &MESSAGE_PACK_X1,
        },
    )
    .await;

    let first = receiver.next_broadcast("codec receiver").await;
    assert_eq!(
        first,
        Broadcast {
            encoding: PACK,
            delivery: CompactDelivery::Reliable,
            sender_index,
            seq: 1,
            codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
            payload: body(1),
        }
    );
    let plain = receiver.next_broadcast("codec receiver, plain").await;
    assert_eq!(
        (plain.encoding, plain.delivery, plain.seq, plain.codec),
        (PACK, CompactDelivery::Reliable, 2, None)
    );

    for (name, client, _) in &mut withheld {
        let (seq, texts) = first_game_data_seq(client, name).await;
        if client.profile.version >= 3 {
            assert_eq!(seq, Some(2), "{name}: the codec frame was withheld");
            assert_withheld(&texts, sender.id, 1..=1);
        } else {
            // A v2 recipient has no seq and no report: only the advisory.
            assert!(
                texts.iter().any(|message| matches!(
                    message,
                    ServerMessage::Error {
                        error_code: Some(ErrorCode::UnsupportedGameDataFormat),
                        ..
                    }
                )),
                "{name}: {texts:?}"
            );
        }
    }

    let metrics = server.codec_metrics().await;
    assert_eq!(metrics.relayed(GameDataCodec::Zstd), 1);
    assert_eq!(metrics.withheld(CodecWithholdReason::Codec), 5);
    assert_eq!(metrics.withheld(CodecWithholdReason::Format), 1);
    assert_eq!(metrics.withheld(CodecWithholdReason::Barrier), 0);
    drop((sender, receiver, withheld));
    server.shutdown().await;
}

/// #2050: the batch bit of the codec byte reaches the recipient unchanged on
/// a stateless frame, a stream reset and a stream follow-on. The server
/// re-writes the codec byte from the parsed section, so a lost bit shows here.
#[tokio::test]
async fn the_batch_bit_reaches_the_recipient() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CBAT", "a").await;
    let mut b = join(addr, profile, "CBAT", "b").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);
    let basis = a.highest_index();

    let sections = [
        CompactCodecSection::new(GameDataCodec::Zstd).batched(),
        CompactCodecSection::reset(GameDataCodec::ZstdStream, basis).batched(),
        CompactCodecSection::new(GameDataCodec::ZstdStream).batched(),
        CompactCodecSection::new(GameDataCodec::ZstdStream),
    ];
    for (tag, section) in (1u8..).zip(sections) {
        a.send_codec(section, &body(tag)).await;
        assert_eq!(
            b.next_broadcast("batched frame").await,
            Broadcast {
                encoding: PACK,
                delivery: CompactDelivery::Reliable,
                sender_index: a_index,
                seq: u64::from(tag),
                codec: Some(section),
                payload: body(tag),
            },
            "frame {tag}"
        );
    }
    drop((a, b));
    server.shutdown().await;
}

/// The advertised `game_data_limits` entry bounds the codec body alone: a
/// body exactly at the entry is relayed, with the compact header on top of
/// it, and one byte more is refused with `MESSAGE_TOO_LARGE`. The test
/// server configures no per-encoding cap, so the entry is
/// `security.max_message_size` (`codecs_need_the_switch_the_request_and_known_ids`
/// pins that).
#[tokio::test]
async fn a_codec_body_at_the_advertised_limit_is_relayed() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CLIM", "a").await;
    let mut b = join(addr, profile, "CLIM", "b").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);
    let limit = test_server_config().max_message_size;
    let section = CompactCodecSection::reset(GameDataCodec::ZstdStream, a.highest_index());

    let at_limit = vec![0x5a_u8; limit];
    a.send_codec(section, &at_limit).await;
    assert_eq!(
        b.next_broadcast("body at the limit").await,
        Broadcast {
            encoding: PACK,
            delivery: CompactDelivery::Reliable,
            sender_index: a_index,
            seq: 1,
            codec: Some(section),
            payload: at_limit,
        },
    );

    a.send_codec(section, &vec![0x5a_u8; limit + 1]).await;
    let (message, code) = a.next_error("body above the limit").await;
    assert_eq!(code, Some(ErrorCode::MessageTooLarge), "{message}");
    b.assert_quiet("refused body").await;
    drop((a, b));
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Spectators
// ---------------------------------------------------------------------------

#[tokio::test]
async fn codec_spectator_takes_a_room_index_and_waits_for_a_reset() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CSPC", "a").await;
    let mut plain = join(addr, Profile::new(3, PACK, true), "CSPC", "plain").await;
    a.await_joins(1).await;
    let a_index = a.index_of(a.id);
    let basis = a.highest_index();
    a.send_reset(basis, &body(1)).await;
    await_withheld_notice(&mut plain, a.id, 1, "plain member").await;

    let mut s = spectate(addr, profile.clone(), "CSPC", "s").await;
    let s_index = a
        .await_message("NewSpectatorJoined", |text, message| match message {
            ServerMessage::NewSpectatorJoined { spectator, .. } => {
                assert!(text.contains(r#""game_data_codecs":[0,1]"#), "{text}");
                Some(
                    spectator
                        .sender_index
                        .expect("a codec member reads the index"),
                )
            }
            _ => None,
        })
        .await;
    assert!(
        s_index > basis,
        "the spectator index is above the old basis"
    );
    plain
        .await_message("NewSpectatorJoined", |text, message| {
            matches!(message, ServerMessage::NewSpectatorJoined { .. }).then(|| {
                assert!(!text.contains("sender_index"), "{text}");
                assert!(!text.contains("game_data_codecs"), "{text}");
            })
        })
        .await;
    assert_eq!(s.index_of(a.id), a_index);

    a.send_follow_on(&body(2)).await;
    a.send_reset(s_index, &body(3)).await;
    let (texts, wire) = s.until_binary("spectator").await;
    assert_withheld(&texts, a.id, 2..=2);
    assert_eq!(
        decode_broadcast(&wire, "spectator reset"),
        stream_frame(a_index, 3, Some(s_index), &body(3))
    );

    // A spectator can ask a sender for a reset.
    send_text(
        &mut s.ws,
        &ClientMessage::GameDataCodecResync {
            sender_index: a_index,
        },
    )
    .await;
    let by = a
        .await_message("resync", |_, message| match message {
            ServerMessage::GameDataCodecResyncRequested { by } => Some(*by),
            _ => None,
        })
        .await;
    assert_eq!(by, s_index);

    // A later non-codec spectator's snapshot lists `s` without its room
    // index or codec profile: the stored spectator row never carries them.
    for (name, profile) in [
        ("compact-s", Profile::new(3, PACK, true)),
        ("json-s", Profile::new(3, GameDataEncoding::Json, false)),
    ] {
        let (mut ws, _, _) = authenticate(addr, &profile).await;
        send_text(
            &mut ws,
            &ClientMessage::JoinAsSpectator {
                game_name: "codec_e2e".into(),
                room_code: "CSPC".into(),
                spectator_name: name.into(),
                password: None,
            },
        )
        .await;
        loop {
            let frame = next_frame(&mut ws, name).await;
            let Frame::Text(text) = &frame else {
                panic!("{name}: binary frame before SpectatorJoined");
            };
            let message = frame.message();
            if let Some(ServerMessage::SpectatorJoinFailed { .. }) = &message {
                panic!("{name}: {text}");
            }
            if let Some(ServerMessage::SpectatorJoined(joined)) = message {
                assert!(!text.contains("game_data_codecs"), "{name}: {text}");
                let listed = joined
                    .current_spectators
                    .iter()
                    .find(|spectator| spectator.id == s.id)
                    .unwrap_or_else(|| panic!("{name}: the snapshot lists s: {text}"));
                assert_eq!(listed.sender_index, None, "{name}");
                assert_eq!(listed.game_data_format, None, "{name}");
                break;
            }
        }
    }
    drop((a, plain, s));
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Resync
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resync_is_routed_by_index_and_rate_limited() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CRSY", "a").await;
    let mut b = join(addr, profile.clone(), "CRSY", "b").await;
    let mut c = join(addr, profile.clone(), "CRSY", "c").await;
    let mut plain = join(addr, Profile::new(3, PACK, true), "CRSY", "plain").await;
    let mut z = join(addr, Profile::codec(PACK, &[0]), "CRSY", "zstd").await;
    a.await_joins(4).await;
    b.await_joins(3).await;
    c.await_joins(2).await;
    plain.await_joins(1).await;
    let mut s = spectate(addr, profile.clone(), "CRSY", "s").await;
    let s_index = a
        .await_message("NewSpectatorJoined", |_, message| match message {
            ServerMessage::NewSpectatorJoined { spectator, .. } => spectator.sender_index,
            _ => None,
        })
        .await;
    for member in [&mut b, &mut c, &mut plain, &mut z] {
        member
            .await_message("NewSpectatorJoined", |_, message| {
                matches!(message, ServerMessage::NewSpectatorJoined { .. }).then_some(())
            })
            .await;
    }
    let (a_index, b_index, c_index) = (a.index_of(a.id), a.index_of(b.id), a.index_of(c.id));
    let resync = |sender_index| ClientMessage::GameDataCodecResync { sender_index };

    // B asks A twice in one second: A gets one request.
    send_text(&mut b.ws, &resync(a_index)).await;
    send_text(&mut b.ws, &resync(a_index)).await;
    // C asks A too, and B asks C: the limit is per requester and sender.
    send_text(&mut c.ws, &resync(a_index)).await;
    send_text(&mut b.ws, &resync(c_index)).await;
    // Unknown index, self, a member without codecs, a member without
    // `zstd_stream`, and a spectator: none can reset a stream, so dropped.
    send_text(&mut b.ws, &resync(9_999)).await;
    send_text(&mut b.ws, &resync(b_index)).await;
    send_text(&mut b.ws, &resync(a.index_of(plain.id))).await;
    send_text(&mut b.ws, &resync(a.index_of(z.id))).await;
    send_text(&mut b.ws, &resync(s_index)).await;
    let mut requested = Vec::new();
    for _ in 0..2 {
        requested.push(
            a.await_message("resync", |_, message| match message {
                ServerMessage::GameDataCodecResyncRequested { by } => Some(*by),
                _ => None,
            })
            .await,
        );
    }
    requested.sort_unstable();
    assert_eq!(requested, vec![b_index, c_index]);
    let by = c
        .await_message("resync to c", |_, message| match message {
            ServerMessage::GameDataCodecResyncRequested { by } => Some(*by),
            _ => None,
        })
        .await;
    assert_eq!(by, b_index, "one requester reaches a second sender");
    a.assert_quiet("one request per requester and sender").await;
    c.assert_quiet("one request from b").await;
    b.assert_quiet("dropped requests get no reply").await;
    plain
        .assert_quiet("a member without codecs gets no request")
        .await;
    z.assert_quiet("a member without zstd_stream gets no request")
        .await;
    s.assert_quiet("a spectator gets no request").await;

    // A connection without codecs is refused.
    send_text(&mut plain.ws, &resync(a_index)).await;
    let (message, code) = plain.next_error("resync without codecs").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput), "{message}");

    // After the interval, the next request goes through.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    send_text(&mut b.ws, &resync(a_index)).await;
    let by = a
        .await_message("resync after the interval", |_, message| match message {
            ServerMessage::GameDataCodecResyncRequested { by } => Some(*by),
            _ => None,
        })
        .await;
    assert_eq!(by, b_index);

    let metrics = server.codec_metrics().await;
    assert_eq!(metrics.resync(CodecResyncOutcome::Relayed), 4);
    assert_eq!(metrics.resync(CodecResyncOutcome::RateLimited), 1);
    assert_eq!(metrics.resync(CodecResyncOutcome::Dropped), 5);
    drop((a, b, c, plain, z, s));
    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Refusals and negotiation
// ---------------------------------------------------------------------------

/// The base protocol's refusal of header bit 7.
const RESERVED_BIT_REFUSAL: &str =
    "Invalid compact game data frame: compact frame header has the reserved bit set";

#[tokio::test]
async fn codec_frames_are_refused_with_invalid_input() {
    let server = start(true).await;
    let addr = server.addr();
    let profile = Profile::codec(PACK, ALL_CODECS);
    let mut a = join(addr, profile.clone(), "CREF", "a").await;
    let mut b = join(addr, profile.clone(), "CREF", "b").await;
    let mut zstd_only = join(addr, Profile::codec(PACK, &[0]), "CREF", "zstd").await;
    let mut plain = join(addr, Profile::new(3, PACK, true), "CREF", "plain").await;
    a.await_joins(3).await;
    let highest = a.highest_index();

    // Without the capability: the base refusal, whatever follows the header.
    for wire in [vec![0x84, 0x00, 0x01], vec![0x84], vec![0x84, 0x40]] {
        send_raw(&mut plain.ws, wire).await;
        let (message, code) = plain.next_error("no capability").await;
        assert_eq!(code, Some(ErrorCode::InvalidInput));
        assert_eq!(message, RESERVED_BIT_REFUSAL);
    }
    // A codec that the connection did not negotiate.
    zstd_only.send_reset(highest, &body(1)).await;
    let (message, code) = zstd_only.next_error("not negotiated").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput));
    assert!(message.contains("zstd_stream"), "{message}");

    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("stream not started", vec![0x84, 0x20, 0x01], "reset"),
        (
            "basis above the highest index",
            {
                let mut wire = vec![0x84, 0x30];
                let mut basis = highest + 1;
                while basis >= 0x80 {
                    wire.push(u8::try_from(basis & 0x7f).expect("seven bits") | 0x80);
                    basis >>= 7;
                }
                wire.push(u8::try_from(basis).expect("below 0x80"));
                wire.push(0x01);
                wire
            },
            "highest issued index",
        ),
        (
            "reserved codec id 2",
            vec![0x84, 0x40, 0x01],
            "codec id 2 is reserved",
        ),
        ("reserved bits", vec![0x84, 0x01, 0x01], "reserved bit"),
        (
            "stateful latest",
            vec![0x85, 0x07, 0x20, 0x01],
            "reliable broadcast",
        ),
        ("reset of zstd", vec![0x84, 0x10, 0x05, 0x01], "stateless"),
        (
            "encoding mismatch",
            vec![0x80, 0x00, 0x01],
            "does not match",
        ),
    ];
    for (name, wire, expected) in cases {
        send_raw(&mut a.ws, wire).await;
        let (message, code) = a.next_error(name).await;
        assert_eq!(code, Some(ErrorCode::InvalidInput), "{name}: {message}");
        assert!(message.contains(expected), "{name}: {message}");
    }

    // Any refused codec frame ends the stream.
    a.send_reset(highest, &body(2)).await;
    let a_index = a.index_of(a.id);
    assert_eq!(
        b.next_broadcast("valid reset").await,
        stream_frame(a_index, 1, Some(highest), &body(2))
    );
    send_raw(&mut a.ws, vec![0x84, 0x40, 0x01]).await;
    let (_, code) = a.next_error("refused frame").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput));
    a.send_follow_on(&body(3)).await;
    let (message, code) = a.next_error("follow-on after a refusal").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput));
    assert!(message.contains("reset"), "{message}");

    // An addressed codec frame needs a target that negotiated its codec.
    let plain_index = a.index_of(plain.id);
    send_compact(
        &mut a.ws,
        CompactClientFrame::Addressed {
            encoding: PACK,
            target_index: plain_index,
            codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
            payload: &body(4),
        },
    )
    .await;
    let (message, code) = a.next_error("addressed codec target").await;
    assert_eq!(code, Some(ErrorCode::InvalidInput), "{message}");
    b.assert_quiet("refused frames reach no one").await;
    // The plain member gets only the notice of the one valid reset.
    await_withheld_notice(&mut plain, a.id, 1, "plain member").await;
    plain.assert_quiet("refused frames reach no one").await;
    drop((a, b, zstd_only, plain));
    server.shutdown().await;
}

#[tokio::test]
async fn codecs_need_the_switch_the_request_and_known_ids() {
    for (enable, request, ids, expected) in [
        (false, true, Some(vec![0, 1]), None),
        // The ids alone, without the capability token.
        (true, false, Some(vec![0, 1]), None),
        // The token alone, without an id list or with an empty one.
        (true, true, None, None),
        (true, true, Some(vec![]), None),
        (true, true, Some(vec![2, 3, 7]), None),
        (
            true,
            true,
            Some(vec![7, 1, 2, 0, 1]),
            Some(GameDataCodecSet::all()),
        ),
    ] {
        let server = start(enable).await;
        let mut profile = Profile::new(3, PACK, true);
        profile.codec_token = request;
        profile.codecs = ids.clone();
        let (mut ws, capabilities, text) = authenticate(server.addr(), &profile).await;
        let context = format!("enable={enable} request={request} ids={ids:?}");
        assert_eq!(
            capabilities
                .iter()
                .any(|capability| capability == GAME_DATA_CODECS_CAPABILITY),
            expected.is_some(),
            "{context}"
        );
        assert_eq!(
            text.contains("game_data_codecs"),
            expected.is_some(),
            "{context}: {text}"
        );
        if expected.is_some() {
            assert!(
                text.contains(r#""game_data_codecs":[0,1]"#),
                "{context}: {text}"
            );
        }
        // A codec connection learns the ceiling of every format, the frame
        // cap included; any other connection keeps the old shape (the test
        // server configures no per-encoding cap).
        let Ok(ServerMessage::ProtocolInfo(info)) = serde_json::from_str::<ServerMessage>(&text)
        else {
            panic!("{context}: expected ProtocolInfo, got {text}");
        };
        let frame_cap = test_server_config().max_message_size;
        let every_format: Vec<GameDataLimitPayload> = test_protocol_config()
            .supported_game_data_formats()
            .into_iter()
            .map(|encoding| GameDataLimitPayload {
                encoding,
                max_bytes: frame_cap,
            })
            .collect();
        assert_eq!(
            info.game_data_limits,
            expected.is_some().then_some(every_format),
            "{context}: {text}"
        );
        let closed = ws.close(None).await;
        assert!(closed.is_ok(), "{context}: {closed:?}");
        server.shutdown().await;
    }
}
