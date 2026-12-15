//! Codec for compact game-data frames (#2049).
//!
//! A compact frame is one WebSocket binary message: one header byte, a few
//! unsigned LEB128 varints, and the opaque payload. The server offers the
//! `compact_game_data` capability behind `protocol.enable_compact_game_data`.
//! `docs/protocol.md` ("Compact game data") and
//! `tests/v3_compact_wire_golden.rs` pin the layout.
//!
//! Header byte, most significant bit first:
//!
//! ```text
//! X(1) kind(3) enc(2) class(2)
//! X     = 1: a codec section follows the envelope varints (#2057)
//! kind  = 000 broadcast | 001 addressed | others refused
//! enc   = 00 json | 01 message_pack | 10 rkyv | 11 protobuf
//! class = 00 reliable | 01 latest | 10 volatile | 11 refused
//! ```
//!
//! The codec section (#2057) is one byte, `codec(3) reset(1) batch(1)
//! reserved(3)`, and a varint `basis` when `reset` is 1. The codec body is
//! the rest of the frame. The server never reads the body. `enc` names the
//! encoding of the decoded payload. With `batch` set, the decoded payload is
//! a sequence of messages, each with a varint length prefix (#2050); the
//! server relays the bit and never reads the sequence.
//!
//! Each frame has exactly one wire form: varints must use their shortest
//! form and reserved bits must be 0, so a decoded frame re-encodes to the
//! same bytes.

use thiserror::Error;

use super::{DeliveryClass, GameDataEncoding};

/// Largest server → client envelope: header, `sender_index` (u32), `seq`
/// (u64) and `key` (u32), each varint at its longest.
pub const COMPACT_SERVER_ENVELOPE_MAX_LEN: usize =
    1 + U32_VARINT_MAX_LEN + U64_VARINT_MAX_LEN + U32_VARINT_MAX_LEN;

/// Largest client → server envelope: header plus one u32 varint (`key` or
/// `target_index`).
pub const COMPACT_CLIENT_ENVELOPE_MAX_LEN: usize = 1 + U32_VARINT_MAX_LEN;

/// Largest codec section (#2057): the codec byte and a reset `basis` (u32)
/// at its longest. A codec frame adds this to its envelope.
pub const COMPACT_CODEC_SECTION_MAX_LEN: usize = 1 + U32_VARINT_MAX_LEN;

const U32_VARINT_MAX_LEN: usize = 5;
const U64_VARINT_MAX_LEN: usize = 10;
/// Largest last byte of a longest-form u32 varint: 32 - 4 * 7 = 4 bits.
const U32_VARINT_LAST_BYTE_MAX: u8 = 0x0f;
/// Largest last byte of a longest-form u64 varint: 64 - 9 * 7 = 1 bit.
const U64_VARINT_LAST_BYTE_MAX: u8 = 0x01;

const HEADER_CODEC_BIT: u8 = 0b1000_0000;
const CODEC_RESET_BIT: u8 = 0b0001_0000;
const CODEC_BATCH_BIT: u8 = 0b0000_1000;
const CODEC_RESERVED_BITS: u8 = 0b0000_0111;
const CODEC_ID_SHIFT: u8 = 5;
const KIND_BROADCAST: u8 = 0b000;
const KIND_ADDRESSED: u8 = 0b001;
const CLASS_RELIABLE: u8 = 0b00;
const CLASS_LATEST: u8 = 0b01;
const CLASS_VOLATILE: u8 = 0b10;

/// Delivery class of a compact broadcast frame. `latest` carries its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactDelivery {
    Reliable,
    /// Keep only the newest undelivered value for this sender-defined key.
    Latest {
        key: u32,
    },
    Volatile,
}

impl CompactDelivery {
    /// The delivery class this value names.
    #[must_use]
    pub const fn class(self) -> DeliveryClass {
        match self {
            Self::Reliable => DeliveryClass::Reliable,
            Self::Latest { .. } => DeliveryClass::Latest,
            Self::Volatile => DeliveryClass::Volatile,
        }
    }

    /// The `latest` key, or `None` for the other classes.
    #[must_use]
    pub const fn key(self) -> Option<u32> {
        match self {
            Self::Latest { key } => Some(key),
            Self::Reliable | Self::Volatile => None,
        }
    }

    /// Apply the text-lane rule: `latest` needs a key, and an omitted class,
    /// `reliable` and `volatile` forbid one. `None` means the pair is
    /// invalid.
    #[must_use]
    pub const fn from_class_and_key(
        class: Option<DeliveryClass>,
        key: Option<u32>,
    ) -> Option<Self> {
        match (class, key) {
            (None | Some(DeliveryClass::Reliable), None) => Some(Self::Reliable),
            (Some(DeliveryClass::Latest), Some(key)) => Some(Self::Latest { key }),
            (Some(DeliveryClass::Volatile), None) => Some(Self::Volatile),
            _ => None,
        }
    }

    const fn class_bits(self) -> u8 {
        match self {
            Self::Reliable => CLASS_RELIABLE,
            Self::Latest { .. } => CLASS_LATEST,
            Self::Volatile => CLASS_VOLATILE,
        }
    }
}

/// A game-data codec (#2057). The sender's SDK encodes each payload once;
/// the server relays the codec section and body unchanged and never decodes
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GameDataCodec {
    /// Id 0: each body is a varint decoded length and one zstd frame. It has
    /// no state.
    Zstd,
    /// Id 1: one zstd stream per sender incarnation, flushed after each
    /// frame. The bodies from a reset frame up to the next reset form one
    /// zstd frame. Only reliable broadcast frames can use it.
    ZstdStream,
}

