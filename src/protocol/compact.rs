//! Codec for compact game-data frames (#2049, draft).
//!
//! A compact frame is one WebSocket binary message: one header byte, a few
//! unsigned LEB128 varints, and the opaque payload. The server does not offer
//! the `compact_game_data` capability yet; this module only encodes and
//! decodes the bytes. `docs/protocol.md` ("Compact game data") and
//! `tests/v3_compact_wire_golden.rs` pin the layout.
//!
//! Header byte, most significant bit first:
//!
//! ```text
//! X(1) kind(3) enc(2) class(2)
//! X     = 0 (a frame with it set is refused)
//! kind  = 000 broadcast | 001 addressed | others refused
//! enc   = 00 json | 01 message_pack | 10 rkyv | 11 protobuf
//! class = 00 reliable | 01 latest | 10 volatile | 11 refused
//! ```
//!
//! Each frame has exactly one wire form: varints must use their shortest
//! form, so a decoded frame re-encodes to the same bytes.

use thiserror::Error;

use super::{DeliveryClass, GameDataEncoding};

/// Largest server → client envelope: header, `sender_index` (u32), `seq`
/// (u64) and `key` (u32), each varint at its longest.
pub const COMPACT_SERVER_ENVELOPE_MAX_LEN: usize =
    1 + U32_VARINT_MAX_LEN + U64_VARINT_MAX_LEN + U32_VARINT_MAX_LEN;

/// Largest client → server envelope: header plus one u32 varint (`key` or
/// `target_index`).
pub const COMPACT_CLIENT_ENVELOPE_MAX_LEN: usize = 1 + U32_VARINT_MAX_LEN;

const U32_VARINT_MAX_LEN: usize = 5;
const U64_VARINT_MAX_LEN: usize = 10;
/// Largest last byte of a longest-form u32 varint: 32 - 4 * 7 = 4 bits.
const U32_VARINT_LAST_BYTE_MAX: u8 = 0x0f;
/// Largest last byte of a longest-form u64 varint: 64 - 9 * 7 = 1 bit.
const U64_VARINT_LAST_BYTE_MAX: u8 = 0x01;

const HEADER_RESERVED_BIT: u8 = 0b1000_0000;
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

/// A server → client compact frame. The payload borrows the decoded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactServerFrame<'a> {
    /// `[hdr kind=000][sender_index][seq][key if latest][payload]`
    Broadcast {
        encoding: GameDataEncoding,
        delivery: CompactDelivery,
        sender_index: u32,
        /// Relay sequence of the sender's incarnation. At least 1.
        seq: u64,
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][sender_index][receipt][payload]`
    Addressed {
        encoding: GameDataEncoding,
        sender_index: u32,
        /// Sender-socket receipt ID from the addressed receipt space. At least 1.
        receipt: u64,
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

    /// The opaque payload bytes.
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        match self {
            Self::Broadcast { payload, .. } | Self::Addressed { payload, .. } => payload,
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
        envelope.saturating_add(self.payload().len())
    }
}

/// A client → server compact frame. The payload borrows the decoded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactClientFrame<'a> {
    /// `[hdr kind=000][key if latest][payload]`
    Broadcast {
        encoding: GameDataEncoding,
        delivery: CompactDelivery,
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][target_index][payload]`
    Addressed {
        encoding: GameDataEncoding,
        target_index: u32,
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
        envelope.saturating_add(self.payload().len())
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
    #[error("compact frame header has the reserved bit set")]
    ReservedBit,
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
    #[error("unable to reserve compact frame capacity")]
    Allocation,
}

