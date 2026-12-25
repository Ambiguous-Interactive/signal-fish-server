use crate::coordination::lite_watch;
use crate::coordination::outbound_queue::{
    DataDeliveryMetadata, OutboundReceiver, RecipientWireProfile, WRITTEN_CLASS_ORDER,
};
use crate::metrics::CodecWithholdReason;
use crate::protocol::compact::{
    encode_compact_server_frame, CompactCodecRelay, CompactCodecSection, CompactDelivery,
    CompactServerFrame,
};
use crate::protocol::relay_value::RelayValue;
use crate::protocol::{
    msgpack_depth_within, ErrorCode, GameDataEncoding, PlayerId, PlayerInfo, RoomOperationResult,
    ServerMessage, SpectatorInfo, MSGPACK_MAX_NESTING_DEPTH,
};
use crate::server::EnhancedGameServer;
use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures_util::SinkExt;
use rmp_serde::{encode::write_named, from_slice};
use serde::Serialize;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::time::Instant;

use super::connection::{record_outbound_probe_activity, PingProbeState};

/// Whether this binary message is guaranteed to take the accounted
/// unsupported-format path for the recipient.
///
/// This synchronous preflight is used only to choose the writer deadline. The
/// send path still performs the conversion and authoritative accounting, so a
/// successful fallback remains reliable and every failure still emits its
/// exact report before any successor.
pub(super) enum BinaryFallbackPreflight {
    NotNeeded,
    Decoded {
        data: Arc<serde_json::Value>,
        message_pack_decodes: u64,
    },
    Undeliverable(String),
}

impl BinaryFallbackPreflight {
    pub(super) const fn is_unsupported(&self) -> bool {
        matches!(self, Self::Undeliverable(_))
    }
}

#[cfg(any(test, feature = "allocation-tracking"))]
pub(super) fn preflight_binary_fallback(
    message: &ServerMessage,
    recipient_format: GameDataEncoding,
    relay_cache: Option<&RelayFrameCache>,
) -> BinaryFallbackPreflight {
    preflight_binary_fallback_limited(
        message,
        recipient_format,
        relay_cache,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    )
}

/// Why `recipient` must not get a codec frame (#2057), or `None` when it
/// may. A codec frame goes only to a compact recipient that negotiated its
/// codec and reads its `enc`. A stateful frame also needs the recipient's
/// room index for this delivery at or below the sender's stream basis.
pub(crate) fn codec_withhold_reason(
    relay: CompactCodecRelay,
    encoding: GameDataEncoding,
    recipient: RecipientWireProfile,
    member_index: Option<u32>,
) -> Option<CodecWithholdReason> {
    if !(recipient.v3 && recipient.compact && recipient.codecs.contains(relay.section.codec)) {
        return Some(CodecWithholdReason::Codec);
    }
    if recipient.format != encoding {
        return Some(CodecWithholdReason::Format);
    }
    if !relay.barrier_admits(member_index) {
        return Some(CodecWithholdReason::Barrier);
    }
    None
}

/// The text of a withheld codec frame's `unsupported_format` notice (#2057).
fn codec_withhold_text(reason: CodecWithholdReason, relay: CompactCodecRelay) -> String {
    let codec = relay.section.codec.as_str();
    match reason {
        CodecWithholdReason::Codec => format!("this connection did not negotiate codec {codec}"),
        CodecWithholdReason::Format => {
            format!("the {codec} frame encoding is not this connection's game data format")
        }
        CodecWithholdReason::Barrier => format!(
            "this connection joined after the sender's last {codec} stream reset; wait for the next reset"
        ),
    }
}

/// [`preflight_binary_fallback_limited`] with the codec rules (#2057). A
/// codec frame is never converted: it is direct or withheld. The second
/// value names why the writer withheld a codec frame.
pub(super) fn preflight_relay_limited(
    message: &ServerMessage,
    recipient: RecipientWireProfile,
    member_index: Option<u32>,
    relay_cache: Option<&RelayFrameCache>,
    max_outbound_message_size: usize,
) -> (BinaryFallbackPreflight, Option<CodecWithholdReason>) {
    if let ServerMessage::GameDataBinary {
        encoding,
        codec: Some(relay),
        ..
    } = message
    {
        return match codec_withhold_reason(*relay, *encoding, recipient, member_index) {
            None => (BinaryFallbackPreflight::NotNeeded, None),
            Some(reason) => (
                BinaryFallbackPreflight::Undeliverable(codec_withhold_text(reason, *relay)),
                Some(reason),
            ),
        };
    }
    (
        preflight_binary_fallback_limited(
            message,
            recipient.format,
            relay_cache,
            max_outbound_message_size,
        ),
        None,
    )
}

pub(super) fn preflight_binary_fallback_limited(
    message: &ServerMessage,
    recipient_format: GameDataEncoding,
    relay_cache: Option<&RelayFrameCache>,
    max_outbound_message_size: usize,
) -> BinaryFallbackPreflight {
    let ServerMessage::GameDataBinary {
        encoding, payload, ..
    } = message
    else {
        return BinaryFallbackPreflight::NotNeeded;
    };
    if *encoding == recipient_format {
        return BinaryFallbackPreflight::NotNeeded;
    }
    // Decoding a compact MessagePack tree into `serde_json::Value` can amplify
    // one input byte into a heap node. Requiring the opaque source to fit the
    // outbound budget bounds both node count and string storage before any
    // fallback allocation. This affects format conversion only; direct binary
    // forwarding remains zero-copy and is checked against its encoded frame.
    if payload.len() > max_outbound_message_size {
        return BinaryFallbackPreflight::Undeliverable(format!(
            "binary fallback input is {} bytes, exceeding the decode budget of {} bytes",
            payload.len(),
            max_outbound_message_size,
        ));
    }
    if let Some(cache) = relay_cache.filter(|cache| cache.kind == RelayFrameKind::Binary) {
        return match cache.decoded_fallback.get_or_init(|| {
            let decoded = decode_binary_to_json(*encoding, payload).map(Arc::new);
            if decoded.is_ok() && *encoding == GameDataEncoding::MessagePack {
                cache
                    .message_pack_decode_unreported
                    .store(true, Ordering::Release);
            }
            decoded
        }) {
            Ok(data) => BinaryFallbackPreflight::Decoded {
                data: Arc::clone(data),
                message_pack_decodes: 0,
            },
            Err(reason) => BinaryFallbackPreflight::Undeliverable(reason.clone()),
        };
    }
    match decode_binary_to_json(*encoding, payload) {
        Ok(data) => BinaryFallbackPreflight::Decoded {
            data: Arc::new(data),
            message_pack_decodes: u64::from(*encoding == GameDataEncoding::MessagePack),
        },
        Err(reason) => BinaryFallbackPreflight::Undeliverable(reason),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SerializationWork {
    pub(super) json_encodes: u64,
    pub(super) message_pack_encodes: u64,
    pub(super) message_pack_decodes: u64,
}

#[derive(Debug, Clone)]
pub(super) struct MaterializedFrame {
    pub(super) frame: Message,
    pub(super) work: SerializationWork,
    /// A rare error, boxed to keep each cached frame slot small: the relay
    /// cache holds several slots inline.
    binary_encode_error: Option<Box<str>>,
}

#[derive(Debug, Clone)]
pub(super) enum GameDataMaterializationError {
    InvalidV3Stamp,
    Serialization(String),
    Undeliverable(String),
    MessageTooLarge { size: usize, max: usize },
}

#[derive(Debug, Clone, Copy)]
enum RelayFrameCohort {
    TextV2,
    TextV3,
    BinaryDirectV2,
    BinaryDirectV3,
    BinaryFallbackV2,
    BinaryFallbackV3,
    /// Compact frame of a text source: `enc=json` (#2049).
    CompactText,
    /// Compact frame of a binary source in the recipient's own format.
    CompactBinaryDirect,
    /// Compact `enc=json` frame of a binary source decoded to JSON.
    CompactBinaryFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayFrameKind {
    Text,
    Binary,
}

impl RelayFrameCohort {
    const fn kind(self) -> RelayFrameKind {
        match self {
            Self::TextV2 | Self::TextV3 | Self::CompactText => RelayFrameKind::Text,
            Self::BinaryDirectV2
            | Self::BinaryDirectV3
            | Self::BinaryFallbackV2
            | Self::BinaryFallbackV3
            | Self::CompactBinaryDirect
            | Self::CompactBinaryFallback => RelayFrameKind::Binary,
        }
    }

    /// Whether this cohort reads the shared decoded JSON tree of a binary
    /// source.
    const fn is_binary_fallback(self) -> bool {
        matches!(
            self,
            Self::BinaryFallbackV2 | Self::BinaryFallbackV3 | Self::CompactBinaryFallback
        )
    }

    /// The opposite protocol cohort of the same relay frame kind, whose frame
    /// carries the identical `head + data` body. Direct binary frames are
    /// cohort-unique and have no sibling.
    const fn sibling_text_cohort(self) -> Option<Self> {
        match self {
            Self::TextV2 => Some(Self::TextV3),
            Self::TextV3 => Some(Self::TextV2),
            Self::BinaryFallbackV2 => Some(Self::BinaryFallbackV3),
            Self::BinaryFallbackV3 => Some(Self::BinaryFallbackV2),
            Self::BinaryDirectV2
            | Self::BinaryDirectV3
            | Self::CompactText
            | Self::CompactBinaryDirect
            | Self::CompactBinaryFallback => None,
        }
    }
}

type CachedFrameSlot = OnceLock<Result<MaterializedFrame, GameDataMaterializationError>>;

#[derive(Debug)]
pub(crate) struct RelayFrameCache {
    kind: RelayFrameKind,
    // Text and binary relays are mutually exclusive for one logical message,
    // so their v2/v3 slots can share storage instead of reserving six full
    // MaterializedFrame results for every shared relay.
    primary_v2: CachedFrameSlot,
    primary_v3: CachedFrameSlot,
    /// The binary fallback of a v2 recipient, or the compact frame of a
    /// text source: a text relay has no fallback (#2049).
    fallback_v2: CachedFrameSlot,
    fallback_v3: CachedFrameSlot,
    /// The two compact frames of a binary source (#2049): direct, then
    /// fallback. Boxed on first use, so a relay with no compact binary
    /// recipient keeps its size.
    compact_binary: OnceLock<Box<[CachedFrameSlot; 2]>>,
    decoded_fallback: OnceLock<Result<Arc<serde_json::Value>, String>>,
    message_pack_decode_unreported: AtomicBool,
}

impl RelayFrameCache {
    pub(crate) fn for_message(message: &ServerMessage) -> Option<Self> {
        let kind = if message.text_game_data().is_some() {
            RelayFrameKind::Text
        } else if matches!(message, ServerMessage::GameDataBinary { .. }) {
            RelayFrameKind::Binary
        } else {
            return None;
        };
        Some(Self {
            kind,
            primary_v2: OnceLock::new(),
            primary_v3: OnceLock::new(),
            fallback_v2: OnceLock::new(),
            fallback_v3: OnceLock::new(),
            compact_binary: OnceLock::new(),
            decoded_fallback: OnceLock::new(),
            message_pack_decode_unreported: AtomicBool::new(false),
        })
    }

    fn supports(&self, cohort: RelayFrameCohort) -> bool {
        self.kind == cohort.kind()
    }

    fn slot(&self, cohort: RelayFrameCohort) -> &CachedFrameSlot {
        match cohort {
            RelayFrameCohort::TextV2 | RelayFrameCohort::BinaryDirectV2 => &self.primary_v2,
            RelayFrameCohort::TextV3 | RelayFrameCohort::BinaryDirectV3 => &self.primary_v3,
            RelayFrameCohort::BinaryFallbackV2 | RelayFrameCohort::CompactText => &self.fallback_v2,
            RelayFrameCohort::BinaryFallbackV3 => &self.fallback_v3,
            RelayFrameCohort::CompactBinaryDirect => &self.compact_binary_slots()[0],
            RelayFrameCohort::CompactBinaryFallback => &self.compact_binary_slots()[1],
        }
    }

    fn compact_binary_slots(&self) -> &[CachedFrameSlot; 2] {
        self.compact_binary
            .get_or_init(|| Box::new([OnceLock::new(), OnceLock::new()]))
    }

    fn materialize(
        &self,
        cohort: RelayFrameCohort,
        initialize: impl FnOnce() -> Result<MaterializedFrame, GameDataMaterializationError>,
    ) -> Result<MaterializedFrame, GameDataMaterializationError> {
        let mut initialized = false;
        let cached = self.slot(cohort).get_or_init(|| {
            initialized = true;
            initialize()
        });
        let mut materialized = cached.clone()?;
        if initialized {
            if cohort.is_binary_fallback()
                && self
                    .message_pack_decode_unreported
                    .swap(false, Ordering::AcqRel)
            {
                materialized.work.message_pack_decodes =
                    materialized.work.message_pack_decodes.saturating_add(1);
            }
        } else {
            materialized.work = SerializationWork::default();
            materialized.binary_encode_error = None;
        }
        Ok(materialized)
    }
}

/// Apply the exact per-recipient game-data wire projection synchronously.
///
/// Production calls this immediately before the socket write. The allocation
/// benchmark sends the same returned Axum frame to an in-memory ledger, so the
/// measurement cannot drift from v2 field stripping, the v3 binary envelope,
/// or MessagePack-to-JSON fallback.
#[cfg(any(test, feature = "allocation-tracking"))]
pub(super) fn materialize_game_data_frame(
    message: &ServerMessage,
    recipient_supports_v3: bool,
    recipient_format: GameDataEncoding,
    fallback_preflight: BinaryFallbackPreflight,
    relay_cache: Option<&RelayFrameCache>,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    materialize_game_data_frame_limited(
        message,
        RecipientWireProfile::legacy(recipient_supports_v3, recipient_format),
        fallback_preflight,
        relay_cache,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    )
}

/// [`materialize_game_data_frame`] for a recipient that negotiated
/// `compact_game_data` (#2049).
#[cfg(test)]
pub(super) fn materialize_compact_game_data_frame(
    message: &ServerMessage,
    recipient_format: GameDataEncoding,
    fallback_preflight: BinaryFallbackPreflight,
    relay_cache: Option<&RelayFrameCache>,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    materialize_game_data_frame_limited(
        message,
        RecipientWireProfile::compact(recipient_format),
        fallback_preflight,
        relay_cache,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    )
}

fn materialize_game_data_frame_limited(
    message: &ServerMessage,
    recipient: RecipientWireProfile,
    fallback_preflight: BinaryFallbackPreflight,
    relay_cache: Option<&RelayFrameCache>,
    max_outbound_message_size: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    let recipient_supports_v3 = recipient.v3;
    let recipient_format = recipient.format;
    // A codec frame is never converted (#2057). The writer's preflight
    // withholds it from every other recipient; this check fails closed if a
    // path skips that preflight.
    if let ServerMessage::GameDataBinary {
        encoding,
        codec: Some(relay),
        ..
    } = message
    {
        // The writer's preflight withheld it: the direct cohort never reads
        // the preflight, so stop here.
        if let BinaryFallbackPreflight::Undeliverable(reason) = &fallback_preflight {
            return Err(GameDataMaterializationError::Undeliverable(reason.clone()));
        }
        if !(recipient.v3
            && recipient.compact
            && recipient.codecs.contains(relay.section.codec)
            && recipient_format == *encoding)
        {
            return Err(GameDataMaterializationError::Undeliverable(
                codec_withhold_text(CodecWithholdReason::Codec, *relay),
            ));
        }
    }
    let text = message.text_game_data().is_some();
    let cohort = match message {
        _ if text && recipient.compact => RelayFrameCohort::CompactText,
        ServerMessage::GameDataBinary { encoding, .. } if recipient.compact => {
            if *encoding == recipient_format {
                RelayFrameCohort::CompactBinaryDirect
            } else {
                RelayFrameCohort::CompactBinaryFallback
            }
        }
        _ if text && recipient_supports_v3 => RelayFrameCohort::TextV3,
        _ if text => RelayFrameCohort::TextV2,
        ServerMessage::GameDataBinary { encoding, .. }
            if *encoding == recipient_format && recipient_supports_v3 =>
        {
            RelayFrameCohort::BinaryDirectV3
        }
        ServerMessage::GameDataBinary { encoding, .. } if *encoding == recipient_format => {
            RelayFrameCohort::BinaryDirectV2
        }
        ServerMessage::GameDataBinary { .. } if recipient_supports_v3 => {
            RelayFrameCohort::BinaryFallbackV3
        }
        ServerMessage::GameDataBinary { .. } => RelayFrameCohort::BinaryFallbackV2,
        _ => {
            return Err(GameDataMaterializationError::Serialization(
                "game-data materializer received a non-game-data message".to_string(),
            ));
        }
    };
    if recipient.compact {
        if let Some(cache) = relay_cache.filter(|cache| cache.supports(cohort)) {
            return cache.materialize(cohort, || {
                materialize_compact_frame(
                    message,
                    cohort,
                    fallback_preflight,
                    max_outbound_message_size,
                )
            });
        }
        return materialize_compact_frame(
            message,
            cohort,
            fallback_preflight,
            max_outbound_message_size,
        );
    }
    if let Some(cache) = relay_cache.filter(|cache| cache.supports(cohort)) {
        return cache.materialize(cohort, || {
            materialize_game_data_frame_shared_body(
                cache,
                cohort,
                message,
                recipient_supports_v3,
                recipient_format,
                fallback_preflight,
                max_outbound_message_size,
            )
        });
    }
    materialize_game_data_frame_uncached(
        message,
        recipient_supports_v3,
        recipient_format,
        fallback_preflight,
        max_outbound_message_size,
    )
}

fn materialize_game_data_frame_uncached(
    message: &ServerMessage,
    recipient_supports_v3: bool,
    recipient_format: GameDataEncoding,
    fallback_preflight: BinaryFallbackPreflight,
    max_outbound_message_size: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    match message {
        ServerMessage::GameData {
            from_player,
            data,
            seq,
            epoch,
            class,
            key,
            ..
        } => {
            // Same fail-closed stamp contract as the binary carrier below: a
            // v3 recipient must never observe a partially-stamped relay frame,
            // which would silently break gap accountability. Stamps must also
            // be non-zero, mirroring the binary encoders' gate, so both
            // carriers share one contract. Production construction sites
            // stamp-or-suppress (`next_relay_stamp_in_room`), so reaching this
            // arm means an internal contract breach.
            if recipient_supports_v3 {
                gated_relay_stamps(*seq, *epoch)?;
            }
            let frame = if !recipient_supports_v3
                && (seq.is_some() || epoch.is_some() || class.is_some() || key.is_some())
            {
                serialize_json_relay_frame_limited(
                    &LegacyGameDataEnvelope::new(*from_player, data),
                    data,
                    max_outbound_message_size,
                )
            } else {
                serialize_json_relay_frame_limited(message, data, max_outbound_message_size)
            }?;
            Ok(MaterializedFrame {
                frame,
                work: SerializationWork {
                    json_encodes: 1,
                    ..SerializationWork::default()
                },
                binary_encode_error: None,
            })
        }
        ServerMessage::GameDataRaw {
            from_player,
            data,
            seq,
            epoch,
            ..
        } => {
            // The same stamp contract as `GameData` above. The frame is built
            // without serde: the cohort suffix already leaves out the v3
            // fields for a pre-v3 recipient, as `LegacyGameDataEnvelope` does.
            if recipient_supports_v3 {
                gated_relay_stamps(*seq, *epoch)?;
            }
            let frame = raw_game_data_frame(
                *from_player,
                data.get(),
                message,
                recipient_supports_v3,
                max_outbound_message_size,
            )?;
            // Joining the parts is no JSON encode, so the work is zero.
            Ok(MaterializedFrame {
                frame,
                work: SerializationWork::default(),
                binary_encode_error: None,
            })
        }
        ServerMessage::GameDataBinary {
            from_player,
            encoding,
            payload,
            seq,
            epoch,
            class,
            key,
            ..
        } => {
            let (seq, epoch) = if recipient_supports_v3 {
                // Gate before the carrier split: the text fallback projection
                // below must never carry the zero stamps the binary encoder
                // rejects, so both sides of the split share one contract.
                let (seq, epoch) = gated_relay_stamps(*seq, *epoch)?;
                (Some(seq), Some(epoch))
            } else {
                (None, None)
            };

            let binary_encode_error = if recipient_format == *encoding {
                match encode_binary_game_data_limited(
                    *from_player,
                    *encoding,
                    payload,
                    seq,
                    epoch,
                    max_outbound_message_size,
                ) {
                    Ok(frame_bytes) => {
                        return Ok(MaterializedFrame {
                            frame: Message::Binary(frame_bytes),
                            work: SerializationWork {
                                message_pack_encodes: u64::from(
                                    seq.is_some() || *encoding == GameDataEncoding::MessagePack,
                                ),
                                ..SerializationWork::default()
                            },
                            binary_encode_error: None,
                        });
                    }
                    Err(GameDataMaterializationError::Serialization(error)) => {
                        Some(error.into_boxed_str())
                    }
                    Err(error @ GameDataMaterializationError::MessageTooLarge { .. }) => {
                        return Err(error);
                    }
                    Err(
                        GameDataMaterializationError::InvalidV3Stamp
                        | GameDataMaterializationError::Undeliverable(_),
                    ) => {
                        return Err(GameDataMaterializationError::Serialization(
                            "binary encoder returned an invalid error class".to_string(),
                        ));
                    }
                }
            } else {
                None
            };

            let (data, message_pack_decodes) = match fallback_preflight {
                BinaryFallbackPreflight::NotNeeded => (
                    decode_binary_to_json(*encoding, payload)
                        .map(Arc::new)
                        .map_err(GameDataMaterializationError::Undeliverable)?,
                    u64::from(*encoding == GameDataEncoding::MessagePack),
                ),
                BinaryFallbackPreflight::Decoded {
                    data,
                    message_pack_decodes,
                } => (data, message_pack_decodes),
                BinaryFallbackPreflight::Undeliverable(reason) => {
                    return Err(GameDataMaterializationError::Undeliverable(reason));
                }
            };
            // A v3 JSON fallback echoes the payload's class and key (#2049),
            // as a text relay does; the frozen v2 form has neither.
            let (class, key) = if recipient_supports_v3 {
                (*class, *key)
            } else {
                (None, None)
            };
            let fallback = BorrowedGameDataEnvelope::new(
                *from_player,
                data.as_ref(),
                RelayStampEcho {
                    seq,
                    epoch,
                    class,
                    key,
                },
            );
            let frame = serialize_json_fallback_frame_limited(
                &fallback,
                payload.len(),
                max_outbound_message_size,
            )?;
            Ok(MaterializedFrame {
                frame,
                work: SerializationWork {
                    json_encodes: 1,
                    message_pack_decodes,
                    ..SerializationWork::default()
                },
                binary_encode_error,
            })
        }
        _ => Err(GameDataMaterializationError::Serialization(
            "game-data materializer received a non-game-data message".to_string(),
        )),
    }
}

/// Build the compact frame (#2049) of one relayed game-data message for a
/// recipient that negotiated `compact_game_data`.
///
/// The frame carries the sender index, `seq`, the class and its key, and the
/// payload. Every field belongs to the message, so one frame serves every
/// compact recipient of the same cohort. A text source and a binary source
/// decoded to JSON go out as `enc=json`; a binary source in the recipient's
/// format goes out with its own encoding and its bytes as received. The same
/// stamp contract as the v3 JSON and MessagePack frames applies: a missing
/// stamp or sender index fails closed.
fn materialize_compact_frame(
    message: &ServerMessage,
    cohort: RelayFrameCohort,
    fallback_preflight: BinaryFallbackPreflight,
    max_outbound_message_size: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    let (seq, epoch, class, key, sender_index, codec) = if let Some(text) = message.text_game_data()
    {
        (
            text.seq,
            text.epoch,
            text.class,
            text.key,
            text.sender_index,
            None,
        )
    } else if let ServerMessage::GameDataBinary {
        seq,
        epoch,
        class,
        key,
        sender_index,
        codec,
        ..
    } = message
    {
        (
            *seq,
            *epoch,
            *class,
            *key,
            *sender_index,
            codec.map(|relay| relay.section),
        )
    } else {
        return Err(GameDataMaterializationError::Serialization(
            "compact materializer received a non-game-data message".to_string(),
        ));
    };
    let (seq, _epoch) = gated_relay_stamps(seq, epoch)?;
    let sender_index = sender_index.ok_or(GameDataMaterializationError::InvalidV3Stamp)?;
    let delivery = CompactDelivery::from_class_and_key(class, key).ok_or_else(|| {
        GameDataMaterializationError::Serialization(
            "compact frame has an invalid delivery class and key".to_string(),
        )
    })?;
    let mut work = SerializationWork::default();
    // Every byte before the payload. A JSON payload is serialized within the
    // rest of the cap, so an oversized one stops at the limit.
    let envelope_len = CompactServerFrame::Broadcast {
        encoding: GameDataEncoding::Json,
        delivery,
        sender_index,
        seq,
        codec,
        payload: &[],
    }
    .encoded_len();
    // The JSON text of a decoded payload, kept alive while the frame borrows it.
    let encoded_json: Vec<u8>;
    let (encoding, payload): (GameDataEncoding, &[u8]) = match (cohort, message) {
        (RelayFrameCohort::CompactText, ServerMessage::GameDataRaw { data, .. }) => {
            (GameDataEncoding::Json, data.get().as_bytes())
        }
        (RelayFrameCohort::CompactText, ServerMessage::GameData { data, .. }) => {
            encoded_json = compact_json_payload_limited(
                data,
                envelope_len,
                estimated_json_value_len(data).unwrap_or(JSON_RELAY_HEADROOM),
                max_outbound_message_size,
            )?;
            work.json_encodes = 1;
            (GameDataEncoding::Json, encoded_json.as_slice())
        }
        (
            RelayFrameCohort::CompactBinaryDirect,
            ServerMessage::GameDataBinary {
                encoding, payload, ..
            },
        ) => (*encoding, payload.as_ref()),
        (
            RelayFrameCohort::CompactBinaryFallback,
            ServerMessage::GameDataBinary {
                encoding, payload, ..
            },
        ) => {
            let (data, message_pack_decodes) = match fallback_preflight {
                BinaryFallbackPreflight::NotNeeded => (
                    decode_binary_to_json(*encoding, payload)
                        .map(Arc::new)
                        .map_err(GameDataMaterializationError::Undeliverable)?,
                    u64::from(*encoding == GameDataEncoding::MessagePack),
                ),
                BinaryFallbackPreflight::Decoded {
                    data,
                    message_pack_decodes,
                } => (data, message_pack_decodes),
                BinaryFallbackPreflight::Undeliverable(reason) => {
                    return Err(GameDataMaterializationError::Undeliverable(reason));
                }
            };
            encoded_json = compact_json_payload_limited(
                data.as_ref(),
                envelope_len,
                payload.len().saturating_add(JSON_RELAY_HEADROOM),
                max_outbound_message_size,
            )?;
            work.json_encodes = 1;
            work.message_pack_decodes = message_pack_decodes;
            (GameDataEncoding::Json, encoded_json.as_slice())
        }
        _ => {
            return Err(GameDataMaterializationError::Serialization(
                "compact cohort does not match the game-data carrier".to_string(),
            ));
        }
    };
    // A codec body is relayed as received, never converted (#2057).
    if codec.is_some() && !matches!(cohort, RelayFrameCohort::CompactBinaryDirect) {
        return Err(GameDataMaterializationError::Serialization(
            "a codec frame can only take the direct compact cohort".to_string(),
        ));
    }
    let frame = CompactServerFrame::Broadcast {
        encoding,
        delivery,
        sender_index,
        seq,
        codec,
        payload,
    };
    let len = frame.encoded_len();
    if len > max_outbound_message_size {
        return Err(GameDataMaterializationError::MessageTooLarge {
            size: len,
            max: max_outbound_message_size,
        });
    }
    let mut wire = Vec::new();
    encode_compact_server_frame(&frame, &mut wire)
        .map_err(|error| GameDataMaterializationError::Serialization(error.to_string()))?;
    Ok(MaterializedFrame {
        frame: Message::Binary(wire.into()),
        work,
        binary_encode_error: None,
    })
}

/// Serialize the JSON payload of a compact frame (#2049) within what the
/// frame cap leaves after the frame's `envelope_len` bytes.
fn compact_json_payload_limited(
    value: &serde_json::Value,
    envelope_len: usize,
    initial_capacity: usize,
    max_outbound_message_size: usize,
) -> Result<Vec<u8>, GameDataMaterializationError> {
    let too_large = |size: usize| GameDataMaterializationError::MessageTooLarge {
        size,
        max: max_outbound_message_size,
    };
    let budget = max_outbound_message_size
        .checked_sub(envelope_len)
        .ok_or_else(|| too_large(envelope_len))?;
    serialize_json_bytes_limited(value, budget, initial_capacity, "compact JSON").map_err(|error| {
        match error {
            BoundedSerializationError::MessageTooLarge { size, .. } => {
                too_large(size.saturating_add(envelope_len))
            }
            BoundedSerializationError::Serialization(error) => {
                GameDataMaterializationError::Serialization(error)
            }
        }
    })
}

/// The relay stamp contract shared by every v3 projection (cached and
/// uncached, text and binary): both stamps must be present and non-zero, or
/// the projection fails closed.
fn gated_relay_stamps(
    seq: Option<u64>,
    epoch: Option<u32>,
) -> Result<(u64, u32), GameDataMaterializationError> {
    match (seq, epoch) {
        (Some(seq), Some(epoch)) if seq != 0 && epoch != 0 => Ok((seq, epoch)),
        _ => Err(GameDataMaterializationError::InvalidV3Stamp),
    }
}

/// Cached projection of one relay cohort.
///
/// Both protocol cohorts of a relay frame kind serialize the identical
/// `head + data` body, so whichever cohort initializes first performs the one
/// full struct serialization and the sibling cohort derives its frame by
/// copying that body — everything before the sibling's cohort suffix — and
/// appending its own exact suffix. Wire output stays byte-identical to the
/// direct serialization; mixed v2+v3 rooms pay one `data`-tree encode per
/// relay instead of one per cohort (#636 candidate 1).
fn materialize_game_data_frame_shared_body(
    cache: &RelayFrameCache,
    cohort: RelayFrameCohort,
    message: &ServerMessage,
    recipient_supports_v3: bool,
    recipient_format: GameDataEncoding,
    fallback_preflight: BinaryFallbackPreflight,
    max_outbound_message_size: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    // Cohort-specific contract first: a v3 recipient must never observe a
    // partially-stamped relay frame, and this gate must hold no matter which
    // cohort of the relay initialized first (the sibling cohort may be a
    // stamp-free frozen-v2 frame).
    if recipient_supports_v3 {
        let stamps = match message {
            ServerMessage::GameDataBinary { seq, epoch, .. } => Some((*seq, *epoch)),
            _ => message.text_game_data().map(|text| (text.seq, text.epoch)),
        };
        let Some((seq, epoch)) = stamps else {
            return Err(GameDataMaterializationError::Serialization(
                "game-data materializer received a non-game-data message".to_string(),
            ));
        };
        gated_relay_stamps(seq, epoch)?;
    }

    // Derive from the sibling cohort's frame when one exists: its bytes up to
    // the sibling's suffix are this cohort's exact head plus `data` body.
    if let Some(sibling_cohort) = cohort.sibling_text_cohort() {
        if let Some(Ok(sibling)) = cache.slot(sibling_cohort).get() {
            return derive_relay_frame_from_sibling(
                &sibling.frame,
                sibling_cohort,
                cohort,
                message,
                recipient_supports_v3,
                max_outbound_message_size,
            );
        }
    }

    // First cohort of this relay: the full struct serialization. The sibling
    // cohort derives its frame from these bytes instead of re-encoding.
    materialize_game_data_frame_uncached(
        message,
        recipient_supports_v3,
        recipient_format,
        fallback_preflight,
        max_outbound_message_size,
    )
}

/// Byte length of the frozen-v2 relay suffix: the two closing braces after
/// the shared `head + data` body.
const FROZEN_V2_SUFFIX_LEN: usize = 2;

/// Byte length of a cohort's exact suffix after the shared `head + data`
/// body: the frozen-v2 constant `}}`, or the v3 delivery-stamp suffix
/// measured on the stack.
fn relay_frame_suffix_len(
    cohort: RelayFrameCohort,
    message: &ServerMessage,
) -> Result<usize, GameDataMaterializationError> {
    if matches!(
        cohort,
        RelayFrameCohort::TextV3 | RelayFrameCohort::BinaryFallbackV3
    ) {
        measure_relay_frame_suffix(message)
    } else {
        Ok(FROZEN_V2_SUFFIX_LEN)
    }
}

/// Write this cohort's exact suffix (everything after the shared body) into
/// `writer`: `}}` for the frozen-v2 envelope, or the comma-spliced v3 stamp
/// fields `,"seq":…,"epoch":…[,"class":…][,"key":…]` plus both closing braces.
///
/// The field scaffolding mirrors the envelope structs' declaration order.
/// serde_json emits plain decimal integers, so `write!` reproduces them
/// byte-for-byte, and the echoed delivery class is serialized by serde
/// itself. The wire-identity tests pin the exact bytes against the struct
/// serialization, and the checked-in bench digests pin the relay payloads.
fn write_relay_frame_suffix<W: std::io::Write>(
    writer: &mut W,
    message: &ServerMessage,
    recipient_supports_v3: bool,
) -> std::io::Result<()> {
    if !recipient_supports_v3 {
        writer.write_all(b"}}")?;
        return Ok(());
    }
    let (seq, epoch, class, key) = relay_stamp_fields(message);
    write!(writer, ",\"seq\":{seq},\"epoch\":{epoch}")?;
    if let Some(class) = class {
        write!(writer, ",\"class\":")?;
        serde_json::to_writer(&mut *writer, &class)?;
    }
    if let Some(key) = key {
        write!(writer, ",\"key\":{key}")?;
    }
    writer.write_all(b"}}")
}

/// Measure the v3 stamp suffix without touching the heap.
fn measure_relay_frame_suffix(
    message: &ServerMessage,
) -> Result<usize, GameDataMaterializationError> {
    let mut buffer = [0u8; RELAY_SUFFIX_SCRATCH_LEN];
    relay_frame_suffix_text(&mut buffer, message, true).map(str::len)
}

/// The scratch buffer for one relay frame suffix. The suffix is at most ~83
/// bytes (20-digit seq, 10-digit epoch, longest class and key names); any
/// breach fails closed.
const RELAY_SUFFIX_SCRATCH_LEN: usize = 128;

/// Write this cohort's relay frame suffix into `buffer`, with no heap use,
/// and return it.
fn relay_frame_suffix_text<'a>(
    buffer: &'a mut [u8; RELAY_SUFFIX_SCRATCH_LEN],
    message: &ServerMessage,
    recipient_supports_v3: bool,
) -> Result<&'a str, GameDataMaterializationError> {
    let mut cursor = buffer.as_mut_slice();
    write_relay_frame_suffix(&mut cursor, message, recipient_supports_v3).map_err(|error| {
        GameDataMaterializationError::Serialization(format!(
            "relay stamp suffix exceeded its scratch buffer: {error}"
        ))
    })?;
    // The cursor only shrinks, so this cannot underflow; the checked form
    // keeps the arithmetic panic-policy-clean.
    let len = RELAY_SUFFIX_SCRATCH_LEN
        .checked_sub(cursor.len())
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "relay stamp suffix measurement underflowed".to_string(),
            )
        })?;
    let written = buffer.get(..len).ok_or_else(|| {
        GameDataMaterializationError::Serialization(
            "relay stamp suffix length exceeds its scratch buffer".to_string(),
        )
    })?;
    std::str::from_utf8(written).map_err(|error| {
        GameDataMaterializationError::Serialization(format!(
            "relay stamp suffix is not UTF-8: {error}"
        ))
    })
}

