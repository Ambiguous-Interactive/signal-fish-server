use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::compact::{CompactCodecRelay, CompactCodecSection};
use super::delivery::{DeliveryClass, DeliveryReportPayload};
use super::error_codes::ErrorCode;
use super::room_state::LobbyState;
use super::types::{
    ConnectionInfo, GameDataEncoding, IceServer, PeerConnectionInfo, PlayerId, PlayerInfo,
    ProtocolInfoPayload, RateLimitInfo, RelayTransport, RoomId, RoomOperationId, SessionGeneration,
    SessionPlanPayload, SpectatorInfo, SpectatorStateChangeReason, Topology, Transport,
};

/// Serde boundary for client-authored room-operation identifiers.
///
/// JSON UUID parsers commonly accept compact, braced, URN, and uppercase
/// spellings. Correlation identifiers deliberately have one textual spelling
/// so logs, schemas, and exact echoed responses cannot disagree about the same
/// value. Binary formats retain `uuid`'s compact 16-byte representation.
mod canonical_room_operation_id {
    use serde::de::Error as _;

    use super::{Deserialize, Deserializer, RoomOperationId, Serialize, Serializer};

    pub(super) fn serialize<S>(value: &RoomOperationId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            serializer.serialize_str(&value.hyphenated().to_string())
        } else {
            value.serialize(serializer)
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<RoomOperationId, D::Error>
    where
        D: Deserializer<'de>,
    {
        if !deserializer.is_human_readable() {
            return RoomOperationId::deserialize(deserializer);
        }

        let encoded = String::deserialize(deserializer)?;
        let parsed = RoomOperationId::parse_str(&encoded).map_err(D::Error::custom)?;
        let canonical = parsed.hyphenated().to_string();
        if encoded != canonical {
            return Err(D::Error::custom(format_args!(
                "room operation id must use lowercase hyphenated UUID text; expected {canonical}"
            )));
        }
        Ok(parsed)
    }
}

/// Message types sent from client to server
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ClientMessage {
    /// Submit a public app ID (MUST be the first application message).
    /// The frozen `Authenticate` name does not imply a client credential.
    Authenticate {
        /// Public App ID (safe to embed in game builds, e.g., "mb_app_abc123...")
        app_id: String,
        /// Optional tenant credential (issue #517), minted and Ed25519-signed
        /// by the deployment's control plane; verified against the
        /// `security.connect_token.public_key` after the app-ID allowlist
        /// resolves. Absent keeps the public-app_id semantics, so released
        /// SDKs and self-hosted deployments are unaffected. Presented on a
        /// server without a configured key is refused (fail closed) with
        /// `CONNECT_TOKEN_INVALID`. Every verification failure reports that
        /// same code; the `error` text carries the reason and the token is
        /// never logged or echoed. Format:
        /// `sfct_v1.<base64url(payload)>.<base64url(signature)>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connect_token: Option<String>,
        /// SDK version for debugging and analytics
        #[serde(skip_serializing_if = "Option::is_none")]
        sdk_version: Option<String>,
        /// Platform information (e.g., "unity", "godot", "unreal")
        #[serde(skip_serializing_if = "Option::is_none")]
        platform: Option<String>,
        /// Preferred game data encoding (defaults to JSON text frames)
        #[serde(skip_serializing_if = "Option::is_none")]
        game_data_format: Option<GameDataEncoding>,
        /// Highest protocol version the client speaks.
        ///
        /// When absent, the endpoint default is used (`/v2/ws` => v2,
        /// `/v3/ws` => v3), then capped at the server maximum. A result below
        /// the server minimum is rejected rather than raised.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u16>,
        /// Data-path transports the client supports.
        ///
        /// Absent means a relay-only capability set, even if `/v3/ws` defaulted
        /// the omitted `protocol_version` to v3.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supported_transports: Option<Vec<Transport>>,
        /// Session topologies the client supports.
        ///
        /// Absent means a relay-only capability set, even if `/v3/ws` defaulted
        /// the omitted `protocol_version` to v3.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supported_topologies: Option<Vec<Topology>>,
        /// Additive protocol capabilities the client is prepared to use.
        ///
        /// A client must wait for the same token in
        /// `ProtocolInfo.capabilities` before changing its wire shape. That
        /// field also carries SDK compatibility capabilities; this reserved
        /// token is added only when explicitly requested and enabled. Unknown
        /// request tokens are ignored for forward compatibility.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_capabilities: Option<Vec<String>>,
        /// Codec ids that the client can encode and decode (#2057): 0 `zstd`,
        /// 1 `zstd_stream`. Read only when `requested_capabilities` has
        /// `game_data_codecs`. Unknown ids are ignored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        game_data_codecs: Option<Vec<u8>>,
    },
    /// Join or create a room for a specific game
    JoinRoom {
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        /// Reserved compatibility hint. The server currently ignores this
        /// field and relays game data over the authenticated WebSocket path.
        /// Omission and every accepted token have identical behavior.
        #[serde(default)]
        relay_transport: Option<RelayTransport>,
        /// Join password for password-protected rooms (issue #525).
        ///
        /// Required when the target room carries an authority-set password.
        /// A password presented to an open room is refused (issue #546): the
        /// join states the intent to enter a sealed room, and the room under
        /// that code was created by someone else. When the join creates the
        /// room, this password seals it from birth. Never logged by the
        /// server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        /// Collision-safe admission (issue #625). With `true`, a join naming
        /// an explicit `room_code` must resolve to an existing, visible room;
        /// an unknown code is refused `ROOM_NOT_FOUND` and never creates a
        /// room. Application room directories set this on routed joins, so a
        /// stale directory entry surfaces as a refusal the client can
        /// re-resolve instead of silently creating a duplicate room on the
        /// wrong home. Absent or `false` keeps the legacy contract: an
        /// unknown code creates the room. Requires `room_code`; `true`
        /// without one is refused `INVALID_INPUT`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join_only: Option<bool>,
    },
    /// Leave the current room
    LeaveRoom,
    /// Send game data to other players in the room.
    GameData {
        #[serde(deserialize_with = "super::relay_value::deserialize")]
        data: serde_json::Value,
        /// Protocol-v3 delivery policy. Omission preserves the reliable v2
        /// contract; `latest` requires `key`, while the other classes forbid it.
        #[serde(
            default,
            deserialize_with = "deserialize_present_optional",
            skip_serializing_if = "Option::is_none"
        )]
        class: Option<DeliveryClass>,
        /// Sender-defined coalescing key, present exactly for `class: latest`.
        #[serde(
            default,
            deserialize_with = "deserialize_present_optional",
            skip_serializing_if = "Option::is_none"
        )]
        key: Option<u32>,
    },
    /// Text game data whose payload is the JSON text that the client sent
    /// (#1929).
    ///
    /// The server makes it with the fast relay parse
    /// ([`crate::protocol::raw_relay`]) for a connection without token
    /// binding, and relays the payload bytes as received. It serializes
    /// exactly like [`ClientMessage::GameData`] and is never deserialized.
    #[doc(hidden)]
    #[serde(rename = "GameData", skip_deserializing)]
    GameDataRaw {
        data: Box<serde_json::value::RawValue>,
        /// As on [`ClientMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<DeliveryClass>,
        /// As on [`ClientMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<u32>,
    },
    /// Relay an opaque WebRTC signal to a specific peer in the same room (v3 only).
    ///
    /// The `signal` payload is never parsed by the server — it is forwarded
    /// verbatim. By convention it is matchbox-compatible, i.e. one of
    /// `{"Offer":"..."}`, `{"Answer":"..."}`, or `{"IceCandidate":"..."}`.
    Signal {
        to: PlayerId,
        /// Generation copied from the sender's latest authoritative
        /// `SessionPlan`.
        generation: SessionGeneration,
        #[serde(deserialize_with = "super::relay_value::deserialize")]
        signal: serde_json::Value,
    },
    /// Request to become or connect to authoritative server
    AuthorityRequest { become_authority: bool },
    /// Toggle this player's readiness in the lobby.
    ///
    /// Readiness can be toggled at any time while the room is open (not yet
    /// `Finalized`); the room need not be full. The server broadcasts
    /// `LobbyStateChanged` after each toggle, with `all_ready` set once every
    /// *current* player is ready. Readiness alone no longer starts the game — an
    /// explicit [`ClientMessage::StartGame`] is required (see its docs).
    PlayerReady,
    /// Explicitly start the game, finalizing the lobby with its *current*
    /// members (`max_players` is a ceiling, not a required count).
    ///
    /// Accepted only when **every current player is ready** (`all_ready`). The
    /// sender must be permitted to start: if the room has a designated authority
    /// player, only that authority may start; if no authority is set, **any**
    /// player in the room may start. On success the server transitions the room
    /// to `Finalized` and broadcasts `GameStarting`. Every negotiated-v3 member
    /// then receives a per-recipient `SessionPlan`, including an explicit
    /// `relay`/`relay` plan with no peers when the room stays on the floor. A
    /// room with a single ready player may start (solo is allowed).
    StartGame,
    /// Provide legacy, self-declared v2/back-compat connection metadata.
    ///
    /// Stored for `GameStarting.peer_connections[*].connection_info`. A usable
    /// Direct endpoint may make an otherwise capability-compatible v3
    /// `host + direct` plan executable and is then repeated in `SessionPlan`;
    /// it does not negotiate capability or prove P2P reachability.
    ProvideConnectionInfo { connection_info: ConnectionInfo },
    /// Heartbeat to maintain connection
    Ping,
    /// Reconnect to a room after disconnection
    Reconnect {
        player_id: PlayerId,
        room_id: RoomId,
        /// Authentication token generated on initial join
        auth_token: String,
    },
    /// Join a room as a spectator (read-only observer)
    JoinAsSpectator {
        game_name: String,
        room_code: String,
        spectator_name: String,
        /// Join password for password-protected rooms (issue #525). Required
        /// when the room carries an authority-set password. A password
        /// presented to an open room is refused (issue #546). Never logged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    /// Leave spectator mode
    LeaveSpectator,
    /// A room-membership operation carrying an opaque client-generated id.
    ///
    /// This envelope is accepted only after negotiating the
    /// `room_operation_ids` capability. Legacy command variants remain
    /// byte-identical for Server 0.4/0.7 compatibility.
    RoomOperation {
        #[serde(with = "canonical_room_operation_id")]
        operation_id: RoomOperationId,
        operation: Box<RoomOperationRequest>,
    },
    /// Report this client's current data-path transport state to the server (v3 only).
    /// Lets the server distinguish P2P-connected peers from relay-fallback peers
    /// (drives metrics and, in future, targeted relay for stuck peers). Purely
    /// informational — the relay floor never closes regardless of what is reported.
    TransportStatus {
        transport: Transport,
        connected: bool,
    },
    /// Ask the sender with this index to reset its codec stream (#2057).
    ///
    /// A recipient that cannot decode a stateful codec frame drops that
    /// sender's stateful frames until the next reset frame and sends this
    /// message. The server relays it to the sender as
    /// [`ServerMessage::GameDataCodecResyncRequested`], at most once per
    /// requester, sender and second. Needs `game_data_codecs`.
    GameDataCodecResync { sender_index: u32 },
}