/// The decoded header byte. Every value of this type is a valid header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Header {
    Broadcast {
        encoding: GameDataEncoding,
        class_bits: u8,
    },
    Addressed {
        encoding: GameDataEncoding,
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

const fn header_byte(kind: u8, encoding: GameDataEncoding, class_bits: u8) -> u8 {
    ((kind & 0b111) << 4) | (encoding_bits(encoding) << 2) | (class_bits & 0b11)
}

/// Split the header byte off a frame and check every header rule.
fn read_header(wire: &[u8]) -> Result<(Header, &[u8]), CompactFrameError> {
    let (&byte, rest) = wire.split_first().ok_or(CompactFrameError::Empty)?;
    if byte & HEADER_RESERVED_BIT != 0 {
        return Err(CompactFrameError::ReservedBit);
    }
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
        return Ok((Header::Addressed { encoding }, rest));
    }
    Ok((
        Header::Broadcast {
            encoding,
            class_bits,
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
        } => {
            let (seq, rest) = read_nonzero_u64(rest, CompactField::Seq)?;
            let (delivery, payload) = read_delivery(class_bits, rest)?;
            Ok(CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                payload,
            })
        }
        Header::Addressed { encoding } => {
            let (receipt, payload) = read_nonzero_u64(rest, CompactField::Receipt)?;
            Ok(CompactServerFrame::Addressed {
                encoding,
                sender_index,
                receipt,
                payload,
            })
        }
    }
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
        } => {
            let (delivery, payload) = read_delivery(class_bits, rest)?;
            Ok(CompactClientFrame::Broadcast {
                encoding,
                delivery,
                payload,
            })
        }
        Header::Addressed { encoding } => {
            let (target_index, payload) = read_u32(rest, CompactField::TargetIndex)?;
            Ok(CompactClientFrame::Addressed {
                encoding,
                target_index,
                payload,
            })
        }
    }
}

/// Append one server → client compact frame to `out`.
///
/// A zero `seq` or `receipt` is refused before any byte is written.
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
        _ => {}
    }
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactServerFrame::Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            payload,
        } => {
            out.push(header_byte(KIND_BROADCAST, encoding, delivery.class_bits()));
            write_varint(out, u64::from(sender_index));
            write_varint(out, seq);
            if let Some(key) = delivery.key() {
                write_varint(out, u64::from(key));
            }
            out.extend_from_slice(payload);
        }
        CompactServerFrame::Addressed {
            encoding,
            sender_index,
            receipt,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE));
            write_varint(out, u64::from(sender_index));
            write_varint(out, receipt);
            out.extend_from_slice(payload);
        }
    }
    Ok(())
}

/// Append one client → server compact frame to `out`.
pub fn encode_compact_client_frame(
    frame: &CompactClientFrame<'_>,
    out: &mut Vec<u8>,
) -> Result<(), CompactFrameError> {
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactClientFrame::Broadcast {
            encoding,
            delivery,
            payload,
        } => {
            out.push(header_byte(KIND_BROADCAST, encoding, delivery.class_bits()));
            if let Some(key) = delivery.key() {
                write_varint(out, u64::from(key));
            }
            out.extend_from_slice(payload);
        }
        CompactClientFrame::Addressed {
            encoding,
            target_index,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE));
            write_varint(out, u64::from(target_index));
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
    fn header_rules_apply_in_order() {
        assert_eq!(read_header(&[]), Err(CompactFrameError::Empty));
        // X wins over a reserved kind and class 11.
        assert_eq!(read_header(&[0xff]), Err(CompactFrameError::ReservedBit));
        // A reserved kind wins over class 11.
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
    }

    #[test]
    fn every_valid_header_byte_round_trips() {
        let mut valid = 0;
        for byte in 0u8..=0xff {
            let Ok((header, _)) = read_header(&[byte]) else {
                continue;
            };
            valid += 1;
            let rebuilt = match header {
                Header::Broadcast {
                    encoding,
                    class_bits,
                } => header_byte(KIND_BROADCAST, encoding, class_bits),
                Header::Addressed { encoding } => {
                    header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE)
                }
            };
            assert_eq!(rebuilt, byte);
        }
        // Broadcast: 4 encodings x 3 classes. Addressed: 4 encodings.
        assert_eq!(valid, 16);
    }

    #[test]
    fn envelope_maxima_match_the_design() {
        assert_eq!(COMPACT_SERVER_ENVELOPE_MAX_LEN, 21);
        assert_eq!(COMPACT_CLIENT_ENVELOPE_MAX_LEN, 6);
    }
}