/// The `GameData` wire form up to the sender id.
const RAW_GAME_DATA_HEAD: &str = r#"{"type":"GameData","data":{"from_player":""#;
/// The `GameData` wire form between the sender id and the payload.
const RAW_GAME_DATA_PAYLOAD_KEY: &str = r#"","data":"#;

/// Build the text frame of a `GameDataRaw` message without serde: a fixed
/// head with the sender id, the payload as received, and the cohort suffix.
/// The frame is the `GameData` wire form, its buffer has the exact length,
/// and it needs no UTF-8 scan because each part is already a `str`.
fn raw_game_data_frame(
    from_player: PlayerId,
    payload: &str,
    message: &ServerMessage,
    recipient_supports_v3: bool,
    max: usize,
) -> Result<Message, GameDataMaterializationError> {
    let mut sender_buffer = uuid::Uuid::encode_buffer();
    let sender: &str = from_player.hyphenated().encode_lower(&mut sender_buffer);
    let mut suffix_buffer = [0u8; RELAY_SUFFIX_SCRATCH_LEN];
    let suffix = relay_frame_suffix_text(&mut suffix_buffer, message, recipient_supports_v3)?;
    let parts = [
        RAW_GAME_DATA_HEAD,
        sender,
        RAW_GAME_DATA_PAYLOAD_KEY,
        payload,
        suffix,
    ];
    let len = parts
        .iter()
        .try_fold(0usize, |len, part| len.checked_add(part.len()))
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "raw relay frame capacity overflow".to_string(),
            )
        })?;
    if len > max {
        return Err(GameDataMaterializationError::MessageTooLarge { size: len, max });
    }
    let mut frame = String::new();
    frame.try_reserve_exact(len).map_err(|error| {
        GameDataMaterializationError::Serialization(format!(
            "failed to reserve raw relay frame capacity: {error}"
        ))
    })?;
    for part in parts {
        frame.push_str(part);
    }
    Ok(Message::Text(frame.into()))
}

/// `(seq, epoch, class, key)` for the v3 stamp suffix of one relay message.
/// Both stamps are gated non-`None` before the suffix is written. A binary
/// carrier echoes the class and key of a compact sender (#2049).
fn relay_stamp_fields(
    message: &ServerMessage,
) -> (
    u64,
    u32,
    Option<crate::protocol::DeliveryClass>,
    Option<u32>,
) {
    if let Some(text) = message.text_game_data() {
        return (
            text.seq.unwrap_or_default(),
            text.epoch.unwrap_or_default(),
            text.class,
            text.key,
        );
    }
    match message {
        ServerMessage::GameDataBinary {
            seq,
            epoch,
            class,
            key,
            ..
        } => (
            seq.unwrap_or_default(),
            epoch.unwrap_or_default(),
            *class,
            *key,
        ),
        _ => (0, 0, None, None),
    }
}

/// Assemble a sibling cohort's frame from the shared relay body plus this
/// cohort's exact suffix. The body bytes are copied verbatim from the
/// sibling's already-serialized frame, so the wire output is byte-identical
/// to a direct serialization without walking the `data` tree again.
fn derive_relay_frame_from_sibling(
    sibling_frame: &Message,
    sibling_cohort: RelayFrameCohort,
    cohort: RelayFrameCohort,
    message: &ServerMessage,
    recipient_supports_v3: bool,
    max_outbound_message_size: usize,
) -> Result<MaterializedFrame, GameDataMaterializationError> {
    let source = match sibling_frame {
        Message::Text(text) => text.as_str(),
        _ => {
            return Err(GameDataMaterializationError::Serialization(
                "relay sibling frame is not text".to_string(),
            ));
        }
    };
    let body_len = source
        .len()
        .checked_sub(relay_frame_suffix_len(sibling_cohort, message)?)
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "relay sibling frame is shorter than its cohort suffix".to_string(),
            )
        })?;
    let suffix_len = relay_frame_suffix_len(cohort, message)?;
    let total_len = body_len.checked_add(suffix_len).ok_or_else(|| {
        GameDataMaterializationError::Serialization("relay frame capacity overflow".to_string())
    })?;
    if total_len > max_outbound_message_size {
        // The full-build path reports the first write chunk that crossed the
        // limit, so its logged `size` can be smaller than the exact total
        // reported here; the send/fail decision is identical.
        return Err(GameDataMaterializationError::MessageTooLarge {
            size: total_len,
            max: max_outbound_message_size,
        });
    }
    let mut text = String::new();
    text.try_reserve_exact(total_len).map_err(|error| {
        GameDataMaterializationError::Serialization(format!(
            "failed to reserve relay frame capacity: {error}"
        ))
    })?;
    // `str::get` also refuses a cut that is not on a character boundary.
    let body = source.get(..body_len).ok_or_else(|| {
        GameDataMaterializationError::Serialization(
            "relay sibling body length exceeds its frame".to_string(),
        )
    })?;
    let mut suffix_buffer = [0u8; RELAY_SUFFIX_SCRATCH_LEN];
    let suffix = relay_frame_suffix_text(&mut suffix_buffer, message, recipient_supports_v3)?;
    // Both parts are `str`, so the frame is UTF-8 with no scan of its bytes.
    text.push_str(body);
    text.push_str(suffix);
    Ok(MaterializedFrame {
        frame: Message::Text(text.into()),
        // The shared body was copied, not re-encoded: this cohort performs no
        // codec work of its own.
        work: SerializationWork::default(),
        binary_encode_error: None,
    })
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ImmediateSendError {
    #[error("failed to serialize server message: {0}")]
    Serialization(#[source] serde_json::Error),
    #[error("failed to write server message: {0}")]
    Socket(#[source] axum::Error),
    #[error("encoded server message is {size} bytes, exceeding the outbound limit of {max} bytes")]
    MessageTooLarge { size: usize, max: usize },
}

pub(super) async fn send_immediate_server_message(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &ServerMessage,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) -> Result<(), ImmediateSendError> {
    let payload = serialize_json_text_limited(message, max_outbound_message_size, 256, "JSON")
        .map_err(|error| match error {
            BoundedSerializationError::MessageTooLarge { size, max } => {
                ImmediateSendError::MessageTooLarge { size, max }
            }
            BoundedSerializationError::Serialization(message) => {
                let err = serde_json::Error::io(std::io::Error::other(message));
                tracing::error!(error = %err, "Failed to serialize server message");
                ImmediateSendError::Serialization(err)
            }
        })?;

    let payload_len = payload.len();
    sender
        .send(Message::Text(payload.into()))
        .await
        .map_err(ImmediateSendError::Socket)?;
    // The immediate path bypasses the queue write leaf, so it charges the
    // egress counter itself: this is an application frame on the wire, and
    // the teardown farewell/report flushes must count like their live-path
    // siblings do.
    metrics.record_websocket_egress_bytes(payload_len as u64);
    Ok(())
}

pub(super) async fn send_single_message(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: Arc<ServerMessage>,
    relay_cache: Option<&RelayFrameCache>,
    player_id: &PlayerId,
    recipient: RecipientWireProfile,
    fallback_preflight: BinaryFallbackPreflight,
    metadata: Option<DataDeliveryMetadata>,
    accounting: &mut SendAccounting<'_>,
) -> Result<SendDisposition, SendMessageError> {
    send_single_message_ref(
        sender,
        message.as_ref(),
        relay_cache,
        player_id,
        recipient,
        fallback_preflight,
        metadata,
        accounting,
    )
    .await
}

pub(super) async fn send_single_message_ref(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &ServerMessage,
    relay_cache: Option<&RelayFrameCache>,
    player_id: &PlayerId,
    recipient: RecipientWireProfile,
    fallback_preflight: BinaryFallbackPreflight,
    metadata: Option<DataDeliveryMetadata>,
    accounting: &mut SendAccounting<'_>,
) -> Result<SendDisposition, SendMessageError> {
    let max_outbound_message_size = accounting.server.config().max_outbound_message_size;
    let recipient_supports_v3 = recipient.v3;
    match project_outbound_frame(
        message,
        relay_cache,
        player_id,
        recipient,
        fallback_preflight,
        max_outbound_message_size,
    )? {
        OutboundProjection::Frame(frame) => {
            send_materialized_frame(
                sender,
                frame,
                player_id,
                max_outbound_message_size,
                &accounting.server.metrics(),
            )
            .await?;
            Ok(SendDisposition::Written)
        }
        OutboundProjection::DropBeforeWrite => {
            accounting.complete_rejected_before_write();
            Ok(SendDisposition::AccountedDrop)
        }
        OutboundProjection::Undeliverable {
            from_player,
            encoding,
            reason,
        } => {
            notify_on_undeliverable(
                sender,
                from_player,
                encoding,
                reason,
                player_id,
                recipient_supports_v3,
                metadata,
                accounting,
            )
            .await
        }
    }
}

/// What one queued server message becomes on one recipient's wire.
///
/// Projection does no socket I/O and resolves no accounting, so a writer can
/// project a message before it decides how to write it. It can still log.
#[derive(Debug)]
pub(super) enum OutboundProjection {
    /// The frame to write.
    Frame(Message),
    /// A protocol-v3-only message on a pre-v3 connection. The writer accounts
    /// it as rejected before write: no byte reached the sink.
    DropBeforeWrite,
    /// Binary game data that cannot be converted for this recipient. The
    /// writer counts the omission, then reports it or closes the connection.
    Undeliverable {
        from_player: PlayerId,
        encoding: GameDataEncoding,
        reason: String,
    },
}

/// Materialize the frame `message` becomes for this recipient, or the reason
/// no frame is written.
///
/// This applies the per-recipient protocol projections (v3 stamps, v2-only
/// roster metadata, spectator fan-out slimming, the v3-only gate). Encoding is
/// capped at `max_outbound_message_size`, so an over-limit frame fails here
/// with `MessageTooLarge`. The write checks the final frame size again.
pub(super) fn project_outbound_frame(
    message: &ServerMessage,
    relay_cache: Option<&RelayFrameCache>,
    player_id: &PlayerId,
    recipient: RecipientWireProfile,
    fallback_preflight: BinaryFallbackPreflight,
    max_outbound_message_size: usize,
) -> Result<OutboundProjection, SendMessageError> {
    // A spectator's room index and codec profile go to codec recipients
    // only (#2057). Strip them, then project the rest as before.
    if let ServerMessage::NewSpectatorJoined { spectator, .. } = message {
        if !recipient.reads_codecs() && spectator_has_codec_profile(spectator) {
            let mut stripped = message.clone();
            if let ServerMessage::NewSpectatorJoined { spectator, .. } = &mut stripped {
                strip_spectator_codec_profile(spectator);
            }
            return project_outbound_frame(
                &stripped,
                relay_cache,
                player_id,
                recipient,
                fallback_preflight,
                max_outbound_message_size,
            );
        }
    }
    let recipient_supports_v3 = recipient.v3;
    let recipient_format = recipient.format;
    let frame = match message {
        ServerMessage::AddressedGameDataBinary {
            from_player,
            recipient: addressed_recipient,
            encoding,
            payload,
            receipt,
            epoch,
            sender_index,
            codec,
            ..
        } => {
            // Admission checks the target's codecs (#2057); a codec frame
            // to any other recipient fails closed.
            if player_id != addressed_recipient
                || !recipient_supports_v3
                || recipient_format != *encoding
                || codec.is_some_and(|section| {
                    !(recipient.compact && recipient.codecs.contains(section.codec))
                })
            {
                return Err(SendMessageError::Materialization);
            }
            if recipient.compact {
                return compact_addressed_frame(
                    *encoding,
                    *sender_index,
                    *receipt,
                    *codec,
                    payload,
                    max_outbound_message_size,
                )
                .map(OutboundProjection::Frame);
            }
            let frame = V3BinaryGameDataFrame {
                from_player: *from_player,
                encoding: *encoding,
                payload,
                seq: *receipt,
                epoch: *epoch,
            };
            let wire = encode_named_binary_frame_limited(
                &frame,
                payload.len(),
                max_outbound_message_size,
                &[1],
            )
            .map_err(|error| match error {
                GameDataMaterializationError::MessageTooLarge { size, max } => {
                    SendMessageError::MessageTooLarge { size, max }
                }
                _ => SendMessageError::Materialization,
            })?;
            Message::Binary(wire.into())
        }
        ServerMessage::GameDataBinary {
            from_player,
            encoding,
            seq,
            epoch,
            ..
        } => {
            match materialize_game_data_frame_limited(
                message,
                recipient,
                fallback_preflight,
                relay_cache,
                max_outbound_message_size,
            ) {
                Ok(materialized) => {
                    if let Some(error) = materialized.binary_encode_error {
                        tracing::error!(
                            %player_id,
                            %from_player,
                            encoding = ?encoding,
                            %error,
                            "Failed to encode binary game data; attempting JSON fallback"
                        );
                    }
                    materialized.frame
                }
                Err(GameDataMaterializationError::InvalidV3Stamp) => {
                    tracing::error!(
                        %player_id,
                        %from_player,
                        seq = ?seq,
                        epoch = ?epoch,
                        "Protocol-v3 binary game data lacked a complete, non-zero delivery stamp; closing fail-closed"
                    );
                    return Err(SendMessageError::Materialization);
                }
                Err(GameDataMaterializationError::Serialization(error)) => {
                    tracing::error!(
                        %player_id,
                        %from_player,
                        encoding = ?encoding,
                        %error,
                        "Failed to serialize binary game data fallback"
                    );
                    return Err(SendMessageError::Materialization);
                }
                Err(GameDataMaterializationError::Undeliverable(reason)) => {
                    return Ok(OutboundProjection::Undeliverable {
                        from_player: *from_player,
                        encoding: *encoding,
                        reason,
                    });
                }
                Err(GameDataMaterializationError::MessageTooLarge { size, max }) => {
                    return Err(SendMessageError::MessageTooLarge { size, max });
                }
            }
        }
        ServerMessage::GameData {
            from_player,
            seq,
            epoch,
            ..
        }
        | ServerMessage::GameDataRaw {
            from_player,
            seq,
            epoch,
            ..
        } => {
            let materialized = materialize_game_data_frame_limited(
                message,
                recipient,
                fallback_preflight,
                relay_cache,
                max_outbound_message_size,
            )
            .map_err(|error| {
                match error {
                    GameDataMaterializationError::InvalidV3Stamp => {
                        tracing::error!(
                            %player_id,
                            %from_player,
                            seq = ?seq,
                            epoch = ?epoch,
                            "Protocol-v3 text game data lacked a complete, non-zero delivery stamp; closing fail-closed"
                        );
                    }
                    GameDataMaterializationError::Serialization(ref inner) => {
                        tracing::error!(
                            %player_id,
                            %from_player,
                            error = %inner,
                            "Failed to serialize game data"
                        );
                    }
                    GameDataMaterializationError::Undeliverable(ref reason) => {
                        tracing::error!(
                            %player_id,
                            %from_player,
                            reason = ?reason,
                            "Game data became undeliverable during materialization"
                        );
                    }
                    GameDataMaterializationError::MessageTooLarge { .. } => {}
                }
                match error {
                    GameDataMaterializationError::MessageTooLarge { size, max } => {
                        SendMessageError::MessageTooLarge { size, max }
                    }
                    _ => SendMessageError::Materialization,
                }
            })?;
            materialized.frame
        }
        ServerMessage::PlayerJoined { .. } | ServerMessage::PlayerReconnected { .. } => {
            let projected = borrowed_player_event(message, recipient)
                .ok_or(SendMessageError::Materialization)?;
            serialize_text_frame(&projected, player_id, max_outbound_message_size)?
        }
        ServerMessage::RoomJoined(payload)
            if recipient_supports_v3
                && roster_has_v2_only_snapshot_metadata(
                    &payload.current_players,
                    &payload.current_spectators,
                ) =>
        {
            let mut payload = payload.as_ref().clone();
            strip_roster_v2_only_snapshot_metadata(
                &mut payload.current_players,
                &mut payload.current_spectators,
            );
            serialize_text_frame(
                &ServerMessage::RoomJoined(Box::new(payload)),
                player_id,
                max_outbound_message_size,
            )?
        }
        ServerMessage::Reconnected(payload)
            if recipient_supports_v3
                && (roster_has_v2_only_snapshot_metadata(
                    &payload.current_players,
                    &payload.current_spectators,
                ) || payload
                    .missed_events
                    .iter()
                    .any(replayed_event_needs_v3_projection)) =>
        {
            let mut payload = payload.as_ref().clone();
            project_reconnect_payload_for_v3(&mut payload);
            serialize_text_frame(
                &ServerMessage::Reconnected(Box::new(payload)),
                player_id,
                max_outbound_message_size,
            )?
        }
        ServerMessage::SpectatorJoined(payload)
            if recipient_supports_v3
                && roster_has_v2_only_snapshot_metadata(
                    &payload.current_players,
                    &payload.current_spectators,
                ) =>
        {
            let mut payload = payload.as_ref().clone();
            strip_roster_v2_only_snapshot_metadata(
                &mut payload.current_players,
                &mut payload.current_spectators,
            );
            serialize_text_frame(
                &ServerMessage::SpectatorJoined(Box::new(payload)),
                player_id,
                max_outbound_message_size,
            )?
        }
        ServerMessage::SpectatorJoined(payload)
            if payload
                .current_players
                .iter()
                .any(|player| player.epoch.is_some() || player.seq.is_some())
                && !recipient_supports_v3 =>
        {
            let mut payload = payload.as_ref().clone();
            for player in &mut payload.current_players {
                player.epoch = None;
                player.seq = None;
            }
            serialize_text_frame(
                &ServerMessage::SpectatorJoined(Box::new(payload)),
                player_id,
                max_outbound_message_size,
            )?
        }
        ServerMessage::PlayerLeft {
            player_id: departed,
            epoch,
            final_seq,
        } if (epoch.is_some() || final_seq.is_some()) && !recipient_supports_v3 => {
            let stripped = ServerMessage::PlayerLeft {
                player_id: *departed,
                epoch: None,
                final_seq: None,
            };
            serialize_text_frame(&stripped, player_id, max_outbound_message_size)?
        }
        // Issue #525: on v3 connections the room-uniform spectator fan-outs
        // are delta+count events — the roster clears (the field stays present
        // because released SDK parsers require it) and `spectator_count`
        // carries the post-change total. Every member already holds the
        // authoritative roster from its join/reconnect snapshot and applies
        // these deltas, so a full roster on every fan-out paid O(recipients ×
        // spectators) bytes for state members can derive in O(1). Replays are
        // recorded verbatim from the live broadcast, so the same slimming
        // applies to the nested copies (see
        // [`project_replayed_event_for_v3`]).
        ServerMessage::NewSpectatorJoined {
            spectator,
            current_spectators,
            spectator_count,
            reason,
        } if recipient_supports_v3
            && spectator_count.is_some()
            && (!current_spectators.is_empty()
                || spectator_has_v2_only_snapshot_metadata(spectator)) =>
        {
            // Rebuild instead of clone-then-clear: the roster payload is the
            // term this projection exists to drop, so cloning it per
            // recipient would halve the win. A constructor that omitted the
            // count fails open — the arm below delivers the parseable
            // full-roster shape instead of a countless slim one. The delta
            // spectator keeps the v3 shape (issues #529 and #539): no
            // server-internal join timestamp.
            let mut spectator = spectator.clone();
            strip_spectator_v2_only_snapshot_metadata(&mut spectator);
            let slim = ServerMessage::NewSpectatorJoined {
                spectator,
                current_spectators: Vec::new(),
                spectator_count: *spectator_count,
                reason: reason.clone(),
            };
            serialize_text_frame(&slim, player_id, max_outbound_message_size)?
        }
        // Fail-open full-roster projection: a count-less constructor keeps
        // the parseable full-roster shape for v3 recipients, minus the
        // v2-only metadata (issues #529 and #539).
        ServerMessage::NewSpectatorJoined {
            spectator,
            current_spectators,
            reason,
            ..
        } if recipient_supports_v3
            && (spectator_has_v2_only_snapshot_metadata(spectator)
                || spectators_have_v2_only_snapshot_metadata(current_spectators)) =>
        {
            let mut spectator = spectator.clone();
            strip_spectator_v2_only_snapshot_metadata(&mut spectator);
            let mut current_spectators = current_spectators.clone();
            for member in &mut current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
            serialize_text_frame(
                &ServerMessage::NewSpectatorJoined {
                    spectator,
                    current_spectators,
                    spectator_count: None,
                    reason: reason.clone(),
                },
                player_id,
                max_outbound_message_size,
            )?
        }
        ServerMessage::SpectatorDisconnected {
            spectator_id,
            reason,
            current_spectators,
            spectator_count,
        } if recipient_supports_v3
            && !current_spectators.is_empty()
            && spectator_count.is_some() =>
        {
            let slim = ServerMessage::SpectatorDisconnected {
                spectator_id: *spectator_id,
                reason: reason.clone(),
                current_spectators: Vec::new(),
                spectator_count: *spectator_count,
            };
            serialize_text_frame(&slim, player_id, max_outbound_message_size)?
        }
        // Fail-open full-roster projection: a count-less constructor keeps
        // the parseable full-roster shape for v3 recipients, minus the
        // v2-only roster metadata (issues #529 and #539).
        ServerMessage::SpectatorDisconnected {
            spectator_id,
            reason,
            current_spectators,
            spectator_count: count,
        } if recipient_supports_v3
            && spectators_have_v2_only_snapshot_metadata(current_spectators) =>
        {
            let mut current_spectators = current_spectators.clone();
            for member in &mut current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
            serialize_text_frame(
                &ServerMessage::SpectatorDisconnected {
                    spectator_id: *spectator_id,
                    reason: reason.clone(),
                    current_spectators,
                    spectator_count: *count,
                },
                player_id,
                max_outbound_message_size,
            )?
        }
        // Issues #529 and #539: the leave fan-out is not slimmed (no count),
        // but its roster carries the same v2-only spectator metadata.
        ServerMessage::SpectatorLeft {
            room_id,
            room_code,
            reason,
            current_spectators,
        } if recipient_supports_v3
            && spectators_have_v2_only_snapshot_metadata(current_spectators) =>
        {
            let mut current_spectators = current_spectators.clone();
            for member in &mut current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
            serialize_text_frame(
                &ServerMessage::SpectatorLeft {
                    room_id: *room_id,
                    room_code: room_code.clone(),
                    reason: reason.clone(),
                    current_spectators,
                },
                player_id,
                max_outbound_message_size,
            )?
        }
        // The frozen v2 bytes never carried `spectator_count`, so the count
        // is stripped for pre-v3 recipients while they keep the full roster.
        ServerMessage::NewSpectatorJoined {
            spectator_count: Some(_),
            ..
        }
        | ServerMessage::SpectatorDisconnected {
            spectator_count: Some(_),
            ..
        } if !recipient_supports_v3 => {
            let mut message = message.clone();
            if let ServerMessage::NewSpectatorJoined {
                spectator_count: count,
                ..
            }
            | ServerMessage::SpectatorDisconnected {
                spectator_count: count,
                ..
            } = &mut message
            {
                *count = None;
            }
            serialize_text_frame(&message, player_id, max_outbound_message_size)?
        }
        // Issues #529 and #539: a correlated operation result (v3-only
        // capability) NESTS the same snapshot payloads (`RoomJoined`,
        // `Reconnected`, `SpectatorJoined`, `SpectatorLeft`) that the arms
        // above project at the top level, so the identical per-cohort
        // projection must apply here — otherwise a correlated
        // join/reconnect leaks the server-internal join timestamps and the
        // legacy `connection_info` echo to v3 peers inside the result
        // envelope.
        ServerMessage::RoomOperationResult {
            operation_id,
            result,
        } if recipient_supports_v3 && room_operation_result_needs_v3_projection(result) => {
            let mut result = result.as_ref().clone();
            project_room_operation_result_for_v3(&mut result);
            serialize_text_frame(
                &ServerMessage::RoomOperationResult {
                    operation_id: *operation_id,
                    result: Box::new(result),
                },
                player_id,
                max_outbound_message_size,
            )?
        }
        // Fail-closed protocol gate: these are ALL the server→client variants
        // documented as v3-only (`docs/protocol.md` "New v3 messages",
        // `src/protocol/messages.rs`), so a pre-v3 connection can never parse
        // them. Every emission site checks the recipient's negotiated version
        // (and variant-specific capabilities) before enqueueing, but routing
        // can still race that check (a reconnect identity swap landing
        // between a dispatch's recipient validation and this write), so the
        // writer — the last serialization point that owns the recipient's
        // version — suppresses them here, beside the per-recipient GameData
        // stamp projection. No legitimate delivery is lost: each variant's
        // emission gates already exclude pre-v3 recipients (`Signal` also
        // requires a v3 WebRTC-capable target; `RoomOperationResult` requires
        // the v3-negotiated `room_operation_ids` capability). The writer
        // accounts the suppressed frame like any other pre-write rejection:
        // counted, never fenced (the sink never saw bytes), and never written.
        // (Writer-generated report flushes are covered separately: see
        // `write_pending_unsupported_report`.)
        ServerMessage::Signal { .. }
        | ServerMessage::NewPeer { .. }
        | ServerMessage::SessionPlan { .. }
        | ServerMessage::PeerTransportStatus { .. }
        | ServerMessage::RelayStats { .. }
        | ServerMessage::GoingAway { .. }
        | ServerMessage::DeliveryReport { .. }
        | ServerMessage::RoomOperationResult { .. }
        | ServerMessage::GameDataCodecResyncRequested { .. }
            if !recipient_supports_v3 =>
        {
            tracing::debug!(
                %player_id,
                variant = v3_only_message_name(message),
                "Suppressed a protocol-v3-only server message on a pre-v3 connection"
            );
            return Ok(OutboundProjection::DropBeforeWrite);
        }
        other => serialize_text_frame(other, player_id, max_outbound_message_size)?,
    };

    Ok(OutboundProjection::Frame(frame))
}

/// The compact addressed frame (#2049) of one private delivery.
fn compact_addressed_frame(
    encoding: GameDataEncoding,
    sender_index: u32,
    receipt: u64,
    codec: Option<CompactCodecSection>,
    payload: &[u8],
    max_outbound_message_size: usize,
) -> Result<Message, SendMessageError> {
    let frame = CompactServerFrame::Addressed {
        encoding,
        sender_index,
        receipt,
        codec,
        payload,
    };
    let size = frame.encoded_len();
    if size > max_outbound_message_size {
        return Err(SendMessageError::MessageTooLarge {
            size,
            max: max_outbound_message_size,
        });
    }
    let mut wire = Vec::new();
    encode_compact_server_frame(&frame, &mut wire)
        .map_err(|_| SendMessageError::Materialization)?;
    Ok(Message::Binary(wire.into()))
}

/// Whether a spectator carries a room index or codec profile (#2057).
pub(crate) const fn spectator_has_codec_profile(spectator: &SpectatorInfo) -> bool {
    spectator.sender_index.is_some()
        || spectator.game_data_codecs.is_some()
        || spectator.game_data_format.is_some()
}

/// Remove a spectator's room index and codec profile (#2057).
pub(crate) fn strip_spectator_codec_profile(spectator: &mut SpectatorInfo) {
    spectator.sender_index = None;
    spectator.game_data_codecs = None;
    spectator.game_data_format = None;
}

#[derive(Serialize)]
struct BorrowedPlayerSnapshot<'a> {
    id: PlayerId,
    name: &'a str,
    is_authority: bool,
    is_ready: bool,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::wall_time::serialize_optional_timestamp"
    )]
    connected_at: Option<jiff::Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection_info: Option<&'a crate::protocol::ConnectionInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    game_data_codecs: Option<crate::protocol::compact::GameDataCodecSet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    game_data_format: Option<GameDataEncoding>,
}