impl ClientMessage {
    /// The wire `type` tag of this message.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Authenticate { .. } => "Authenticate",
            Self::JoinRoom { .. } => "JoinRoom",
            Self::LeaveRoom => "LeaveRoom",
            Self::GameData { .. } | Self::GameDataRaw { .. } => "GameData",
            Self::Signal { .. } => "Signal",
            Self::AuthorityRequest { .. } => "AuthorityRequest",
            Self::PlayerReady => "PlayerReady",
            Self::StartGame => "StartGame",
            Self::ProvideConnectionInfo { .. } => "ProvideConnectionInfo",
            Self::Ping => "Ping",
            Self::Reconnect { .. } => "Reconnect",
            Self::JoinAsSpectator { .. } => "JoinAsSpectator",
            Self::LeaveSpectator => "LeaveSpectator",
            Self::RoomOperation { .. } => "RoomOperation",
            Self::TransportStatus { .. } => "TransportStatus",
            Self::GameDataCodecResync { .. } => "GameDataCodecResync",
        }
    }
}

// Debug omits command bodies, which can carry credentials. Serde retains the wire fields.
impl std::fmt::Debug for ClientMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct(self.type_name());
        match self {
            Self::Authenticate {
                app_id,
                protocol_version,
                ..
            } => {
                debug
                    .field("app_id", app_id)
                    .field("protocol_version", protocol_version);
            }
            Self::Reconnect {
                player_id, room_id, ..
            } => {
                debug
                    .field("player_id", player_id)
                    .field("room_id", room_id);
            }
            Self::RoomOperation {
                operation_id,
                operation,
            } => {
                debug
                    .field("operation_id", operation_id)
                    .field("operation", operation);
            }
            Self::AuthorityRequest { become_authority } => {
                debug.field("become_authority", become_authority);
            }
            Self::TransportStatus {
                transport,
                connected,
            } => {
                debug
                    .field("transport", transport)
                    .field("connected", connected);
            }
            _ => {}
        }
        debug.finish_non_exhaustive()
    }
}

