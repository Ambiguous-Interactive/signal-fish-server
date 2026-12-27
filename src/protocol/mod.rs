// Protocol module: Message types, validation, and room state management

pub mod binary;
pub mod compact;
pub mod delivery;
pub mod error_codes;
pub mod messages;
/// Fast relay parse for the parse bench and the `decode_protocol` fuzz
/// target. Not a supported API: the JSON ingress (#1929 part 5) is its
/// production caller.
#[doc(hidden)]
pub mod raw_relay;
pub(crate) mod relay_value;
pub mod room_codes;
pub mod room_state;
pub mod types;
pub mod validation;

// Re-export everything for backward compatibility
// This allows external code to use `use crate::protocol::*`

// From binary
pub(crate) use binary::msgpack_scan;
pub use binary::{
    decode_v3_binary_game_data, msgpack_depth_within, V3BinaryGameDataFrame,
    MSGPACK_MAX_NESTING_DEPTH,
};

// From delivery
pub use delivery::{
    DeliveryClass, DeliveryCountersByClass, DeliveryGap, DeliveryGapReason, DeliveryReportPayload,
    LatestDeliveryCounters, ReliableDeliveryCounters, VolatileDeliveryCounters,
    DELIVERY_REPORT_MAX_GAPS,
};

// From error_codes
pub use error_codes::ErrorCode;

// From types
pub use types::{
    AddressedBinaryPeer, ConnectionInfo, DirectEndpoint, GameDataEncoding, GameDataLimitPayload,
    IceServer, PeerConnectionInfo, PlayerId, PlayerInfo, PlayerNameRulesPayload,
    ProtocolInfoPayload, RateLimitInfo, RelayTransport, RoomId, RoomOperationId, SessionGeneration,
    SessionPeer, SessionPlanPayload, SpectatorInfo, SpectatorStateChangeReason, Topology,
    Transport, ADDRESSED_BINARY_GAME_DATA_CAPABILITY, COMPACT_GAME_DATA_CAPABILITY,
    DEFAULT_MAX_GAME_NAME_LENGTH, DEFAULT_MAX_PLAYERS_LIMIT, DEFAULT_MAX_PLAYER_NAME_LENGTH,
    DEFAULT_REGION_ID, DEFAULT_ROOM_CODE_LENGTH, GAME_DATA_CODECS_CAPABILITY,
    PROTOCOL_INFO_TRANSPORT_WEBSOCKET, ROOM_OPERATION_IDS_CAPABILITY, SPECTATOR_RELAY_CAPABILITY,
};

// From messages
pub use messages::{
    ClientMessage, ReconnectedPayload, ReplayStatus, RoomJoinedPayload, RoomOperationRequest,
    RoomOperationResult, SenderWatermark, ServerMessage, SpectatorJoinedPayload,
};

// From room_state
pub use room_state::{LobbyState, Room, RoomPasswordCredential, MAX_ROOM_PASSWORD_LENGTH};

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "protocol_tests.rs"]
mod tests;