impl<'a> BorrowedPlayerSnapshot<'a> {
    fn for_recipient(player: &'a PlayerInfo, recipient: RecipientWireProfile) -> Self {
        let PlayerInfo {
            id,
            name,
            is_authority,
            is_ready,
            connected_at,
            connection_info,
            epoch,
            seq,
            sender_index,
            game_data_codecs,
            game_data_format,
            region_id: _,
        } = player;
        let supports_v3 = recipient.v3;
        // Only a codec recipient reads each member's codecs and format (#2057).
        let codecs = supports_v3 && recipient.reads_codecs();
        Self {
            id: *id,
            name,
            is_authority: *is_authority,
            is_ready: *is_ready,
            connected_at: (!supports_v3).then_some(*connected_at).flatten(),
            connection_info: (!supports_v3)
                .then_some(connection_info.as_deref())
                .flatten(),
            epoch: supports_v3.then_some(*epoch).flatten(),
            seq: supports_v3.then_some(*seq).flatten(),
            // Only a compact recipient reads sender indexes (#2049).
            sender_index: (supports_v3 && recipient.compact)
                .then_some(*sender_index)
                .flatten(),
            game_data_codecs: codecs.then_some(*game_data_codecs).flatten(),
            game_data_format: codecs.then_some(*game_data_format).flatten(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", content = "data")]
enum BorrowedPlayerEvent<'a> {
    PlayerJoined {
        player: BorrowedPlayerSnapshot<'a>,
    },
    PlayerReconnected {
        player_id: PlayerId,
        #[serde(skip_serializing_if = "Option::is_none")]
        epoch: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sender_index: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        player: Option<BorrowedPlayerSnapshot<'a>>,
    },
}

fn borrowed_player_event(
    message: &ServerMessage,
    recipient: RecipientWireProfile,
) -> Option<BorrowedPlayerEvent<'_>> {
    let recipient_supports_v3 = recipient.v3;
    let compact = recipient_supports_v3 && recipient.compact;
    Some(match message {
        ServerMessage::PlayerJoined { player } => BorrowedPlayerEvent::PlayerJoined {
            player: BorrowedPlayerSnapshot::for_recipient(player, recipient),
        },
        ServerMessage::PlayerReconnected {
            player_id,
            epoch,
            sender_index,
            player,
        } => BorrowedPlayerEvent::PlayerReconnected {
            player_id: *player_id,
            epoch: recipient_supports_v3.then_some(*epoch).flatten(),
            sender_index: compact.then_some(*sender_index).flatten(),
            player: player
                .as_ref()
                .map(|player| BorrowedPlayerSnapshot::for_recipient(player, recipient)),
        },
        _ => return None,
    })
}

#[cfg(any(test, feature = "allocation-tracking"))]
pub(super) fn materialize_player_event_frame(
    message: &ServerMessage,
    recipient_supports_v3: bool,
    max_outbound_message_size: usize,
) -> Result<Message, SendMessageError> {
    let projected = borrowed_player_event(
        message,
        RecipientWireProfile::legacy(recipient_supports_v3, GameDataEncoding::Json),
    )
    .ok_or(SendMessageError::Materialization)?;
    serialize_json_text_limited(&projected, max_outbound_message_size, 256, "JSON")
        .map(|text| Message::Text(text.into()))
        .map_err(|error| match error {
            BoundedSerializationError::MessageTooLarge { size, max } => {
                SendMessageError::MessageTooLarge { size, max }
            }
            BoundedSerializationError::Serialization(error) => {
                tracing::error!(%error, "Failed to serialize player event");
                SendMessageError::Materialization
            }
        })
}

/// The wire name of a server→client [`ServerMessage`] variant documented as
/// v3-only, for diagnostics; empty for variants that exist below v3.
fn v3_only_message_name(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::Signal { .. } => "Signal",
        ServerMessage::NewPeer { .. } => "NewPeer",
        ServerMessage::SessionPlan { .. } => "SessionPlan",
        ServerMessage::PeerTransportStatus { .. } => "PeerTransportStatus",
        ServerMessage::RelayStats { .. } => "RelayStats",
        ServerMessage::GoingAway { .. } => "GoingAway",
        ServerMessage::DeliveryReport { .. } => "DeliveryReport",
        ServerMessage::GameDataCodecResyncRequested { .. } => "GameDataCodecResyncRequested",
        ServerMessage::RoomOperationResult { .. } => "RoomOperationResult",
        _ => "",
    }
}

/// Whether a room-member snapshot still carries a field the frozen v2 wire
/// contract includes but protocol v3 omits (issues #529 and #539): the
/// server-internal `connected_at` join timestamp and the legacy
/// `connection_info` echo.
fn player_has_v2_only_snapshot_metadata(player: &PlayerInfo) -> bool {
    player.connected_at.is_some() || player.connection_info.is_some()
}

/// [`player_has_v2_only_snapshot_metadata`] for a spectator roster entry.
fn spectator_has_v2_only_snapshot_metadata(spectator: &SpectatorInfo) -> bool {
    spectator.connected_at.is_some()
}

fn players_have_v2_only_snapshot_metadata(players: &[PlayerInfo]) -> bool {
    players.iter().any(player_has_v2_only_snapshot_metadata)
}

fn spectators_have_v2_only_snapshot_metadata(spectators: &[SpectatorInfo]) -> bool {
    spectators
        .iter()
        .any(spectator_has_v2_only_snapshot_metadata)
}

/// Whether a snapshot payload's rosters still carry v2-only metadata. The
/// snapshot payload types (`RoomJoinedPayload`, `ReconnectedPayload`,
/// `SpectatorJoinedPayload`) share these two roster fields.
fn roster_has_v2_only_snapshot_metadata(
    players: &[PlayerInfo],
    spectators: &[SpectatorInfo],
) -> bool {
    players_have_v2_only_snapshot_metadata(players)
        || spectators_have_v2_only_snapshot_metadata(spectators)
}

fn strip_player_v2_only_snapshot_metadata(player: &mut PlayerInfo) {
    player.connected_at = None;
    player.connection_info = None;
}

fn strip_spectator_v2_only_snapshot_metadata(spectator: &mut SpectatorInfo) {
    spectator.connected_at = None;
}

fn strip_roster_v2_only_snapshot_metadata(
    players: &mut [PlayerInfo],
    spectators: &mut [SpectatorInfo],
) {
    for player in players {
        strip_player_v2_only_snapshot_metadata(player);
    }
    for spectator in spectators {
        strip_spectator_v2_only_snapshot_metadata(spectator);
    }
}

/// Project one replayed room-uniform event for a v3 recipient (issues #529,
/// #525, and #539): strip the v2-only member metadata from `PlayerJoined`,
/// slim the spectator fan-outs to their delta+count shape, and keep every
/// spectator delta in the v3 shape. Replay rings store the verbatim live
/// broadcast (where v2 recipients need the frozen shape), so the same
/// per-cohort projection applies to the nested copies.
fn project_replayed_event_for_v3(event: &mut ServerMessage) {
    match event {
        ServerMessage::PlayerJoined { player } => strip_player_v2_only_snapshot_metadata(player),
        ServerMessage::PlayerReconnected {
            player: Some(player),
            ..
        } => strip_player_v2_only_snapshot_metadata(player),
        ServerMessage::NewSpectatorJoined {
            spectator,
            current_spectators,
            ..
        } => {
            strip_spectator_v2_only_snapshot_metadata(spectator);
            for member in current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
            slim_spectator_fan_out_for_v3(event);
        }
        ServerMessage::SpectatorDisconnected {
            current_spectators, ..
        } => {
            for member in current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
            slim_spectator_fan_out_for_v3(event);
        }
        _ => {}
    }
}

/// Apply the socket writer's v3 reconnect projection before admission sizing.
pub(crate) fn project_reconnect_payload_for_v3(payload: &mut crate::protocol::ReconnectedPayload) {
    strip_roster_v2_only_snapshot_metadata(
        &mut payload.current_players,
        &mut payload.current_spectators,
    );
    for event in &mut payload.missed_events {
        project_replayed_event_for_v3(event);
    }
}

/// Whether one nested replay event still needs the v3 projection (the mirror
/// of [`project_replayed_event_for_v3`]; keep the two exhaustive in lockstep).
fn replayed_event_needs_v3_projection(event: &ServerMessage) -> bool {
    match event {
        ServerMessage::PlayerJoined { player } => player_has_v2_only_snapshot_metadata(player),
        ServerMessage::PlayerReconnected {
            player: Some(player),
            ..
        } => player_has_v2_only_snapshot_metadata(player),
        ServerMessage::NewSpectatorJoined {
            spectator,
            current_spectators,
            ..
        } => spectator_has_v2_only_snapshot_metadata(spectator) || !current_spectators.is_empty(),
        ServerMessage::SpectatorDisconnected {
            current_spectators, ..
        } => !current_spectators.is_empty(),
        _ => false,
    }
}

/// Slim the room-uniform spectator fan-outs to their v3 delta+count shape
/// (issue #525): the roster clears and `spectator_count` carries the
/// post-change total. The roster field itself stays present — released SDK
/// parsers require it — so the slim shape is wire-compatible by construction.
/// An event without a count fails open: it is left untouched (the parseable
/// full-roster shape) instead of slimmed to a countless delta.
fn slim_spectator_fan_out_for_v3(message: &mut ServerMessage) {
    match message {
        ServerMessage::NewSpectatorJoined {
            current_spectators,
            spectator_count: Some(_),
            ..
        }
        | ServerMessage::SpectatorDisconnected {
            current_spectators,
            spectator_count: Some(_),
            ..
        } => current_spectators.clear(),
        _ => {}
    }
}

/// Whether a correlated operation result nests snapshot payloads that still
/// need the v3 projection (issues #529, #525, and #539). Only the success
/// variants carry snapshot payloads; failure variants have nothing to
/// project.
fn room_operation_result_needs_v3_projection(result: &RoomOperationResult) -> bool {
    match result {
        RoomOperationResult::RoomJoined(payload) => roster_has_v2_only_snapshot_metadata(
            &payload.current_players,
            &payload.current_spectators,
        ),
        RoomOperationResult::Reconnected(payload) => {
            roster_has_v2_only_snapshot_metadata(
                &payload.current_players,
                &payload.current_spectators,
            ) || payload
                .missed_events
                .iter()
                .any(replayed_event_needs_v3_projection)
        }
        RoomOperationResult::SpectatorJoined(payload) => roster_has_v2_only_snapshot_metadata(
            &payload.current_players,
            &payload.current_spectators,
        ),
        RoomOperationResult::SpectatorLeft {
            current_spectators, ..
        } => spectators_have_v2_only_snapshot_metadata(current_spectators),
        RoomOperationResult::RoomJoinFailed { .. }
        | RoomOperationResult::RoomLeft
        | RoomOperationResult::ReconnectionFailed { .. }
        | RoomOperationResult::SpectatorJoinFailed { .. }
        | RoomOperationResult::OperationFailed { .. }
        | RoomOperationResult::PlayerKicked { .. }
        | RoomOperationResult::RoomCodeRegenerated { .. }
        | RoomOperationResult::RoomAccessUpdated { .. }
        | RoomOperationResult::PlayerBanned { .. }
        | RoomOperationResult::PlayerUnbanned { .. }
        | RoomOperationResult::AuthorityTransferred { .. }
        | RoomOperationResult::SessionPromoted { .. } => false,
    }
}

/// Apply the per-cohort projection to every snapshot payload nested in a
/// correlated operation result (issues #529, #525, and #539). The mirror of
/// [`room_operation_result_needs_v3_projection`]; keep the two
/// exhaustive in lockstep.
fn project_room_operation_result_for_v3(result: &mut RoomOperationResult) {
    match result {
        RoomOperationResult::RoomJoined(payload) => {
            strip_roster_v2_only_snapshot_metadata(
                &mut payload.current_players,
                &mut payload.current_spectators,
            );
        }
        RoomOperationResult::Reconnected(payload) => {
            project_reconnect_payload_for_v3(payload);
        }
        RoomOperationResult::SpectatorJoined(payload) => {
            strip_roster_v2_only_snapshot_metadata(
                &mut payload.current_players,
                &mut payload.current_spectators,
            );
        }
        RoomOperationResult::SpectatorLeft {
            current_spectators, ..
        } => {
            for member in current_spectators {
                strip_spectator_v2_only_snapshot_metadata(member);
            }
        }
        RoomOperationResult::RoomJoinFailed { .. }
        | RoomOperationResult::RoomLeft
        | RoomOperationResult::ReconnectionFailed { .. }
        | RoomOperationResult::SpectatorJoinFailed { .. }
        | RoomOperationResult::OperationFailed { .. }
        | RoomOperationResult::PlayerKicked { .. }
        | RoomOperationResult::RoomCodeRegenerated { .. }
        | RoomOperationResult::RoomAccessUpdated { .. }
        | RoomOperationResult::PlayerBanned { .. }
        | RoomOperationResult::PlayerUnbanned { .. }
        | RoomOperationResult::AuthorityTransferred { .. }
        | RoomOperationResult::SessionPromoted { .. } => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendDisposition {
    Written,
    AccountedDrop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendMessageError {
    SocketClosed,
    Materialization,
    MessageTooLarge { size: usize, max: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutboundSizeError {
    size: usize,
    max: usize,
}

fn enforce_outbound_payload_size(size: usize, max: usize) -> Result<(), OutboundSizeError> {
    if size <= max {
        Ok(())
    } else {
        Err(OutboundSizeError { size, max })
    }
}

fn application_payload_len(frame: &Message) -> Option<usize> {
    match frame {
        Message::Text(payload) => Some(payload.len()),
        Message::Binary(payload) => Some(payload.len()),
        Message::Ping(_) | Message::Pong(_) | Message::Close(_) => None,
    }
}

/// Write one frame: check its size, feed it, and flush it.
async fn send_materialized_frame(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frame: Message,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) -> Result<(), SendMessageError> {
    let payload_len =
        feed_outbound_frame(sender, frame, player_id, max_outbound_message_size).await?;
    flush_outbound_frames(sender, player_id).await?;
    charge_egress_bytes(metrics, payload_len);
    Ok(())
}

/// Check one frame against the aggregate payload limit, then give it to the
/// sink without a flush. A frame over the limit never reaches the sink.
///
/// Returns the application payload length. Charge it with
/// [`charge_egress_bytes`] only after a flush succeeds.
async fn feed_outbound_frame(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frame: Message,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
) -> Result<Option<usize>, SendMessageError> {
    let payload_len = application_payload_len(&frame);
    if let Some(size) = payload_len {
        enforce_outbound_payload_size(size, max_outbound_message_size).map_err(|error| {
            tracing::warn!(
                %player_id,
                size = error.size,
                max = error.max,
                "Encoded outbound message exceeds aggregate payload limit; closing without writing it"
            );
            SendMessageError::MessageTooLarge {
                size: error.size,
                max: error.max,
            }
        })?;
    }
    sender
        .feed(frame)
        .await
        .map_err(|error| socket_send_failed(player_id, &error))?;
    Ok(payload_len)
}

/// The application payload length of a frame the coalesced writer can feed,
/// or `None` when the frame has no payload or passes the aggregate limit.
/// A frame over the limit takes the single-item path, which rejects it.
pub(super) fn feedable_payload_len(
    frame: &Message,
    max_outbound_message_size: usize,
) -> Option<usize> {
    application_payload_len(frame).filter(|size| *size <= max_outbound_message_size)
}

/// Wait until the sink can take one frame. Below the transport's write
/// buffer size this normally moves the previous frame into that buffer
/// without a socket write. A larger frame, or a held control reply, can
/// still start a write.
pub(super) async fn outbound_sink_ready(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    player_id: &PlayerId,
) -> Result<(), SendMessageError> {
    std::future::poll_fn(|cx| sender.poll_ready_unpin(cx))
        .await
        .map_err(|error| socket_send_failed(player_id, &error))
}

/// Give one frame to a sink that [`outbound_sink_ready`] made ready, without
/// a flush.
pub(super) fn start_send_outbound_frame(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frame: Message,
    player_id: &PlayerId,
) -> Result<(), SendMessageError> {
    sender
        .start_send_unpin(frame)
        .map_err(|error| socket_send_failed(player_id, &error))
}

/// Flush every frame fed to the sink.
pub(super) async fn flush_outbound_frames(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    player_id: &PlayerId,
) -> Result<(), SendMessageError> {
    sender
        .flush()
        .await
        .map_err(|error| socket_send_failed(player_id, &error))
}

fn socket_send_failed(player_id: &PlayerId, error: &axum::Error) -> SendMessageError {
    tracing::warn!(%player_id, %error, "Failed to send message, connection closed");
    SendMessageError::SocketClosed
}

/// Charge egress bytes after the flush succeeded: an egress byte is a byte
/// that reached the connection. Ping/pong/close carry no application payload
/// (`payload_len` is None) and are not counted, mirroring the sender-side
/// `relay_bytes_total` admission counter.
pub(super) fn charge_egress_bytes(
    metrics: &crate::metrics::ServerMetrics,
    payload_len: Option<usize>,
) {
    if let Some(size) = payload_len {
        metrics.record_websocket_egress_bytes(size as u64);
    }
}

/// Cancellation-safe terminal accounting for the one queue item actively
/// owned by a socket write. Dropping the write future records abandonment, so
/// the outer close `select!` cannot create an untracked one-message hole.
pub(super) struct SendAccounting<'a> {
    receiver: &'a OutboundReceiver,
    server: &'a Arc<EnhancedGameServer>,
    ping_probe_state: &'a lite_watch::Sender<PingProbeState>,
    player_id: PlayerId,
    class: Option<crate::protocol::DeliveryClass>,
    resolved: bool,
    /// An omission counted here whose exact range has not been held yet.
    /// Cleared by [`Self::hold_unsupported`]; a drop while it is set means the
    /// write that would have made room was cancelled, leaving a hole nothing
    /// describes.
    unheld_omission: bool,
}

impl<'a> SendAccounting<'a> {
    pub(super) fn new(
        receiver: &'a OutboundReceiver,
        server: &'a Arc<EnhancedGameServer>,
        ping_probe_state: &'a lite_watch::Sender<PingProbeState>,
        player_id: PlayerId,
        class: Option<crate::protocol::DeliveryClass>,
    ) -> Self {
        Self {
            receiver,
            server,
            ping_probe_state,
            player_id,
            class,
            resolved: false,
            unheld_omission: false,
        }
    }

    fn record_outbound_progress(&self) {
        record_outbound_probe_activity(self.ping_probe_state, Instant::now());
    }

    pub(super) fn complete_written(&mut self) {
        if self.resolved {
            return;
        }
        if let Some(class) = self.class {
            self.receiver.record_written(class);
        }
        self.resolved = true;
    }

    /// Resolve a payload rejected by the encoded outbound-size preflight.
    /// Unlike cancellation of a socket write, this is known not to have handed
    /// any bytes to the sink, so it must not set the unknown-wire-position
    /// fence. The connection still closes because no successor can be exposed
    /// after the missing authoritative message.
    pub(super) fn complete_rejected_before_write(&mut self) {
        if self.resolved {
            return;
        }
        if let Some(class) = self.class {
            self.receiver.record_abandoned(class, 1);
        }
        self.record_drop_metrics();
        self.resolved = true;
    }

    /// Account one undeliverable payload, coalescing its exact range. `false`
    /// means the pending report has to be written before this range can be held
    /// (see [`Self::hold_unsupported`]); the omission itself is counted either
    /// way.
    fn complete_unsupported(&mut self, metadata: Option<DataDeliveryMetadata>) -> bool {
        if self.resolved {
            return true;
        }
        let coalesced =
            metadata.is_none_or(|metadata| self.receiver.record_unsupported_format(metadata));
        if metadata.is_none() {
            if let Some(class) = self.class {
                self.receiver.record_unsupported_class(class);
            }
        }
        self.record_drop_metrics();
        self.resolved = true;
        self.unheld_omission = !coalesced;
        coalesced
    }

    pub(super) const fn is_resolved(&self) -> bool {
        self.resolved
    }

    /// Hold an omission whose range only fits once the pending report is written.
    ///
    /// The omission stays outstanding — and therefore still fences the queue on
    /// drop — unless the range is genuinely stored.
    fn hold_unsupported(&mut self, metadata: Option<DataDeliveryMetadata>) {
        let held = match metadata {
            Some(metadata) => self.receiver.hold_unsupported_format(metadata),
            None => true,
        };
        if !held {
            tracing::error!(
                player_id = %self.player_id,
                "Undeliverable range did not fit the emptied report; fencing the queue"
            );
        }
        self.unheld_omission = !held;
    }

    fn record_drop_metrics(&self) {
        record_accounted_drop(self.server, &self.player_id);
    }

    fn unsupported_notice(&self, sender: PlayerId) -> Option<u64> {
        self.receiver.unsupported_notice(sender)
    }
}

impl Drop for SendAccounting<'_> {
    fn drop(&mut self) {
        if self.resolved {
            if self.unheld_omission {
                // The omission was counted but its exact range never reached the
                // pending report, because the write that would have made room
                // was cancelled. The counter is clamped to the written frontier,
                // so nothing would ever describe this hole: fence the queue so
                // teardown abandons the frames behind it instead of showing the
                // recipient a sequence that skips an unreported omission.
                self.receiver.record_abandoned_in_flight_write();
            }
            return;
        }
        // The payload was owned by a socket write that never resolved, so the
        // sink may or may not have accepted its frame. Fence the connection's
        // remaining queue before counting the loss: whatever is still queued
        // sits *behind* an item whose wire position is unknown, and writing it
        // would show the recipient a delivered sequence that skips one it was
        // never told about. `finalize_closed_connection` reads this and
        // abandons the remainder instead of flushing it.
        self.receiver.record_abandoned_in_flight_write();
        if let Some(class) = self.class {
            self.receiver.record_abandoned(class, 1);
        }
        self.record_drop_metrics();
    }
}

/// Count one dropped payload in the server and per-connection metrics.
fn record_accounted_drop(server: &EnhancedGameServer, player_id: &PlayerId) {
    let metrics = server.metrics();
    metrics.increment_websocket_messages_dropped();
    if let Some(stats) = metrics.connection_delivery_stats(player_id) {
        stats
            .dropped_for_you
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Most frames one coalesced socket write carries (#1928).
pub(super) const MAX_COALESCED_FRAMES: usize = 16;

/// Accounting for the items of one coalesced socket write (#1928).
///
/// The writer checks [`Self::has_room`] before it pops an item, adds the item
/// before its next await, feeds the item's frame, and resolves the whole batch
/// after one flush. Until then the write owns every item. If the write future
/// is dropped first, the sink may hold any prefix of the batch, so no item's
/// wire position is known. The drop then fences the queue once and counts
/// every item as abandoned. With one item, the drop does exactly what an
/// unresolved [`SendAccounting`] drop does. An item rejected before write
/// (for example, too large) never enters the batch. The items live inline,
/// so a batch allocates nothing.
pub(super) struct BatchAccounting<'a> {
    receiver: &'a OutboundReceiver,
    server: &'a Arc<EnhancedGameServer>,
    player_id: PlayerId,
    /// Class and application payload length of each unresolved item, in
    /// write order.
    items: [(Option<crate::protocol::DeliveryClass>, usize); MAX_COALESCED_FRAMES],
    len: usize,
}

impl<'a> BatchAccounting<'a> {
    pub(super) fn new(
        receiver: &'a OutboundReceiver,
        server: &'a Arc<EnhancedGameServer>,
        player_id: PlayerId,
    ) -> Self {
        Self {
            receiver,
            server,
            player_id,
            items: [(None, 0); MAX_COALESCED_FRAMES],
            len: 0,
        }
    }

    /// Whether the batch can own one more item. Check this before popping:
    /// a popped item that no accounting owns would leave an untracked hole.
    pub(super) const fn has_room(&self) -> bool {
        self.len < MAX_COALESCED_FRAMES
    }

    /// Make the write own one popped item. `payload_len` is the application
    /// payload length that [`charge_egress_bytes`] charges. A full batch takes
    /// nothing and returns `false`.
    #[must_use]
    pub(super) fn push(
        &mut self,
        class: Option<crate::protocol::DeliveryClass>,
        payload_len: usize,
    ) -> bool {
        let Some(slot) = self.items.get_mut(self.len) else {
            return false;
        };
        *slot = (class, payload_len);
        self.len = self.len.saturating_add(1);
        true
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    /// Application payload bytes of the unresolved items.
    pub(super) fn payload_bytes(&self) -> usize {
        self.pending()
            .iter()
            .fold(0_usize, |total, (_, payload_len)| {
                total.saturating_add(*payload_len)
            })
    }

    /// Resolve every item as written, after the batch's flush succeeds.
    /// Returns the payload bytes to charge as egress.
    #[must_use]
    pub(super) fn complete_written(&mut self) -> usize {
        let payload_bytes = self.payload_bytes();
        let mut written = [0_u64; 3];
        for (count, class) in written.iter_mut().zip(WRITTEN_CLASS_ORDER) {
            let items = self
                .pending()
                .iter()
                .filter(|(item_class, _)| *item_class == Some(class))
                .count();
            *count = u64::try_from(items).unwrap_or(u64::MAX);
        }
        if written.iter().any(|count| *count > 0) {
            self.receiver.record_written_by_class(written);
        }
        self.len = 0;
        payload_bytes
    }

    fn pending(&self) -> &[(Option<crate::protocol::DeliveryClass>, usize)] {
        self.items.get(..self.len).unwrap_or(&[])
    }
}

impl Drop for BatchAccounting<'_> {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        // Same fence as an unresolved `SendAccounting`: whatever is still
        // queued sits behind items whose wire position is unknown.
        self.receiver.record_abandoned_in_flight_write();
        for (class, _) in self.pending() {
            if let Some(class) = class {
                self.receiver.record_abandoned(*class, 1);
            }
            record_accounted_drop(self.server, &self.player_id);
        }
    }
}

/// Handle a failed binary fallback without ever silently dropping game data:
/// a payload that genuinely cannot be represented for this recipient is
/// counted as dropped and replaced by an explicit error frame so the recipient
/// knows it is missing data (e.g. an rkyv-encoded room relayed to a JSON-only
/// client).
async fn notify_on_undeliverable(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    from_player: PlayerId,
    encoding: GameDataEncoding,
    reason: String,
    player_id: &PlayerId,
    recipient_supports_v3: bool,
    metadata: Option<DataDeliveryMetadata>,
    accounting: &mut SendAccounting<'_>,
) -> Result<SendDisposition, SendMessageError> {
    let coalesced = accounting.complete_unsupported(metadata);
    let metrics = accounting.server.metrics();
    if recipient_supports_v3 && metadata.is_none() {
        tracing::error!(
            %player_id,
            %from_player,
            encoding = ?encoding,
            reason = %reason,
            "Stamped v3 binary fallback lacked delivery metadata; closing fail-closed"
        );
        return Err(SendMessageError::Materialization);
    }
    if !coalesced {
        // The pending report is full, or this range cannot join it:
        // write what is pending, then hold this range in the emptied
        // report. Holding only after the write keeps the two sets
        // disjoint if the write is cancelled.
        if write_pending_unsupported_report(
            sender,
            accounting.receiver,
            player_id,
            accounting.server.config().max_outbound_message_size,
            &metrics,
        )
        .await?
        {
            accounting.record_outbound_progress();
        }
        accounting.hold_unsupported(metadata);
    }
    if let Some(suppressed) = accounting.unsupported_notice(from_player) {
        // The warn rides the advisory cadence (at most one per sender per
        // second): every per-frame drop is already counted by the delivery
        // ledgers, so a sustained mismatch must not flood operator logs.
        tracing::warn!(
            %player_id,
            %from_player,
            encoding = ?encoding,
            reason = %reason,
            suppressed_since_last_notice = suppressed,
            "Game data undeliverable to this recipient; sending an error notice instead"
        );
        // The advisory must never precede the exact report that
        // explains it, so the rate-limited notice is also the pending
        // report's flush cadence: at most one report per sender per
        // second instead of one per omitted message.
        if write_pending_unsupported_report(
            sender,
            accounting.receiver,
            player_id,
            accounting.server.config().max_outbound_message_size,
            &metrics,
        )
        .await?
        {
            accounting.record_outbound_progress();
        }
        let suppressed = if suppressed == 0 {
            String::new()
        } else {
            format!("; {suppressed} similar advisories suppressed since the last notice")
        };
        let notice = ServerMessage::Error {
            message: format!(
                "Undeliverable game data from player {from_player} \
                         ({} payload cannot be converted for this connection): {reason}{suppressed}",
                encoding.as_wire_str()
            ),
            error_code: Some(ErrorCode::UnsupportedGameDataFormat),
        };
        send_text_message(
            sender,
            &notice,
            player_id,
            accounting.server.config().max_outbound_message_size,
            &metrics,
        )
        .await?;
        accounting.record_outbound_progress();
    }
    Ok(SendDisposition::AccountedDrop)
}

/// Write the recipient's coalesced unsupported-format report, if any, and retire
/// its ranges only once the frame is on the wire.
///
/// Peek-write-commit rather than take-then-write: the send task's close
/// `select!` can cancel this at its await, and losing the only copy of a
/// coalesced burst would silently drop accountability for every omission in it.
/// A cancelled write preserves the ranges as evidence but fences re-emission:
/// the sink may still hold the first copy. Teardown may flush that retained
/// copy as it closes, but must not submit another report or later game data.
pub(super) async fn write_pending_unsupported_report(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    receiver: &OutboundReceiver,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) -> Result<bool, SendMessageError> {
    // `DeliveryReport` is a v3-only server-to-client variant, so this write
    // path — which bypasses the fail-closed v3-only arm of
    // `send_single_message_ref` — carries its own fail-closed gate. A pre-v3
    // queue can never HAVE a pending unsupported report: accumulation is
    // v3-gated at record time (`OutboundQueueState::record_unsupported_format`
    // / `hold_unsupported_format` refuse a `!v3()` queue), and no
    // `Authenticate` is ever processed after any other client message has been
    // seen (later attempts are refused, or the connection is closed outright
    // in allowlist mode), while omissions require room data flow. So pending
    // ranges always belong to a queue that negotiated v3 and never left it.
    // Keeping the gate local
    // rather than trusting that cross-file argument means a violation can only
    // leave the ranges pending (they retire only after the wire), never leak
    // the frame onto a v2 wire.
    if receiver.report_write_is_ambiguous() {
        return Err(SendMessageError::SocketClosed);
    }
    if !receiver.supports_v3() {
        return Ok(false);
    }
    let Some(report) = receiver.pending_unsupported_report() else {
        return Ok(false);
    };
    let report_write = receiver.begin_report_write();
    let result = send_text_message(
        sender,
        &ServerMessage::DeliveryReport(Box::new(report.clone())),
        player_id,
        max_outbound_message_size,
        metrics,
    )
    .await;
    match result {
        Ok(()) => {
            receiver.commit_pending_unsupported_report(&report);
            report_write.resolve();
            Ok(true)
        }
        Err(error @ SendMessageError::MessageTooLarge { .. }) => {
            report_write.resolve();
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn send_text_message(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &ServerMessage,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) -> Result<(), SendMessageError> {
    let frame = serialize_text_frame(message, player_id, max_outbound_message_size)?;
    send_materialized_frame(sender, frame, player_id, max_outbound_message_size, metrics).await
}

/// Serialize any wire-shaped value to a JSON text frame. Shared by the
/// `ServerMessage` path and the borrowed player-event projection
/// ([`BorrowedPlayerEvent`]).
fn serialize_text_frame<T: Serialize>(
    message: &T,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
) -> Result<Message, SendMessageError> {
    match serialize_json_text_limited(message, max_outbound_message_size, 256, "JSON") {
        Ok(json) => Ok(Message::Text(json.into())),
        Err(BoundedSerializationError::MessageTooLarge { size, max }) => {
            Err(SendMessageError::MessageTooLarge { size, max })
        }
        Err(BoundedSerializationError::Serialization(error)) => {
            tracing::error!(%player_id, %error, "Failed to serialize message");
            Err(SendMessageError::Materialization)
        }
    }
}

#[cfg(test)]
fn serialize_json_text<T: Serialize>(message: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string(message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BoundedSerializationError {
    MessageTooLarge { size: usize, max: usize },
    Serialization(String),
}

fn serialize_json_text_limited<T: Serialize>(
    message: &T,
    max: usize,
    initial_capacity: usize,
    frame_kind: &'static str,
) -> Result<String, BoundedSerializationError> {
    let bytes = serialize_json_bytes_limited(message, max, initial_capacity, frame_kind)?;
    String::from_utf8(bytes).map_err(|error| {
        BoundedSerializationError::Serialization(format!(
            "JSON serializer emitted invalid UTF-8: {error}"
        ))
    })
}

/// Serialize JSON into at most `max` bytes. The writer stops at the first
/// write past the limit, so an oversized value never allocates its full text.
fn serialize_json_bytes_limited<T: Serialize>(
    message: &T,
    max: usize,
    initial_capacity: usize,
    frame_kind: &'static str,
) -> Result<Vec<u8>, BoundedSerializationError> {
    let mut bytes = Vec::new();
    let capacity = initial_capacity.min(max);
    bytes.try_reserve_exact(capacity).map_err(|error| {
        BoundedSerializationError::Serialization(format!(
            "failed to reserve {frame_kind} frame capacity: {error}"
        ))
    })?;
    let (result, exceeded_len) = {
        let mut writer = FallibleVecWriter::with_limit(&mut bytes, frame_kind, max);
        let result = serde_json::to_writer(&mut writer, message);
        (result, writer.exceeded_len)
    };
    if let Some(size) = exceeded_len {
        return Err(BoundedSerializationError::MessageTooLarge { size, max });
    }
    result.map_err(|error| BoundedSerializationError::Serialization(error.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
fn serialize_json_frame<T: Serialize>(message: &T) -> Result<Message, serde_json::Error> {
    serialize_json_text(message).map(|json| Message::Text(json.into()))
}

/// Serialize a JSON game-data relay into one pre-sized output allocation.
///
/// The value estimate counts its unescaped wire structure and the relay
/// headroom covers the tagged envelope, UUID, delivery stamps, and ordinary
/// string escaping. Inputs with unusually escape-heavy strings may still grow
/// through `Vec`'s normal allocator-abort path. Excess capacity from that
/// growth is compacted only when it exceeds the same fixed headroom,
/// preserving exact wire bytes without making a fixed-size assumption part of
/// the protocol contract.
const JSON_RELAY_HEADROOM: usize = 256;
const JSON_ESTIMATE_WORK_BUDGET: usize = 256;
// A float's one-byte lower bound can miss at most 23 bytes of its ordinary
// serde_json representation. Charge that uncertainty as sizing work so a
// float-dense value falls back before a second traversal plus buffer
// grow/compact cycle costs more than the allocation it was meant to avoid.
const JSON_FLOAT_ESTIMATE_UNCERTAINTY: usize = 23;

#[cfg(test)]
fn serialize_json_relay_frame<T: Serialize>(
    message: &T,
    data: &serde_json::Value,
) -> Result<Message, String> {
    serialize_json_relay_frame_limited(
        message,
        data,
        crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
    )
    .map_err(|error| format!("{error:?}"))
}

fn serialize_json_relay_frame_limited<T: Serialize>(
    message: &T,
    data: &serde_json::Value,
    max: usize,
) -> Result<Message, GameDataMaterializationError> {
    let Some(estimated_value_len) = estimated_json_value_len(data) else {
        return bounded_json_frame(message, max, 256, "JSON relay");
    };
    let capacity = estimated_value_len
        .checked_add(JSON_RELAY_HEADROOM)
        .filter(|capacity| *capacity <= isize::MAX as usize)
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "JSON relay frame capacity overflow".to_string(),
            )
        })?;
    bounded_json_frame(message, max, capacity, "JSON relay")
}

/// Lower-bound serialized length that is cheap to derive from an existing
/// `serde_json::Value`. String escaping may expand beyond this estimate; the
/// caller deliberately permits ordinary `Vec` growth for that case. Returning
/// `None` caps sizing work for structurally dense inputs, which then use the
/// reference serializer without paying for a second complete traversal.
fn estimated_json_value_len(value: &serde_json::Value) -> Option<usize> {
    let mut remaining_work = JSON_ESTIMATE_WORK_BUDGET;
    estimated_json_value_len_bounded(value, &mut remaining_work)
}

fn estimated_json_value_len_bounded(
    value: &serde_json::Value,
    remaining_work: &mut usize,
) -> Option<usize> {
    *remaining_work = remaining_work.checked_sub(1)?;
    match value {
        serde_json::Value::Null => Some(4),
        serde_json::Value::Bool(value) => {
            if *value {
                Some(4)
            } else {
                Some(5)
            }
        }
        serde_json::Value::Number(value) => {
            let (estimated_len, uncertainty) = estimated_json_number_len(value);
            *remaining_work = remaining_work.checked_sub(uncertainty)?;
            Some(estimated_len)
        }
        serde_json::Value::String(value) => Some(value.len().saturating_add(2)),
        serde_json::Value::Array(values) => values.iter().try_fold(
            2usize.saturating_add(values.len().saturating_sub(1)),
            |size, value| {
                Some(size.saturating_add(estimated_json_value_len_bounded(value, remaining_work)?))
            },
        ),
        serde_json::Value::Object(values) => values.iter().try_fold(
            2usize.saturating_add(values.len().saturating_sub(1)),
            |size, (key, value)| {
                Some(
                    size.saturating_add(key.len().saturating_add(3))
                        .saturating_add(estimated_json_value_len_bounded(value, remaining_work)?),
                )
            },
        ),
    }
}

fn estimated_json_number_len(value: &serde_json::Number) -> (usize, usize) {
    if let Some(value) = value.as_i64() {
        (
            decimal_digit_count(value.unsigned_abs())
                .saturating_add(usize::from(value.is_negative())),
            0,
        )
    } else if let Some(value) = value.as_u64() {
        (decimal_digit_count(value), 0)
    } else {
        // Formatting a float here duplicates serde_json's comparatively
        // expensive conversion. One byte is a safe lower bound; ordinary Vec
        // growth handles the remainder and the caller trims excess capacity.
        (1, JSON_FLOAT_ESTIMATE_UNCERTAINTY)
    }
}

fn decimal_digit_count(value: u64) -> usize {
    if value == 0 {
        1
    } else {
        (value.ilog10() as usize).saturating_add(1)
    }
}

/// Serialize a decoded binary fallback without repeatedly growing the JSON
/// output buffer. MessagePack is normally denser than JSON, so its opaque
/// payload length is a useful lower bound; fixed headroom covers the relay
/// envelope and common representation expansion. Unusually compact inputs can
/// still grow through the fallible writer without changing wire bytes.
#[cfg(test)]
fn serialize_json_fallback_frame<T: Serialize>(
    message: &T,
    payload_len: usize,
) -> Result<Message, String> {
    const JSON_FALLBACK_HEADROOM: usize = 256;

    let capacity = payload_len
        .checked_add(JSON_FALLBACK_HEADROOM)
        .filter(|capacity| *capacity <= isize::MAX as usize)
        .ok_or_else(|| "JSON fallback frame capacity overflow".to_string())?;
    serialize_json_frame_with_capacity(message, capacity, "JSON fallback")
}

fn serialize_json_fallback_frame_limited<T: Serialize>(
    message: &T,
    payload_len: usize,
    max: usize,
) -> Result<Message, GameDataMaterializationError> {
    const JSON_FALLBACK_HEADROOM: usize = 256;
    let capacity = payload_len
        .checked_add(JSON_FALLBACK_HEADROOM)
        .filter(|capacity| *capacity <= isize::MAX as usize)
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "JSON fallback frame capacity overflow".to_string(),
            )
        })?;
    bounded_json_frame(message, max, capacity, "JSON fallback")
}

fn bounded_json_frame<T: Serialize>(
    message: &T,
    max: usize,
    initial_capacity: usize,
    frame_kind: &'static str,
) -> Result<Message, GameDataMaterializationError> {
    serialize_json_text_limited(message, max, initial_capacity, frame_kind)
        .map(|json| Message::Text(json.into()))
        .map_err(|error| match error {
            BoundedSerializationError::MessageTooLarge { size, max } => {
                GameDataMaterializationError::MessageTooLarge { size, max }
            }
            BoundedSerializationError::Serialization(error) => {
                GameDataMaterializationError::Serialization(error)
            }
        })
}

#[cfg(test)]
fn serialize_json_frame_with_capacity<T: Serialize>(
    message: &T,
    capacity: usize,
    frame_kind: &'static str,
) -> Result<Message, String> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|error| format!("failed to reserve {frame_kind} frame capacity: {error}"))?;
    serde_json::to_writer(&mut FallibleVecWriter::new(&mut bytes, frame_kind), message)
        .map_err(|error| error.to_string())?;
    String::from_utf8(bytes)
        .map(|json| Message::Text(json.into()))
        .map_err(|error| format!("JSON serializer emitted invalid UTF-8: {error}"))
}

/// Borrowed wire shadow of a `ServerMessage::GameData` frame WITHOUT the v3
/// `seq` stamp, used to serialize a stamped shared-`Arc` relay message for a
/// pre-v3 recipient without cloning the payload.
///
/// IMPORTANT: this must serialize byte-identically to
/// `ServerMessage::GameData { from_player, data, seq: None }` — the adjacently
/// tagged `{"type":"GameData","data":{"from_player":..,"data":..}}` envelope
/// (v2-frozen in `tests/v2_wire_golden.rs`). The unit tests below pin that
/// equivalence, mirroring how [`LegacyBinaryGameDataFrame`] freezes the v2
/// MessagePack frame.
#[derive(Serialize)]
struct LegacyGameDataEnvelope<'a> {
    r#type: &'static str,
    data: LegacyGameDataBody<'a>,
}

#[derive(Serialize)]
struct LegacyGameDataBody<'a> {
    from_player: PlayerId,
    data: &'a serde_json::Value,
}

impl<'a> LegacyGameDataEnvelope<'a> {
    fn new(from_player: PlayerId, data: &'a serde_json::Value) -> Self {
        Self {
            r#type: "GameData",
            data: LegacyGameDataBody { from_player, data },
        }
    }
}

/// Borrowed JSON fallback envelope for a binary source. Borrowing the decoded
/// value lets one relay cache share both the MessagePack decode and the
/// serialized text frame without cloning the ~payload-sized JSON tree.
#[derive(Serialize)]
struct BorrowedGameDataEnvelope<'a> {
    r#type: &'static str,
    data: BorrowedGameDataBody<'a>,
}

#[derive(Serialize)]
struct BorrowedGameDataBody<'a> {
    from_player: PlayerId,
    data: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<crate::protocol::DeliveryClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<u32>,
}

/// The v3 fields that a JSON fallback echoes, already gated per recipient.
#[derive(Debug, Clone, Copy)]
struct RelayStampEcho {
    seq: Option<u64>,
    epoch: Option<u32>,
    class: Option<crate::protocol::DeliveryClass>,
    key: Option<u32>,
}

impl<'a> BorrowedGameDataEnvelope<'a> {
    fn new(from_player: PlayerId, data: &'a serde_json::Value, echo: RelayStampEcho) -> Self {
        Self {
            r#type: "GameData",
            data: BorrowedGameDataBody {
                from_player,
                data,
                seq: echo.seq,
                epoch: echo.epoch,
                class: echo.class,
                key: echo.key,
            },
        }
    }
}

/// The exact legacy struct serialized onto the wire for v2 MessagePack
/// game-data frames.
///
/// IMPORTANT: binary frames do NOT travel through the `ServerMessage` enum's
/// `{type, data}` envelope. The `ServerMessage::GameDataBinary` variant is only
/// an *in-memory* carrier used to route the payload through the broadcast layer;
/// `send_single_message` intercepts it and instead serializes this bare struct
/// via named MessagePack encoding (see `encode_binary_game_data`). V2 JSON and
/// rkyv frames remain raw payload passthrough; the legacy MessagePack frame is
/// retained only to preserve the frozen v2 wire contract.
#[derive(Serialize)]
struct LegacyBinaryGameDataFrame<'a> {
    from_player: PlayerId,
    encoding: GameDataEncoding,
    #[serde(with = "serde_bytes")]
    payload: &'a [u8],
}

