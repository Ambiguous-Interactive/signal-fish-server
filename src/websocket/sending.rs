use crate::coordination::lite_watch;
use crate::coordination::outbound_queue::{
    DataDeliveryMetadata, OutboundReceiver, RecipientWireProfile, WRITTEN_CLASS_ORDER,
};
use crate::metrics::CodecWithholdReason;
use crate::protocol::compact::{
    encode_compact_server_frame, CompactCodecRelay, CompactCodecSection, CompactDelivery,
    CompactServerFrame,
};
use crate::protocol::raw_relay::PAYLOAD_MAX_DEPTH;
use crate::protocol::relay_value::RelayValue;
use crate::protocol::{
    msgpack_scan, ErrorCode, GameDataEncoding, PlayerId, PlayerInfo, RoomOperationResult,
    ServerMessage, SpectatorInfo,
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
#[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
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
#[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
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
#[cfg(all(test, signal_fish_repository_tests))]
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
#[cfg(all(test, signal_fish_repository_tests))]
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
    #[cfg(all(test, signal_fish_repository_tests))]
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
    let max_depth = usize::from(PAYLOAD_MAX_DEPTH);
    match encoding {
        GameDataEncoding::MessagePack => {
            // Enforce the JSON fallback payload depth before any recursive
            // decode. The text relay allows 125 container levels because the
            // GameData envelope uses two of serde_json's 128-container limit.
            // rmp-serde 1.3 carries only an internal 1024-level guard; the
            // payload budget stays independent of that implementation detail.
            let scan = msgpack_scan(payload, max_depth);
            if !scan.within_depth {
                return Err(format!(
                    "MessagePack nesting exceeds the {PAYLOAD_MAX_DEPTH}-level decode limit"
                ));
            }
            if scan.has_trailing_bytes(payload.len()) {
                return Err(
                    "MessagePack payload has trailing bytes after the first value".to_string(),
                );
            }
            from_slice(payload)
                .map(|RelayValue(value)| value)
                .map_err(|err| err.to_string())
        }
        GameDataEncoding::Json => {
            let value: serde_json::Value = serde_json::from_slice(payload)
                .map(|RelayValue(value)| value)
                .map_err(|err| err.to_string())?;
            if !json_payload_depth_within(payload, max_depth) {
                return Err(format!(
                    "JSON nesting exceeds the {PAYLOAD_MAX_DEPTH}-level decode limit"
                ));
            }
            Ok(value)
        }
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

/// True when a valid JSON payload nests at most `limit` containers.
///
/// The caller parses the payload first, so this scan can count the raw
/// structure without a second decode. It reads the bytes instead of the
/// decoded value because duplicate object members are overwritten in the
/// value and could otherwise hide a deep member.
fn json_payload_depth_within(payload: &[u8], limit: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in payload {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > limit {
                    return false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "sending_tests.rs"]
mod tests;