/// A correlated room-membership command.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum RoomOperationRequest {
    JoinRoom {
        game_name: String,
        room_code: Option<String>,
        player_name: String,
        max_players: Option<u8>,
        supports_authority: Option<bool>,
        /// Reserved compatibility hint. The server currently ignores this
        /// field and relays game data over the authenticated WebSocket path.
        /// Omission and every accepted token have identical behavior.
        #[serde(default)]
        relay_transport: Option<RelayTransport>,
        /// Join password for password-protected rooms (issue #525). See
        /// [`ClientMessage::JoinRoom`]: a password presented to an open room
        /// is refused (issue #546).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        /// Collision-safe admission (issue #625). See
        /// [`ClientMessage::JoinRoom`]: with `true` an unknown code is
        /// refused `ROOM_NOT_FOUND` and never creates a room.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join_only: Option<bool>,
    },
    LeaveRoom,
    Reconnect {
        player_id: PlayerId,
        room_id: RoomId,
        auth_token: String,
    },
    JoinAsSpectator {
        game_name: String,
        room_code: String,
        spectator_name: String,
        /// Join password for password-protected rooms (issue #525). See
        /// [`ClientMessage::JoinAsSpectator`]: a password presented to an
        /// open room is refused (issue #546).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    LeaveSpectator,
    /// Authority-only: remove a seated player from the room (v3 only).
    ///
    /// Only the room's designated authority may kick. The target must be a
    /// current seated member — or hold this room's pending reconnection
    /// record — and cannot be the sender. The server removes the seat (a
    /// pending record is tombstoned instead), broadcasts the usual
    /// `PlayerLeft` roster delta to the remaining members when a seat was
    /// removed, closes the target's connection with private close code
    /// `4007` (`kicked`) unless the target is live in another room, and
    /// never arms reconnection for a kicked seat.
    /// The requester receives [`RoomOperationResult::PlayerKicked`] on
    /// success.
    KickPlayer {
        /// Seated player to remove — or the holder of this room's pending
        /// reconnection record. Must not be the sender.
        player_id: PlayerId,
    },
    /// Authority-only: replace the room code with a freshly generated one
    /// (v3 only).
    ///
    /// Only the room's designated authority may rotate the code. The old code
    /// stops resolving to this room immediately; joins that name it behave
    /// like any unknown code: join-creates-room may open a fresh, unrelated
    /// room under it, while a `join_only` join is refused `ROOM_NOT_FOUND`
    /// (issue #625). Existing members stay connected and reconnection
    /// tokens are unaffected; the success response
    /// ([`RoomOperationResult::RoomCodeRegenerated`]) carries the new code,
    /// which the authority distributes to future invitees.
    RegenerateRoomCode,
    /// Authority-only: set or clear the room's join password (v3 only).
    ///
    /// `Some(password)` seals the room: every later seated or spectator join
    /// must present the same password or is refused with
    /// `PASSWORD_REQUIRED` (the server never distinguishes a missing from a
    /// mismatched password). `None` reopens the room. Current members and
    /// their reconnection tokens are unaffected. The password is stored only
    /// as a salted hash and is never logged or echoed.
    SetRoomAccess {
        /// `None` opens the room; a non-empty value (max 256 bytes) sets the
        /// join password.
        password: Option<String>,
    },
    /// Authority-only: ban a seated member — or this room's pending-record
    /// holder — from the room (v3 only).
    ///
    /// The target is removed exactly as by [`RoomOperationRequest::KickPlayer`]
    /// (close code `4007` unless the target is live in another room, no
    /// reconnection) and additionally recorded in the
    /// room's in-memory ban list: while this room lives, the banned player id
    /// cannot rejoin it as a player or spectator (`BANNED`). The ban is
    /// room-scoped and dies with the room.
    BanPlayer {
        /// Seated player to ban — or the holder of this room's pending
        /// reconnection record. Must not be the sender.
        player_id: PlayerId,
    },
    /// Authority-only: lift a room ban (v3 only). The named player may join
    /// the room again. Idempotent: unbanning an id that is not banned
    /// succeeds.
    UnbanPlayer {
        /// Player id whose ban should be lifted.
        player_id: PlayerId,
    },
    /// Authority-only: hand the authority role to a seated member (v3
    /// only).
    ///
    /// Only the room's designated authority may transfer, the target must be
    /// a seated member other than the sender, and the room must be an
    /// authority room. Every member receives the usual `AuthorityChanged`
    /// broadcast (personalized `you_are_authority` per recipient); the
    /// sender receives [`RoomOperationResult::AuthorityTransferred`] and
    /// loses the ability to start the game or moderate the room.
    TransferAuthority {
        /// Seated member that becomes the room's authority.
        player_id: PlayerId,
    },
    /// Promote a finalized relay-floor room to a fresh Mesh + WebRTC generation
    /// (v3 only, issue #1889).
    ///
    /// The room must still be finalized, the sender must be a routed seated
    /// member, and every current routed seat must have negotiated v3, Mesh, and
    /// WebRTC. The server keeps the room id, code, authority, and player
    /// identities unchanged. It publishes one fresh per-recipient
    /// [`ServerMessage::SessionPlan`] generation with reciprocal offerers and
    /// stores the Mesh plan as the room's sticky decision. Relay delivery stays
    /// available throughout negotiation. A refusal leaves the relay session
    /// unchanged and returns [`RoomOperationResult::OperationFailed`].
    PromoteToMesh,
}

// Debug omits command bodies, which can carry credentials. Serde retains the wire fields.
impl std::fmt::Debug for RoomOperationRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::JoinRoom { .. } => "JoinRoom",
            Self::LeaveRoom => "LeaveRoom",
            Self::Reconnect { .. } => "Reconnect",
            Self::JoinAsSpectator { .. } => "JoinAsSpectator",
            Self::LeaveSpectator => "LeaveSpectator",
            Self::KickPlayer { .. } => "KickPlayer",
            Self::RegenerateRoomCode => "RegenerateRoomCode",
            Self::SetRoomAccess { .. } => "SetRoomAccess",
            Self::BanPlayer { .. } => "BanPlayer",
            Self::UnbanPlayer { .. } => "UnbanPlayer",
            Self::TransferAuthority { .. } => "TransferAuthority",
            Self::PromoteToMesh => "PromoteToMesh",
        };
        let mut debug = f.debug_struct(name);
        match self {
            Self::Reconnect {
                player_id, room_id, ..
            } => {
                debug
                    .field("player_id", player_id)
                    .field("room_id", room_id);
            }
            Self::KickPlayer { player_id }
            | Self::BanPlayer { player_id }
            | Self::UnbanPlayer { player_id }
            | Self::TransferAuthority { player_id } => {
                debug.field("player_id", player_id);
            }
            _ => {}
        }
        debug.finish_non_exhaustive()
    }
}