/// Protocol-v3 binary relay envelope. Its MessagePack encoding is independent
/// of the opaque payload's declared encoding, so every binary recipient sees
/// the same mandatory accountability metadata without the server inspecting or
/// rewriting the payload bytes.
#[derive(Serialize)]
struct V3BinaryGameDataFrame<'a> {
    from_player: PlayerId,
    encoding: GameDataEncoding,
    #[serde(with = "serde_bytes")]
    payload: &'a [u8],
    seq: u64,
    epoch: u32,
}

/// Materializes the binary bytes exactly as production puts them on the wire.
///
/// This is the single source of truth for the binary send path. Keep this
/// private to the websocket module so the wire frame layout can be tested
/// without becoming public library API.
///
/// `seq`/`epoch` must already be gated per recipient: both present for v3, both
/// absent for v2. V3 always uses the MessagePack metadata envelope while keeping
/// `payload` opaque. V2 retains its historical representation byte-for-byte:
/// the legacy MessagePack envelope or raw JSON/rkyv passthrough. Raw passthrough
/// clones the shared `Bytes` handle, not the payload buffer.
#[cfg(test)]
pub(super) fn encode_binary_game_data(
    from_player: PlayerId,
    encoding: GameDataEncoding,
    payload: &Bytes,
    seq: Option<u64>,
    epoch: Option<u32>,
) -> Result<Bytes, String> {
    match (seq, epoch) {
        (Some(seq), Some(epoch)) => {
            if seq == 0 || epoch == 0 {
                return Err("protocol-v3 binary delivery stamps must be non-zero".to_string());
            }
            let frame = V3BinaryGameDataFrame {
                from_player,
                encoding,
                payload,
                seq,
                epoch,
            };
            encode_named_binary_frame(&frame, payload.len()).map(Bytes::from)
        }
        (None, None) => match encoding {
            GameDataEncoding::MessagePack => encode_named_binary_frame(
                &LegacyBinaryGameDataFrame {
                    from_player,
                    encoding,
                    payload,
                },
                payload.len(),
            )
            .map(Bytes::from),
            GameDataEncoding::Json | GameDataEncoding::Rkyv | GameDataEncoding::Protobuf => {
                Ok(payload.clone())
            }
        },
        _ => Err("binary delivery seq and epoch must be present or absent together".to_string()),
    }
}

fn encode_binary_game_data_limited(
    from_player: PlayerId,
    encoding: GameDataEncoding,
    payload: &Bytes,
    seq: Option<u64>,
    epoch: Option<u32>,
    max: usize,
) -> Result<Bytes, GameDataMaterializationError> {
    match (seq, epoch) {
        (Some(seq), Some(epoch)) => {
            if seq == 0 || epoch == 0 {
                return Err(GameDataMaterializationError::Serialization(
                    "protocol-v3 binary delivery stamps must be non-zero".to_string(),
                ));
            }
            let frame = V3BinaryGameDataFrame {
                from_player,
                encoding,
                payload,
                seq,
                epoch,
            };
            encode_named_binary_frame_limited(&frame, payload.len(), max, &[]).map(Bytes::from)
        }
        (None, None) => match encoding {
            GameDataEncoding::MessagePack => encode_named_binary_frame_limited(
                &LegacyBinaryGameDataFrame {
                    from_player,
                    encoding,
                    payload,
                },
                payload.len(),
                max,
                &[],
            )
            .map(Bytes::from),
            GameDataEncoding::Json | GameDataEncoding::Rkyv | GameDataEncoding::Protobuf => {
                enforce_outbound_payload_size(payload.len(), max).map_err(|error| {
                    GameDataMaterializationError::MessageTooLarge {
                        size: error.size,
                        max: error.max,
                    }
                })?;
                Ok(payload.clone())
            }
        },
        _ => Err(GameDataMaterializationError::Serialization(
            "binary delivery seq and epoch must be present or absent together".to_string(),
        )),
    }
}