impl GameDataCodec {
    /// Every codec of protocol v1, in id order.
    pub const ALL: [Self; 2] = [Self::Zstd, Self::ZstdStream];

    /// The codec id on the wire.
    #[must_use]
    pub const fn id(self) -> u8 {
        match self {
            Self::Zstd => 0,
            Self::ZstdStream => 1,
        }
    }

    /// The codec with this id. Id 2 (the dropped `xor_zstd`) and ids 3-7
    /// are reserved.
    #[must_use]
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Zstd),
            1 => Some(Self::ZstdStream),
            _ => None,
        }
    }

    /// Whether the codec keeps state from frame to frame. A stateful frame
    /// can be decoded only after its stream's reset frame.
    #[must_use]
    pub const fn is_stateful(self) -> bool {
        matches!(self, Self::ZstdStream)
    }

    /// The codec name used in the protocol documentation and metric labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::ZstdStream => "zstd_stream",
        }
    }
}

/// A set of game-data codecs (#2057). It serializes as a JSON array of codec
/// ids in ascending order. Deserialization ignores ids that this version
/// does not know.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct GameDataCodecSet(u8);

impl GameDataCodecSet {
    /// The set with no codec.
    pub const EMPTY: Self = Self(0);

    const fn bit(codec: GameDataCodec) -> u8 {
        1 << codec.id()
    }

    /// Every codec that this server can relay.
    #[must_use]
    pub const fn all() -> Self {
        Self(Self::bit(GameDataCodec::Zstd) | Self::bit(GameDataCodec::ZstdStream))
    }

    /// The known codecs among `ids`. Unknown and repeated ids are ignored.
    #[must_use]
    pub fn from_ids(ids: &[u8]) -> Self {
        ids.iter()
            .filter_map(|id| GameDataCodec::from_id(*id))
            .fold(Self::EMPTY, Self::with)
    }

    /// This set with `codec` added.
    #[must_use]
    pub const fn with(self, codec: GameDataCodec) -> Self {
        Self(self.0 | Self::bit(codec))
    }

    /// Whether the set holds `codec`.
    #[must_use]
    pub const fn contains(self, codec: GameDataCodec) -> bool {
        self.0 & Self::bit(codec) != 0
    }

    /// Whether the set holds no codec.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The codecs in both sets.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// The set as a bit mask: bit `id` is set for each codec.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The set of a bit mask from [`Self::bits`]. Unknown bits are dropped.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::all().0)
    }

    /// The codecs of the set, in id order.
    pub fn iter(self) -> impl Iterator<Item = GameDataCodec> {
        GameDataCodec::ALL
            .into_iter()
            .filter(move |codec| self.contains(*codec))
    }
}

impl serde::Serialize for GameDataCodecSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter().map(GameDataCodec::id))
    }
}

impl<'de> serde::Deserialize<'de> for GameDataCodecSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let ids = Vec::<u8>::deserialize(deserializer)?;
        Ok(Self::from_ids(&ids))
    }
}

/// The codec section of a compact frame (#2057).
///
/// On the wire it is one byte, `codec(3) reset(1) batch(1) reserved(3)`
/// (most significant bit first), and a varint `basis` when `reset` is 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactCodecSection {
    pub codec: GameDataCodec,
    /// `Some(basis)` on a reset frame of a stateful codec: the highest
    /// member index that the sender knew when it reset. `None` otherwise.
    pub reset_basis: Option<u32>,
    /// Whether the decoded payload is a batch (#2050): a sequence of
    /// application messages, each with a varint length prefix. The server
    /// relays the bit and never reads the sequence.
    pub batch: bool,
}

impl CompactCodecSection {
    /// A frame of a stateless codec, or a follow-on frame of a stream.
    #[must_use]
    pub const fn new(codec: GameDataCodec) -> Self {
        Self {
            codec,
            reset_basis: None,
            batch: false,
        }
    }

    /// The reset frame that starts a new stream of a stateful codec.
    #[must_use]
    pub const fn reset(codec: GameDataCodec, basis: u32) -> Self {
        Self {
            codec,
            reset_basis: Some(basis),
            batch: false,
        }
    }

    /// The same section with the batch bit set (#2050).
    #[must_use]
    pub const fn batched(self) -> Self {
        Self {
            batch: true,
            ..self
        }
    }

    /// Whether this frame starts a new stream.
    #[must_use]
    pub const fn is_reset(self) -> bool {
        self.reset_basis.is_some()
    }

    /// The codec byte.
    const fn byte(self) -> u8 {
        let reset = if self.reset_basis.is_some() {
            CODEC_RESET_BIT
        } else {
            0
        };
        let batch = if self.batch { CODEC_BATCH_BIT } else { 0 };
        (self.codec.id() << CODEC_ID_SHIFT) | reset | batch
    }

    /// Bytes of the section on the wire.
    fn encoded_len(self) -> usize {
        1usize.saturating_add(
            self.reset_basis
                .map_or(0, |basis| varint_len(u64::from(basis))),
        )
    }

    /// Check the rules that a section must meet in a frame of this shape:
    /// only a stateful codec resets, and only a reliable broadcast frame can
    /// use a stateful codec.
    fn check(self, reliable_broadcast: bool) -> Result<(), CompactFrameError> {
        if self.reset_basis.is_some() && !self.codec.is_stateful() {
            return Err(CompactFrameError::ResetOnStatelessCodec);
        }
        if self.codec.is_stateful() && !reliable_broadcast {
            return Err(CompactFrameError::StatefulCodecNotReliableBroadcast);
        }
        Ok(())
    }