/// A terminal response to a correlated room-membership command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum RoomOperationResult {
    RoomJoined(Box<RoomJoinedPayload>),
    RoomJoinFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    RoomLeft,
    Reconnected(Box<ReconnectedPayload>),
    ReconnectionFailed {
        reason: String,
        error_code: ErrorCode,
    },
    SpectatorJoined(Box<SpectatorJoinedPayload>),
    SpectatorJoinFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    SpectatorLeft {
        #[serde(skip_serializing_if = "Option::is_none")]
        room_id: Option<RoomId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        room_code: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<SpectatorStateChangeReason>,
        #[serde(default)]
        current_spectators: Vec<SpectatorInfo>,
    },
    /// A correlated operation that could not produce its operation-specific
    /// success response. This is distinct from a top-level `Error`, which is
    /// never safe to attribute to any pending operation.
    OperationFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    /// The requested [`RoomOperationRequest::KickPlayer`] succeeded: the
    /// target seat was removed and its connection is being closed with close
    /// code `4007` (`kicked`). The remaining members receive the usual
    /// `PlayerLeft` roster delta.
    PlayerKicked {
        /// The removed player.
        player_id: PlayerId,
    },
    /// The requested [`RoomOperationRequest::RegenerateRoomCode`] succeeded.
    /// Distribute the new code to future invitees; the old code no longer
    /// resolves to this room.
    RoomCodeRegenerated {
        /// The fresh room code.
        room_code: String,
    },
    /// The requested [`RoomOperationRequest::SetRoomAccess`] succeeded.
    RoomAccessUpdated {
        /// Whether the room now requires a join password (`true`) or is open
        /// (`false`).
        requires_password: bool,
    },
    /// The requested [`RoomOperationRequest::BanPlayer`] succeeded: the
    /// target seat was removed (as by `PlayerKicked`) and the player id was
    /// recorded in the room's ban list for the room's remaining lifetime.
    PlayerBanned {
        /// The banned player.
        player_id: PlayerId,
    },
    /// The requested [`RoomOperationRequest::UnbanPlayer`] succeeded: the
    /// player may join the room again. Idempotent.
    PlayerUnbanned {
        /// The unbanned player.
        player_id: PlayerId,
    },
    /// The requested [`RoomOperationRequest::TransferAuthority`] succeeded:
    /// the named member now holds the authority role. All members received
    /// the usual `AuthorityChanged` broadcast.
    AuthorityTransferred {
        /// The member that now holds the authority role.
        player_id: PlayerId,
    },
    /// The requested [`RoomOperationRequest::PromoteToMesh`] succeeded.
    /// Every routed v3 member received a fresh Mesh + WebRTC `SessionPlan`
    /// with this generation. The relay floor remains available during and
    /// after negotiation.
    SessionPromoted {
        /// The fresh signaling generation shared by the published plans.
        generation: SessionGeneration,
    },
}

/// Payload for the RoomJoined server message.
/// Boxed in ServerMessage to reduce enum size.
#[derive(Clone, Serialize, Deserialize)]
pub struct RoomJoinedPayload {
    pub room_id: RoomId,
    pub room_code: String,
    pub player_id: PlayerId,
    pub game_name: String,
    pub max_players: u8,
    pub supports_authority: bool,
    pub current_players: Vec<PlayerInfo>,
    pub is_authority: bool,
    pub lobby_state: LobbyState,
    pub ready_players: Vec<PlayerId>,
    /// Deployment-defined legacy integration label.
    ///
    /// This is informational only: it neither selects nor proves the active
    /// physical transport. Use the negotiated `SessionPlan` or the
    /// authenticated WebSocket relay floor for executable routing.
    pub relay_type: String,
    /// List of spectators currently watching (if any)
    #[serde(default)]
    pub current_spectators: Vec<SpectatorInfo>,
    /// ICE (STUN/TURN) servers for early candidate gathering during the lobby
    /// wait (v3 only — the deferred "RoomJoined ICE pre-gather"
    /// refinement). Populated only under the pre-gather gate
    /// (`session.enable_ice_pregather` + WebRTC enabled + non-relay desired
    /// topology + non-finalized room + a v3 recipient that negotiated the
    /// WebRTC transport and whose negotiated topologies contain the game's
    /// desired topology); empty — and absent from the wire via
    /// `skip_serializing_if`, keeping the v2 JSON and MessagePack bytes
    /// identical — otherwise. The `SessionPlan` ICE list supersedes this one:
    /// clients should apply the most recent set, because pre-gather TURN
    /// credentials may expire during a long lobby and fresh ones always arrive
    /// in the `SessionPlan`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ice_servers: Vec<IceServer>,
    /// Reconnection token for THIS room, minted at join (v3+ recipients only;
    /// absent on the v2 wire via `skip_serializing_if`). Present the token in
    /// a later `Reconnect` after an unexpected disconnect. The token string
    /// is stable from join through the disconnect, but it only becomes
    /// claimable for `server.reconnection_window` seconds counted from the
    /// DISCONNECT — holding it early does not widen the window. Rotated on
    /// every join and on every successful reconnect (see
    /// `ReconnectedPayload::reconnection_token`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnection_token: Option<String>,
}

// Credentials and member connection metadata are intentionally absent from Debug.
impl std::fmt::Debug for RoomJoinedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomJoinedPayload")
            .field("room_id", &self.room_id)
            .field("player_id", &self.player_id)
            .field("max_players", &self.max_players)
            .field("is_authority", &self.is_authority)
            .field("lobby_state", &self.lobby_state)
            .field("player_count", &self.current_players.len())
            .field("spectator_count", &self.current_spectators.len())
            .finish_non_exhaustive()
    }
}

