use serde::{Deserialize, Serialize};
use std::fmt;

/// Error codes for structured error handling
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    // Authentication errors (1xxx)
    Unauthorized,
    /// Reserved for source and decode compatibility. Signal Fish Server does
    /// not emit this legacy token; invalid reconnect credentials use
    /// [`Self::ReconnectionTokenInvalid`].
    InvalidToken,
    /// Reserved for source and decode compatibility. Signal Fish Server does
    /// not emit this legacy token; a required app-ID handshake that was not
    /// supplied uses [`Self::MissingAppId`].
    AuthenticationRequired,
    InvalidAppId,
    /// Reserved for source and decode compatibility with potential external
    /// authentication backends. The shipped in-memory allowlist cannot emit it.
    AppIdExpired,
    /// Reserved for source and decode compatibility with potential external
    /// authentication backends. The shipped in-memory allowlist cannot emit it.
    AppIdRevoked,
    /// Reserved for source and decode compatibility with potential external
    /// authentication backends. The shipped in-memory allowlist cannot emit it.
    AppIdSuspended,
    MissingAppId,
    AuthenticationTimeout,
    SdkVersionUnsupported,
    UnsupportedGameDataFormat,

    // Validation errors (2xxx)
    InvalidInput,
    InvalidGameName,
    InvalidRoomCode,
    InvalidPlayerName,
    InvalidMaxPlayers,
    MessageTooLarge,

    // Room errors (3xxx)
    RoomNotFound,
    RoomFull,
    AlreadyInRoom,
    NotInRoom,
    RoomCreationFailed,
    MaxRoomsPerGameExceeded,
    InvalidRoomState,

    // Authority errors (4xxx)
    AuthorityNotSupported,
    AuthorityConflict,
    AuthorityDenied,

    // Rate limiting (5xxx)
    RateLimitExceeded,
    TooManyConnections,

    // Reconnection errors (6xxx)
    ReconnectionFailed,
    ReconnectionTokenInvalid,
    ReconnectionExpired,
    PlayerAlreadyConnected,

    // Spectator errors (7xxx)
    SpectatorNotAllowed,
    TooManySpectators,
    NotASpectator,
    SpectatorJoinFailed,

    // Server errors (9xxx)
    InternalError,
    StorageError,
    /// Reserved for source and decode compatibility. Signal Fish Server does
    /// not emit this token on WebSockets; HTTP admission can return status 503,
    /// while socket shutdown uses [`Self::ServerDraining`].
    ServiceUnavailable,

    // Signaling errors (8xxx). Variants stay in the order they were added:
    // the wire encoding is name-based (SCREAMING_SNAKE_CASE serde tokens), so
    // order is free, but this file's grouping-by-category comments only make
    // sense read as a history of appends.
    CrossRoomSignal,
    UnsupportedTransport,
    SignalTargetNotFound,
    SignalRateLimited,
    /// Signaling errors (8xxx), continued: the serialized `Signal` payload
    /// exceeds `security.max_signal_bytes`.
    SignalTooLarge,

    // Connection lifecycle errors (1xxx category, appended at the END — see
    // the signaling-errors note above).
    ConnectionIdleTimeout,

    // Game-start errors (3xxx category, appended at the END — see the
    // signaling-errors note above). Raised by the explicit `StartGame` flow.
    /// `StartGame` was sent before every current player was ready.
    GameStartNotReady,
    /// `StartGame` was sent by a player not permitted to start the game (the
    /// room has a designated authority and the sender is not it).
    GameStartForbidden,
    /// The room already finalized a peer-to-peer session whose sticky
    /// topology/transport pair this connection did not negotiate, so it cannot
    /// seat-fill that running session (issue #421).
    RoomSessionIncompatible,

    // Connection lifecycle errors (1xxx category, appended at the END — see
    // the signaling-errors note above).
    /// The connection's outbound queue stayed full past
    /// `websocket.slow_consumer_timeout_ms`, so the server disconnected it
    /// rather than silently dropping relayed messages. Sent best-effort as a
    /// final `Error` frame before the close.
    SlowConsumer,
    /// The server's activity reaper (`server.ping_timeout`) evicted this
    /// connection because no messages of any kind were received within the
    /// window. Distinct from [`Self::ConnectionIdleTimeout`], which is the
    /// socket-level `websocket.idle_timeout_secs` close. Sent best-effort as
    /// a final `Error` frame before the close.
    ActivityTimeout,
    /// The server is draining for shutdown and is rejecting new room creation
    /// and reconnection/spectator admission. Existing connections will close
    /// with WebSocket close code 4000 (`server_shutdown`) at the drain
    /// deadline.
    ServerDraining,

    // Delivery-class validation (2xxx category). Appended at the END; see the
    // signaling-errors note above.
    /// The requested delivery class/key combination is invalid.
    InvalidDeliveryClass,

    // Authentication errors (1xxx category). Appended at the END; see the
    // signaling-errors note above.
    /// The client cannot speak this deployment's minimum protocol version.
    UnsupportedProtocolVersion,

    // Moderation errors (4xxx category). Appended at the END; see the
    // signaling-errors note above. Raised by the authority-only
    // `KickPlayer` / `RegenerateRoomCode` room operations (issue #525).
    /// A moderation operation (`KickPlayer` / `RegenerateRoomCode`) was sent
    /// by a connection that is not the room's designated authority player.
    NotRoomAuthority,
    /// The player named by `KickPlayer` is not a seated member of the room.
    KickTargetNotFound,
    /// This connection was removed from its room by the room's authority
    /// player. The WebSocket closed with private close code `4007`
    /// (`kicked`); reconnection is not offered.
    Kicked,
    // Moderation errors, access control (4xxx category). Appended at the END;
    // see the signaling-errors note above. Raised by the authority-only
    // `SetRoomAccess` / `BanPlayer` / `TransferAuthority` room operations
    // (issue #525).
    /// The room requires a join password and the request presented none, the
    /// wrong one, or a password for an open room (issue #546). The server
    /// does not distinguish the three cases.
    PasswordRequired,
    /// This player id is banned from the room by its authority player and
    /// cannot join it (as a player or spectator) while the room lives. The
    /// ban is room-scoped and expires with the room.
    Banned,
    /// The player named by `TransferAuthority` is not a seated member of the
    /// room.
    TransferTargetNotFound,

    // Authentication errors (1xxx category). Appended at the END; see the
    // signaling-errors note above. Raised by optional tenant `connect_token`
    // verification (issue #517); only when the client presents the field.
    /// The optional `connect_token` presented in `Authenticate` failed
    /// verification (encoding, signature, expiry, validity window, or app-id
    /// binding). The reason is in the `error` text; the token itself is never
    /// quoted.
    ConnectTokenInvalid,
    // Authentication errors (1xxx category). Appended at the END; see the
    // signaling-errors note above. Raised by tenant `connect_token`
    // enforcement (issue #574) when the deployment requires the credential.
    /// `Authenticate` carried no `connect_token`, but this deployment (or
    /// this application's registration) requires one. Obtain a token from
    /// the game's backend and retry. Distinct from
    /// [`Self::ConnectTokenInvalid`] so clients can tell "obtain a token
    /// first" from "your token is bad".
    ConnectTokenRequired,
}