    fn write(self, out: &mut Vec<u8>) {
        out.push(self.byte());
        if let Some(basis) = self.reset_basis {
            write_varint(out, u64::from(basis));
        }
    }
}

/// A codec frame on its way through the relay (#2057): the codec section as
/// the sender wrote it, and for a stateful codec the basis of the sender's
/// stream at the time of the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactCodecRelay {
    pub section: CompactCodecSection,
    /// The basis that the server stored at the sender's last reset frame
    /// (this frame, if it resets). `None` for a stateless codec.
    pub stream_basis: Option<u32>,
}

impl CompactCodecRelay {
    /// Whether the stream barrier lets a recipient with member index
    /// `recipient_index` read this frame. A stateless frame passes. A
    /// stateful frame passes only when the recipient's index is at most the
    /// stream basis: the recipient then got the stream's reset frame.
    #[must_use]
    pub fn barrier_admits(self, recipient_index: Option<u32>) -> bool {
        if !self.section.codec.is_stateful() {
            return true;
        }
        match (recipient_index, self.stream_basis) {
            (Some(index), Some(basis)) => index <= basis,
            _ => false,
        }
    }
}

/// The bytes of an optional codec section.
fn codec_len(codec: Option<CompactCodecSection>) -> usize {
    codec.map_or(0, CompactCodecSection::encoded_len)
}

/// Read the codec section of a frame whose X bit is set, and check it.
fn read_codec_section(
    input: &[u8],
    reliable_broadcast: bool,
) -> Result<(CompactCodecSection, &[u8]), CompactFrameError> {
    let (&byte, rest) = input
        .split_first()
        .ok_or(CompactFrameError::Missing(CompactField::Codec))?;
    if byte & CODEC_RESERVED_BITS != 0 {
        return Err(CompactFrameError::CodecReservedBits);
    }
    let id = byte >> CODEC_ID_SHIFT;
    let codec = GameDataCodec::from_id(id).ok_or(CompactFrameError::ReservedCodec(id))?;
    let (reset_basis, rest) = if byte & CODEC_RESET_BIT == 0 {
        (None, rest)
    } else {
        if !codec.is_stateful() {
            return Err(CompactFrameError::ResetOnStatelessCodec);
        }
        let (basis, rest) = read_u32(rest, CompactField::Basis)?;
        (Some(basis), rest)
    };
    let section = CompactCodecSection {
        codec,
        reset_basis,
        batch: byte & CODEC_BATCH_BIT != 0,
    };
    section.check(reliable_broadcast)?;
    Ok((section, rest))
}

/// Read the codec section when the header's X bit asks for one.
fn read_optional_codec(
    has_codec: bool,
    input: &[u8],
    reliable_broadcast: bool,
) -> Result<(Option<CompactCodecSection>, &[u8]), CompactFrameError> {
    if !has_codec {
        return Ok((None, input));
    }
    let (section, rest) = read_codec_section(input, reliable_broadcast)?;
    Ok((Some(section), rest))
}

/// A server → client compact frame. The payload borrows the decoded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactServerFrame<'a> {
    /// `[hdr kind=000][sender_index][seq][key if latest][codec][payload]`
    Broadcast {
        encoding: GameDataEncoding,
        delivery: CompactDelivery,
        sender_index: u32,
        /// Relay sequence of the sender's incarnation. At least 1.
        seq: u64,
        /// The codec section (#2057), present when the header's X bit is set.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][sender_index][receipt][codec][payload]`
    Addressed {
        encoding: GameDataEncoding,
        sender_index: u32,
        /// Sender-socket receipt ID from the addressed receipt space. At least 1.
        receipt: u64,
        /// The codec section (#2057). Only a stateless codec is allowed.
        codec: Option<CompactCodecSection>,
        payload: &'a [u8],
    },
}

impl<'a> CompactServerFrame<'a> {
    /// The payload encoding named by the header.
    #[must_use]
    pub const fn encoding(&self) -> GameDataEncoding {
        match self {
            Self::Broadcast { encoding, .. } | Self::Addressed { encoding, .. } => *encoding,
        }
    }

    /// The opaque payload bytes, or the codec body when the frame has a
    /// codec section.
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        match self {
            Self::Broadcast { payload, .. } | Self::Addressed { payload, .. } => payload,
        }
    }

    /// The codec section (#2057), if the frame has one.
    #[must_use]
    pub const fn codec(&self) -> Option<CompactCodecSection> {
        match self {
            Self::Broadcast { codec, .. } | Self::Addressed { codec, .. } => *codec,
        }
    }

    /// Number of bytes [`encode_compact_server_frame`] writes for this frame.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let envelope = match *self {
            Self::Broadcast {
                delivery,
                sender_index,
                seq,
                ..
            } => 1usize
                .saturating_add(varint_len(u64::from(sender_index)))
                .saturating_add(varint_len(seq))
                .saturating_add(delivery.key().map_or(0, |key| varint_len(u64::from(key)))),
            Self::Addressed {
                sender_index,
                receipt,
                ..
            } => 1usize
                .saturating_add(varint_len(u64::from(sender_index)))
                .saturating_add(varint_len(receipt)),
        };
        envelope
            .saturating_add(codec_len(self.codec()))
            .saturating_add(self.payload().len())
    }
}