/// Payload for the Reconnected server message.
/// Boxed in ServerMessage to reduce enum size.
#[derive(Clone, Serialize, Deserialize)]
pub struct ReconnectedPayload {
    pub room_id: RoomId,
    pub room_code: String,
    pub player_id: PlayerId,
    pub game_name: String,
    pub max_players: u8,
    pub supports_authority: bool,
    pub current_players: Vec<PlayerInfo>,
    pub is_authority: bool,
    pub lobby_state: LobbyState,
    pub ready_players: Vec<PlayerId>,
    /// Deployment-defined legacy integration label.
    ///
    /// This is informational only: it neither selects nor proves the active
    /// physical transport. Use the negotiated `SessionPlan` or the
    /// authenticated WebSocket relay floor for executable routing.
    pub relay_type: String,
    /// List of spectators currently watching (if any)
    #[serde(default)]
    pub current_spectators: Vec<SpectatorInfo>,
    /// ICE (STUN/TURN) servers for early candidate gathering during the lobby
    /// wait (v3 only — the deferred "RoomJoined ICE pre-gather"
    /// refinement). Populated only under the pre-gather gate
    /// (`session.enable_ice_pregather` + WebRTC enabled + non-relay desired
    /// topology + non-finalized room + a v3 recipient that negotiated the
    /// WebRTC transport and whose negotiated topologies contain the game's
    /// desired topology); empty — and absent from the wire via
    /// `skip_serializing_if`, keeping the v2 JSON and MessagePack bytes
    /// identical — otherwise. The `SessionPlan` ICE list supersedes this one:
    /// clients should apply the most recent set, because pre-gather TURN
    /// credentials may expire during a long lobby and fresh ones always arrive
    /// in the `SessionPlan` (a reconnect into an active session gets its fresh
    /// ICE from the late-join `SessionPlan`, never from here).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ice_servers: Vec<IceServer>,
    /// Historical control events after the server's disconnect cursor, with
    /// own membership and superseded authority events removed. Optional history
    /// processing must precede snapshot replacement; older player metadata must
    /// not overwrite this payload's current state.
    pub missed_events: Vec<ServerMessage>,
    /// Ring retention and outbound size truncation for `missed_events` (v3+ only).
    /// Populated only for a
    /// recipient that negotiated protocol v3+; `None` — and absent from the
    /// wire via `skip_serializing_if`, keeping the v2 JSON and MessagePack
    /// bytes identical — otherwise. See [`ReplayStatus`] for the contract each
    /// value places on the client. Every status requires replacement from this
    /// payload's snapshot fields, after any optional history processing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplayStatus>,
    /// Authoritative per-sender relay baseline for this room (v3+ only).
    ///
    /// A reconnecting client never receives missed `GameData`; it resyncs from
    /// the room snapshot. These watermarks tell it the current `(epoch, seq)`
    /// tail for every current room member so any post-reconnect gap can be
    /// attributed to its own absence or replay truncation, not silent relay
    /// loss. Empty — and absent from the wire — for pre-v3 recipients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sender_watermarks: Vec<SenderWatermark>,
    /// Fresh (rotated) reconnection token for this room, replacing the one
    /// just used (v3+ recipients only; absent on the v2 wire via
    /// `skip_serializing_if`). Store it for the NEXT unexpected disconnect —
    /// the previous token was consumed by this reconnect and is no longer
    /// claimable. Same window semantics as
    /// `RoomJoinedPayload::reconnection_token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnection_token: Option<String>,
}

// Credentials and member connection metadata are intentionally absent from Debug.
impl std::fmt::Debug for ReconnectedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReconnectedPayload")
            .field("room_id", &self.room_id)
            .field("player_id", &self.player_id)
            .field("max_players", &self.max_players)
            .field("is_authority", &self.is_authority)
            .field("lobby_state", &self.lobby_state)
            .field("player_count", &self.current_players.len())
            .field("spectator_count", &self.current_spectators.len())
            .finish_non_exhaustive()
    }
}

/// A v3 reconnect baseline for one current room member's relayed game-data
/// stream.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct SenderWatermark {
    pub player_id: PlayerId,
    pub epoch: u32,
    pub seq: u64,
}

/// Retained history for `Reconnected.missed_events` (v3+ recipients only; the field
/// is absent on the v2 wire).
///
/// Only room-uniform control events (`PlayerJoined`, `PlayerLeft`,
/// `PlayerReconnected`, `NewSpectatorJoined`, `SpectatorDisconnected`,
/// `LobbyStateChanged`, `AuthorityChanged`) are ever replayed; GameData,
/// `Signal`, and the per-recipient `GameStarting` never are — reconnectors
/// resync from the `Reconnected` snapshot and, for started sessions, the
/// late-join `SessionPlan` flow.
/// The server removes own membership events and authority events that disagree
/// with the current authority after checking retention. The server-side cursor
/// does not acknowledge receipt of an old socket's unread events. Always replace
/// room state with the snapshot after any optional history processing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStatus {
    /// No event after the server's disconnect cursor was evicted or omitted
    /// for the outbound frame limit. Recipient
    /// filtering still applies; this is not a client-receipt guarantee.
    Complete,
    /// Events were evicted from the replay ring or older retained events were
    /// omitted for the outbound frame limit. `missed_events` is a suffix.
    /// Resync from the `Reconnected` snapshot fields.
    Truncated,
    /// Event replay is not active on this deployment (`event_buffer_size` 0);
    /// treat reconnection as a full resync from the snapshot.
    Unavailable,
}

/// Payload for the SpectatorJoined server message.
/// Boxed in ServerMessage to reduce enum size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpectatorJoinedPayload {
    pub room_id: RoomId,
    pub room_code: String,
    pub spectator_id: PlayerId,
    pub game_name: String,
    pub current_players: Vec<PlayerInfo>,
    pub current_spectators: Vec<SpectatorInfo>,
    pub lobby_state: LobbyState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<SpectatorStateChangeReason>,
}