/// Encode a named MessagePack envelope without repeatedly growing its output
/// buffer. The opaque payload length is known and dominates relay frame size;
/// 128 bytes covers the fixed field names, UUID, encoding, stamps, and
/// MessagePack container headers.
#[cfg(test)]
fn encode_named_binary_frame<T: Serialize>(
    frame: &T,
    payload_len: usize,
) -> Result<Vec<u8>, String> {
    const ENVELOPE_HEADROOM: usize = 128;

    let capacity = payload_len
        .checked_add(ENVELOPE_HEADROOM)
        .filter(|capacity| *capacity <= isize::MAX as usize)
        .ok_or_else(|| "binary frame capacity overflow".to_string())?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|error| format!("failed to reserve binary frame capacity: {error}"))?;
    write_named(&mut FallibleVecWriter::new(&mut bytes, "binary"), frame)
        .map_err(|err| err.to_string())?;
    Ok(bytes)
}

fn encode_named_binary_frame_limited<T: Serialize>(
    frame: &T,
    payload_len: usize,
    max: usize,
    prefix: &[u8],
) -> Result<Vec<u8>, GameDataMaterializationError> {
    const BINARY_ENVELOPE_HEADROOM: usize = 128;
    let minimum = payload_len.saturating_add(prefix.len());
    if minimum > max {
        return Err(GameDataMaterializationError::MessageTooLarge { size: minimum, max });
    }
    let capacity = minimum
        .checked_add(BINARY_ENVELOPE_HEADROOM)
        .filter(|capacity| *capacity <= isize::MAX as usize)
        .ok_or_else(|| {
            GameDataMaterializationError::Serialization(
                "binary frame capacity overflow".to_string(),
            )
        })?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity.min(max))
        .map_err(|error| {
            GameDataMaterializationError::Serialization(format!(
                "failed to reserve binary frame capacity: {error}"
            ))
        })?;
    bytes.extend_from_slice(prefix);
    let (result, exceeded_len) = {
        let mut writer = FallibleVecWriter::with_limit(&mut bytes, "binary", max);
        let result = write_named(&mut writer, frame);
        (result, writer.exceeded_len)
    };
    if let Some(size) = exceeded_len {
        return Err(GameDataMaterializationError::MessageTooLarge { size, max });
    }
    result.map_err(|error| GameDataMaterializationError::Serialization(error.to_string()))?;
    Ok(bytes)
}

/// Preserve rmp-serde's fallible allocation behavior while supplying a
/// pre-sized output vector. Writing directly to `Vec<u8>` would use its
/// infallible `Write` implementation if fixed envelope headroom ever became
/// insufficient.
struct FallibleVecWriter<'a> {
    bytes: &'a mut Vec<u8>,
    frame_kind: &'static str,
    max_len: Option<usize>,
    exceeded_len: Option<usize>,
}

impl FallibleVecWriter<'_> {
    #[cfg(test)]
    fn new<'a>(bytes: &'a mut Vec<u8>, frame_kind: &'static str) -> FallibleVecWriter<'a> {
        FallibleVecWriter {
            bytes,
            frame_kind,
            max_len: None,
            exceeded_len: None,
        }
    }

    fn with_limit<'a>(
        bytes: &'a mut Vec<u8>,
        frame_kind: &'static str,
        max_len: usize,
    ) -> FallibleVecWriter<'a> {
        FallibleVecWriter {
            bytes,
            frame_kind,
            max_len: Some(max_len),
            exceeded_len: None,
        }
    }

    fn reserve_for_write(&mut self, additional_len: usize) -> std::io::Result<()> {
        let required_len = self
            .bytes
            .len()
            .checked_add(additional_len)
            .filter(|required_len| *required_len <= isize::MAX as usize)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} frame capacity overflow", self.frame_kind),
                )
            })?;
        if self.max_len.is_some_and(|max_len| required_len > max_len) {
            self.exceeded_len = Some(required_len);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} frame exceeds configured payload limit", self.frame_kind),
            ));
        }
        if required_len > self.bytes.capacity() {
            self.bytes
                .try_reserve_exact(additional_len)
                .map_err(|error| {
                    std::io::Error::new(
                        std::io::ErrorKind::OutOfMemory,
                        format!("failed to grow {} frame buffer: {error}", self.frame_kind),
                    )
                })?;
        }
        Ok(())
    }
}