/// A client → server compact frame. The payload borrows the decoded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactClientFrame<'a> {
    /// `[hdr kind=000][key if latest][codec][payload]`
    Broadcast {
        encoding: GameDataEncoding,
        delivery: CompactDelivery,
        /// The codec section (#2057), present when the header's X bit is set.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][target_index][codec][payload]`
    Addressed {
        encoding: GameDataEncoding,
        target_index: u32,
        /// The codec section (#2057). Only a stateless codec is allowed.
        codec: Option<CompactCodecSection>,
        payload: &'a [u8],
    },
}

impl<'a> CompactClientFrame<'a> {
    /// The payload encoding named by the header.
    #[must_use]
    pub const fn encoding(&self) -> GameDataEncoding {
        match self {
            Self::Broadcast { encoding, .. } | Self::Addressed { encoding, .. } => *encoding,
        }
    }

    /// The opaque payload bytes.
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        match self {
            Self::Broadcast { payload, .. } | Self::Addressed { payload, .. } => payload,
        }
    }

    /// The codec section (#2057), if the frame has one.
    #[must_use]
    pub const fn codec(&self) -> Option<CompactCodecSection> {
        match self {
            Self::Broadcast { codec, .. } | Self::Addressed { codec, .. } => *codec,
        }
    }

    /// Number of bytes [`encode_compact_client_frame`] writes for this frame.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let envelope = match *self {
            Self::Broadcast { delivery, .. } => {
                1usize.saturating_add(delivery.key().map_or(0, |key| varint_len(u64::from(key))))
            }
            Self::Addressed { target_index, .. } => {
                1usize.saturating_add(varint_len(u64::from(target_index)))
            }
        };
        envelope
            .saturating_add(codec_len(self.codec()))
            .saturating_add(self.payload().len())
    }
}

/// A varint field of a compact frame, named in [`CompactFrameError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactField {
    SenderIndex,
    Seq,
    Key,
    Receipt,
    TargetIndex,
    /// The codec byte of the codec section (#2057).
    Codec,
    /// The reset `basis` of the codec section (#2057).
    Basis,
}

impl CompactField {
    /// The field name used in the protocol documentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SenderIndex => "sender_index",
            Self::Seq => "seq",
            Self::Key => "key",
            Self::Receipt => "receipt",
            Self::TargetIndex => "target_index",
            Self::Codec => "codec",
            Self::Basis => "basis",
        }
    }
}

impl std::fmt::Display for CompactField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a compact frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CompactFrameError {
    #[error("compact frame is empty")]
    Empty,
    #[error("compact frame kind {0:#05b} is reserved")]
    ReservedKind(u8),
    #[error("compact frame class 11 is refused")]
    ReservedClass,
    #[error("addressed compact frame must use the reliable class")]
    AddressedNotReliable,
    #[error("compact frame has no {0}")]
    Missing(CompactField),
    #[error("compact frame {0} varint is truncated")]
    Truncated(CompactField),
    #[error("compact frame {0} varint is not in its shortest form")]
    NonMinimal(CompactField),
    #[error("compact frame {0} varint is out of range")]
    Overflow(CompactField),
    #[error("compact frame {0} must be at least 1")]
    Zero(CompactField),
    #[error("compact frame codec byte has a reserved bit set")]
    CodecReservedBits,
    #[error("compact frame codec id {0} is reserved")]
    ReservedCodec(u8),
    #[error("compact frame resets a stateless codec")]
    ResetOnStatelessCodec,
    #[error("a stateful codec needs a reliable broadcast frame")]
    StatefulCodecNotReliableBroadcast,
    #[error("unable to reserve compact frame capacity")]
    Allocation,
}

/// The decoded header byte. Every value of this type is a valid header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Header {
    Broadcast {
        encoding: GameDataEncoding,
        class_bits: u8,
        /// X bit: a codec section follows the envelope varints (#2057).
        has_codec: bool,
    },
    Addressed {
        encoding: GameDataEncoding,
        has_codec: bool,
    },
}

const fn encoding_bits(encoding: GameDataEncoding) -> u8 {
    match encoding {
        GameDataEncoding::Json => 0b00,
        GameDataEncoding::MessagePack => 0b01,
        GameDataEncoding::Rkyv => 0b10,
        GameDataEncoding::Protobuf => 0b11,
    }
}

const fn encoding_from_bits(bits: u8) -> GameDataEncoding {
    match bits & 0b11 {
        0b00 => GameDataEncoding::Json,
        0b01 => GameDataEncoding::MessagePack,
        0b10 => GameDataEncoding::Rkyv,
        _ => GameDataEncoding::Protobuf,
    }
}

const fn header_byte(
    kind: u8,
    encoding: GameDataEncoding,
    class_bits: u8,
    codec: Option<CompactCodecSection>,
) -> u8 {
    let codec_bit = if codec.is_some() { HEADER_CODEC_BIT } else { 0 };
    codec_bit | ((kind & 0b111) << 4) | (encoding_bits(encoding) << 2) | (class_bits & 0b11)
}

/// Split the header byte off a frame and check every header rule.
fn read_header(wire: &[u8]) -> Result<(Header, &[u8]), CompactFrameError> {
    let (&byte, rest) = wire.split_first().ok_or(CompactFrameError::Empty)?;
    let has_codec = byte & HEADER_CODEC_BIT != 0;
    let kind = (byte >> 4) & 0b111;
    let encoding = encoding_from_bits(byte >> 2);
    let class_bits = byte & 0b11;
    if kind != KIND_BROADCAST && kind != KIND_ADDRESSED {
        return Err(CompactFrameError::ReservedKind(kind));
    }
    if class_bits == 0b11 {
        return Err(CompactFrameError::ReservedClass);
    }
    if kind == KIND_ADDRESSED {
        if class_bits != CLASS_RELIABLE {
            return Err(CompactFrameError::AddressedNotReliable);
        }
        return Ok((
            Header::Addressed {
                encoding,
                has_codec,
            },
            rest,
        ));
    }
    Ok((
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        },
        rest,
    ))
}