impl ErrorCode {
    /// Variants retained for Rust source and wire-decoding compatibility that
    /// the shipped server does not emit.
    ///
    /// Code generators should exclude these from the server-emitted contract.
    pub const NON_EMITTED: &'static [Self] = &[
        Self::InvalidToken,
        Self::AuthenticationRequired,
        Self::AppIdExpired,
        Self::AppIdRevoked,
        Self::AppIdSuspended,
        Self::ServiceUnavailable,
    ];

    /// Every error-code variant, in declaration order.
    ///
    /// Exhaustive consumers and tests iterate this list so a new variant
    /// cannot skip description or documentation checks.
    pub const ALL: &'static [Self] = &[
        Self::Unauthorized,
        Self::InvalidToken,
        Self::AuthenticationRequired,
        Self::InvalidAppId,
        Self::AppIdExpired,
        Self::AppIdRevoked,
        Self::AppIdSuspended,
        Self::MissingAppId,
        Self::AuthenticationTimeout,
        Self::SdkVersionUnsupported,
        Self::UnsupportedGameDataFormat,
        Self::InvalidInput,
        Self::InvalidGameName,
        Self::InvalidRoomCode,
        Self::InvalidPlayerName,
        Self::InvalidMaxPlayers,
        Self::MessageTooLarge,
        Self::RoomNotFound,
        Self::RoomFull,
        Self::AlreadyInRoom,
        Self::NotInRoom,
        Self::RoomCreationFailed,
        Self::MaxRoomsPerGameExceeded,
        Self::InvalidRoomState,
        Self::AuthorityNotSupported,
        Self::AuthorityConflict,
        Self::AuthorityDenied,
        Self::RateLimitExceeded,
        Self::TooManyConnections,
        Self::ReconnectionFailed,
        Self::ReconnectionTokenInvalid,
        Self::ReconnectionExpired,
        Self::PlayerAlreadyConnected,
        Self::SpectatorNotAllowed,
        Self::TooManySpectators,
        Self::NotASpectator,
        Self::SpectatorJoinFailed,
        Self::InternalError,
        Self::StorageError,
        Self::ServiceUnavailable,
        Self::CrossRoomSignal,
        Self::UnsupportedTransport,
        Self::SignalTargetNotFound,
        Self::SignalRateLimited,
        Self::SignalTooLarge,
        Self::ConnectionIdleTimeout,
        Self::GameStartNotReady,
        Self::GameStartForbidden,
        Self::RoomSessionIncompatible,
        Self::SlowConsumer,
        Self::ActivityTimeout,
        Self::ServerDraining,
        Self::InvalidDeliveryClass,
        Self::UnsupportedProtocolVersion,
        Self::NotRoomAuthority,
        Self::KickTargetNotFound,
        Self::Kicked,
        Self::PasswordRequired,
        Self::Banned,
        Self::TransferTargetNotFound,
        Self::ConnectTokenInvalid,
        Self::ConnectTokenRequired,
    ];

    /// Returns a human-readable description of this error code.
    ///
    /// This method provides actionable error messages that SDK developers
    /// can display to end users or use for debugging.
    pub fn description(&self) -> &'static str {
        match self {
            // Authentication errors (1xxx)
            Self::Unauthorized => {
                "The connection failed token-binding verification: the required proof, signature, client fingerprint, handshake metadata, version, sequence, or scheme was missing or invalid, or the token-bound binary envelope was malformed."
            }
            Self::InvalidToken => {
                "The authentication token is invalid, malformed, or has expired. Please obtain a new token."
            }
            Self::AuthenticationRequired => {
                "Complete the legacy Authenticate handshake before this operation."
            }
            Self::InvalidAppId => {
                "The provided application ID is not recognized, or it is not acceptable (control characters such as newlines or ANSI escapes, or more than 256 bytes)."
            }
            Self::AppIdExpired => {
                "The application ID has expired. Please renew your application registration."
            }
            Self::AppIdRevoked => {
                "The application ID has been revoked. Contact the administrator for assistance."
            }
            Self::AppIdSuspended => {
                "The application ID has been suspended. Contact the administrator for assistance."
            }
            Self::MissingAppId => {
                "The required app-ID handshake was not completed before an application message."
            }
            Self::AuthenticationTimeout => {
                "Authentication did not complete strictly before the exclusive authentication deadline; the connection closed."
            }
            Self::SdkVersionUnsupported => {
                "The SDK version is no longer supported. Upgrade to the latest version."
            }
            Self::UnsupportedGameDataFormat => {
                "The requested game-data format is not supported, so the server falls back to JSON; or a payload could not be represented in the recipient's negotiated format. For v3, an exact DeliveryReport gap with reason unsupported_format covers the omission and is written before this supplemental error; consecutive omissions from one sender coalesce into one range, so the report count does not scale with the relayed message count. This supplemental error is best effort, and a failed error write disconnects without exposing a successor."
            }

            // Validation errors (2xxx)
            Self::InvalidInput => {
                "The provided input is invalid or malformed."
            }
            Self::InvalidGameName => {
                "The game name is invalid. Must be non-empty and follow naming requirements."
            }
            Self::InvalidRoomCode => {
                "The room code is invalid or malformed."
            }
            Self::InvalidPlayerName => {
                "The player name is invalid. Must be non-empty and meet length requirements."
            }
            Self::InvalidMaxPlayers => {
                "The maximum player count is invalid. Must be a positive number within server limits and any configured application limit."
            }
            Self::MessageTooLarge => {
                "The message size exceeds the maximum allowed limit. Producers: an inbound frame over security.max_message_size, an oversized JSON or binary game-data payload over its effective cap (security.max_game_data_bytes.<encoding>, else security.max_message_size), or a ProvideConnectionInfo entry whose canonical JSON exceeds security.max_connection_info_bytes (rejected and not stored; the connection stays open)."
            }

            // Room errors (3xxx)
            Self::RoomNotFound => {
                "The requested room could not be found. It may have been closed. Inactive-room maintenance sends this as a best-effort farewell before authoritative close 4005 room_inactive."
            }
            Self::RoomFull => {
                "The room cannot admit another player: it reached its maximum player capacity or exhausted its sender-index space. Try joining a different room."
            }
            Self::AlreadyInRoom => {
                "You already hold a room role as a player or spectator. Leave the current room before joining another."
            }
            Self::NotInRoom => {
                "You are not currently in a room, or your connection is not routed in it. Join or rejoin a room first."
            }
            Self::RoomCreationFailed => {
                "Failed to create the room, for example because no unique room code could be allocated or the creation transaction failed. Try again later."
            }
            Self::MaxRoomsPerGameExceeded => {
                "A room limit was reached: the maximum number of rooms for this game, this application, or the server has been reached."
            }
            Self::InvalidRoomState => {
                "The room is in an invalid state for this operation."
            }

            // Authority errors (4xxx)
            Self::AuthorityNotSupported => {
                "The room was created with supports_authority: false, so no member can ever hold authority."
            }
            Self::AuthorityConflict => {
                "Another client currently holds authority in this room. Retry after an AuthorityChanged clears it."
            }
            Self::AuthorityDenied => {
                "You are not a member of this room, or you released a role you do not hold."
            }

            // Rate limiting (5xxx)
            Self::RateLimitExceeded => {
                "Too many requests in a short time. Slow down and retry later."
            }
            Self::TooManyConnections => {
                "The connection limit was reached: too many active connections from this address or on the server. Close some connections or retry later."
            }

            // Reconnection errors (6xxx)
            Self::ReconnectionFailed => {
                "Failed to reconnect. The session may have expired, reconnection may be disabled, the room may have closed, or the server could not restore the session. A reconnect attempt delivered on a socket already scheduled to close (activity timeout, slow consumer, teardown) is also refused with this code and does not consume the token."
            }
            Self::ReconnectionTokenInvalid => {
                "The reconnection token is invalid or malformed."
            }
            Self::ReconnectionExpired => {
                "The reconnection window has expired. Join as a new player."
            }
            Self::PlayerAlreadyConnected => {
                "This player is already connected from another session."
            }

            // Spectator errors (7xxx)
            Self::SpectatorNotAllowed => {
                "You are seated in a player room. Leave the current player room before joining as a spectator."
            }
            Self::TooManySpectators => {
                "The room has reached its maximum spectator capacity."
            }
            Self::NotASpectator => {
                "You are not a spectator in this room."
            }
            Self::SpectatorJoinFailed => {
                "Failed to join as a spectator. The client is already spectating, the connection closed or was replaced, the join response could not be delivered, or admission failed unexpectedly."
            }

            // Signaling errors (8xxx)
            Self::CrossRoomSignal => {
                "Cannot signal a peer in a different room. Signaling is restricted to same-room peers."
            }
            Self::UnsupportedTransport => {
                "WebRTC is required but unavailable: signaling requires the WebRTC transport negotiated for this connection, and mesh promotion requires WebRTC enabled on the server."
            }
            Self::SignalTargetNotFound => {
                "The signal target is invalid or unavailable: you cannot signal yourself, or the target is not in your room, is not routed, or does not support WebRTC signaling."
            }
            Self::SignalRateLimited => {
                "Too many signaling messages in a short time. Slow down trickle-ICE and retry shortly."
            }
            Self::SignalTooLarge => {
                "The serialized signal payload exceeds the server's security.max_signal_bytes cap (default 16 KiB)."
            }

            // Connection lifecycle errors (1xxx)
            Self::ConnectionIdleTimeout => {
                "The connection was closed because no inbound WebSocket frame was observed strictly before the exclusive idle deadline (websocket.idle_timeout_secs). Send periodic Ping messages to keep the connection alive."
            }

            // Server errors (9xxx)
            Self::InternalError => {
                "An internal server error occurred. Try again or contact support."
            }
            Self::StorageError => {
                "A storage error occurred while processing the request."
            }
            Self::ServiceUnavailable => {
                "The service is temporarily unavailable. Please try again in a few moments."
            }

            // Game-start errors (3xxx)
            Self::GameStartNotReady => {
                "StartGame was sent before every current player was ready."
            }
            Self::GameStartForbidden => {
                "The StartGame sender is absent from the current roster, or another member holds authority."
            }
            Self::RoomSessionIncompatible => {
                "The room already finalized a peer-to-peer session whose sticky topology/transport pair this connection did not negotiate, so it cannot be joined mid-session (a seat-fill would silently split the room's data path). A PromoteToMesh request returns this code when any routed seat did not negotiate mesh + WebRTC. Reconnect advertising the session's capabilities or join another room; rooms that finalized to the relay floor remain open to everyone."
            }

            // Connection lifecycle errors (1xxx), continued
            Self::SlowConsumer => {
                "The delivery contract failed closed: reliable queue/sojourn timed out, a selected socket write did not complete strictly before its class-aware maximum-sojourn deadline, or the server could not preserve exact report/control ordering. The best-effort error is followed by authoritative close code 4002 slow_consumer."
            }
            Self::ActivityTimeout => {
                "The server could not complete an otherwise-idle WebSocket Ping write strictly before its bounded write deadline, the connection missed the matching Pong deadline without superseding application progress, or the activity reaper (server.ping_timeout) observed no successfully processed inbound application or transport-liveness traffic within its window (frames rejected for size or content do not refresh the window). A Ping queued after outbound progress uses the earlier capacity-wait/maximum-sojourn delivery boundary and closes 4002 slow_consumer if it stalls instead. Distinct from CONNECTION_IDLE_TIMEOUT (the socket-level websocket.idle_timeout_secs close). Compliant WebSocket stacks answer protocol Pings automatically; clients should still send application Ping messages when server probes are disabled."
            }
            Self::ServerDraining => {
                "The server is draining for shutdown. New room creation, reconnection admission, and spectator joins are rejected; existing sockets will close with 4000 server_shutdown at the drain deadline."
            }
            Self::InvalidDeliveryClass => {
                "A well-typed delivery class/key pairing is illegal: latest requires a u32 key; reliable/default and volatile forbid a key; connections below v3 must omit both fields. Malformed metadata is INVALID_INPUT instead."
            }
            Self::UnsupportedProtocolVersion => {
                "The client's highest supported protocol version is below the deployment minimum, or a pre-v3 connection sent a frame class that requires a newer protocol surface (such as the v3 RoomOperation envelope). Upgrade the client or use a compatible deployment; the server will not silently raise the client's declared maximum."
            }

            // Moderation errors (4xxx)
            Self::NotRoomAuthority => {
                "Only the room's authority player may perform this moderation operation (KickPlayer / RegenerateRoomCode / SetRoomAccess / BanPlayer / UnbanPlayer / TransferAuthority)."
            }
            Self::KickTargetNotFound => {
                "The player named by the moderation operation (KickPlayer / BanPlayer) is not a seated member of this room."
            }
            Self::Kicked => {
                "This player was removed from the room by its authority player. A kicked WebSocket closes with code 4007 (kicked); reconnection is not offered. Join again with a valid room code."
            }
            Self::PasswordRequired => {
                "The room requires a join password and the request presented none, the wrong one, or a password for an open room (the server does not distinguish the three). Send the join password chosen by its authority player, or join an open room without a password (JoinRoom.password / JoinAsSpectator.password, or SetRoomAccess to change it)."
            }
            Self::Banned => {
                "This player id is banned from the room by its authority player (BanPlayer) and cannot join it, as a player or spectator, or restore its seat through reconnection, while the ban lives. The ban is room-scoped and expires with the room; the authority can lift it with UnbanPlayer (a pending reconnection record is kept, so a mid-window unban lets the token work again)."
            }
            Self::TransferTargetNotFound => {
                "The player named by TransferAuthority is not a seated member of the room."
            }
            Self::ConnectTokenInvalid => {
                "The optional connect_token in Authenticate failed verification: malformed encoding, wrong signature, expired, a validity window past the server maximum, or the token was minted for a different app id. The error text names the reason. The refusal is retryable with a fresh token on the same connection."
            }
            Self::ConnectTokenRequired => {
                "Authenticate carried no connect_token, but the deployment (or this application's registration) requires one. Obtain a token from the game's backend and retry on the same connection. Distinct from CONNECT_TOKEN_INVALID so clients can tell \"obtain a token first\" from \"your token is bad\"."
            }
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.description())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_error_codes_have_descriptions() {
        let mut seen = std::collections::BTreeSet::new();
        for error_code in ErrorCode::ALL {
            assert!(
                seen.insert(format!("{error_code:?}")),
                "ErrorCode::ALL repeats ErrorCode::{error_code:?}"
            );
            let description = error_code.description();
            assert!(
                !description.is_empty(),
                "ErrorCode::{error_code:?} has empty description"
            );
            assert!(
                description.len() > 10,
                "ErrorCode::{error_code:?} has suspiciously short description: '{description}'"
            );
        }
        assert_eq!(seen.len(), ErrorCode::ALL.len());
        for code in ErrorCode::NON_EMITTED {
            assert!(
                seen.contains(&format!("{code:?}")),
                "ErrorCode::NON_EMITTED entry ErrorCode::{code:?} is missing from ErrorCode::ALL"
            );
        }
    }

    #[test]
    fn non_emitted_error_codes_remain_serializable_and_decodable() {
        assert_eq!(ErrorCode::NON_EMITTED.len(), 6);
        for code in ErrorCode::NON_EMITTED {
            let wire = serde_json::to_string(code).unwrap();
            assert_eq!(serde_json::from_str::<ErrorCode>(&wire).unwrap(), *code);
        }
    }

    #[test]
    fn test_display_uses_description() {
        let error = ErrorCode::RoomNotFound;
        let display_output = format!("{error}");
        let description_output = error.description();
        assert_eq!(display_output, description_output);
    }

    #[test]
    fn test_sample_descriptions() {
        // Verify a few specific descriptions to ensure they're actionable
        assert!(ErrorCode::InvalidToken
            .description()
            .contains("authentication token"));
        assert!(ErrorCode::RoomFull.description().contains("maximum"));
        assert!(ErrorCode::RateLimitExceeded
            .description()
            .contains("Too many requests"));
        assert!(ErrorCode::AuthorityConflict
            .description()
            .contains("currently holds authority"));
    }

    #[test]
    fn descriptions_name_every_audited_emission_cause() {
        for (code, fragments) in [
            (
                ErrorCode::Unauthorized,
                &["token-binding", "binary envelope"][..],
            ),
            (
                ErrorCode::UnsupportedGameDataFormat,
                &["falls back to JSON", "recipient's negotiated format"][..],
            ),
            (
                ErrorCode::UnsupportedTransport,
                &["signaling", "mesh promotion"][..],
            ),
            (
                ErrorCode::SignalTargetNotFound,
                &[
                    "cannot signal yourself",
                    "not in your room",
                    "does not support WebRTC",
                ][..],
            ),
            (ErrorCode::AlreadyInRoom, &["player", "spectator"][..]),
            (
                ErrorCode::RoomFull,
                &["maximum player capacity", "sender-index"][..],
            ),
            (
                ErrorCode::MaxRoomsPerGameExceeded,
                &["game", "application", "server"][..],
            ),
            (
                ErrorCode::InvalidMaxPlayers,
                &["server limits", "application limit"][..],
            ),
            (ErrorCode::TooManyConnections, &["address", "server"][..]),
            (
                ErrorCode::ReconnectionFailed,
                &["reconnection may be disabled", "could not restore"][..],
            ),
            (
                ErrorCode::Kicked,
                &["4007", "reconnection is not offered"][..],
            ),
        ] {
            let description = code.description();
            for fragment in fragments {
                assert!(
                    description.contains(fragment),
                    "ErrorCode::{code:?} description must name `{fragment}`: {description}"
                );
            }
        }
    }

    #[test]
    fn corrected_descriptions_match_their_emission_sites() {
        for (code, expected) in [
            (
                ErrorCode::AuthorityNotSupported,
                "The room was created with supports_authority: false, so no member can ever hold authority.",
            ),
            (
                ErrorCode::SpectatorNotAllowed,
                "You are seated in a player room. Leave the current player room before joining as a spectator.",
            ),
            (
                ErrorCode::SpectatorJoinFailed,
                "Failed to join as a spectator. The client is already spectating, the connection closed or was replaced, the join response could not be delivered, or admission failed unexpectedly.",
            ),
        ] {
            assert_eq!(code.description(), expected, "ErrorCode::{code:?}");
        }
    }

    #[test]
    fn test_serialization_unchanged() {
        // Ensure adding descriptions doesn't change serialization
        let error = ErrorCode::RoomNotFound;
        let json = serde_json::to_string(&error).unwrap();
        assert_eq!(json, "\"ROOM_NOT_FOUND\"");
    }

    #[test]
    fn invalid_delivery_class_uses_the_append_only_wire_token() {
        let encoded = serde_json::to_string(&ErrorCode::InvalidDeliveryClass).unwrap();
        assert_eq!(encoded, "\"INVALID_DELIVERY_CLASS\"");
        assert_eq!(
            serde_json::from_str::<ErrorCode>(&encoded).unwrap(),
            ErrorCode::InvalidDeliveryClass
        );
    }
}