/// Message types sent from server to client
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ServerMessage {
    /// Public app ID accepted (frozen legacy wire name).
    Authenticated {
        /// App name for confirmation
        app_name: String,
        /// Organization name (if any)
        #[serde(skip_serializing_if = "Option::is_none")]
        organization: Option<String>,
        /// Rate limits for this app
        rate_limits: RateLimitInfo,
    },
    /// SDK/protocol compatibility details advertised after the app-ID handshake.
    /// Boxed to keep rare negotiation metadata from enlarging every relayed
    /// game-data message.
    ProtocolInfo(Box<ProtocolInfoPayload>),
    /// App-ID handshake rejected (frozen legacy wire name).
    AuthenticationError {
        /// Error message
        error: String,
        /// Error code for programmatic handling
        error_code: ErrorCode,
    },
    /// Successfully joined a room (boxed to reduce enum size)
    RoomJoined(Box<RoomJoinedPayload>),
    /// Failed to join room
    RoomJoinFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    /// Successfully left room
    RoomLeft,
    /// Another player joined the room
    PlayerJoined { player: PlayerInfo },
    /// Another player left the room. Protocol-v3 recipients also receive the
    /// terminal relay watermark for the departed player's final incarnation;
    /// these fields are stripped from the frozen v2 wire representation.
    PlayerLeft {
        player_id: PlayerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_seq: Option<u64>,
    },
    /// Game data from another player
    GameData {
        from_player: PlayerId,
        data: serde_json::Value,
        /// Server-stamped relay sequence number (v3 only). Per-(sender, room),
        /// it starts at 1 and is strictly increasing within an `epoch`.
        /// Lossy delivery classes may create gaps on one continuing recipient;
        /// each such gap is legal only after an exact, causally prior
        /// [`ServerMessage::DeliveryReport`] range for the same sender and
        /// epoch. Aggregate counters and supplemental `Error` frames are not
        /// gap authorization. A loud close instead terminates this physical
        /// connection's observable stream.
        ///
        /// The counter restarts at 1 in a new incarnation, identified directly
        /// by the accompanying `epoch`. Stamped at relay time in
        /// `server::game_data`; stripped per recipient in `websocket::sending`
        /// for pre-v3 recipients, keeping their bytes byte-identical.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        /// Server-tracked incarnation epoch (v3 only), stamped beside `seq`. It
        /// increments once per `(sender, room)` incarnation — a join-after-leave
        /// or a reconnect — and `seq` restarts at 1 within each epoch, so
        /// `(epoch, seq)` is strictly lexicographically increasing across data
        /// frames from one sender on one physical recipient connection. Priority
        /// lifecycle control for a newer epoch may overtake already-queued data
        /// from the prior epoch; clients tolerate that trailing data until the
        /// first newer-epoch data frame, while suppressing it from application
        /// state after the lifecycle announcement. This makes the `seq` restart
        /// self-describing instead of inferred from separately ordered control.
        /// Gated exactly like `seq`: present only for v3 recipients and absent
        /// (bytes byte-identical to pre-v3) below.
        /// Precedent: Aeron image sessionId, Kafka producer epoch (KIP-98).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        /// Echoed protocol-v3 delivery class when the sender supplied one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<DeliveryClass>,
        /// Echoed sender-defined coalescing key for `class: latest`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<u32>,
        /// Compact sender index of the sender's incarnation (#2049), stamped
        /// beside `epoch`. Only a compact frame carries it; the JSON wire
        /// form never does.
        #[serde(skip)]
        sender_index: Option<u32>,
    },
    /// Text game data whose payload is the JSON text that the sender sent
    /// (#1929).
    ///
    /// It serializes exactly like [`ServerMessage::GameData`], with the same
    /// wire tag and field order, and with `data` written byte for byte as
    /// received. It is never deserialized: a client always reads `GameData`.
    /// Not a supported API yet; the JSON ingress (#1929 part 5) builds it.
    #[doc(hidden)]
    #[serde(rename = "GameData", skip_deserializing)]
    GameDataRaw {
        from_player: PlayerId,
        data: Box<serde_json::value::RawValue>,
        /// The relay sequence number, as on [`ServerMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        /// The incarnation epoch, as on [`ServerMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        /// The echoed delivery class, as on [`ServerMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<DeliveryClass>,
        /// The echoed coalescing key, as on [`ServerMessage::GameData`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<u32>,
        /// The compact sender index, as on [`ServerMessage::GameData`].
        #[serde(skip)]
        sender_index: Option<u32>,
    },
    /// Binary game data payload from another player.
    ///
    /// This is an in-memory broadcast carrier. Every v3 binary recipient
    /// receives a MessagePack metadata envelope from `websocket::sending`, not
    /// this enum variant serialized through the `{type, data}` envelope. The
    /// envelope leaves `payload` opaque and uses `encoding` only to tag those
    /// bytes. Uses `Bytes` for zero-copy cloning during broadcast.
    GameDataBinary {
        from_player: PlayerId,
        encoding: GameDataEncoding,
        #[serde(with = "bytes_serde")]
        payload: Bytes,
        /// Server-stamped relay sequence number (v3 only): the same counter,
        /// semantics, and per-recipient gating as [`ServerMessage::GameData::seq`]
        /// — text and binary relay share one per-(sender, room) stream. This
        /// in-memory field is optional for v2 recipient projection; on a v3
        /// binary wire frame, `V3BinaryGameDataFrame` (see
        /// `websocket::sending`) carries `seq` as a mandatory non-zero key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        /// Server-tracked incarnation epoch (v3 only): the same per-(sender,
        /// room) counter, semantics, and per-recipient gating as
        /// [`ServerMessage::GameData::epoch`] — text and binary relay share the
        /// one epoch on the sender's `ClientConnection`. This in-memory field is
        /// optional for v2 recipient projection; on a v3 binary wire frame,
        /// `V3BinaryGameDataFrame` carries `epoch` beside `seq` as a mandatory
        /// non-zero key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        /// Delivery class of a binary payload (#2049). Only a compact frame
        /// can set it; legacy binary frames are reliable. A v3 JSON fallback
        /// echoes it like [`ServerMessage::GameData::class`]. A v3
        /// MessagePack-map recipient gets the message as reliable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<DeliveryClass>,
        /// Coalescing key for `class: latest`, as on
        /// [`ServerMessage::GameData::key`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<u32>,
        /// The compact sender index, as on [`ServerMessage::GameData`].
        #[serde(skip)]
        sender_index: Option<u32>,
        /// The codec section of a codec frame (#2057). `payload` is then the
        /// codec body, which only a compact recipient that negotiated the
        /// codec and `encoding` can read; every other recipient gets an
        /// `unsupported_format` gap.
        #[serde(skip)]
        codec: Option<CompactCodecRelay>,
    },
    /// Socket-only addressed game data, independent of broadcast sequence accounting.
    #[serde(skip)]
    AddressedGameDataBinary {
        from_player: PlayerId,
        recipient: PlayerId,
        room_id: RoomId,
        encoding: GameDataEncoding,
        payload: Bytes,
        receipt: u64,
        epoch: u32,
        /// Compact sender index of the sender's incarnation (#2049).
        sender_index: u32,
        /// The codec section of a stateless codec frame (#2057). The target
        /// negotiated the codec at admission.
        codec: Option<CompactCodecSection>,
    },
    /// Authority status changed
    AuthorityChanged {
        authority_player: Option<PlayerId>,
        you_are_authority: bool,
    },
    /// Authority request response
    AuthorityResponse {
        granted: bool,
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    /// Lobby state changed (room full, player readiness changed, etc.)
    LobbyStateChanged {
        lobby_state: LobbyState,
        ready_players: Vec<PlayerId>,
        all_ready: bool,
    },
    /// Game is starting with legacy peer metadata.
    ///
    /// `peer_connections` may include self-declared `ConnectionInfo` from
    /// `ProvideConnectionInfo`. v3 topology/transport/endpoint/ICE/fallback
    /// directives are carried by [`ServerMessage::SessionPlan`], not this
    /// message.
    GameStarting {
        peer_connections: Vec<PeerConnectionInfo>,
    },
    /// Relayed opaque WebRTC signal from another peer in the same room (v3 only).
    ///
    /// The `signal` payload is forwarded verbatim from the sender's
    /// [`ClientMessage::Signal`] and is never inspected by the server. By
    /// convention it is matchbox-compatible (`{"Offer":"..."}` |
    /// `{"Answer":"..."}` | `{"IceCandidate":"..."}`).
    Signal {
        from: PlayerId,
        /// Generation copied from the sender and forwarded unchanged. The
        /// recipient validates it against its latest authoritative plan.
        generation: SessionGeneration,
        signal: serde_json::Value,
    },
    /// A new peer is available for a WebRTC peer connection (v3 only).
    ///
    /// `you_initiate` designates exactly one side of each pair as the offerer,
    /// avoiding glare. In `mesh` topology the recipient initiates iff its id is
    /// the lesser of the two UUIDs (the deterministic offerer rule); in `host`
    /// topology the direction is fixed — the client initiates to the host and
    /// the host answers, regardless of UUID order.
    NewPeer {
        peer_id: PlayerId,
        you_initiate: bool,
    },
    /// Per-recipient authoritative session directive (v3 only).
    ///
    /// Initial emission follows [`ServerMessage::GameStarting`]. Membership
    /// refreshes and Direct host endpoint changes send a fresh plan to every
    /// current v3 member. It carries the chosen topology/transport, the host
    /// (for `host` topology), the validated host endpoint for Direct, the
    /// recipient's peer list with per-recipient `initiate` flags, ICE servers,
    /// and the relay `fallback`. Relay-resolved
    /// rooms send an explicit `relay`/`relay` plan with no host, peers, or ICE so
    /// the latest plan is always an authoritative reset. Protocol-v2 clients
    /// never observe this variant (boxed to keep the enum small, mirroring
    /// [`ServerMessage::RoomJoined`]).
    SessionPlan(Box<SessionPlanPayload>),
    /// Pong response to ping
    Pong,
    /// Reconnection successful (boxed to reduce enum size)
    Reconnected(Box<ReconnectedPayload>),
    /// Reconnection failed
    ReconnectionFailed {
        reason: String,
        error_code: ErrorCode,
    },
    /// Another player reconnected to the room.
    ///
    /// `epoch` (v3 only) is the reconnector's new incarnation epoch — the same
    /// value now stamped on that player's relayed [`ServerMessage::GameData`] —
    /// so a recipient can re-baseline the per-sender `(epoch, seq)` stream
    /// immediately, before the first post-reconnect frame arrives. Pre-v3
    /// recipients omit incarnation fields at both levels. The optional `player`
    /// snapshot extends both v2 and v3 without a separate join notification.
    /// Clients replace that peer's metadata before emitting the reconnect event.
    PlayerReconnected {
        player_id: PlayerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        /// Compact sender index of the new incarnation (#2049). Sent only to a
        /// recipient that negotiated `compact_game_data`, beside `epoch`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_index: Option<u32>,
        /// Current peer metadata. Older servers omit it; terminal repair events may omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        player: Option<Box<PlayerInfo>>,
    },
    /// Successfully joined a room as spectator (boxed to reduce enum size)
    SpectatorJoined(Box<SpectatorJoinedPayload>),
    /// Failed to join as spectator
    SpectatorJoinFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    /// Successfully left spectator mode
    SpectatorLeft {
        #[serde(skip_serializing_if = "Option::is_none")]
        room_id: Option<RoomId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        room_code: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<SpectatorStateChangeReason>,
        #[serde(default)]
        current_spectators: Vec<SpectatorInfo>,
    },
    /// Terminal response to a negotiated correlated room operation.
    RoomOperationResult {
        operation_id: RoomOperationId,
        result: Box<RoomOperationResult>,
    },
    /// Another spectator joined the room
    NewSpectatorJoined {
        spectator: SpectatorInfo,
        #[serde(default)]
        current_spectators: Vec<SpectatorInfo>,
        /// Total spectators in the room after this join (v3+ recipients only;
        /// pre-v3 connections receive the full roster instead, so the count
        /// is stripped before the frozen v2 bytes are written).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spectator_count: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<SpectatorStateChangeReason>,
    },
    /// Another spectator left the room
    SpectatorDisconnected {
        spectator_id: PlayerId,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<SpectatorStateChangeReason>,
        #[serde(default)]
        current_spectators: Vec<SpectatorInfo>,
        /// Total spectators in the room after this departure (v3+ recipients
        /// only; pre-v3 connections receive the full roster instead, so the
        /// count is stripped before the frozen v2 bytes are written).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spectator_count: Option<u32>,
    },
    /// Error message
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
    },
    /// A member asks this sender to reset its codec stream (#2057). `by` is
    /// the requester's room index. Sent only to a connection that
    /// negotiated `game_data_codecs`.
    GameDataCodecResyncRequested { by: u32 },
    /// A same-room peer's reported data-path transport state changed (v3 only).
    ///
    /// Fan-out of an accepted [`ClientMessage::TransportStatus`]: when a v3
    /// seated client's report is recorded as a real state change in its current
    /// membership generation (the first report, or a `(transport, connected)`
    /// transition — duplicates are dropped at the handler), every **other**
    /// member of its current room that negotiated v3 is told the new state,
    /// e.g. "the host's WebRTC path died, expect relay-path traffic from it".
    /// Roomless and spectator reports can update accepted state and metrics but
    /// have no room fan-out. Delivery is gated on the recipient's
    /// negotiated protocol version only — deliberately NOT on the recipient's
    /// own transport capabilities, because this is informational status about
    /// a peer, not an instruction to use that transport. Like the report itself
    /// it is purely informational: the relay floor never closes.
    PeerTransportStatus {
        peer_id: PlayerId,
        transport: Transport,
        connected: bool,
    },
    /// Periodic per-connection relay-delivery statistics (v3 only).
    ///
    /// Emitted to a connection only when it negotiated protocol v3+ AND the
    /// deployment enabled `websocket.delivery_stats_interval_secs` (> 0;
    /// default 0 = disabled — enforcement happens at emission, so a pre-v3
    /// recipient can never observe this message). Counters are CUMULATIVE
    /// since the connection registered, so a frame skipped under load loses
    /// nothing — the next one carries the totals. These aggregates are
    /// diagnostic only: they cannot authorize or identify a `GameData.seq`
    /// gap; only an exact prior `DeliveryReport` can do that.
    ///
    /// The frame itself is advisory: it is enqueued best-effort on the
    /// connection's own queue and never counted in the statistics it reports.
    RelayStats {
        /// The configured emission interval in milliseconds
        /// (`websocket.delivery_stats_interval_secs * 1000`).
        interval_ms: u64,
        /// Messages the delivery layer accepted (enqueued) for this
        /// connection since it registered. Excludes the advisory `RelayStats`
        /// frames themselves.
        sent_to_you: u64,
        /// Messages omitted for this connection since it registered, including
        /// class-policy loss, undeliverable-encoding replacements, and messages
        /// abandoned by a slow-consumer close. This is an aggregate legacy
        /// diagnostic; `DeliveryReport` carries the exact v3 causes.
        dropped_for_you: u64,
        /// Deliveries that had to wait (true backpressure) on this connection's
        /// momentarily full outbound queue since it registered. V3 lossy
        /// classes never wait; reliable traffic (and all pre-v3 traffic) may.
        backpressure_events: u64,
    },
    /// Server shutdown advisory (v3 only).
    ///
    /// Emitted best-effort when the process starts a graceful drain. Clients
    /// should stop creating new rooms, prepare to reconnect after the close,
    /// and expect the server to close the WebSocket with private close code
    /// `4000` (`server_shutdown`) at or before `deadline_ms`. Pre-v3
    /// recipients never receive this message; every recipient still receives
    /// the semantic close frame.
    GoingAway {
        /// Unix epoch millisecond deadline when the server will force-close
        /// remaining sockets with close code 4000.
        deadline_ms: u64,
        /// Optional operator hint for client retry backoff.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    /// Exact protocol-v3 accountability for data omitted on this connection.
    ///
    /// Gap-bearing reports are queued atomically with the corresponding lossy
    /// operation on the priority control lane, before any later data can expose
    /// the sequence gap. Counter-only reports may be emitted periodically.
    DeliveryReport(Box<DeliveryReportPayload>),
}

/// The relay fields of a text game-data message, `GameData` or
/// `GameDataRaw`: everything except the payload.
///
/// Code that only reads these fields uses [`ServerMessage::text_game_data`]
/// instead of matching the two text carriers (#1929).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextGameDataFields {
    pub(crate) from_player: PlayerId,
    pub(crate) seq: Option<u64>,
    pub(crate) epoch: Option<u32>,
    pub(crate) class: Option<DeliveryClass>,
    pub(crate) key: Option<u32>,
    pub(crate) sender_index: Option<u32>,
}