/// Read the `latest` key when the class needs one.
fn read_delivery(
    class_bits: u8,
    rest: &[u8],
) -> Result<(CompactDelivery, &[u8]), CompactFrameError> {
    match class_bits {
        CLASS_LATEST => {
            let (key, rest) = read_u32(rest, CompactField::Key)?;
            Ok((CompactDelivery::Latest { key }, rest))
        }
        CLASS_VOLATILE => Ok((CompactDelivery::Volatile, rest)),
        _ => Ok((CompactDelivery::Reliable, rest)),
    }
}

/// Decode one server → client compact frame. The payload borrows `wire`.
pub fn decode_compact_server_frame(
    wire: &[u8],
) -> Result<CompactServerFrame<'_>, CompactFrameError> {
    let (header, rest) = read_header(wire)?;
    let (sender_index, rest) = read_u32(rest, CompactField::SenderIndex)?;
    match header {
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        } => {
            let (seq, rest) = read_nonzero_u64(rest, CompactField::Seq)?;
            let (delivery, rest) = read_delivery(class_bits, rest)?;
            let (codec, payload) =
                read_optional_codec(has_codec, rest, delivery == CompactDelivery::Reliable)?;
            Ok(CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                codec,
                payload,
            })
        }
        Header::Addressed {
            encoding,
            has_codec,
        } => {
            let (receipt, rest) = read_nonzero_u64(rest, CompactField::Receipt)?;
            let (codec, payload) = read_optional_codec(has_codec, rest, false)?;
            Ok(CompactServerFrame::Addressed {
                encoding,
                sender_index,
                receipt,
                codec,
                payload,
            })
        }
    }
}

/// Whether header bit 7 (X) of a compact frame is set: a codec section
/// follows the envelope (#2057). This reads only the first byte.
#[must_use]
pub fn compact_header_has_codec(wire: &[u8]) -> bool {
    wire.first()
        .is_some_and(|header| header & HEADER_CODEC_BIT != 0)
}

/// Decode one client → server compact frame. The payload borrows `wire`.
pub fn decode_compact_client_frame(
    wire: &[u8],
) -> Result<CompactClientFrame<'_>, CompactFrameError> {
    let (header, rest) = read_header(wire)?;
    match header {
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        } => {
            let (delivery, rest) = read_delivery(class_bits, rest)?;
            let (codec, payload) =
                read_optional_codec(has_codec, rest, delivery == CompactDelivery::Reliable)?;
            Ok(CompactClientFrame::Broadcast {
                encoding,
                delivery,
                codec,
                payload,
            })
        }
        Header::Addressed {
            encoding,
            has_codec,
        } => {
            let (target_index, rest) = read_u32(rest, CompactField::TargetIndex)?;
            let (codec, payload) = read_optional_codec(has_codec, rest, false)?;
            Ok(CompactClientFrame::Addressed {
                encoding,
                target_index,
                codec,
                payload,
            })
        }
    }
}

/// Check an optional codec section against the frame shape it rides in.
fn check_codec(
    codec: Option<CompactCodecSection>,
    reliable_broadcast: bool,
) -> Result<(), CompactFrameError> {
    codec.map_or(Ok(()), |section| section.check(reliable_broadcast))
}

/// Append one server → client compact frame to `out`.
///
/// A zero `seq` or `receipt`, and a codec section that the frame cannot
/// carry, are refused before any byte is written.
pub fn encode_compact_server_frame(
    frame: &CompactServerFrame<'_>,
    out: &mut Vec<u8>,
) -> Result<(), CompactFrameError> {
    match *frame {
        CompactServerFrame::Broadcast { seq: 0, .. } => {
            return Err(CompactFrameError::Zero(CompactField::Seq));
        }
        CompactServerFrame::Addressed { receipt: 0, .. } => {
            return Err(CompactFrameError::Zero(CompactField::Receipt));
        }
        CompactServerFrame::Broadcast {
            delivery, codec, ..
        } => check_codec(codec, delivery == CompactDelivery::Reliable)?,
        CompactServerFrame::Addressed { codec, .. } => check_codec(codec, false)?,
    }
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactServerFrame::Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            codec,
            payload,
        } => {
            out.push(header_byte(
                KIND_BROADCAST,
                encoding,
                delivery.class_bits(),
                codec,
            ));
            write_varint(out, u64::from(sender_index));
            write_varint(out, seq);
            if let Some(key) = delivery.key() {
                write_varint(out, u64::from(key));
            }
            if let Some(section) = codec {
                section.write(out);
            }
            out.extend_from_slice(payload);
        }
        CompactServerFrame::Addressed {
            encoding,
            sender_index,
            receipt,
            codec,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec));
            write_varint(out, u64::from(sender_index));
            write_varint(out, receipt);
            if let Some(section) = codec {
                section.write(out);
            }
            out.extend_from_slice(payload);
        }
    }
    Ok(())
}