impl Write for FallibleVecWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.write_all(buffer)?;
        Ok(buffer.len())
    }

    fn write_all(&mut self, buffer: &[u8]) -> std::io::Result<()> {
        self.reserve_for_write(buffer.len())?;
        self.bytes.extend_from_slice(buffer);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn decode_binary_to_json(
    encoding: GameDataEncoding,
    payload: &[u8],
) -> Result<serde_json::Value, String> {
    match encoding {
        GameDataEncoding::MessagePack => {
            // Enforce the wire's nesting contract before any recursive
            // decode. rmp-serde 1.3 carries only an internal 1024-level
            // guard; the 128-level wire budget stays independent of that
            // implementation detail and matches serde_json's JSON limit.
            if !msgpack_depth_within(payload, MSGPACK_MAX_NESTING_DEPTH) {
                return Err(format!(
                    "MessagePack nesting exceeds the {MSGPACK_MAX_NESTING_DEPTH}-level decode limit"
                ));
            }
            from_slice(payload)
                .map(|RelayValue(value)| value)
                .map_err(|err| err.to_string())
        }
        GameDataEncoding::Json => serde_json::from_slice(payload)
            .map(|RelayValue(value)| value)
            .map_err(|err| err.to_string()),
        // Opaque byte-oriented encodings (rkyv, protobuf) cannot be converted
        // to JSON without their schema. Cross-format delivery reports these as
        // `unsupported_format` gaps instead of guessing a lossy shape.
        GameDataEncoding::Rkyv | GameDataEncoding::Protobuf => Err(format!(
            "{} payloads cannot be converted to JSON - use native {} decoding",
            encoding.as_wire_str(),
            encoding.as_wire_str()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        decode_v3_binary_game_data, msgpack_depth_within, ConnectionInfo, LobbyState, PlayerInfo,
        ReconnectedPayload, ReplayStatus, RoomId, ServerMessage, SpectatorInfo,
        SpectatorJoinedPayload, V3BinaryGameDataFrame as DecodedV3BinaryGameDataFrame,
    };
    use jiff::Timestamp;
    use serde::{Deserialize, Serializer};
    use uuid::Uuid;

    /// #2057: the writer withholds a codec frame for a recipient without the
    /// codec first, then for a format mismatch, then at the stream barrier.
    #[test]
    fn codec_withhold_reason_applies_codec_format_then_barrier() {
        use crate::protocol::compact::{
            CompactCodecRelay, CompactCodecSection, GameDataCodec, GameDataCodecSet,
        };

        let stream = CompactCodecRelay {
            section: CompactCodecSection::new(GameDataCodec::ZstdStream),
            stream_basis: Some(4),
        };
        let codec_recipient = RecipientWireProfile {
            v3: true,
            format: GameDataEncoding::MessagePack,
            compact: true,
            codecs: GameDataCodecSet::all(),
        };
        let mp = GameDataEncoding::MessagePack;
        assert_eq!(
            codec_withhold_reason(stream, mp, codec_recipient, Some(4)),
            None
        );
        assert_eq!(
            codec_withhold_reason(stream, mp, codec_recipient, Some(5)),
            Some(CodecWithholdReason::Barrier)
        );
        assert_eq!(
            codec_withhold_reason(stream, GameDataEncoding::Json, codec_recipient, Some(5)),
            Some(CodecWithholdReason::Format)
        );
        for recipient in [
            RecipientWireProfile {
                v3: false,
                ..codec_recipient
            },
            RecipientWireProfile {
                compact: false,
                ..codec_recipient
            },
            RecipientWireProfile {
                codecs: GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd),
                ..codec_recipient
            },
        ] {
            assert_eq!(
                codec_withhold_reason(stream, GameDataEncoding::Json, recipient, Some(5)),
                Some(CodecWithholdReason::Codec),
                "{recipient:?}"
            );
        }

        let zstd = CompactCodecRelay {
            section: CompactCodecSection::new(GameDataCodec::Zstd),
            stream_basis: None,
        };
        let zstd_only = RecipientWireProfile {
            codecs: GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd),
            ..codec_recipient
        };
        assert_eq!(codec_withhold_reason(zstd, mp, zstd_only, None), None);

        assert_eq!(
            codec_withhold_text(CodecWithholdReason::Codec, stream),
            "this connection did not negotiate codec zstd_stream"
        );
        assert_eq!(
            codec_withhold_text(CodecWithholdReason::Format, zstd),
            "the zstd frame encoding is not this connection's game data format"
        );
        assert_eq!(
            codec_withhold_text(CodecWithholdReason::Barrier, stream),
            "this connection joined after the sender's last zstd_stream stream reset; wait for the next reset"
        );
    }

    #[test]
    fn spectator_codec_profile_is_found_and_stripped() {
        let mut spectator = SpectatorInfo {
            id: Uuid::from_u128(5),
            name: "watcher".into(),
            connected_at: Some(Timestamp::UNIX_EPOCH),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        };
        assert!(!spectator_has_codec_profile(&spectator));
        for field in 0..3 {
            let mut with_one = spectator.clone();
            match field {
                0 => with_one.sender_index = Some(0),
                1 => {
                    with_one.game_data_codecs =
                        Some(crate::protocol::compact::GameDataCodecSet::EMPTY);
                }
                _ => with_one.game_data_format = Some(GameDataEncoding::Json),
            }
            assert!(spectator_has_codec_profile(&with_one), "field {field}");
        }
        spectator.sender_index = Some(7);
        spectator.game_data_codecs = Some(crate::protocol::compact::GameDataCodecSet::all());
        spectator.game_data_format = Some(GameDataEncoding::MessagePack);
        strip_spectator_codec_profile(&mut spectator);
        assert!(!spectator_has_codec_profile(&spectator));
    }

    #[test]
    fn player_event_projection_preserves_exact_wire_and_optional_fields() {
        for supports_v3 in [false, true] {
            for info in [
                None,
                Some(ConnectionInfo::Direct {
                    host: "192.0.2.1".into(),
                    port: 7777,
                }),
                Some(ConnectionInfo::Custom {
                    data: serde_json::json!({"null": null, "array": [1, true, "魚"]}),
                }),
            ] {
                for (epoch, seq) in [
                    (None, None),
                    (Some(0), None),
                    (None, Some(0)),
                    (Some(7), Some(19)),
                ] {
                    let player = PlayerInfo {
                        id: uuid::Uuid::from_u128(1),
                        name: "Player 魚\n\"".into(),
                        is_authority: true,
                        is_ready: false,
                        connected_at: info.as_ref().map(|_| jiff::Timestamp::UNIX_EPOCH),
                        connection_info: info.clone().map(Box::new),
                        epoch,
                        seq,
                        region_id: "internal".into(),
                        sender_index: None,
                        game_data_codecs: None,
                        game_data_format: None,
                    };
                    let mut expected_player = player.clone();
                    if supports_v3 {
                        strip_player_v2_only_snapshot_metadata(&mut expected_player);
                    } else {
                        expected_player.epoch = None;
                        expected_player.seq = None;
                    }
                    let mut cases = vec![(
                        ServerMessage::PlayerJoined {
                            player: player.clone(),
                        },
                        ServerMessage::PlayerJoined {
                            player: expected_player.clone(),
                        },
                    )];
                    for has_player in [false, true] {
                        cases.push((
                            ServerMessage::PlayerReconnected {
                                player_id: player.id,
                                epoch,
                                player: has_player.then(|| Box::new(player.clone())),
                                sender_index: None,
                            },
                            ServerMessage::PlayerReconnected {
                                player_id: player.id,
                                epoch: supports_v3.then_some(epoch).flatten(),
                                player: has_player.then(|| Box::new(expected_player.clone())),
                                sender_index: None,
                            },
                        ));
                    }
                    for (source, expected) in cases {
                        let expected = serde_json::to_string(&expected).unwrap();
                        let frame =
                            materialize_player_event_frame(&source, supports_v3, expected.len())
                                .unwrap();
                        assert_eq!(
                            frame.to_text().unwrap(),
                            expected,
                            "v3={supports_v3} source={source:?}"
                        );
                        assert!(matches!(
                            materialize_player_event_frame(
                                &source,
                                supports_v3,
                                expected.len() - 1
                            ),
                            Err(SendMessageError::MessageTooLarge { .. })
                        ));
                    }
                }
            }
        }
        assert!(matches!(
            materialize_player_event_frame(&ServerMessage::Pong, true, 1024),
            Err(SendMessageError::Materialization)
        ));
    }

    /// One fixarray marker per byte is the densest legal nesting: a payload
    /// under the 64 KiB frame cap can request ~65k decoder recursion levels.
    /// The guard must refuse it before any recursive decode. The probe runs
    /// on a small stack so a guard regression fails loudly here (stack
    /// overflow abort) instead of silently re-exposing the decode path; the
    /// refusal itself needs only constant stack. The spawn falls back to a
    /// larger stack under pathological thread limits: even 2 MiB aborts on a
    /// regression, so the pin stays loud either way.
    #[test]
    fn over_deep_message_pack_is_refused_before_decoder_recursion() {
        let deep = vec![0x91u8; 60_000];
        let spawn_probe = |stack: usize, payload: Vec<u8>| {
            std::thread::Builder::new()
                .stack_size(stack)
                .spawn(move || decode_binary_to_json(GameDataEncoding::MessagePack, &payload))
        };
        let handle = spawn_probe(256 * 1024, deep.clone())
            .or_else(|_| spawn_probe(2 * 1024 * 1024, deep))
            .expect("probe thread spawns");
        let result = handle.join().expect("decode thread must not abort");
        let error = result.expect_err("over-deep MessagePack must be refused");
        assert!(
            error.contains("nesting exceeds"),
            "expected the depth-limit refusal, got: {error}"
        );
    }

    /// The JSON conversion of a binary payload refuses a
    /// `$serde_json::private::RawValue` key at every position, for both
    /// encodings (#1960). The recipient gets an `unsupported_format` gap.
    /// serde_json 1.0.154 decoded each nested key with a new recursion limit,
    /// so enough layers overflowed the stack (#1958).
    #[test]
    fn binary_conversion_refuses_raw_value_keys_at_every_position() {
        #[derive(serde::Serialize)]
        struct Probe<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            before: Option<u8>,
            #[serde(rename = "$serde_json::private::RawValue")]
            key: &'a str,
        }
        let nested = serde_json::to_string(&Probe {
            before: None,
            key: "[1]",
        })
        .expect("encode one layer");
        for before in [None, Some(1)] {
            for key in ["[1]", "not json", nested.as_str()] {
                let probe = Probe { before, key };
                for (encoding, payload) in [
                    (
                        GameDataEncoding::MessagePack,
                        rmp_serde::to_vec_named(&probe).expect("encode MessagePack"),
                    ),
                    (
                        GameDataEncoding::Json,
                        serde_json::to_vec(&probe).expect("encode JSON"),
                    ),
                ] {
                    let refused = decode_binary_to_json(encoding, &payload);
                    assert!(
                        refused
                            .as_ref()
                            .is_err_and(|error| error.contains("serde_json private key")),
                        "{encoding:?} before={before:?} key={key}: got {refused:?}"
                    );
                }
            }
        }
    }

    /// The limit is exact and ours, not the decoder's: a chain at the boundary
    /// decodes to a `Value`, one deeper is refused by the guard alone.
    #[test]
    fn message_pack_depth_limit_is_exact() {
        let chain = |levels: usize| {
            let mut wire = vec![0x91u8; levels];
            wire.push(0xc0);
            wire
        };
        let at_limit = chain(MSGPACK_MAX_NESTING_DEPTH);
        assert!(msgpack_depth_within(&at_limit, MSGPACK_MAX_NESTING_DEPTH));
        let decoded = decode_binary_to_json(GameDataEncoding::MessagePack, &at_limit)
            .expect("a boundary-depth tree stays decodable");
        let mut expected = serde_json::Value::Null;
        for _ in 0..MSGPACK_MAX_NESTING_DEPTH {
            expected = serde_json::Value::Array(vec![expected]);
        }
        assert_eq!(decoded, expected);

        let over_limit = chain(MSGPACK_MAX_NESTING_DEPTH + 1);
        assert!(!msgpack_depth_within(
            &over_limit,
            MSGPACK_MAX_NESTING_DEPTH
        ));
    }

    const PLAYER_A_STR: &str = "00112233-4455-6677-8899-aabbccddeeff";

    fn player_a() -> Uuid {
        Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff)
    }

    #[test]
    fn outbound_payload_limit_accepts_boundary_and_rejects_limit_plus_one_for_both_encodings() {
        let text_message = ServerMessage::Error {
            message: "four-byte UTF-8: 🐟".to_string(),
            error_code: None,
        };
        let text_size = serialize_json_text(&text_message)
            .expect("text fixture serializes")
            .len();
        let exact_text = serialize_json_text_limited(&text_message, text_size, 0, "test")
            .expect("text exact boundary is accepted");
        assert_eq!(exact_text.len(), text_size);
        assert!(matches!(
            serialize_json_text_limited(&text_message, text_size - 1, 0, "test"),
            Err(BoundedSerializationError::MessageTooLarge { size, max })
                if size > max && max == text_size - 1
        ));

        let binary_message = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: Bytes::from(vec![7_u8; 512]),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let binary_size = application_payload_len(
            &materialize_game_data_frame_limited(
                &binary_message,
                RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
                BinaryFallbackPreflight::NotNeeded,
                None,
                crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
            )
            .expect("binary fixture materializes")
            .frame,
        )
        .expect("binary fixture has application payload");
        let exact_binary = materialize_game_data_frame_limited(
            &binary_message,
            RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
            BinaryFallbackPreflight::NotNeeded,
            None,
            binary_size,
        )
        .expect("binary exact boundary is accepted");
        assert_eq!(
            application_payload_len(&exact_binary.frame),
            Some(binary_size)
        );
        assert!(matches!(
            materialize_game_data_frame_limited(
                &binary_message,
                RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
                BinaryFallbackPreflight::NotNeeded,
                None,
                binary_size - 1),
            Err(GameDataMaterializationError::MessageTooLarge { size, max })
                if size > max && max == binary_size - 1
        ));
    }

    // Miri skips this one like the near-limit serializers below: it asserts
    // encoded-size limits over large aggregate snapshots (pure serde_json
    // byte-exactness, minutes under the interpreter, no UB surface). Native
    // CI runs it at full size.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn aggregate_reconnect_snapshot_and_replay_obey_the_encoded_message_limit() {
        let player = PlayerInfo {
            id: player_a(),
            name: "aggregate-player".to_string(),
            is_authority: true,
            is_ready: false,
            connected_at: Some(Timestamp::now()),
            connection_info: Some(Box::new(ConnectionInfo::WebRTC {
                sdp: Some("s".repeat(512)),
                ice_candidates: vec!["candidate".repeat(32)],
            })),
            epoch: Some(1),
            seq: Some(7),
            sender_index: None,
            region_id: "test".to_string(),
            game_data_codecs: None,
            game_data_format: None,
        };
        let replay_event = ServerMessage::PlayerJoined {
            player: player.clone(),
        };
        let aggregate = ServerMessage::Reconnected(Box::new(ReconnectedPayload {
            room_id: RoomId::from_u128(2),
            room_code: "LIMIT1".to_string(),
            player_id: player.id,
            game_name: "aggregate-limit".to_string(),
            max_players: 100,
            supports_authority: true,
            current_players: vec![player.clone(); 4],
            is_authority: true,
            lobby_state: LobbyState::Lobby,
            ready_players: Vec::new(),
            relay_type: "matchbox".to_string(),
            current_spectators: Vec::new(),
            ice_servers: Vec::new(),
            missed_events: vec![replay_event.clone(); 4],
            replay: Some(ReplayStatus::Complete),
            sender_watermarks: Vec::new(),
            reconnection_token: Some("r".repeat(64)),
        }));

        let event_size = serialize_json_text(&replay_event)
            .expect("replay event serializes")
            .len();
        let aggregate_size = serialize_json_text(&aggregate)
            .expect("aggregate reconnect serializes")
            .len();
        assert!(
            aggregate_size > event_size.saturating_mul(4),
            "fixture must exercise roster plus replay aggregation: event={event_size}, aggregate={aggregate_size}"
        );
        assert_eq!(
            serialize_json_text_limited(&aggregate, aggregate_size, 0, "aggregate")
                .expect("complete aggregate is accepted at exact boundary")
                .len(),
            aggregate_size
        );
        assert!(matches!(
            serialize_json_text_limited(&aggregate, aggregate_size - 1, 0, "aggregate"),
            Err(BoundedSerializationError::MessageTooLarge { size, max })
                if size > max && max == aggregate_size - 1
        ));
    }

    #[test]
    fn spectator_snapshot_obeys_the_complete_encoded_message_limit() {
        let spectator = SpectatorInfo {
            id: player_a(),
            name: "spectator".repeat(8),
            connected_at: Some(Timestamp::now()),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        };
        let message = ServerMessage::SpectatorJoined(Box::new(SpectatorJoinedPayload {
            room_id: RoomId::from_u128(3),
            room_code: "WATCH1".to_string(),
            spectator_id: spectator.id,
            game_name: "spectator-limit".to_string(),
            current_players: Vec::new(),
            current_spectators: vec![spectator; 16],
            lobby_state: LobbyState::Lobby,
            reason: None,
        }));
        let size = serialize_json_text(&message)
            .expect("spectator snapshot serializes")
            .len();

        assert_eq!(
            serialize_json_text_limited(&message, size, 0, "spectator")
                .expect("snapshot exact boundary is accepted")
                .len(),
            size
        );
        assert!(matches!(
            serialize_json_text_limited(&message, size - 1, 0, "spectator"),
            Err(BoundedSerializationError::MessageTooLarge { size: attempted, max })
                if attempted > max && max == size - 1
        ));
    }

    /// Issue #525: a fan-out constructor that forgot `spectator_count`
    /// fails open — the event keeps the parseable full-roster shape instead
    /// of being slimmed to a countless delta.
    #[test]
    fn spectator_fan_out_without_a_count_fails_open_to_the_full_roster() {
        let spectator = SpectatorInfo {
            id: player_a(),
            name: "Watcher".to_string(),
            connected_at: Some(Timestamp::now()),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        };
        let countless = ServerMessage::NewSpectatorJoined {
            spectator: spectator.clone(),
            current_spectators: vec![spectator.clone()],
            spectator_count: None,
            reason: None,
        };
        let mut event = countless;
        slim_spectator_fan_out_for_v3(&mut event);
        assert!(matches!(
            &event,
            ServerMessage::NewSpectatorJoined {
                current_spectators,
                spectator_count: None,
                ..
            } if current_spectators.len() == 1
        ));

        let mut counted = ServerMessage::SpectatorDisconnected {
            spectator_id: spectator.id,
            reason: None,
            current_spectators: vec![spectator],
            spectator_count: Some(1),
        };
        slim_spectator_fan_out_for_v3(&mut counted);
        assert!(matches!(
            &counted,
            ServerMessage::SpectatorDisconnected {
                current_spectators,
                spectator_count: Some(1),
                ..
            } if current_spectators.is_empty()
        ));
    }

    /// Issues #529/#539: a correlated `SpectatorLeft` result nests the same
    /// remaining-spectator roster the top-level fan-out carries, so the v3
    /// projection must cover the correlated form too (production path: the
    /// leaving spectator's acknowledgement).
    #[test]
    fn correlated_spectator_left_projection_trims_the_v2_only_roster() {
        let rosters = |connected_at: Option<jiff::Timestamp>| {
            vec![
                SpectatorInfo {
                    id: player_a(),
                    name: "Keeper".to_string(),
                    connected_at,
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
                SpectatorInfo {
                    id: Uuid::from_u128(2),
                    name: "Watcher".to_string(),
                    connected_at,
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
            ]
        };
        let seeded = RoomOperationResult::SpectatorLeft {
            room_id: None,
            room_code: None,
            reason: None,
            current_spectators: rosters(Some(Timestamp::now())),
        };
        assert!(room_operation_result_needs_v3_projection(&seeded));
        let mut projected = seeded;
        project_room_operation_result_for_v3(&mut projected);
        match projected {
            RoomOperationResult::SpectatorLeft {
                current_spectators, ..
            } => {
                assert!(
                    current_spectators
                        .iter()
                        .all(|spectator| spectator.connected_at.is_none()),
                    "the correlated projection must strip every roster join time"
                );
                assert_eq!(current_spectators.len(), 2, "the roster itself survives");
            }
            other => panic!("variant drifted: {other:?}"),
        }

        let clean = RoomOperationResult::SpectatorLeft {
            room_id: None,
            room_code: None,
            reason: None,
            current_spectators: rosters(None),
        };
        assert!(!room_operation_result_needs_v3_projection(&clean));
    }

    /// Issue #274: only an unresolved socket write fences the queue behind it.
    ///
    /// The fence stops a closing connection from writing past a payload whose
    /// wire position is unknown. It must therefore fire for exactly one
    /// terminal state — the write future dropped before resolving — because a
    /// false positive would make every healthy teardown abandon its queue.
    #[tokio::test]
    async fn only_an_unresolved_socket_write_fences_the_queue_behind_it() {
        use crate::coordination::outbound_queue::{channel, DataDeliveryMetadata};
        use crate::database::DatabaseConfig;
        use crate::protocol::RoomId;
        use crate::server::ServerConfig;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Resolution {
            Written,
            UnsupportedFormat,
            RejectedBeforeWrite,
            AbandonedInFlight,
        }

        for (resolution, expected_fence) in [
            (Resolution::Written, false),
            (Resolution::UnsupportedFormat, false),
            (Resolution::RejectedBeforeWrite, false),
            (Resolution::AbandonedInFlight, true),
        ] {
            let server = EnhancedGameServer::new(
                ServerConfig::default(),
                crate::config::ProtocolConfig::default(),
                crate::config::RelayTypeConfig::default(),
                crate::config::SessionConfig::default(),
                crate::config::TurnConfig::default(),
                DatabaseConfig::InMemory,
                crate::config::MetricsConfig::default(),
                crate::config::CoordinationConfig::default(),
                crate::config::TransportSecurityConfig::default(),
                Vec::new(),
            )
            .await
            .expect("construct accounting-fence test server");
            let (_tx, rx) = channel(4, 4);
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            let from_player = PlayerId::from_u128(3);
            let metadata = DataDeliveryMetadata {
                class: crate::protocol::DeliveryClass::Reliable,
                key: None,
                from_player,
                room_id: RoomId::from_u128(5),
                epoch: 1,
                seq: 7,
            };

            {
                let mut accounting = SendAccounting::new(
                    &rx,
                    &server,
                    &probe_state,
                    from_player,
                    Some(crate::protocol::DeliveryClass::Reliable),
                );
                match resolution {
                    Resolution::Written => accounting.complete_written(),
                    Resolution::UnsupportedFormat => {
                        let _coalesced = accounting.complete_unsupported(Some(metadata));
                    }
                    Resolution::RejectedBeforeWrite => {
                        accounting.complete_rejected_before_write();
                        accounting.complete_rejected_before_write();
                    }
                    Resolution::AbandonedInFlight => {}
                }
            }

            assert_eq!(
                rx.abandoned_in_flight_write(),
                expected_fence,
                "{resolution:?}: the teardown fence must reflect exactly this terminal state"
            );
            assert_eq!(
                server
                    .metrics()
                    .websocket_messages_dropped
                    .load(Ordering::Relaxed),
                u64::from(!matches!(resolution, Resolution::Written)),
                "{resolution:?}: terminal accounting must be idempotent"
            );
        }
    }

    async fn accounting_test_server() -> Arc<EnhancedGameServer> {
        EnhancedGameServer::new(
            crate::server::ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            crate::database::DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("construct batch-accounting test server")
    }

    /// What one accounting outcome left behind: the teardown fence, the
    /// per-class delivery metrics, the dropped-message count, and the
    /// connection's `dropped_for_you` count.
    fn accounting_outcome(
        rx: &OutboundReceiver,
        server: &EnhancedGameServer,
        player_id: PlayerId,
    ) -> (
        bool,
        crate::metrics::DeliveryMetricsByClass,
        u64,
        Option<u64>,
    ) {
        let metrics = server.metrics();
        (
            rx.abandoned_in_flight_write(),
            metrics.delivery_metrics_by_class(),
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            metrics
                .connection_delivery_stats(&player_id)
                .map(|stats| stats.dropped_for_you.load(Ordering::Relaxed)),
        )
    }

    /// A server whose metrics track `player_id`'s connection, and a queue
    /// that reports into the same metrics.
    async fn tracked_accounting_queue(
        player_id: PlayerId,
    ) -> (
        Arc<EnhancedGameServer>,
        crate::coordination::outbound_queue::OutboundSender,
        OutboundReceiver,
    ) {
        let server = accounting_test_server().await;
        let _stats = server
            .metrics()
            .register_connection_delivery_stats(player_id);
        let (tx, rx) =
            crate::coordination::outbound_queue::channel_with_metrics(1, 1, server.metrics());
        (server, tx, rx)
    }

    /// An unresolved one-item batch leaves exactly what an unresolved
    /// `SendAccounting` leaves, for every class and for control.
    #[tokio::test]
    async fn one_item_batch_drop_matches_the_single_write_drop() {
        use crate::protocol::DeliveryClass;

        for class in [
            Some(DeliveryClass::Reliable),
            Some(DeliveryClass::Latest),
            Some(DeliveryClass::Volatile),
            None,
        ] {
            let player_id = PlayerId::from_u128(1);
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

            let (single_server, _single_tx, single_rx) = tracked_accounting_queue(player_id).await;
            drop(SendAccounting::new(
                &single_rx,
                &single_server,
                &probe_state,
                player_id,
                class,
            ));

            let (batch_server, _batch_tx, batch_rx) = tracked_accounting_queue(player_id).await;
            let mut batch = BatchAccounting::new(&batch_rx, &batch_server, player_id);
            assert!(batch.push(class, 64));
            drop(batch);

            let single = accounting_outcome(&single_rx, &single_server, player_id);
            assert!(single.0, "{class:?}: the single write must fence");
            assert_eq!(
                single.3,
                Some(1),
                "{class:?}: the single write counts one drop for the connection"
            );
            assert_eq!(
                accounting_outcome(&batch_rx, &batch_server, player_id),
                single,
                "{class:?}: a one-item batch must drop like a single write"
            );
        }
    }

    /// A dropped batch fences the queue once and counts every item it owned
    /// as abandoned. An empty batch owns nothing and leaves no trace.
    #[tokio::test]
    async fn dropped_batch_abandons_every_item_it_owned() {
        use crate::protocol::DeliveryClass;

        let player_id = PlayerId::from_u128(1);
        let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
        drop(BatchAccounting::new(&rx, &server, player_id));
        let (fenced, by_class, dropped, dropped_for_you) =
            accounting_outcome(&rx, &server, player_id);
        assert!(!fenced, "an empty batch must not fence");
        assert_eq!(
            (by_class, dropped, dropped_for_you),
            (
                crate::metrics::DeliveryMetricsByClass::default(),
                0,
                Some(0)
            )
        );

        let mut batch = BatchAccounting::new(&rx, &server, player_id);
        for class in [
            DeliveryClass::Reliable,
            DeliveryClass::Volatile,
            DeliveryClass::Reliable,
        ] {
            assert!(batch.push(Some(class), 64));
        }
        drop(batch);
        let (fenced, by_class, dropped, dropped_for_you) =
            accounting_outcome(&rx, &server, player_id);
        assert!(fenced, "a dropped batch must fence the queue behind it");
        assert_eq!(
            (
                by_class.reliable.abandoned,
                by_class.latest.abandoned,
                by_class.volatile.abandoned
            ),
            (2, 0, 1)
        );
        assert_eq!(
            (dropped, dropped_for_you),
            (3, Some(3)),
            "each abandoned item counts as one drop for the server and the connection"
        );
    }

    /// A written batch counts each classed item as delivered, returns its
    /// payload bytes for the egress charge, and does not fence or abandon
    /// anything on drop. A class-less item counts nothing, as in
    /// `SendAccounting`. After it resolves, the batch owns only new items.
    #[tokio::test]
    async fn written_batch_counts_each_item_and_does_not_fence() {
        use crate::protocol::DeliveryClass;

        let player_id = PlayerId::from_u128(1);
        let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
        let mut batch = BatchAccounting::new(&rx, &server, player_id);
        for (class, payload_len) in [
            (Some(DeliveryClass::Reliable), 100),
            (Some(DeliveryClass::Latest), 20),
            (None, 7),
            (Some(DeliveryClass::Reliable), 3),
        ] {
            assert!(batch.push(class, payload_len));
        }
        assert_eq!(batch.len(), 4);
        assert_eq!(batch.payload_bytes(), 130);
        assert_eq!(batch.complete_written(), 130);
        assert_eq!((batch.len(), batch.payload_bytes()), (0, 0));

        // Reuse: only the new item is owned, then written.
        assert!(batch.push(Some(DeliveryClass::Volatile), 5));
        assert_eq!(batch.payload_bytes(), 5);
        assert_eq!(batch.complete_written(), 5);
        drop(batch);

        let (fenced, by_class, dropped, dropped_for_you) =
            accounting_outcome(&rx, &server, player_id);
        assert!(!fenced, "a written batch must not fence");
        assert_eq!(
            (
                by_class.reliable.delivered,
                by_class.latest.delivered,
                by_class.volatile.delivered
            ),
            (2, 1, 1)
        );
        assert_eq!(
            (
                by_class.reliable.abandoned,
                by_class.latest.abandoned,
                by_class.volatile.abandoned,
                dropped,
                dropped_for_you
            ),
            (0, 0, 0, 0, Some(0))
        );
    }

    /// A full batch has no room and takes no more items, so the writer
    /// flushes before it pops another one.
    #[tokio::test]
    async fn full_batch_refuses_another_item() {
        use crate::protocol::DeliveryClass;

        let player_id = PlayerId::from_u128(1);
        let (server, _tx, rx) = tracked_accounting_queue(player_id).await;
        let mut batch = BatchAccounting::new(&rx, &server, player_id);
        for _ in 0..MAX_COALESCED_FRAMES {
            assert!(batch.has_room());
            assert!(batch.push(Some(DeliveryClass::Reliable), 1));
        }
        assert!(!batch.has_room());
        assert!(!batch.push(Some(DeliveryClass::Volatile), 1));
        assert_eq!(batch.len(), MAX_COALESCED_FRAMES);
        assert_eq!(batch.complete_written(), MAX_COALESCED_FRAMES);
        assert!(batch.has_room(), "a resolved batch has room again");
        let (_, by_class, _, _) = accounting_outcome(&rx, &server, player_id);
        assert_eq!(
            by_class.reliable.delivered,
            u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
        );
        assert_eq!(
            by_class.volatile.delivered, 0,
            "the refused item is not owned"
        );
    }

    /// An omission whose exact range did not fit the pending report is only
    /// safe once that range is held. Until then the recipient has a hole that
    /// nothing describes: the counter is clamped to the written frontier, so a
    /// teardown that flushed the rest of the queue would show a sequence
    /// skipping an omission it was never told about.
    #[tokio::test]
    async fn an_unheld_undeliverable_range_fences_the_queue() {
        use crate::coordination::outbound_queue::{channel, DataDeliveryMetadata};
        use crate::database::DatabaseConfig;
        use crate::protocol::{RoomId, DELIVERY_REPORT_MAX_GAPS};
        use crate::server::ServerConfig;

        let server = EnhancedGameServer::new(
            ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("construct unheld-range test server");
        let (tx, rx) = channel(4, 4);
        tx.set_protocol_version(3);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let room_id = RoomId::from_u128(5);
        let metadata = |sender: u128| DataDeliveryMetadata {
            class: crate::protocol::DeliveryClass::Reliable,
            key: None,
            from_player: PlayerId::from_u128(sender),
            room_id,
            epoch: 1,
            seq: 7,
        };

        // Fill the pending report so the next omission cannot coalesce: each
        // range comes from a different sender, so none of them merge.
        for sender in 0..DELIVERY_REPORT_MAX_GAPS as u128 {
            assert!(
                rx.record_unsupported_format(metadata(sender)),
                "range {sender} should fit the pending report"
            );
        }
        let overflow = metadata(DELIVERY_REPORT_MAX_GAPS as u128);

        {
            let mut accounting = SendAccounting::new(
                &rx,
                &server,
                &probe_state,
                overflow.from_player,
                Some(crate::protocol::DeliveryClass::Reliable),
            );
            assert!(
                !accounting.complete_unsupported(Some(overflow)),
                "the overflow range must require the pending report to be written first"
            );
            // The write that would make room is cancelled here: the send task's
            // close `select!` can drop it at any await, so `hold_unsupported`
            // never runs.
        }

        assert!(
            rx.abandoned_in_flight_write(),
            "an omission whose range was never held must fence the remaining queue"
        );
    }

    #[test]
    fn unsupported_binary_fallback_preflight_is_exact() {
        let message = |encoding, payload: &'static [u8]| ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding,
            payload: bytes::Bytes::from_static(payload),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };

        assert!(preflight_binary_fallback(
            &message(GameDataEncoding::MessagePack, &[0xc1]),
            GameDataEncoding::Json,
            None,
        )
        .is_unsupported());
        assert!(preflight_binary_fallback(
            &message(GameDataEncoding::Rkyv, &[0x01]),
            GameDataEncoding::Json,
            None,
        )
        .is_unsupported());
        // Issue #627: protobuf is opaque to the server like rkyv — no JSON
        // fallback, only an `unsupported_format` delivery report.
        assert!(preflight_binary_fallback(
            &message(GameDataEncoding::Protobuf, &[0x01]),
            GameDataEncoding::Json,
            None,
        )
        .is_unsupported());
        // Every directed pair from an opaque source is unsupported: the
        // MessagePack target takes the same refusal as the JSON target.
        assert!(preflight_binary_fallback(
            &message(GameDataEncoding::Rkyv, &[0x01]),
            GameDataEncoding::MessagePack,
            None,
        )
        .is_unsupported());
        assert!(preflight_binary_fallback(
            &message(GameDataEncoding::Protobuf, &[0x01]),
            GameDataEncoding::MessagePack,
            None,
        )
        .is_unsupported());
        assert!(!preflight_binary_fallback(
            &message(GameDataEncoding::MessagePack, &[0xc1]),
            GameDataEncoding::MessagePack,
            None,
        )
        .is_unsupported());
        assert!(!preflight_binary_fallback(
            &message(GameDataEncoding::MessagePack, &[0x01]),
            GameDataEncoding::Json,
            None,
        )
        .is_unsupported());
    }

    #[test]
    fn binary_fallback_decode_budget_rejects_compact_tree_before_cache_allocation() {
        let payload =
            rmp_serde::to_vec(&vec![None::<u8>; 4_096]).expect("encode compact MessagePack array");
        assert!(
            payload.len() > 64,
            "fixture must exceed the tiny decode budget"
        );
        let message = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: Bytes::from(payload),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let cache = RelayFrameCache::for_message(&message).expect("binary message has cache");

        let preflight =
            preflight_binary_fallback_limited(&message, GameDataEncoding::Json, Some(&cache), 64);
        assert!(preflight.is_unsupported());
        assert!(
            cache.decoded_fallback.get().is_none(),
            "over-budget compact input must be rejected before allocating and retaining a Value tree"
        );
    }

    /// `project_outbound_frame` alone decides what a queued message becomes on
    /// one recipient's wire. Each row pins one outcome the writer acts on.
    #[test]
    fn outbound_projection_decides_frame_drop_or_report_per_recipient() {
        #[derive(Debug)]
        enum Expected {
            Frame(Message),
            DropBeforeWrite,
            Undeliverable(GameDataEncoding),
            TooLarge,
            Materialization,
        }
        let recipient = Uuid::from_u128(0xfeed);
        let data = serde_json::json!({"x": 1.5, "y": -2.0});
        let game_data = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(7),
            epoch: Some(2),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };
        let unstamped_game_data = ServerMessage::GameData {
            from_player: player_a(),
            data,
            seq: None,
            epoch: None,
            class: None,
            key: None,
            sender_index: None,
        };
        let going_away = ServerMessage::GoingAway {
            deadline_ms: 1,
            retry_after_secs: None,
        };
        let rkyv = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::Rkyv,
            payload: bytes::Bytes::from_static(&[0x01]),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let addressed_elsewhere = ServerMessage::AddressedGameDataBinary {
            from_player: player_a(),
            recipient: player_a(),
            room_id: Uuid::from_u128(1),
            encoding: GameDataEncoding::MessagePack,
            payload: bytes::Bytes::from_static(&[0x01]),
            receipt: 1,
            epoch: 1,
            sender_index: 0,
            codec: None,
        };
        let long_error = ServerMessage::Error {
            message: "x".repeat(64),
            error_code: None,
        };
        let frame = |message: &ServerMessage| {
            Expected::Frame(serialize_json_frame(message).expect("expected frame"))
        };
        let json = GameDataEncoding::Json;
        let cases = [
            (
                "v3 game data",
                &game_data,
                true,
                json,
                1024,
                frame(&game_data),
            ),
            (
                "v2 game data",
                &game_data,
                false,
                json,
                1024,
                frame(&unstamped_game_data),
            ),
            (
                "v3-only on v3",
                &going_away,
                true,
                json,
                1024,
                frame(&going_away),
            ),
            (
                "v3-only on v2",
                &going_away,
                false,
                json,
                1024,
                Expected::DropBeforeWrite,
            ),
            (
                "rkyv to JSON",
                &rkyv,
                true,
                json,
                1024,
                Expected::Undeliverable(GameDataEncoding::Rkyv),
            ),
            (
                "addressed to another player",
                &addressed_elsewhere,
                true,
                GameDataEncoding::MessagePack,
                1024,
                Expected::Materialization,
            ),
            (
                "over the limit",
                &long_error,
                true,
                json,
                16,
                Expected::TooLarge,
            ),
        ];
        for (name, message, supports_v3, format, max, expected) in cases {
            let preflight = preflight_binary_fallback_limited(message, format, None, max);
            let projected = project_outbound_frame(
                message,
                None,
                &recipient,
                RecipientWireProfile::legacy(supports_v3, format),
                preflight,
                max,
            );
            match (projected, expected) {
                (Ok(OutboundProjection::Frame(actual)), Expected::Frame(expected)) => {
                    assert_eq!(actual, expected, "{name}");
                }
                (Ok(OutboundProjection::DropBeforeWrite), Expected::DropBeforeWrite)
                | (Err(SendMessageError::MessageTooLarge { .. }), Expected::TooLarge)
                | (Err(SendMessageError::Materialization), Expected::Materialization) => {}
                (
                    Ok(OutboundProjection::Undeliverable {
                        from_player,
                        encoding,
                        reason,
                    }),
                    Expected::Undeliverable(expected),
                ) => {
                    assert_eq!(from_player, player_a(), "{name}");
                    assert_eq!(encoding, expected, "{name}");
                    assert!(!reason.is_empty(), "{name}");
                }
                (actual, expected) => panic!("{name}: got {actual:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn materializer_projects_exact_recipient_cohorts_and_codec_work() {
        let data = serde_json::json!({"move": "up", "n": 3});
        let text = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(42),
            epoch: Some(3),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };

        for text in text_carriers(&text) {
            let v2_text = materialize_game_data_frame(
                &text,
                false,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .expect("v2 text projection");
            assert_eq!(
                v2_text.frame,
                serialize_json_frame(&ServerMessage::GameData {
                    from_player: player_a(),
                    data: data.clone(),
                    seq: None,
                    epoch: None,
                    class: None,
                    key: None,
                    sender_index: None,
                })
                .expect("expected v2 text")
            );
            assert_eq!(
                v2_text.work,
                SerializationWork {
                    json_encodes: text_frame_json_encodes(&text),
                    ..SerializationWork::default()
                }
            );

            let v3_text = materialize_game_data_frame(
                &text,
                true,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .expect("v3 text projection");
            assert_eq!(
                v3_text.frame,
                serialize_json_frame(&text).expect("expected v3 text")
            );
            assert_eq!(
                v3_text.work,
                SerializationWork {
                    json_encodes: text_frame_json_encodes(&text),
                    ..SerializationWork::default()
                }
            );
        }

        let payload: Bytes = rmp_serde::to_vec_named(&data)
            .expect("MessagePack fixture")
            .into();
        let binary = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.clone(),
            seq: Some(42),
            epoch: Some(3),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        for supports_v3 in [false, true] {
            let direct = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::MessagePack,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .expect("direct MessagePack projection");
            let stamp = supports_v3.then_some((42, 3));
            assert_eq!(
                direct.frame,
                Message::Binary(
                    encode_binary_game_data(
                        player_a(),
                        GameDataEncoding::MessagePack,
                        &payload,
                        stamp.map(|value| value.0),
                        stamp.map(|value| value.1),
                    )
                    .expect("expected direct binary")
                )
            );
            assert_eq!(
                direct.work,
                SerializationWork {
                    message_pack_encodes: 1,
                    ..SerializationWork::default()
                }
            );

            let fallback = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::Json,
                preflight_binary_fallback(&binary, GameDataEncoding::Json, None),
                None,
            )
            .expect("MessagePack-to-JSON fallback");
            let expected = ServerMessage::GameData {
                from_player: player_a(),
                data: data.clone(),
                seq: stamp.map(|value| value.0),
                epoch: stamp.map(|value| value.1),
                class: None,
                key: None,
                sender_index: None,
            };
            assert_eq!(
                fallback.frame,
                serialize_json_frame(&expected).expect("expected fallback text")
            );
            assert_eq!(
                fallback.work,
                SerializationWork {
                    json_encodes: 1,
                    message_pack_decodes: 1,
                    ..SerializationWork::default()
                }
            );
        }

        assert!(matches!(
            materialize_game_data_frame(
                &ServerMessage::GameDataBinary {
                    from_player: player_a(),
                    encoding: GameDataEncoding::MessagePack,
                    payload,
                    seq: Some(42),
                    epoch: None,
                    class: None,
                    key: None,
                    sender_index: None,
                    codec: None,
                },
                true,
                GameDataEncoding::MessagePack,
                BinaryFallbackPreflight::NotNeeded,
                None,
            ),
            Err(GameDataMaterializationError::InvalidV3Stamp)
        ));
    }

    /// A protocol-v3 recipient must never receive an incomplete or zero
    /// `(seq, epoch)` relay stamp on EITHER carrier. The binary path fails
    /// closed; the text path must too — a silently unsequenced text frame
    /// would break the recipient-side gap-accountability contract without any
    /// signal, and a zero stamp would break the non-zero stamp contract the
    /// binary carrier already enforces.
    #[test]
    fn text_delivery_stamp_must_be_complete_and_nonzero_for_v3_recipients() {
        let data = serde_json::json!({ "tick": 7 });
        for (seq, epoch) in [
            (Some(1u64), None),
            (None, Some(1u32)),
            (None, None),
            (Some(0u64), Some(1u32)),
            (Some(1u64), Some(0u32)),
            (Some(0u64), Some(0u32)),
        ] {
            let message = ServerMessage::GameData {
                from_player: player_a(),
                data: data.clone(),
                seq,
                epoch,
                class: None,
                key: None,
                sender_index: None,
            };
            for message in text_carriers(&message) {
                assert!(
                    matches!(
                        materialize_game_data_frame(
                            &message,
                            true,
                            GameDataEncoding::Json,
                            BinaryFallbackPreflight::NotNeeded,
                            None,
                        ),
                        Err(GameDataMaterializationError::InvalidV3Stamp)
                    ),
                    "invalid stamp {seq:?}/{epoch:?} must fail closed for a v3 text recipient"
                );
                // A pre-v3 recipient of the same frame is unaffected: the metadata
                // is stripped and delivery proceeds.
                materialize_game_data_frame(
                    &message,
                    false,
                    GameDataEncoding::Json,
                    BinaryFallbackPreflight::NotNeeded,
                    None,
                )
                .expect("v2 text projection strips the incomplete stamp");
            }
        }
    }

    /// The `GameDataBinary` stamp gate must fire before the carrier split: a
    /// format-mismatched v3 recipient takes the text fallback projection,
    /// which would otherwise carry the zero stamps the binary carrier
    /// rejects. Both sides of the split share one fail-closed contract.
    #[test]
    fn binary_fallback_text_projection_rejects_zero_v3_stamps() {
        let payload = Bytes::from_static(b"opaque");
        for (seq, epoch) in [
            (Some(0u64), Some(1u32)),
            (Some(1u64), Some(0u32)),
            (Some(0u64), Some(0u32)),
        ] {
            let message = ServerMessage::GameDataBinary {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload: payload.clone(),
                seq,
                epoch,
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            };
            assert!(
                matches!(
                    materialize_game_data_frame(
                        &message,
                        true,
                        GameDataEncoding::Json,
                        BinaryFallbackPreflight::NotNeeded,
                        None,
                    ),
                    Err(GameDataMaterializationError::InvalidV3Stamp)
                ),
                "zero stamp {seq:?}/{epoch:?} must fail closed on the binary-fallback text projection"
            );
        }
    }

    #[test]
    fn relay_cache_reuses_wire_cohorts_and_decodes_message_pack_once() {
        let data = serde_json::json!({"move": "up", "n": 3});
        let text = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(42),
            epoch: Some(3),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };
        for text in text_carriers(&text) {
            let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");
            assert!(text_cache.supports(RelayFrameCohort::TextV2));
            assert!(text_cache.supports(RelayFrameCohort::TextV3));
            assert!(!text_cache.supports(RelayFrameCohort::BinaryDirectV3));
            for (index, supports_v3) in [false, true].into_iter().enumerate() {
                let first = materialize_game_data_frame(
                    &text,
                    supports_v3,
                    GameDataEncoding::Json,
                    BinaryFallbackPreflight::NotNeeded,
                    Some(&text_cache),
                )
                .expect("first text cohort projection");
                let reused = materialize_game_data_frame(
                    &text,
                    supports_v3,
                    GameDataEncoding::Json,
                    BinaryFallbackPreflight::NotNeeded,
                    Some(&text_cache),
                )
                .expect("reused text cohort projection");
                assert_eq!(reused.frame, first.frame);
                // The first-initializing cohort performs the relay's one full
                // `data` serialization; its sibling cohort derives the shared
                // body instead of re-encoding the tree.
                assert_eq!(
                    first.work.json_encodes,
                    u64::from(index == 0) * text_frame_json_encodes(&text)
                );
                assert_eq!(reused.work, SerializationWork::default());
            }
        }

        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        let binary = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.into(),
            seq: Some(42),
            epoch: Some(3),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let binary_cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
        assert!(binary_cache.supports(RelayFrameCohort::BinaryDirectV2));
        assert!(binary_cache.supports(RelayFrameCohort::BinaryFallbackV3));
        assert!(!binary_cache.supports(RelayFrameCohort::TextV3));
        assert!(RelayFrameCache::for_message(&ServerMessage::RoomLeft).is_none());
        for (index, supports_v3) in [false, true].into_iter().enumerate() {
            let preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
            let first = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::Json,
                preflight,
                Some(&binary_cache),
            )
            .expect("first fallback cohort projection");
            // Index 0 initializes first: one full serialization plus the
            // relay's one shared MessagePack decode. Index 1 derives the
            // shared body and performs no codec work.
            assert_eq!(first.work.json_encodes, u64::from(index == 0));
            assert_eq!(first.work.message_pack_decodes, u64::from(index == 0));

            let preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
            let reused = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::Json,
                preflight,
                Some(&binary_cache),
            )
            .expect("reused fallback cohort projection");
            assert_eq!(reused.frame, first.frame);
            assert_eq!(reused.work, SerializationWork::default());
        }

        for supports_v3 in [false, true] {
            let first = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::MessagePack,
                BinaryFallbackPreflight::NotNeeded,
                Some(&binary_cache),
            )
            .expect("first direct binary cohort projection");
            let reused = materialize_game_data_frame(
                &binary,
                supports_v3,
                GameDataEncoding::MessagePack,
                BinaryFallbackPreflight::NotNeeded,
                Some(&binary_cache),
            )
            .expect("reused direct binary cohort projection");
            assert_eq!(reused.frame, first.frame);
            assert_eq!(first.work.message_pack_encodes, 1);
            assert_eq!(reused.work, SerializationWork::default());
        }
    }

    fn compact_wire(frame: &MaterializedFrame) -> Vec<u8> {
        match &frame.frame {
            Message::Binary(bytes) => bytes.to_vec(),
            other => panic!("a compact frame is binary, got {other:?}"),
        }
    }

    fn compact_text_message(sender_index: Option<u32>) -> ServerMessage {
        ServerMessage::GameDataRaw {
            from_player: player_a(),
            data: serde_json::value::RawValue::from_string(r#"{"x":1}"#.to_string())
                .expect("raw fixture"),
            seq: Some(43),
            epoch: Some(2),
            class: None,
            key: None,
            sender_index,
        }
    }

    fn compact_binary_message(
        encoding: GameDataEncoding,
        payload: Vec<u8>,
        class: Option<crate::protocol::DeliveryClass>,
        key: Option<u32>,
    ) -> ServerMessage {
        ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding,
            payload: payload.into(),
            seq: Some(300),
            epoch: Some(2),
            class,
            key,
            sender_index: Some(130),
            codec: None,
        }
    }

    /// #2049: a compact recipient gets the frame layout that
    /// `tests/v3_compact_wire_golden.rs` pins, for each source carrier.
    #[test]
    fn compact_recipient_gets_golden_frames_for_every_source() {
        let text = compact_text_message(Some(3));
        let frame = materialize_compact_game_data_frame(
            &text,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("compact text frame");
        assert_eq!(
            compact_wire(&frame),
            [0x00, 0x03, 0x2b, b'{', b'"', b'x', b'"', b':', b'1', b'}']
        );

        let direct = compact_binary_message(
            GameDataEncoding::MessagePack,
            vec![0x81, 0xa1, 0x78, 0x01],
            Some(crate::protocol::DeliveryClass::Latest),
            Some(7),
        );
        let frame = materialize_compact_game_data_frame(
            &direct,
            GameDataEncoding::MessagePack,
            BinaryFallbackPreflight::NotNeeded,
            None,
        )
        .expect("compact direct frame");
        assert_eq!(
            compact_wire(&frame),
            [0x05, 0x82, 0x01, 0xac, 0x02, 0x07, 0x81, 0xa1, 0x78, 0x01]
        );

        // A MessagePack payload for a JSON-format compact recipient is
        // decoded to JSON and keeps its class and key.
        let frame = materialize_compact_game_data_frame(
            &direct,
            GameDataEncoding::Json,
            preflight_binary_fallback(&direct, GameDataEncoding::Json, None),
            None,
        )
        .expect("compact fallback frame");
        assert_eq!(
            compact_wire(&frame),
            [0x01, 0x82, 0x01, 0xac, 0x02, 0x07, b'{', b'"', b'x', b'"', b':', b'1', b'}']
        );

        // rkyv cannot be decoded without its schema: no frame.
        let opaque = compact_binary_message(GameDataEncoding::Rkyv, vec![1, 2], None, None);
        assert!(matches!(
            materialize_compact_game_data_frame(
                &opaque,
                GameDataEncoding::MessagePack,
                preflight_binary_fallback(&opaque, GameDataEncoding::MessagePack, None),
                None,
            ),
            Err(GameDataMaterializationError::Undeliverable(_))
        ));

        // A message without a sender index or stamp fails closed.
        let mut unseq = compact_text_message(Some(3));
        if let ServerMessage::GameDataRaw { seq, .. } = &mut unseq {
            *seq = None;
        }
        for unstamped in [compact_text_message(None), unseq] {
            assert!(materialize_compact_game_data_frame(
                &unstamped,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .is_err());
        }
    }

    /// #2049: one relay message is encoded once for each compact cohort,
    /// however many compact recipients share it.
    /// The JSON payload of a compact frame is serialized within what the
    /// frame cap leaves after the compact envelope, as the legacy fallback
    /// is: an oversized payload stops at the cap, and an exact fit is valid.
    #[test]
    fn compact_json_payload_stops_at_the_frame_cap() {
        let carriers = |data: &serde_json::Value| {
            let payload = rmp_serde::to_vec(data).expect("MessagePack fixture");
            [
                (
                    ServerMessage::GameData {
                        from_player: player_a(),
                        data: data.clone(),
                        seq: Some(1),
                        epoch: Some(1),
                        class: None,
                        key: None,
                        sender_index: Some(0),
                    },
                    RelayFrameCohort::CompactText,
                ),
                (
                    ServerMessage::GameDataBinary {
                        from_player: player_a(),
                        encoding: GameDataEncoding::MessagePack,
                        payload: payload.into(),
                        seq: Some(1),
                        epoch: Some(1),
                        class: None,
                        key: None,
                        sender_index: Some(0),
                        codec: None,
                    },
                    RelayFrameCohort::CompactBinaryFallback,
                ),
            ]
        };
        // 20,000 nulls: a 20,003-byte MessagePack array, 100,001 JSON bytes.
        let max = 65_536;
        let nulls = serde_json::Value::Array(vec![serde_json::Value::Null; 20_000]);
        for (message, cohort) in carriers(&nulls) {
            match materialize_compact_frame(
                &message,
                cohort,
                BinaryFallbackPreflight::NotNeeded,
                max,
            ) {
                Err(GameDataMaterializationError::MessageTooLarge { size, max: limit }) => {
                    assert_eq!(limit, max);
                    assert!(
                        size > max && size <= max + 8,
                        "{cohort:?}: serialization must stop at the cap, reported {size}"
                    );
                }
                other => panic!("{cohort:?}: expected MessageTooLarge, got {other:?}"),
            }
        }

        let small = serde_json::json!({"k": "v"});
        let exact = r#"{"k":"v"}"#.len() + 3;
        for (message, cohort) in carriers(&small) {
            let frame = materialize_compact_frame(
                &message,
                cohort,
                BinaryFallbackPreflight::NotNeeded,
                exact,
            )
            .unwrap_or_else(|error| panic!("{cohort:?}: exact fit refused: {error:?}"));
            // One JSON encode; the binary source also counts its decode.
            assert_eq!(frame.work.json_encodes, 1, "{cohort:?}");
            assert_eq!(
                frame.work.message_pack_decodes,
                u64::from(matches!(cohort, RelayFrameCohort::CompactBinaryFallback)),
                "{cohort:?}"
            );
            let Message::Binary(wire) = frame.frame else {
                panic!("{cohort:?}: expected a binary frame");
            };
            assert_eq!(wire.len(), exact, "{cohort:?}");
            assert!(matches!(
                materialize_compact_frame(
                    &message,
                    cohort,
                    BinaryFallbackPreflight::NotNeeded,
                    exact - 1,
                ),
                Err(GameDataMaterializationError::MessageTooLarge { .. })
            ));
        }
    }

    #[test]
    fn relay_cache_encodes_each_compact_cohort_once() {
        let text = compact_text_message(Some(3));
        let cache = RelayFrameCache::for_message(&text).expect("text relay cache");
        assert!(cache.compact_binary.get().is_none());
        let first = materialize_compact_game_data_frame(
            &text,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            Some(&cache),
        )
        .expect("first compact text frame");
        for format in [GameDataEncoding::Json, GameDataEncoding::MessagePack] {
            let reused = materialize_compact_game_data_frame(
                &text,
                format,
                BinaryFallbackPreflight::NotNeeded,
                Some(&cache),
            )
            .expect("reused compact text frame");
            assert_eq!(reused.frame, first.frame);
        }
        // A text relay keeps the compact frame in a slot it already has.
        assert!(cache.compact_binary.get().is_none());
        // The v3 text cohort still gets its own JSON frame.
        let v3 = materialize_game_data_frame(
            &text,
            true,
            GameDataEncoding::Json,
            BinaryFallbackPreflight::NotNeeded,
            Some(&cache),
        )
        .expect("v3 text frame");
        assert!(matches!(v3.frame, Message::Text(_)));

        let binary = compact_binary_message(
            GameDataEncoding::MessagePack,
            vec![0x81, 0xa1, 0x78, 0x01],
            Some(crate::protocol::DeliveryClass::Volatile),
            None,
        );
        let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
        assert!(cache.compact_binary.get().is_none());
        for format in [GameDataEncoding::MessagePack, GameDataEncoding::Json] {
            let preflight = preflight_binary_fallback(&binary, format, Some(&cache));
            let first =
                materialize_compact_game_data_frame(&binary, format, preflight, Some(&cache))
                    .expect("first compact binary frame");
            let preflight = preflight_binary_fallback(&binary, format, Some(&cache));
            let reused =
                materialize_compact_game_data_frame(&binary, format, preflight, Some(&cache))
                    .expect("reused compact binary frame");
            assert_eq!(reused.frame, first.frame);
            assert_eq!(reused.work, SerializationWork::default());
        }
        assert!(cache.compact_binary.get().is_some());
    }

    /// #2049: a v3 JSON fallback of a classified binary payload echoes the
    /// class and key on the cached and uncached paths alike; v2 gets neither.
    #[test]
    fn binary_json_fallback_echoes_class_and_key_for_v3_only() {
        let binary = compact_binary_message(
            GameDataEncoding::MessagePack,
            vec![0x81, 0xa1, 0x78, 0x01],
            Some(crate::protocol::DeliveryClass::Latest),
            Some(7),
        );
        let expected_v3 = format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"x":1}},"seq":300,"epoch":2,"class":"latest","key":7}}}}"#
        );
        let expected_v2 = format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"x":1}}}}}}"#
        );
        for (supports_v3, expected) in [(true, &expected_v3), (false, &expected_v2)] {
            let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
            for relay_cache in [None, Some(&cache)] {
                let preflight =
                    preflight_binary_fallback(&binary, GameDataEncoding::Json, relay_cache);
                let frame = materialize_game_data_frame(
                    &binary,
                    supports_v3,
                    GameDataEncoding::Json,
                    preflight,
                    relay_cache,
                )
                .expect("JSON fallback frame");
                assert_eq!(frame.frame, Message::Text(expected.clone().into()));
            }
        }
    }

    /// #2049: an addressed delivery to a compact recipient is a compact
    /// addressed frame; the legacy recipient keeps its prefixed map.
    #[test]
    fn addressed_delivery_to_compact_recipient_is_a_compact_frame() {
        let recipient = Uuid::from_u128(9);
        let message = ServerMessage::AddressedGameDataBinary {
            room_id: Uuid::from_u128(1),
            from_player: player_a(),
            recipient,
            encoding: GameDataEncoding::MessagePack,
            payload: Bytes::from_static(&[0x81, 0xa1, 0x78, 0x01]),
            receipt: 9,
            epoch: 1,
            sender_index: 3,
            codec: None,
        };
        let compact = RecipientWireProfile::compact(GameDataEncoding::MessagePack);
        let projected = project_outbound_frame(
            &message,
            None,
            &recipient,
            compact,
            BinaryFallbackPreflight::NotNeeded,
            crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
        );
        let Ok(OutboundProjection::Frame(Message::Binary(wire))) = projected else {
            panic!("compact addressed frame, got {projected:?}");
        };
        assert_eq!(wire.as_ref(), [0x14, 0x03, 0x09, 0x81, 0xa1, 0x78, 0x01]);

        let legacy = project_outbound_frame(
            &message,
            None,
            &recipient,
            RecipientWireProfile::legacy(true, GameDataEncoding::MessagePack),
            BinaryFallbackPreflight::NotNeeded,
            crate::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE,
        );
        let Ok(OutboundProjection::Frame(Message::Binary(wire))) = legacy else {
            panic!("legacy addressed frame, got {legacy:?}");
        };
        assert_eq!(wire.first(), Some(&1));
    }

    /// #2049: lifecycle events carry `sender_index` only to a compact v3
    /// recipient.
    #[test]
    fn sender_index_reaches_only_compact_recipients() {
        let mut player = PlayerInfo {
            id: player_a(),
            name: "Ada".into(),
            is_authority: false,
            is_ready: false,
            connected_at: None,
            connection_info: None,
            epoch: Some(2),
            seq: Some(0),
            sender_index: Some(5),
            region_id: "test".into(),
            game_data_codecs: None,
            game_data_format: None,
        };
        let joined = ServerMessage::PlayerJoined {
            player: player.clone(),
        };
        player.sender_index = Some(6);
        let reconnected = ServerMessage::PlayerReconnected {
            player_id: player_a(),
            epoch: Some(3),
            sender_index: Some(6),
            player: Some(Box::new(player)),
        };
        for message in [&joined, &reconnected] {
            for (supports_v3, compact, expected) in [
                (false, false, false),
                (false, true, false),
                (true, false, false),
                (true, true, true),
            ] {
                let recipient = RecipientWireProfile {
                    v3: supports_v3,
                    format: GameDataEncoding::Json,
                    compact,
                    codecs: crate::protocol::compact::GameDataCodecSet::EMPTY,
                };
                let event =
                    borrowed_player_event(message, recipient).expect("player event projects");
                let text = serde_json::to_string(&event).expect("player event serializes");
                assert_eq!(
                    text.contains("sender_index"),
                    expected,
                    "v3={supports_v3} compact={compact}: {text}"
                );
            }
        }
    }

    /// The shared-body derive must be byte-identical to the direct struct
    /// serialization for every cohort, payload shape, stamp, class echo, and
    /// cohort initialization order: the sibling cohort copies the exact
    /// `head + data` bytes and appends only its cohort suffix. This pins the
    /// suffix scaffolding (field names, order, integer formatting, and the
    /// serde-serialized delivery class) against the envelope structs.
    #[test]
    fn shared_body_derivation_is_byte_identical_to_direct_serialization() {
        let payloads = [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(42),
            serde_json::json!(-1.5),
            serde_json::json!(2.5e300),
            serde_json::json!(18446744073709551615u64),
            serde_json::json!(""),
            serde_json::json!("quote\" backslash\\ newline\n tab\t fish \u{1f41f}"),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({
                "a": [1, {"b": null}, true, -0.5],
                "c": "x".repeat(96),
                "d": 18446744073709551615u64,
            }),
        ];
        let class_echoes: [(Option<crate::protocol::DeliveryClass>, Option<u32>); 6] = [
            (None, None),
            (Some(crate::protocol::DeliveryClass::Reliable), None),
            (Some(crate::protocol::DeliveryClass::Latest), Some(7)),
            (Some(crate::protocol::DeliveryClass::Volatile), None),
            (Some(crate::protocol::DeliveryClass::Latest), Some(u32::MAX)),
            // The suffix writer emits fields independently; a key without a
            // class still lands in the exact declaration position.
            (None, Some(9)),
        ];

        for data in payloads {
            let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
            for (seq, epoch) in [(42u64, 3u32), (u64::MAX, u32::MAX)] {
                for (class, key) in class_echoes {
                    let legacy = ServerMessage::GameData {
                        from_player: player_a(),
                        data: data.clone(),
                        seq: None,
                        epoch: None,
                        class: None,
                        key: None,
                        sender_index: None,
                    };
                    let expected_v2_text = serialize_json_frame(&legacy).expect("expected v2 text");

                    let message = ServerMessage::GameData {
                        from_player: player_a(),
                        data: data.clone(),
                        seq: Some(seq),
                        epoch: Some(epoch),
                        class,
                        key,
                        sender_index: None,
                    };
                    let expected_v3_text =
                        serialize_json_frame(&message).expect("expected v3 text");

                    for message in text_carriers(&message) {
                        for v3_first in [false, true] {
                            let cache =
                                RelayFrameCache::for_message(&message).expect("text relay cache");
                            let order = if v3_first {
                                [true, false]
                            } else {
                                [false, true]
                            };
                            for supports_v3 in order {
                                let projected = materialize_game_data_frame(
                                    &message,
                                    supports_v3,
                                    GameDataEncoding::Json,
                                    BinaryFallbackPreflight::NotNeeded,
                                    Some(&cache),
                                )
                                .expect("text cohort projection");
                                let expected = if supports_v3 {
                                    &expected_v3_text
                                } else {
                                    &expected_v2_text
                                };
                                assert_eq!(
                                    projected.frame, *expected,
                                    "text cohort (v3_first={v3_first}, supports_v3={supports_v3}) \
                                 wire bytes diverge from the direct serialization"
                                );
                            }
                        }
                    }

                    // A classified binary relay echoes its class and key in
                    // the v3 fallback, whichever cohort fills the cache first.
                    let binary = ServerMessage::GameDataBinary {
                        from_player: player_a(),
                        encoding: GameDataEncoding::MessagePack,
                        payload: payload.clone().into(),
                        seq: Some(seq),
                        epoch: Some(epoch),
                        class,
                        key,
                        sender_index: None,
                        codec: None,
                    };
                    let expected_v3_fallback = serialize_json_frame(&ServerMessage::GameData {
                        from_player: player_a(),
                        data: data.clone(),
                        seq: Some(seq),
                        epoch: Some(epoch),
                        class,
                        key,
                        sender_index: None,
                    })
                    .expect("expected v3 fallback");

                    for v3_first in [false, true] {
                        let cache =
                            RelayFrameCache::for_message(&binary).expect("binary relay cache");
                        let order = if v3_first {
                            [true, false]
                        } else {
                            [false, true]
                        };
                        for supports_v3 in order {
                            let preflight = preflight_binary_fallback(
                                &binary,
                                GameDataEncoding::Json,
                                Some(&cache),
                            );
                            let projected = materialize_game_data_frame(
                                &binary,
                                supports_v3,
                                GameDataEncoding::Json,
                                preflight,
                                Some(&cache),
                            )
                            .expect("fallback cohort projection");
                            let expected = if supports_v3 {
                                &expected_v3_fallback
                            } else {
                                &expected_v2_text
                            };
                            assert_eq!(
                                projected.frame, *expected,
                                "fallback cohort (v3_first={v3_first}, supports_v3={supports_v3}) \
                                 wire bytes diverge from the direct serialization"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The v3 stamp gate on the cached projection must hold regardless of
    /// cohort initialization order: an incomplete or zero stamp fails the v3
    /// cohort closed even when the stamp-free frozen-v2 sibling already
    /// initialized, and the v2 recipient is unaffected.
    #[test]
    fn cached_projection_gates_v3_stamps_in_both_cohort_orders() {
        let data = serde_json::json!({"tick": 1});
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        for (seq, epoch) in [
            (None, Some(1u32)),
            (Some(1u64), None),
            (Some(0u64), Some(1u32)),
            (Some(1u64), Some(0u32)),
        ] {
            let text = ServerMessage::GameData {
                from_player: player_a(),
                data: data.clone(),
                seq,
                epoch,
                class: None,
                key: None,
                sender_index: None,
            };
            for text in text_carriers(&text) {
                let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");
                materialize_game_data_frame(
                    &text,
                    false,
                    GameDataEncoding::Json,
                    BinaryFallbackPreflight::NotNeeded,
                    Some(&text_cache),
                )
                .expect("v2 text cohort is stamp-free");
                assert!(
                    matches!(
                        materialize_game_data_frame(
                            &text,
                            true,
                            GameDataEncoding::Json,
                            BinaryFallbackPreflight::NotNeeded,
                            Some(&text_cache),
                        ),
                        Err(GameDataMaterializationError::InvalidV3Stamp)
                    ),
                    "invalid text stamp {seq:?}/{epoch:?} must fail closed on the cached path"
                );
            }

            let binary = ServerMessage::GameDataBinary {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload: payload.clone().into(),
                seq,
                epoch,
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            };
            let binary_cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
            let preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
            materialize_game_data_frame(
                &binary,
                false,
                GameDataEncoding::Json,
                preflight,
                Some(&binary_cache),
            )
            .expect("v2 fallback cohort is stamp-free");
            let preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&binary_cache));
            assert!(
                matches!(
                    materialize_game_data_frame(
                        &binary,
                        true,
                        GameDataEncoding::Json,
                        preflight,
                        Some(&binary_cache),
                    ),
                    Err(GameDataMaterializationError::InvalidV3Stamp)
                ),
                "invalid fallback stamp {seq:?}/{epoch:?} must fail closed on the cached path"
            );
        }
    }

    /// The derive path enforces the same outbound limit as the direct
    /// serialization: a v3 frame derived from a v2 sibling fails exactly when
    /// the direct v3 frame would, reports the exact total, and the inclusive
    /// boundary still delivers.
    #[test]
    fn derived_relay_frame_enforces_the_outbound_limit() {
        let data = serde_json::json!({"tick": 1});
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        let binary = ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.into(),
            seq: Some(7),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");

        // Reference lengths from full builds at the default limit.
        let preflight = preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&cache));
        let v2 = materialize_game_data_frame(
            &binary,
            false,
            GameDataEncoding::Json,
            preflight,
            Some(&cache),
        )
        .expect("v2 fallback projection");
        let v2_len = match &v2.frame {
            Message::Text(text) => text.len(),
            other => panic!("v2 fallback frame must be text: {other:?}"),
        };
        let uncached_v3 = materialize_game_data_frame(
            &binary,
            true,
            GameDataEncoding::Json,
            preflight_binary_fallback(&binary, GameDataEncoding::Json, None),
            None,
        )
        .expect("direct v3 fallback projection");
        let v3_len = match &uncached_v3.frame {
            Message::Text(text) => text.len(),
            other => panic!("v3 fallback frame must be text: {other:?}"),
        };
        assert!(v3_len > v2_len, "v3 stamp suffix must extend the frame");

        // At the exact total the derived v3 frame delivers; one byte under it
        // fails with the exact size.
        for (max, expect_too_large) in [(v3_len, false), (v3_len - 1, true)] {
            let cache = RelayFrameCache::for_message(&binary).expect("binary relay cache");
            let preflight = preflight_binary_fallback_limited(
                &binary,
                GameDataEncoding::Json,
                Some(&cache),
                max,
            );
            materialize_game_data_frame_limited(
                &binary,
                RecipientWireProfile::legacy(false, GameDataEncoding::Json),
                preflight,
                Some(&cache),
                max,
            )
            .expect("v2 fallback fits the derived-frame limit");
            let preflight = preflight_binary_fallback_limited(
                &binary,
                GameDataEncoding::Json,
                Some(&cache),
                max,
            );
            let derived = materialize_game_data_frame_limited(
                &binary,
                RecipientWireProfile::legacy(true, GameDataEncoding::Json),
                preflight,
                Some(&cache),
                max,
            );
            if expect_too_large {
                assert!(
                    matches!(
                        derived,
                        Err(GameDataMaterializationError::MessageTooLarge { size, max: limit })
                            if size == v3_len && limit == max
                    ),
                    "derived v3 frame must fail with its exact total at limit {max}"
                );
            } else {
                let derived = derived.expect("derived v3 frame fits the exact limit");
                match &derived.frame {
                    Message::Text(text) => {
                        assert_eq!(text.len(), v3_len, "derived frame keeps the exact length");
                    }
                    other => panic!("derived v3 fallback frame must be text: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn wrong_kind_cache_bypasses_binary_preflight_and_materialization() {
        let text = ServerMessage::GameData {
            from_player: player_a(),
            data: serde_json::json!({"kind": "text"}),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
        };
        let text_cache = RelayFrameCache::for_message(&text).expect("text relay cache");

        for (index, data) in [
            serde_json::json!({"move": "up", "n": 3}),
            serde_json::json!({"move": "down", "n": 9}),
        ]
        .into_iter()
        .enumerate()
        {
            let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
            let binary = ServerMessage::GameDataBinary {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload: payload.into(),
                seq: Some(index as u64 + 1),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            };
            let expected_preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, None);
            let expected = materialize_game_data_frame(
                &binary,
                true,
                GameDataEncoding::Json,
                expected_preflight,
                None,
            )
            .expect("uncached fallback projection");

            let mismatched_preflight =
                preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&text_cache));
            let actual = materialize_game_data_frame(
                &binary,
                true,
                GameDataEncoding::Json,
                mismatched_preflight,
                Some(&text_cache),
            )
            .expect("wrong-kind cache must use the uncached projection");

            assert_eq!(actual.frame, expected.frame, "message {index} wire frame");
            assert_eq!(actual.work, expected.work, "message {index} codec work");
        }
    }

    #[test]
    fn relay_cache_attributes_one_decode_across_concurrent_fallback_cohorts() {
        let data = serde_json::json!({"move": "up", "n": 3});
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        let binary = Arc::new(ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.into(),
            seq: Some(42),
            epoch: Some(3),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        });
        let cache = Arc::new(RelayFrameCache::for_message(&binary).expect("binary relay cache"));
        let (preflight_ready_tx, preflight_ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let delayed_binary = Arc::clone(&binary);
        let delayed_cache = Arc::clone(&cache);
        let delayed = std::thread::spawn(move || {
            let preflight = preflight_binary_fallback(
                delayed_binary.as_ref(),
                GameDataEncoding::Json,
                Some(&delayed_cache),
            );
            preflight_ready_tx
                .send(())
                .expect("test coordinator must observe decoded preflight");
            release_rx
                .recv()
                .expect("test coordinator must release delayed cohort");
            materialize_game_data_frame(
                delayed_binary.as_ref(),
                false,
                GameDataEncoding::Json,
                preflight,
                Some(&delayed_cache),
            )
            .expect("delayed fallback projection")
        });

        preflight_ready_rx
            .recv()
            .expect("first thread must initialize the shared decode");
        let winning_preflight =
            preflight_binary_fallback(&binary, GameDataEncoding::Json, Some(&cache));
        let winning = materialize_game_data_frame(
            &binary,
            true,
            GameDataEncoding::Json,
            winning_preflight,
            Some(&cache),
        )
        .expect("winning fallback projection");
        release_tx
            .send(())
            .expect("delayed thread must still be waiting");
        let delayed = delayed.join().expect("delayed projection must not panic");

        assert_ne!(
            winning.frame, delayed.frame,
            "v3 and frozen-v2 fallbacks must initialize distinct wire cohorts"
        );
        assert_eq!(
            winning.work.message_pack_decodes + delayed.work.message_pack_decodes,
            1,
            "the shared MessagePack decode must be attributed exactly once across \
             concurrent v2/v3 fallback initialization"
        );
        assert_eq!(
            winning.work.json_encodes + delayed.work.json_encodes,
            1,
            "exactly one of the two fallback cohorts serializes the shared relay \
             body; the loser derives it byte-identically instead of re-encoding"
        );
    }

    #[test]
    fn relay_cache_initializes_one_frame_across_same_fallback_cohort_race() {
        let data = serde_json::json!({"move": "up", "n": 3});
        let payload = rmp_serde::to_vec_named(&data).expect("MessagePack fixture");
        let binary = Arc::new(ServerMessage::GameDataBinary {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: payload.into(),
            seq: Some(42),
            epoch: Some(3),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        });
        let cache = Arc::new(RelayFrameCache::for_message(&binary).expect("binary relay cache"));
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let mut threads = Vec::new();

        for _ in 0..2 {
            let binary = Arc::clone(&binary);
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let preflight = preflight_binary_fallback(
                    binary.as_ref(),
                    GameDataEncoding::Json,
                    Some(&cache),
                );
                barrier.wait();
                materialize_game_data_frame(
                    binary.as_ref(),
                    false,
                    GameDataEncoding::Json,
                    preflight,
                    Some(&cache),
                )
                .expect("racing fallback projection")
            }));
        }

        barrier.wait();
        let frames: [MaterializedFrame; 2] = threads
            .into_iter()
            .map(|thread| thread.join().expect("fallback projection must not panic"))
            .collect::<Vec<_>>()
            .try_into()
            .expect("exactly two fallback projections");
        let [left, right] = frames;
        assert_eq!(left.frame, right.frame);
        assert_eq!(
            [&left, &right]
                .into_iter()
                .map(|frame| frame.work.json_encodes)
                .sum::<u64>(),
            1,
            "one same-cohort racer must initialize the JSON frame"
        );
        assert_eq!(
            [&left, &right]
                .into_iter()
                .map(|frame| frame.work.message_pack_decodes)
                .sum::<u64>(),
            1,
            "the shared MessagePack decode must be attributed exactly once"
        );
    }

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    struct SerializationFailure;

    impl Serialize for SerializationFailure {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(serde::ser::Error::custom(
                "intentional serialization failure",
            ))
        }
    }

    #[test]
    fn json_serialization_failure_is_not_a_successful_frame() {
        let error = serialize_json_text(&SerializationFailure)
            .expect_err("a serializer failure must propagate to the send path");
        assert!(error
            .to_string()
            .contains("intentional serialization failure"));
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct DecodedLegacyBinaryGameDataFrame {
        from_player: PlayerId,
        encoding: GameDataEncoding,
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
    }

    #[test]
    fn binary_game_data_encoder_emits_bare_message_pack_frame() {
        let payload = Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]);
        // Pre-v3 form (`seq`/`epoch` both None): bytes are FROZEN — they must
        // never drift, v3 or not (pre-v3 recipients keep receiving exactly this
        // frame).
        let wire = encode_binary_game_data(
            player_a(),
            GameDataEncoding::MessagePack,
            &payload,
            None,
            None,
        )
        .expect("production binary encode");

        assert_eq!(
            hex(&wire),
            "83ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67ac6d6573736167655f7061636ba77061796c6f6164c40401020304",
            "binary wire frame drift (BREAKING v2 wire change?)"
        );

        let decoded: DecodedLegacyBinaryGameDataFrame =
            rmp_serde::from_slice(&wire).expect("bare binary frame decodes");
        assert_eq!(
            decoded,
            DecodedLegacyBinaryGameDataFrame {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload: payload.to_vec(),
            }
        );

        let frame = LegacyBinaryGameDataFrame {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: &payload,
        };
        assert_eq!(
            serde_json::to_value(frame).expect("json value"),
            serde_json::json!({
                "from_player": PLAYER_A_STR,
                "encoding": "message_pack",
                "payload": [1, 2, 3, 4]
            }),
            "binary frame field-name/casing drift (BREAKING v2 wire change?)"
        );
    }

    /// V3 uses the same mandatory envelope for every opaque payload encoding.
    /// MessagePack remains byte-identical to its previously stamped form.
    #[test]
    fn binary_game_data_encoder_envelopes_every_v3_encoding() {
        let payload = Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]);
        let cases = [
            (
                GameDataEncoding::Json,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67a46a736f6ea77061796c6f6164c40401020304a373657107a565706f636803",
            ),
            (
                GameDataEncoding::MessagePack,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67ac6d6573736167655f7061636ba77061796c6f6164c40401020304a373657107a565706f636803",
            ),
            (
                GameDataEncoding::Rkyv,
                "85ab66726f6d5f706c61796572c41000112233445566778899aabbccddeeffa8656e636f64696e67a4726b7976a77061796c6f6164c40401020304a373657107a565706f636803",
            ),
        ];

        for (encoding, expected_hex) in cases {
            let wire = encode_binary_game_data(player_a(), encoding, &payload, Some(7), Some(3))
                .expect("production binary encode with stamp");
            assert_eq!(
                hex(&wire),
                expected_hex,
                "v3 {encoding:?} binary wire frame drift (BREAKING v3 wire change?)"
            );

            let decoded =
                decode_v3_binary_game_data(&wire).expect("strict v3 binary envelope decodes");
            assert_eq!(
                decoded,
                DecodedV3BinaryGameDataFrame {
                    from_player: player_a(),
                    encoding,
                    payload: payload.to_vec(),
                    seq: 7,
                    epoch: 3,
                }
            );
        }

        let frame = V3BinaryGameDataFrame {
            from_player: player_a(),
            encoding: GameDataEncoding::MessagePack,
            payload: &payload,
            seq: 7,
            epoch: 3,
        };
        assert_eq!(
            serde_json::to_value(frame).expect("json value"),
            serde_json::json!({
                "from_player": PLAYER_A_STR,
                "encoding": "message_pack",
                "payload": [1, 2, 3, 4],
                "seq": 7,
                "epoch": 3
            }),
            "v3 binary frame field-name/casing drift (BREAKING v3 wire change?)"
        );
    }

    #[test]
    fn binary_game_data_encoder_matches_named_encoding_at_bin_boundaries() {
        for payload_len in [0, 255, 256, 65_535, 65_536] {
            let payload = Bytes::from(vec![0xa5; payload_len]);
            let legacy = LegacyBinaryGameDataFrame {
                from_player: player_a(),
                encoding: GameDataEncoding::MessagePack,
                payload: &payload,
            };
            assert_eq!(
                encode_binary_game_data(
                    player_a(),
                    GameDataEncoding::MessagePack,
                    &payload,
                    None,
                    None,
                )
                .expect("preallocated legacy binary encode")
                .as_ref(),
                rmp_serde::to_vec_named(&legacy)
                    .expect("reference legacy binary encode")
                    .as_slice(),
                "legacy payload length {payload_len} changed named MessagePack bytes"
            );

            for encoding in [
                GameDataEncoding::Json,
                GameDataEncoding::MessagePack,
                GameDataEncoding::Rkyv,
            ] {
                let v3 = V3BinaryGameDataFrame {
                    from_player: player_a(),
                    encoding,
                    payload: &payload,
                    seq: u64::MAX,
                    epoch: u32::MAX,
                };
                assert_eq!(
                    encode_binary_game_data(
                        player_a(),
                        encoding,
                        &payload,
                        Some(u64::MAX),
                        Some(u32::MAX),
                    )
                    .expect("preallocated v3 binary encode")
                    .as_ref(),
                    rmp_serde::to_vec_named(&v3)
                        .expect("reference v3 binary encode")
                        .as_slice(),
                    "v3 {encoding:?} payload length {payload_len} changed named MessagePack bytes"
                );
            }
        }
    }

    // Miri skips the near-limit serializer boundary tests below: they are pure
    // serde_json byte-exactness/capacity assertions over tens of thousands of
    // elements (no unsafe, no concurrency), and interpreting them costs
    // minutes each for zero additional UB coverage. Native CI runs them at
    // full size.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn json_fallback_preallocation_preserves_wire_bytes_across_growth_paths() {
        let data = serde_json::json!({
            "escaped": "\"\\\n".repeat(300),
            "values": [0, 1, 127, 128, 255, 256, u32::MAX],
        });
        let fallback = BorrowedGameDataEnvelope::new(
            player_a(),
            &data,
            RelayStampEcho {
                seq: Some(7),
                epoch: Some(3),
                class: None,
                key: None,
            },
        );
        let expected = serialize_json_frame(&fallback).expect("reference JSON fallback encode");

        for estimated_payload_len in [0, 1, 127, 128, 255, 256, 1_024, 4_096] {
            assert_eq!(
                serialize_json_fallback_frame(&fallback, estimated_payload_len)
                    .expect("preallocated JSON fallback encode"),
                expected,
                "estimated payload length {estimated_payload_len} changed JSON fallback bytes"
            );
        }
    }

    #[test]
    fn json_relay_preallocation_preserves_wire_bytes_across_value_shapes() {
        let cases = [
            ("null", serde_json::Value::Null),
            ("empty object", serde_json::json!({})),
            ("empty array", serde_json::json!([])),
            (
                "nested gameplay state",
                serde_json::json!({
                    "entity": 42,
                    "position": [123.25, -87.5, 9.75],
                    "active": true,
                    "children": [{"id": 1}, {"id": 2}],
                }),
            ),
            (
                "escape-heavy unicode",
                serde_json::json!({"text": "\"\\\n\u{0000}🦀".repeat(300)}),
            ),
        ];

        for (description, data) in cases {
            let message = ServerMessage::GameData {
                from_player: player_a(),
                data: data.clone(),
                seq: Some(u64::MAX),
                epoch: Some(u32::MAX),
                class: Some(crate::protocol::DeliveryClass::Reliable),
                key: None,
                sender_index: None,
            };
            assert_eq!(
                serialize_json_relay_frame(&message, &data)
                    .expect("preallocated JSON relay encode"),
                serialize_json_frame(&message).expect("reference JSON relay encode"),
                "{description} changed JSON relay wire bytes"
            );
            let raw = materialize_game_data_frame(
                &raw_twin(&message),
                true,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                None,
            )
            .expect("raw relay frame");
            assert_eq!(
                raw.frame,
                serialize_json_frame(&message).expect("reference JSON relay encode"),
                "{description} changed raw relay wire bytes"
            );
        }
    }

    #[test]
    fn json_relay_estimate_budget_charges_float_uncertainty() {
        let representative_float_count =
            serde_json::Value::Array(vec![serde_json::json!(123.25); 7]);
        assert!(
            estimated_json_value_len(&representative_float_count).is_some(),
            "the representative relay's seven floats must retain pre-sizing"
        );

        let last_pre_sized_float_array =
            serde_json::Value::Array(vec![serde_json::json!(123.25); 10]);
        assert!(
            estimated_json_value_len(&last_pre_sized_float_array).is_some(),
            "ten floats fit the uncertainty-weighted work budget"
        );

        let first_fallback_float_array =
            serde_json::Value::Array(vec![serde_json::json!(123.25); 11]);
        assert!(
            estimated_json_value_len(&first_fallback_float_array).is_none(),
            "eleven floats must use the one-pass reference serializer"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn numeric_dense_near_limit_json_relay_does_not_retain_amplified_capacity() {
        const DEFAULT_MESSAGE_LIMIT: usize = 64 * 1_024;

        let data = serde_json::Value::Array(vec![serde_json::json!(0); 30_000]);
        let message = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(u64::MAX),
            epoch: Some(u32::MAX),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };
        let expected = serialize_json_frame(&message).expect("reference JSON relay encode");
        let actual =
            serialize_json_relay_frame(&message, &data).expect("preallocated JSON relay encode");
        assert_eq!(actual, expected, "numeric-dense relay changed wire bytes");

        let Message::Text(text) = actual else {
            panic!("JSON relay must produce a text frame");
        };
        let wire_len = text.len();
        assert!(
            (60_000..=DEFAULT_MESSAGE_LIMIT).contains(&wire_len),
            "fixture must remain near the default message limit, got {wire_len} bytes"
        );
        let retained_capacity = Bytes::from(text)
            .try_into_mut()
            .expect("sole-owner text frame must expose its retained allocation")
            .capacity();
        assert!(
            retained_capacity <= DEFAULT_MESSAGE_LIMIT,
            "numeric-dense {wire_len}-byte relay retained {retained_capacity} bytes"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn escape_dense_near_limit_json_relay_does_not_retain_growth_slack() {
        const DEFAULT_MESSAGE_LIMIT: usize = 64 * 1_024;

        let data = serde_json::json!({"text": "\u{0000}".repeat(10_000)});
        let message = ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: Some(u64::MAX),
            epoch: Some(u32::MAX),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        };
        let expected = serialize_json_frame(&message).expect("reference JSON relay encode");
        let actual =
            serialize_json_relay_frame(&message, &data).expect("preallocated JSON relay encode");
        assert_eq!(actual, expected, "escape-dense relay changed wire bytes");

        let Message::Text(text) = actual else {
            panic!("JSON relay must produce a text frame");
        };
        let wire_len = text.len();
        assert!(
            (60_000..=DEFAULT_MESSAGE_LIMIT).contains(&wire_len),
            "fixture must remain near the default message limit, got {wire_len} bytes"
        );
        let retained_capacity = Bytes::from(text)
            .try_into_mut()
            .expect("sole-owner text frame must expose its retained allocation")
            .capacity();
        assert!(
            retained_capacity <= wire_len.saturating_add(JSON_RELAY_HEADROOM),
            "escape-dense {wire_len}-byte relay retained {retained_capacity} bytes"
        );
    }

    #[test]
    fn json_fallback_capacity_overflow_is_reported() {
        for payload_len in [isize::MAX as usize, usize::MAX] {
            let error = serialize_json_fallback_frame(&0_u8, payload_len)
                .expect_err("capacity overflow must fail before allocation");
            assert!(error.contains("capacity overflow"));
        }
    }

    #[test]
    fn binary_frame_capacity_overflow_is_reported() {
        for payload_len in [isize::MAX as usize, usize::MAX] {
            let error = encode_named_binary_frame(&0_u8, payload_len)
                .expect_err("capacity overflow must fail before allocation");
            assert!(error.contains("capacity overflow"));
        }

        let mut bytes = Vec::new();
        let error = FallibleVecWriter::new(&mut bytes, "binary")
            .reserve_for_write(usize::MAX)
            .expect_err("writer length overflow must not be reported as allocation failure");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("capacity overflow"));
    }

    #[test]
    fn binary_frame_growth_preserves_named_encoding() {
        let body = "x".repeat(256);
        assert_eq!(
            encode_named_binary_frame(&body, 0).expect("fallible growth encode"),
            rmp_serde::to_vec_named(&body).expect("reference growth encode")
        );
    }

    #[test]
    fn v2_raw_binary_encodings_return_payload_unchanged() {
        let payload = Bytes::from_static(br#"{"move":"up"}"#);

        // Issue #627: rkyv and protobuf join JSON as opaque v2 passthrough
        // encodings — the shared payload allocation must reach the socket
        // unmodified and zero-copy.
        for encoding in [
            GameDataEncoding::Json,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ] {
            assert_eq!(
                encode_binary_game_data(player_a(), encoding, &payload, None, None)
                    .expect("v2 raw passthrough"),
                payload
            );
            let projected = encode_binary_game_data(player_a(), encoding, &payload, None, None)
                .expect("v2 raw passthrough");
            assert_eq!(
                projected.as_ptr(),
                payload.as_ptr(),
                "v2 raw passthrough must reuse the shared payload allocation"
            );
        }
    }

    #[test]
    fn binary_delivery_stamp_must_be_complete_and_nonzero() {
        let payload = Bytes::from_static(b"opaque");
        for (seq, epoch) in [
            (Some(1), None),
            (None, Some(1)),
            (Some(0), Some(1)),
            (Some(1), Some(0)),
        ] {
            assert!(
                encode_binary_game_data(player_a(), GameDataEncoding::Json, &payload, seq, epoch,)
                    .is_err(),
                "invalid stamp {seq:?}/{epoch:?} was accepted"
            );
        }
    }

    /// The borrowed pre-v3 shadow must serialize byte-identically to the enum
    /// with `seq: None` — this is what keeps pre-v3 recipients' text frames
    /// unchanged when the shared broadcast `Arc` carries a stamp.
    #[test]
    fn legacy_game_data_envelope_matches_enum_bytes_without_seq() {
        let data = serde_json::json!({ "move": "up", "n": 3 });
        let legacy = LegacyGameDataEnvelope::new(player_a(), &data);
        let enum_form = crate::protocol::ServerMessage::GameData {
            from_player: player_a(),
            data: data.clone(),
            seq: None,
            epoch: None,
            class: None,
            key: None,
            sender_index: None,
        };

        let legacy_json = serde_json::to_string(&legacy).expect("legacy json");
        let enum_json = serde_json::to_string(&enum_form).expect("enum json");
        assert_eq!(
            legacy_json, enum_json,
            "pre-v3 shadow must be byte-identical to the unstamped enum form"
        );
        assert_eq!(
            legacy_json,
            format!(
                r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"move":"up","n":3}}}}}}"#
            ),
            "pre-v3 GameData text frame drift (BREAKING v2 wire change?)"
        );

        // And the stamped enum form differs ONLY by the trailing seq + epoch
        // keys (production always pairs them for a v3 recipient).
        let stamped = crate::protocol::ServerMessage::GameData {
            from_player: player_a(),
            data,
            seq: Some(42),
            epoch: Some(3),
            class: None,
            key: None,
            sender_index: None,
        };
        let stamped_json = serde_json::to_string(&stamped).expect("stamped json");
        assert_eq!(
            stamped_json,
            format!(
                r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{{"move":"up","n":3}},"seq":42,"epoch":3}}}}"#
            ),
            "v3 GameData text frame drift (BREAKING v3 wire change?)"
        );
    }

    /// The `GameDataRaw` twin of a text `GameData` message. Its payload is
    /// in serde_json's own form, so both carriers must give the same frames.
    fn raw_twin(message: &ServerMessage) -> ServerMessage {
        match message {
            ServerMessage::GameData {
                from_player,
                data,
                seq,
                epoch,
                class,
                key,
                sender_index,
            } => ServerMessage::GameDataRaw {
                from_player: *from_player,
                data: serde_json::value::to_raw_value(data).expect("raw twin payload"),
                seq: *seq,
                epoch: *epoch,
                class: *class,
                key: *key,
                sender_index: *sender_index,
            },
            other => panic!("a raw twin needs text GameData, got {other:?}"),
        }
    }

    /// A text `GameData` message and its `GameDataRaw` twin.
    fn text_carriers(message: &ServerMessage) -> [ServerMessage; 2] {
        [message.clone(), raw_twin(message)]
    }

    /// The JSON encodes of one full text frame build: one for `GameData`,
    /// none for `GameDataRaw`, which joins its parts without serde.
    fn text_frame_json_encodes(message: &ServerMessage) -> u64 {
        u64::from(matches!(message, ServerMessage::GameData { .. }))
    }

    /// Materialize `message` for one cohort with a fresh relay cache. With
    /// `derive`, the sibling cohort goes first, so this cohort derives its
    /// frame from the sibling's frame when that frame fits.
    fn raw_frame_with_fresh_cache(
        message: &ServerMessage,
        supports_v3: bool,
        derive: bool,
        max: usize,
    ) -> Result<MaterializedFrame, GameDataMaterializationError> {
        let cache = RelayFrameCache::for_message(message).expect("raw cache");
        let relay_cache = if derive {
            // A sibling that does not fit leaves its slot unusable for
            // derivation; the caller checks which case it gets.
            drop(materialize_game_data_frame_limited(
                message,
                RecipientWireProfile::legacy(!supports_v3, GameDataEncoding::Json),
                BinaryFallbackPreflight::NotNeeded,
                Some(&cache),
                max,
            ));
            Some(&cache)
        } else {
            None
        };
        materialize_game_data_frame_limited(
            message,
            RecipientWireProfile::legacy(supports_v3, GameDataEncoding::Json),
            BinaryFallbackPreflight::NotNeeded,
            relay_cache,
            max,
        )
    }

    /// The frame size limit is the exact frame length, on the direct and the
    /// derived path, in both cohorts.
    #[test]
    fn raw_game_data_frame_limit_is_the_exact_frame_length() {
        let message = raw_game_data(
            r#"{"b": [1, 2.50], "a": "x"}"#,
            Some(42),
            Some(3),
            Some(crate::protocol::DeliveryClass::Latest),
            Some(9),
        );
        for supports_v3 in [false, true] {
            let frame = raw_frame_with_fresh_cache(&message, supports_v3, false, usize::MAX)
                .expect("raw text frame");
            let len = text_of(&frame).len();
            let below = len.checked_sub(1).expect("non-empty frame");
            for derive in [false, true] {
                let at_limit = raw_frame_with_fresh_cache(&message, supports_v3, derive, len)
                    .expect("a frame at the limit is sent");
                assert_eq!(at_limit.frame, frame.frame);
                match raw_frame_with_fresh_cache(&message, supports_v3, derive, below) {
                    Err(GameDataMaterializationError::MessageTooLarge { size, max }) => {
                        assert_eq!((size, max), (len, below));
                    }
                    other => panic!("expected MessageTooLarge, got {:?}", other.map(|f| f.frame)),
                }
            }
        }
    }

    /// A raw frame keeps no spare capacity, on the direct and the derived
    /// path.
    #[test]
    fn raw_game_data_frames_have_exact_capacity() {
        let payload = format!(r#"{{"text":"{}"}}"#, "x".repeat(4_096));
        let message = raw_game_data(&payload, Some(u64::MAX), Some(u32::MAX), None, None);
        for supports_v3 in [false, true] {
            for derive in [false, true] {
                // The fresh cache is gone when this returns, so the frame
                // owns its buffer alone.
                let frame = raw_frame_with_fresh_cache(&message, supports_v3, derive, usize::MAX)
                    .expect("raw text frame");
                let Message::Text(text) = frame.frame else {
                    panic!("raw relay must produce a text frame");
                };
                let len = text.len();
                let capacity = Bytes::from(text)
                    .try_into_mut()
                    .expect("sole-owner text frame must expose its allocation")
                    .capacity();
                assert_eq!(capacity, len, "v3={supports_v3}, derive={derive}");
            }
        }
    }

    mod raw_frame_properties {
        use super::*;
        use proptest::prelude::*;

        fn json_value() -> impl Strategy<Value = serde_json::Value> {
            let leaf = prop_oneof![
                Just(serde_json::Value::Null),
                any::<bool>().prop_map(serde_json::Value::Bool),
                any::<i64>().prop_map(serde_json::Value::from),
                (-1.0e300f64..1.0e300).prop_map(serde_json::Value::from),
                ".{0,12}".prop_map(serde_json::Value::String),
            ];
            leaf.prop_recursive(3, 24, 4, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
                    prop::collection::vec(("[a-z\"\\\\]{0,4}", inner), 0..4).prop_map(|entries| {
                        serde_json::Value::Object(entries.into_iter().collect())
                    }),
                ]
            })
        }

        fn class() -> impl Strategy<Value = Option<crate::protocol::DeliveryClass>> {
            prop_oneof![
                Just(None),
                Just(Some(crate::protocol::DeliveryClass::Reliable)),
                Just(Some(crate::protocol::DeliveryClass::Latest)),
                Just(Some(crate::protocol::DeliveryClass::Volatile)),
            ]
        }

        proptest! {
            /// Each raw frame, built directly or derived from its sibling
            /// cohort, equals serde's form of the same message: the full
            /// form for a v3 recipient, and the form with no v3 fields for
            /// a pre-v3 recipient. Pretty payloads keep their whitespace.
            #[test]
            #[cfg_attr(miri, ignore)]
            fn raw_frames_equal_the_serde_form(
                sender in any::<u128>(),
                value in json_value(),
                pretty in any::<bool>(),
                seq in prop::option::of(0u64..=u64::MAX),
                epoch in prop::option::of(0u32..=u32::MAX),
                class in class(),
                key in prop::option::of(any::<u32>()),
                v3_first in any::<bool>(),
            ) {
                let payload = if pretty {
                    serde_json::to_string_pretty(&value)
                } else {
                    serde_json::to_string(&value)
                }
                .expect("payload text");
                let raw = |seq, epoch, class, key| ServerMessage::GameDataRaw {
                    from_player: Uuid::from_u128(sender),
                    data: serde_json::value::RawValue::from_string(payload.clone())
                        .expect("raw payload"),
                    seq,
                    epoch,
                    class,
                    key,
                    sender_index: None,
                };
                let message = raw(seq, epoch, class, key);
                let v2 = serde_json::to_string(&raw(None, None, None, None)).expect("v2 form");
                let v3 = serde_json::to_string(&message).expect("v3 form");
                let stamped = matches!((seq, epoch), (Some(seq), Some(epoch)) if seq != 0 && epoch != 0);
                let cache = RelayFrameCache::for_message(&message).expect("raw cache");
                let order = if v3_first { [true, false] } else { [false, true] };
                for supports_v3 in order {
                    for relay_cache in [None, Some(&cache)] {
                        let frame = materialize_game_data_frame(
                            &message,
                            supports_v3,
                            GameDataEncoding::Json,
                            BinaryFallbackPreflight::NotNeeded,
                            relay_cache,
                        );
                        match (supports_v3, stamped, frame) {
                            (false, _, Ok(frame)) => prop_assert_eq!(text_of(&frame), v2.as_str()),
                            (true, true, Ok(frame)) => prop_assert_eq!(text_of(&frame), v3.as_str()),
                            (true, false, Err(GameDataMaterializationError::InvalidV3Stamp)) => {}
                            (supports_v3, stamped, other) => prop_assert!(
                                false,
                                "v3={} stamped={} gave {:?}",
                                supports_v3,
                                stamped,
                                other.map(|frame| frame.frame)
                            ),
                        }
                    }
                }
            }
        }
    }

    fn raw_game_data(
        payload: &str,
        seq: Option<u64>,
        epoch: Option<u32>,
        class: Option<crate::protocol::DeliveryClass>,
        key: Option<u32>,
    ) -> ServerMessage {
        ServerMessage::GameDataRaw {
            from_player: player_a(),
            data: serde_json::value::RawValue::from_string(payload.to_owned())
                .expect("raw payload fixture"),
            seq,
            epoch,
            class,
            key,
            sender_index: None,
        }
    }

    fn text_of(frame: &MaterializedFrame) -> &str {
        match &frame.frame {
            Message::Text(text) => text.as_str(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// For a payload that is already in serde_json's own form (sorted keys,
    /// compact), `GameDataRaw` produces the same frames as `GameData` in
    /// every text cohort, with and without the relay cache, with no codec
    /// work.
    /// Like `GameData`, it is a text frame for every recipient format.
    #[test]
    fn raw_game_data_frames_match_game_data_frames_for_a_canonical_payload() {
        let value = serde_json::json!({"move": "up", "n": 3, "v": [1.5, -2, null]});
        let canonical = serde_json::to_string(&value).expect("canonical payload");
        let stamps = [
            (None, None, None, None),
            (Some(42), Some(3), None, None),
            (
                Some(42),
                Some(3),
                Some(crate::protocol::DeliveryClass::Latest),
                Some(9),
            ),
        ];
        for (seq, epoch, class, key) in stamps {
            let typed = ServerMessage::GameData {
                from_player: player_a(),
                data: value.clone(),
                seq,
                epoch,
                class,
                key,
                sender_index: None,
            };
            let raw = raw_game_data(&canonical, seq, epoch, class, key);
            assert_eq!(
                serde_json::to_string(&raw).expect("raw serialize"),
                serde_json::to_string(&typed).expect("typed serialize")
            );
            let formats = [
                GameDataEncoding::Json,
                GameDataEncoding::MessagePack,
                GameDataEncoding::Rkyv,
            ];
            for (order, format) in [[false, true], [true, false]]
                .into_iter()
                .flat_map(|order| formats.map(|format| (order, format)))
            {
                let typed_cache = RelayFrameCache::for_message(&typed).expect("typed cache");
                let raw_cache = RelayFrameCache::for_message(&raw).expect("raw cache");
                for supports_v3 in order {
                    for (typed_cache, raw_cache) in
                        [(None, None), (Some(&typed_cache), Some(&raw_cache))]
                    {
                        let typed_frame = materialize_game_data_frame(
                            &typed,
                            supports_v3,
                            format,
                            BinaryFallbackPreflight::NotNeeded,
                            typed_cache,
                        );
                        let raw_frame = materialize_game_data_frame(
                            &raw,
                            supports_v3,
                            format,
                            BinaryFallbackPreflight::NotNeeded,
                            raw_cache,
                        );
                        match (typed_frame, raw_frame) {
                            (Ok(typed_frame), Ok(raw_frame)) => {
                                assert!(matches!(raw_frame.frame, Message::Text(_)));
                                assert_eq!(raw_frame.frame, typed_frame.frame);
                                assert_eq!(raw_frame.work, SerializationWork::default());
                            }
                            (Err(typed_error), Err(raw_error)) => {
                                assert_eq!(format!("{raw_error:?}"), format!("{typed_error:?}"));
                            }
                            (typed_frame, raw_frame) => panic!(
                                "cohorts disagree: typed {:?}, raw {:?}",
                                typed_frame.map(|frame| frame.frame),
                                raw_frame.map(|frame| frame.frame)
                            ),
                        }
                    }
                }
            }
        }
    }

    /// `GameDataRaw` writes its payload as received: key order, whitespace,
    /// and number spelling survive in both cohorts, also when the v2 frame
    /// derives from the cached v3 frame.
    #[test]
    fn raw_game_data_frames_keep_the_payload_text() {
        let payload = r#"{"z":1, "a":[1.50,2E0,-0.0],"m":{"y":true,"b":null}}"#;
        let message = raw_game_data(payload, Some(42), Some(3), None, None);
        let v3 = format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{payload},"seq":42,"epoch":3}}}}"#
        );
        let v2 = format!(
            r#"{{"type":"GameData","data":{{"from_player":"{PLAYER_A_STR}","data":{payload}}}}}"#
        );
        let cache = RelayFrameCache::for_message(&message).expect("raw cache");
        for (supports_v3, cache, expected) in [
            (true, None, &v3),
            (false, None, &v2),
            (true, Some(&cache), &v3),
            (false, Some(&cache), &v2),
        ] {
            let frame = materialize_game_data_frame(
                &message,
                supports_v3,
                GameDataEncoding::Json,
                BinaryFallbackPreflight::NotNeeded,
                cache,
            )
            .expect("raw text frame");
            assert_eq!(text_of(&frame), expected.as_str());
        }
        // The socket projection takes the same path, so a pre-v3 recipient
        // never sees the stamps.
        for (supports_v3, expected) in [(true, &v3), (false, &v2)] {
            match project_outbound_frame(
                &message,
                None,
                &PlayerId::from_u128(99),
                RecipientWireProfile::legacy(supports_v3, GameDataEncoding::Json),
                BinaryFallbackPreflight::NotNeeded,
                1 << 20,
            ) {
                Ok(OutboundProjection::Frame(Message::Text(text))) => {
                    assert_eq!(text.as_str(), expected.as_str());
                }
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    /// The wire form of `GameDataRaw` reads back as `GameData`; nothing
    /// deserializes into the raw carrier.
    #[test]
    fn raw_game_data_reads_back_as_game_data() {
        let message = raw_game_data(r#"{"b":2,"a":1}"#, Some(7), Some(1), None, None);
        let wire = serde_json::to_string(&message).expect("raw serialize");
        match serde_json::from_str::<ServerMessage>(&wire).expect("wire parse") {
            ServerMessage::GameData {
                from_player,
                data,
                seq,
                epoch,
                class,
                key,
                ..
            } => {
                assert_eq!(from_player, player_a());
                assert_eq!(data, serde_json::json!({"a": 1, "b": 2}));
                assert_eq!((seq, epoch, class, key), (Some(7), Some(1), None, None));
            }
            other => panic!("expected GameData, got {other:?}"),
        }
    }
}