impl ServerMessage {
    /// The relay fields when this is text game data, else `None`.
    pub(crate) fn text_game_data(&self) -> Option<TextGameDataFields> {
        match self {
            Self::GameData {
                from_player,
                seq,
                epoch,
                class,
                key,
                sender_index,
                ..
            }
            | Self::GameDataRaw {
                from_player,
                seq,
                epoch,
                class,
                key,
                sender_index,
                ..
            } => Some(TextGameDataFields {
                from_player: *from_player,
                seq: *seq,
                epoch: *epoch,
                class: *class,
                key: *key,
                sender_index: *sender_index,
            }),
            _ => None,
        }
    }

    pub(crate) fn room_operation_failed(
        operation_id: RoomOperationId,
        reason: impl Into<String>,
        error_code: Option<ErrorCode>,
    ) -> Self {
        Self::RoomOperationResult {
            operation_id,
            result: Box::new(RoomOperationResult::OperationFailed {
                reason: reason.into(),
                error_code,
            }),
        }
    }

    /// Wrap a directed room-operation terminal response when an operation id
    /// was negotiated and supplied. Non-terminal messages are returned
    /// unchanged so autonomous lifecycle traffic can never impersonate a
    /// response merely because it shares a legacy message kind.
    pub(crate) fn correlate_room_operation(self, operation_id: Option<RoomOperationId>) -> Self {
        let Some(operation_id) = operation_id else {
            return self;
        };
        let result = match self {
            Self::RoomJoined(payload) => RoomOperationResult::RoomJoined(payload),
            Self::RoomJoinFailed { reason, error_code } => {
                RoomOperationResult::RoomJoinFailed { reason, error_code }
            }
            Self::RoomLeft => RoomOperationResult::RoomLeft,
            Self::Reconnected(payload) => RoomOperationResult::Reconnected(payload),
            Self::ReconnectionFailed { reason, error_code } => {
                RoomOperationResult::ReconnectionFailed { reason, error_code }
            }
            Self::SpectatorJoined(payload) => RoomOperationResult::SpectatorJoined(payload),
            Self::SpectatorJoinFailed { reason, error_code } => {
                RoomOperationResult::SpectatorJoinFailed { reason, error_code }
            }
            Self::SpectatorLeft {
                room_id,
                room_code,
                reason,
                current_spectators,
            } => RoomOperationResult::SpectatorLeft {
                room_id,
                room_code,
                reason,
                current_spectators,
            },
            other => return other,
        };
        Self::RoomOperationResult {
            operation_id,
            result: Box::new(result),
        }
    }
}

/// Deserialize an optional wire field while distinguishing omission from an
/// explicit `null`. The v3 schema makes class/key optional but non-nullable.
pub(super) fn deserialize_present_optional<'de, D, T>(
    deserializer: D,
) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Custom serde module for `bytes::Bytes` serialization
///
/// Binary formats (MessagePack) carry the payload as direct bytes; JSON
/// (serde_json's `ByteBuf` support) serializes it as an array of byte values
/// and accepts either that array or a string of the raw UTF-8 bytes. It is
/// NOT base64 — a base64-looking string decodes to the ASCII text of that
/// string, not to the encoded payload. The wire binary path never uses this
/// module for ingress (the strict envelope decoder in `binary.rs` owns that),
/// so the lenient string form only affects tooling built on these types.
mod bytes_serde {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(bytes: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Use serde_bytes for efficient byte serialization
        serde_bytes::Bytes::new(bytes.as_ref()).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Deserialize to Vec<u8> then convert to Bytes
        let vec: Vec<u8> = serde_bytes::ByteBuf::deserialize(deserializer)?.into_vec();
        Ok(Bytes::from(vec))
    }
}