/// Append one client → server compact frame to `out`.
///
/// A codec section that the frame cannot carry is refused before any byte is
/// written.
pub fn encode_compact_client_frame(
    frame: &CompactClientFrame<'_>,
    out: &mut Vec<u8>,
) -> Result<(), CompactFrameError> {
    match *frame {
        CompactClientFrame::Broadcast {
            delivery, codec, ..
        } => check_codec(codec, delivery == CompactDelivery::Reliable)?,
        CompactClientFrame::Addressed { codec, .. } => check_codec(codec, false)?,
    }
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactClientFrame::Broadcast {
            encoding,
            delivery,
            codec,
            payload,
        } => {
            out.push(header_byte(
                KIND_BROADCAST,
                encoding,
                delivery.class_bits(),
                codec,
            ));
            if let Some(key) = delivery.key() {
                write_varint(out, u64::from(key));
            }
            if let Some(section) = codec {
                section.write(out);
            }
            out.extend_from_slice(payload);
        }
        CompactClientFrame::Addressed {
            encoding,
            target_index,
            codec,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec));
            write_varint(out, u64::from(target_index));
            if let Some(section) = codec {
                section.write(out);
            }
            out.extend_from_slice(payload);
        }
    }
    Ok(())
}

/// Bytes in the shortest unsigned LEB128 form of `value` (1-10).
const fn varint_len(value: u64) -> usize {
    let mut len = 1usize;
    let mut rest = value >> 7;
    while rest != 0 {
        len = len.saturating_add(1);
        rest >>= 7;
    }
    len
}

/// Append the shortest unsigned LEB128 form of `value`.
fn write_varint(out: &mut Vec<u8>, value: u64) {
    let mut rest = value;
    loop {
        let [low, ..] = rest.to_le_bytes();
        let low = low & 0x7f;
        rest >>= 7;
        if rest == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

/// Read one shortest-form unsigned LEB128 varint of at most `max_len` bytes
/// whose last byte is at most `last_byte_max`.
///
/// The last-byte bound refuses values beyond the field's range, so the
/// result always fits it. A terminal zero byte after the first byte is a
/// longer form of a shorter value and is refused.
fn read_varint(
    input: &[u8],
    field: CompactField,
    max_len: usize,
    last_byte_max: u8,
) -> Result<(u64, &[u8]), CompactFrameError> {
    if input.is_empty() {
        return Err(CompactFrameError::Missing(field));
    }
    let mut value = 0u64;
    for (index, &byte) in input.iter().enumerate().take(max_len) {
        let is_last_allowed = index.saturating_add(1) == max_len;
        if is_last_allowed && byte > last_byte_max {
            return Err(CompactFrameError::Overflow(field));
        }
        let shift = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(7))
            .ok_or(CompactFrameError::Overflow(field))?;
        let bits = u64::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or(CompactFrameError::Overflow(field))?;
        value |= bits;
        if byte & 0x80 == 0 {
            if byte == 0 && index > 0 {
                return Err(CompactFrameError::NonMinimal(field));
            }
            let rest = input
                .get(index.saturating_add(1)..)
                .ok_or(CompactFrameError::Truncated(field))?;
            return Ok((value, rest));
        }
    }
    // Every byte read so far carried the continuation bit. Past `max_len`
    // the last-byte check above has already refused the value.
    Err(CompactFrameError::Truncated(field))
}

fn read_u32(input: &[u8], field: CompactField) -> Result<(u32, &[u8]), CompactFrameError> {
    let (value, rest) = read_varint(input, field, U32_VARINT_MAX_LEN, U32_VARINT_LAST_BYTE_MAX)?;
    let value = u32::try_from(value).map_err(|_| CompactFrameError::Overflow(field))?;
    Ok((value, rest))
}

fn read_nonzero_u64(input: &[u8], field: CompactField) -> Result<(u64, &[u8]), CompactFrameError> {
    let (value, rest) = read_varint(input, field, U64_VARINT_MAX_LEN, U64_VARINT_LAST_BYTE_MAX)?;
    if value == 0 {
        return Err(CompactFrameError::Zero(field));
    }
    Ok((value, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, value);
        out
    }

    #[test]
    fn varint_len_matches_the_written_bytes() {
        let mut value = 1u64;
        for _ in 0..64 {
            for probe in [value - 1, value, value | (value - 1)] {
                assert_eq!(varint(probe).len(), varint_len(probe), "{probe}");
            }
            value <<= 1;
        }
        assert_eq!(varint_len(u64::MAX), U64_VARINT_MAX_LEN);
        assert_eq!(varint_len(u64::from(u32::MAX)), U32_VARINT_MAX_LEN);
    }

    #[test]
    fn varint_round_trips_at_every_length_boundary() {
        for bits in (0..=63).step_by(7) {
            let boundary = 1u64 << bits;
            for value in [boundary - 1, boundary, u64::MAX] {
                let wire = varint(value);
                let (decoded, rest) = read_varint(
                    &wire,
                    CompactField::Seq,
                    U64_VARINT_MAX_LEN,
                    U64_VARINT_LAST_BYTE_MAX,
                )
                .expect("shortest form decodes");
                assert_eq!(decoded, value);
                assert!(rest.is_empty());
            }
        }
    }

    #[test]
    fn varint_leaves_the_tail_untouched() {
        let (value, rest) = read_varint(
            &[0xac, 0x02, 0x7b, 0x7d],
            CompactField::Seq,
            U64_VARINT_MAX_LEN,
            U64_VARINT_LAST_BYTE_MAX,
        )
        .expect("decodes");
        assert_eq!(value, 300);
        assert_eq!(rest, &[0x7b, 0x7d]);
    }

    #[test]
    fn varint_refusals_name_the_field() {
        let field = CompactField::Key;
        let read = |wire: &[u8]| read_u32(wire, field).map(|(value, _)| value);
        assert_eq!(read(&[]), Err(CompactFrameError::Missing(field)));
        assert_eq!(read(&[0x80]), Err(CompactFrameError::Truncated(field)));
        assert_eq!(
            read(&[0x80, 0x00]),
            Err(CompactFrameError::NonMinimal(field))
        );
        assert_eq!(
            read(&[0xff, 0xff, 0xff, 0xff, 0x10]),
            Err(CompactFrameError::Overflow(field))
        );
        assert_eq!(read(&[0xff, 0xff, 0xff, 0xff, 0x0f]), Ok(u32::MAX));
        assert_eq!(
            read_nonzero_u64(&[0x00], CompactField::Seq),
            Err(CompactFrameError::Zero(CompactField::Seq))
        );
    }

    #[test]
    fn header_codec_bit_probe_reads_only_bit_7() {
        assert!(!compact_header_has_codec(&[]));
        assert!(!compact_header_has_codec(&[0x7f, 0x80]));
        assert!(compact_header_has_codec(&[0x80]));
        assert!(compact_header_has_codec(&[0xff]));
    }

    #[test]
    fn header_rules_apply_in_order() {
        assert_eq!(read_header(&[]), Err(CompactFrameError::Empty));
        // A reserved kind wins over class 11, with or without the X bit.
        assert_eq!(
            read_header(&[0xff]),
            Err(CompactFrameError::ReservedKind(0b111))
        );
        assert_eq!(
            read_header(&[0x23]),
            Err(CompactFrameError::ReservedKind(0b010))
        );
        // Class 11 wins over the addressed rule.
        assert_eq!(read_header(&[0x13]), Err(CompactFrameError::ReservedClass));
        assert_eq!(
            read_header(&[0x11]),
            Err(CompactFrameError::AddressedNotReliable)
        );
        // The X bit only asks for a codec section.
        assert_eq!(
            read_header(&[0x80, 0x01]),
            Ok((
                Header::Broadcast {
                    encoding: GameDataEncoding::Json,
                    class_bits: CLASS_RELIABLE,
                    has_codec: true,
                },
                &[0x01][..]
            ))
        );
    }

    #[test]
    fn every_valid_header_byte_round_trips() {
        let mut valid = 0;
        for byte in 0u8..=0xff {
            let Ok((header, _)) = read_header(&[byte]) else {
                continue;
            };
            valid += 1;
            let codec = |has_codec: bool| {
                has_codec.then_some(CompactCodecSection::new(GameDataCodec::Zstd))
            };
            let rebuilt = match header {
                Header::Broadcast {
                    encoding,
                    class_bits,
                    has_codec,
                } => header_byte(KIND_BROADCAST, encoding, class_bits, codec(has_codec)),
                Header::Addressed {
                    encoding,
                    has_codec,
                } => header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec(has_codec)),
            };
            assert_eq!(rebuilt, byte);
        }
        // Broadcast: 4 encodings x 3 classes. Addressed: 4 encodings. Each
        // with and without the X bit.
        assert_eq!(valid, 32);
    }

    #[test]
    fn codec_ids_names_and_statefulness() {
        assert_eq!(GameDataCodec::Zstd.id(), 0);
        assert_eq!(GameDataCodec::ZstdStream.id(), 1);
        assert_eq!(GameDataCodec::Zstd.as_str(), "zstd");
        assert_eq!(GameDataCodec::ZstdStream.as_str(), "zstd_stream");
        assert!(!GameDataCodec::Zstd.is_stateful());
        assert!(GameDataCodec::ZstdStream.is_stateful());
        for codec in GameDataCodec::ALL {
            assert_eq!(GameDataCodec::from_id(codec.id()), Some(codec));
        }
        for id in 2u8..=7 {
            assert_eq!(GameDataCodec::from_id(id), None, "id {id} is reserved");
        }
    }

    #[test]
    fn codec_set_operations() {
        let zstd = GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd);
        let stream = GameDataCodecSet::EMPTY.with(GameDataCodec::ZstdStream);
        assert!(GameDataCodecSet::EMPTY.is_empty());
        assert!(!zstd.is_empty());
        assert!(zstd.contains(GameDataCodec::Zstd));
        assert!(!zstd.contains(GameDataCodec::ZstdStream));
        assert!(stream.contains(GameDataCodec::ZstdStream));
        assert!(!stream.contains(GameDataCodec::Zstd));
        assert_eq!(
            GameDataCodecSet::all(),
            zstd.with(GameDataCodec::ZstdStream)
        );
        assert_eq!(GameDataCodecSet::all().intersection(zstd), zstd);
        assert_eq!(zstd.intersection(stream), GameDataCodecSet::EMPTY);
        assert_eq!(GameDataCodecSet::from_ids(&[1, 2, 7, 255, 1]), stream);
        assert_eq!(GameDataCodecSet::from_ids(&[0, 1]), GameDataCodecSet::all());
        assert_eq!(GameDataCodecSet::from_ids(&[]), GameDataCodecSet::EMPTY);
        assert_eq!(
            GameDataCodecSet::all().iter().collect::<Vec<_>>(),
            vec![GameDataCodec::Zstd, GameDataCodec::ZstdStream]
        );
        assert_eq!(
            stream.iter().collect::<Vec<_>>(),
            vec![GameDataCodec::ZstdStream]
        );
        assert_eq!(GameDataCodecSet::all().bits(), 0b11);
        assert_eq!(stream.bits(), 0b10);
        assert_eq!(GameDataCodecSet::from_bits(0xff), GameDataCodecSet::all());
        assert_eq!(GameDataCodecSet::from_bits(0b01), zstd);
    }

    #[test]
    fn codec_set_serializes_as_sorted_ids() {
        assert_eq!(
            serde_json::to_string(&GameDataCodecSet::all()).expect("serialize"),
            "[0,1]"
        );
        assert_eq!(
            serde_json::to_string(&GameDataCodecSet::EMPTY).expect("serialize"),
            "[]"
        );
        let parsed: GameDataCodecSet = serde_json::from_str("[1,9,0,1]").expect("parse");
        assert_eq!(parsed, GameDataCodecSet::all());
    }

    #[test]
    fn codec_section_bytes_and_lengths() {
        let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
        let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
        let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, 300);
        assert_eq!(zstd.byte(), 0x00);
        assert_eq!(follow.byte(), 0x20);
        assert_eq!(reset.byte(), 0x30);
        // The batch bit (#2050) is bit 3, next to the reset bit.
        assert_eq!(zstd.batched().byte(), 0x08);
        assert_eq!(reset.batched().byte(), 0x38);
        assert!(zstd.batched().batch && !zstd.batch);
        assert!(!zstd.is_reset());
        assert!(reset.is_reset());
        assert_eq!(zstd.encoded_len(), 1);
        assert_eq!(reset.encoded_len(), 3);
        let mut out = Vec::new();
        reset.write(&mut out);
        assert_eq!(out, [0x30, 0xac, 0x02]);
        assert_eq!(codec_len(None), 0);
        assert_eq!(codec_len(Some(reset)), 3);
    }

    #[test]
    fn codec_section_rules() {
        let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
        let stream = CompactCodecSection::new(GameDataCodec::ZstdStream);
        assert_eq!(zstd.check(true), Ok(()));
        assert_eq!(zstd.check(false), Ok(()));
        assert_eq!(stream.check(true), Ok(()));
        assert_eq!(
            stream.check(false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
        let reset_zstd = CompactCodecSection {
            codec: GameDataCodec::Zstd,
            reset_basis: Some(0),
            batch: false,
        };
        assert_eq!(
            reset_zstd.check(true),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        assert_eq!(check_codec(None, false), Ok(()));
        assert_eq!(
            check_codec(Some(stream), false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
    }

    #[test]
    fn codec_section_refusals_apply_in_order() {
        let read = |wire: &[u8], reliable_broadcast: bool| {
            read_codec_section(wire, reliable_broadcast)
                .map(|(section, rest)| (section, rest.len()))
        };
        assert_eq!(
            read(&[], true),
            Err(CompactFrameError::Missing(CompactField::Codec))
        );
        // Reserved bits win over a reserved id.
        assert_eq!(
            read(&[0xe1], true),
            Err(CompactFrameError::CodecReservedBits)
        );
        for id in 2u8..=7 {
            assert_eq!(
                read(&[id << 5], true),
                Err(CompactFrameError::ReservedCodec(id))
            );
        }
        assert_eq!(
            read(&[0x10, 0x00], true),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        assert_eq!(
            read(&[0x30], true),
            Err(CompactFrameError::Missing(CompactField::Basis))
        );
        assert_eq!(
            read(&[0x30, 0x80, 0x00], true),
            Err(CompactFrameError::NonMinimal(CompactField::Basis))
        );
        assert_eq!(
            read(&[0x20, 0x01], false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
        assert_eq!(
            read(&[0x30, 0x05, 0xaa], true),
            Ok((CompactCodecSection::reset(GameDataCodec::ZstdStream, 5), 1))
        );
        assert_eq!(
            read(&[0x00, 0xaa, 0xbb], false),
            Ok((CompactCodecSection::new(GameDataCodec::Zstd), 2))
        );
        // The batch bit is not reserved; it survives the read (#2050).
        assert_eq!(
            read(&[0x08, 0xaa], false),
            Ok((CompactCodecSection::new(GameDataCodec::Zstd).batched(), 1))
        );
        assert_eq!(
            read(&[0x38, 0x05], true),
            Ok((
                CompactCodecSection::reset(GameDataCodec::ZstdStream, 5).batched(),
                0
            ))
        );
        assert_eq!(
            read(&[0x0c], true),
            Err(CompactFrameError::CodecReservedBits)
        );
        assert_eq!(
            read_optional_codec(false, &[0xff], false),
            Ok((None, &[0xff][..]))
        );
    }

    #[test]
    fn stream_barrier_admits_only_indexes_at_or_below_the_basis() {
        let stream = |basis| CompactCodecRelay {
            section: CompactCodecSection::new(GameDataCodec::ZstdStream),
            stream_basis: basis,
        };
        assert!(stream(Some(5)).barrier_admits(Some(0)));
        assert!(stream(Some(5)).barrier_admits(Some(5)));
        assert!(!stream(Some(5)).barrier_admits(Some(6)));
        assert!(!stream(Some(5)).barrier_admits(None));
        assert!(!stream(None).barrier_admits(Some(0)));
        assert!(stream(Some(u32::MAX)).barrier_admits(Some(u32::MAX)));

        let stateless = CompactCodecRelay {
            section: CompactCodecSection::new(GameDataCodec::Zstd),
            stream_basis: None,
        };
        assert!(stateless.barrier_admits(None));
        assert!(stateless.barrier_admits(Some(u32::MAX)));
    }

    #[test]
    fn envelope_maxima_match_the_design() {
        assert_eq!(COMPACT_SERVER_ENVELOPE_MAX_LEN, 21);
        assert_eq!(COMPACT_CLIENT_ENVELOPE_MAX_LEN, 6);
        assert_eq!(COMPACT_CODEC_SECTION_MAX_LEN, 6);
    }
}
