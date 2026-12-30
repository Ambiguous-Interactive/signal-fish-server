//! Strict decoding and bounded payload validation for binary protocol data.

use rmp::decode::{read_bin_len, read_int, read_map_len, read_str_from_slice};
use serde::{de::DeserializeOwned, Serialize};

use super::relay_value::RelayValue;
use super::{GameDataEncoding, PlayerId};

/// The mandatory metadata carried by every protocol-v3 binary game-data frame.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct V3BinaryGameDataFrame {
    pub from_player: PlayerId,
    pub encoding: GameDataEncoding,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
    pub seq: u64,
    pub epoch: u32,
}

/// Decode exactly one canonical protocol-v3 binary game-data envelope.
///
/// Unlike a derived Serde decoder, this validates the physical MessagePack
/// representation: a map with string keys, binary UUID/payload fields, string
/// encoding token, integer delivery stamps, and no trailing value.
pub fn decode_v3_binary_game_data(wire: &[u8]) -> Result<V3BinaryGameDataFrame, String> {
    let mut remaining = wire;
    let field_count = read_map_len(&mut remaining)
        .map_err(|error| format!("v3 binary GameData envelope is not a map: {error}"))?;

    let mut from_player = None;
    let mut encoding = None;
    let mut payload = None;
    let mut seq = None;
    let mut epoch = None;

    for _ in 0..field_count {
        let key = read_string(&mut remaining, "envelope key")?;
        match key {
            "from_player" => {
                reject_duplicate(&from_player, key)?;
                let bytes = read_binary(&mut remaining, key)?;
                let bytes: [u8; 16] = bytes.try_into().map_err(|_| {
                    "v3 binary GameData from_player must be a 16-byte binary UUID".to_string()
                })?;
                from_player = Some(PlayerId::from_bytes(bytes));
            }
            "encoding" => {
                reject_duplicate(&encoding, key)?;
                encoding = Some(match read_string(&mut remaining, key)? {
                    "json" => GameDataEncoding::Json,
                    "message_pack" => GameDataEncoding::MessagePack,
                    "rkyv" => GameDataEncoding::Rkyv,
                    "protobuf" => GameDataEncoding::Protobuf,
                    value => {
                        return Err(format!(
                            "v3 binary GameData encoding has unknown token {value:?}"
                        ));
                    }
                });
            }
            "payload" => {
                reject_duplicate(&payload, key)?;
                payload = Some(read_binary(&mut remaining, key)?.to_vec());
            }
            "seq" => {
                reject_duplicate(&seq, key)?;
                let value: u64 = read_int(&mut remaining).map_err(|error| {
                    format!("v3 binary GameData seq is not a u64 integer: {error}")
                })?;
                if value == 0 {
                    return Err("v3 binary GameData seq must be non-zero".to_string());
                }
                seq = Some(value);
            }
            "epoch" => {
                reject_duplicate(&epoch, key)?;
                let value: u32 = read_int(&mut remaining).map_err(|error| {
                    format!("v3 binary GameData epoch is not a u32 integer: {error}")
                })?;
                if value == 0 {
                    return Err("v3 binary GameData epoch must be non-zero".to_string());
                }
                epoch = Some(value);
            }
            unknown => {
                return Err(format!(
                    "v3 binary GameData envelope contains unknown field {unknown:?}"
                ));
            }
        }
    }

    if !remaining.is_empty() {
        return Err("v3 binary GameData envelope contains trailing bytes".to_string());
    }

    Ok(V3BinaryGameDataFrame {
        from_player: require_field(from_player, "from_player")?,
        encoding: require_field(encoding, "encoding")?,
        payload: require_field(payload, "payload")?,
        seq: require_field(seq, "seq")?,
        epoch: require_field(epoch, "epoch")?,
    })
}

/// Maximum MessagePack nesting the token-bound binary envelope scan admits.
///
/// serde_json refuses JSON deeper than 128 levels during decode; rmp-serde
/// 1.3 carries only its own internal 1024-level guard, an implementation
/// detail of one dependency version rather than a wire contract. JSON
/// game-data conversion uses the smaller `raw_relay::PAYLOAD_MAX_DEPTH`
/// payload limit because the emitted `GameData` envelope uses two of those
/// levels.
pub const MSGPACK_MAX_NESTING_DEPTH: usize = 128;

/// Structural scan of a MessagePack payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MessagePackScan {
    /// True when every container in the payload stays within the limit.
    pub(crate) within_depth: bool,
    /// Byte offset just after the first complete value, when one is readable.
    /// `None` means the payload is empty, truncated, or malformed before any
    /// value completes.
    pub(crate) first_value_end: Option<usize>,
}

impl MessagePackScan {
    /// True when a complete first value is followed by any bytes.
    pub(crate) const fn has_trailing_bytes(self, payload_len: usize) -> bool {
        match self.first_value_end {
            Some(value_end) => value_end < payload_len,
            None => false,
        }
    }
}

/// Scan MessagePack structure with an explicit stack, not recursion.
///
/// The scanner tracks both the container depth and the end of the first
/// complete value. Byte-level truncation and malformed markers do not count as
/// depth violations: the decoder owns those errors, and callers only use the
/// value end after seeing a complete first value.
pub(crate) fn msgpack_scan(payload: &[u8], limit: usize) -> MessagePackScan {
    // Fixed-size sibling stack: its capacity IS the enforced limit, so the
    // walk never allocates. The conversion path runs per relay in mixed
    // rooms, and the #558 allocation ceilings count every operation and byte
    // on that path (PR #737: a `Vec` stack cost one allocation per relay and
    // broke the checked-in mixed-source baseline).
    let mut open = [0u32; MSGPACK_MAX_NESTING_DEPTH];
    let mut depth = 0usize;
    let mut cursor = payload;
    let payload_len = payload.len();
    let mut first_value_end = None;

    // A byte-level truncation or malformed marker is the decoder's error.
    macro_rules! malformed {
        () => {
            return MessagePackScan {
                within_depth: true,
                first_value_end,
            };
        };
    }

    // Exceeding the container limit ends the scan before any recursive decode.
    macro_rules! too_deep {
        () => {
            return MessagePackScan {
                within_depth: false,
                first_value_end,
            };
        };
    }

    // Consume one sibling slot at the current depth, closing any containers
    // that just ran out of elements.
    macro_rules! take_element {
        () => {
            while depth > 0 {
                let top = open.get(depth.saturating_sub(1)).copied().unwrap_or(0);
                if top != 0 {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            if depth > 0 {
                if let Some(top) = open.get_mut(depth.saturating_sub(1)) {
                    *top = top.saturating_sub(1);
                }
            }
        };
    }

    // Enter one container level. A depth violation ends the scan.
    macro_rules! enter_container {
        ($siblings:expr) => {{
            if depth >= limit {
                too_deep!();
            }
            match open.get_mut(depth) {
                Some(slot) => {
                    // A sibling count above u32::MAX cannot exist in a frame
                    // the size cap admits, and the decoder rejects impossible
                    // lengths anyway; the clamp only keeps the walk alive
                    // until the decoder speaks.
                    *slot = u32::try_from($siblings).unwrap_or(u32::MAX);
                    depth = depth.saturating_add(1);
                }
                None => {
                    too_deep!();
                }
            }
        }};
    }

    // Read one big-endian `size`-byte length prefix plus the bytes after it.
    // `None` means the prefix itself is truncated; the decoder owns that
    // error, so the caller reports no depth violation.
    fn read_len(cursor: &[u8], size: usize) -> Option<(u64, &[u8])> {
        let (bytes, tail) = cursor.split_at_checked(size)?;
        let mut value = 0u64;
        for byte in bytes {
            value = value.checked_mul(256)?.checked_add(u64::from(*byte))?;
        }
        Some((value, tail))
    }

    // Advance past `count` payload bytes. A length longer than the remaining
    // payload is a decoder error, not a depth violation.
    fn skip_bytes(cursor: &[u8], count: u64) -> Option<&[u8]> {
        cursor
            .split_at_checked(usize::try_from(count).ok()?)
            .map(|(_, tail)| tail)
    }

    while let Some((&marker, rest)) = cursor.split_first() {
        take_element!();
        cursor = match marker {
            // fixmap / map16 / map32: every entry costs a key and a value.
            0x80..=0x8f => {
                enter_container!(u64::from(marker & 0x0f).saturating_mul(2));
                rest
            }
            0xde | 0xdf => {
                let size = if marker == 0xde { 2 } else { 4 };
                let Some((entries, tail)) = read_len(rest, size) else {
                    malformed!();
                };
                enter_container!(entries.saturating_mul(2));
                tail
            }
            // fixarray / array16 / array32
            0x90..=0x9f => {
                enter_container!(u64::from(marker & 0x0f));
                rest
            }
            0xdc | 0xdd => {
                let size = if marker == 0xdc { 2 } else { 4 };
                let Some((count, tail)) = read_len(rest, size) else {
                    malformed!();
                };
                enter_container!(count);
                tail
            }
            // fixstr / str8 / str16 / str32: opaque bytes, never containers.
            0xa0..=0xbf => {
                let Some(tail) = skip_bytes(rest, u64::from(marker & 0x1f)) else {
                    malformed!();
                };
                tail
            }
            0xd9..=0xdb => {
                let size = match marker {
                    0xd9 => 1usize,
                    0xda => 2,
                    _ => 4,
                };
                let Some((len, tail)) = read_len(rest, size) else {
                    malformed!();
                };
                let Some(skipped) = skip_bytes(tail, len) else {
                    malformed!();
                };
                skipped
            }
            // bin8 / bin16 / bin32
            0xc4..=0xc6 => {
                let size = match marker {
                    0xc4 => 1usize,
                    0xc5 => 2,
                    _ => 4,
                };
                let Some((len, tail)) = read_len(rest, size) else {
                    malformed!();
                };
                let Some(skipped) = skip_bytes(tail, len) else {
                    malformed!();
                };
                skipped
            }
            // ext8 / ext16 / ext32: one type byte plus the declared bytes.
            0xc7..=0xc9 => {
                let size = match marker {
                    0xc7 => 1usize,
                    0xc8 => 2,
                    _ => 4,
                };
                let Some((len, tail)) = read_len(rest, size) else {
                    malformed!();
                };
                let Some(total) = len.checked_add(1) else {
                    malformed!();
                };
                let Some(skipped) = skip_bytes(tail, total) else {
                    malformed!();
                };
                skipped
            }
            // fixext1 / fixext2 / fixext4 / fixext8 / fixext16
            0xd4..=0xd8 => {
                let size = match marker {
                    0xd4 => 1u64,
                    0xd5 => 2,
                    0xd6 => 4,
                    0xd7 => 8,
                    _ => 16,
                };
                let Some(total) = size.checked_add(1) else {
                    malformed!();
                };
                let Some(skipped) = skip_bytes(rest, total) else {
                    malformed!();
                };
                skipped
            }
            // f32 / f64
            0xca | 0xcb => {
                let size = if marker == 0xca { 4 } else { 8 };
                let Some((_, tail)) = rest.split_at_checked(size) else {
                    malformed!();
                };
                tail
            }
            // u8/u16/u32/u64 and i8/i16/i32/i64
            0xcc..=0xd3 => {
                let size = match marker {
                    0xcc | 0xd0 => 1usize,
                    0xcd | 0xd1 => 2,
                    0xce | 0xd2 => 4,
                    _ => 8,
                };
                let Some((_, tail)) = rest.split_at_checked(size) else {
                    malformed!();
                };
                tail
            }
            // nil, bool, never-use 0xc1, fixint, negative fixint: leaf values
            // with no payload bytes.
            _ => rest,
        };
        // Close containers whose last element just completed. Once the first
        // root value closes, remember where it ended so callers can refuse
        // trailing bytes instead of letting a decoder ignore them.
        while depth > 0 {
            let top = open.get(depth.saturating_sub(1)).copied().unwrap_or(0);
            if top != 0 {
                break;
            }
            depth = depth.saturating_sub(1);
        }
        if first_value_end.is_none() && depth == 0 {
            first_value_end = Some(payload_len.saturating_sub(cursor.len()));
        }
    }
    MessagePackScan {
        within_depth: true,
        first_value_end,
    }
}

/// Check MessagePack nesting with an explicit stack, not recursion.
///
/// Returns `true` when the payload stays within `limit` container levels.
/// Depth is judged wherever the structure is readable; any byte-level
/// truncation or malformed marker also returns `true`: this scanner only
/// answers the depth question, and the real decoder owns every other error,
/// so the caller never reports a shallower error than the decoder would.
pub fn msgpack_depth_within(payload: &[u8], limit: usize) -> bool {
    msgpack_scan(payload, limit).within_depth
}

/// A refused MessagePack payload before or during bounded decode.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MessagePackPayloadError {
    #[error("MessagePack nesting exceeds the {max_depth}-level decode limit")]
    NestingTooDeep { max_depth: usize },
    #[error("MessagePack payload has trailing bytes after the first value")]
    TrailingBytes,
    #[error(transparent)]
    Decode(#[from] rmp_serde::decode::Error),
}

/// Decode exactly one MessagePack value within the container depth limit.
///
/// `max_depth` must not exceed [`MSGPACK_MAX_NESTING_DEPTH`], the scanner's
/// fixed stack capacity.
pub(crate) fn decode_message_pack_payload<T>(
    payload: &[u8],
    max_depth: usize,
) -> Result<T, MessagePackPayloadError>
where
    T: DeserializeOwned,
{
    let scan = msgpack_scan(payload, max_depth);
    if !scan.within_depth {
        return Err(MessagePackPayloadError::NestingTooDeep { max_depth });
    }
    if scan.has_trailing_bytes(payload.len()) {
        return Err(MessagePackPayloadError::TrailingBytes);
    }
    Ok(rmp_serde::from_slice(payload)?)
}

/// Decode exactly one MessagePack relay payload as JSON without private keys.
pub(crate) fn decode_message_pack_relay_value(
    payload: &[u8],
    max_depth: usize,
) -> Result<serde_json::Value, MessagePackPayloadError> {
    decode_message_pack_payload::<RelayValue>(payload, max_depth).map(|RelayValue(value)| value)
}

/// A refused JSON relay payload before or during bounded decode.
#[derive(Debug, thiserror::Error)]
pub(crate) enum JsonPayloadError {
    #[error("JSON nesting exceeds the {max_depth}-level decode limit")]
    NestingTooDeep { max_depth: usize },
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
}

/// Decode exactly one bounded JSON relay payload without private keys.
pub(crate) fn decode_json_relay_value(
    payload: &[u8],
    max_depth: usize,
) -> Result<serde_json::Value, JsonPayloadError> {
    let value: RelayValue = serde_json::from_slice(payload)?;
    if !json_payload_depth_within(payload, max_depth) {
        return Err(JsonPayloadError::NestingTooDeep { max_depth });
    }
    Ok(value.0)
}

/// True when a valid JSON payload nests at most `limit` containers.
///
/// The caller parses the payload first, so this scan can count the raw
/// structure without a second decode. It reads the bytes instead of the
/// decoded value because duplicate object members are overwritten in the
/// value and could otherwise hide a deep member.
pub(crate) fn json_payload_depth_within(payload: &[u8], limit: usize) -> bool {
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

fn read_string<'a>(remaining: &mut &'a [u8], field: &str) -> Result<&'a str, String> {
    let (value, tail) = read_str_from_slice(*remaining)
        .map_err(|error| format!("v3 binary GameData {field} is not a string: {error}"))?;
    *remaining = tail;
    Ok(value)
}

fn read_binary<'a>(remaining: &mut &'a [u8], field: &str) -> Result<&'a [u8], String> {
    let len = read_bin_len(remaining)
        .map_err(|error| format!("v3 binary GameData {field} is not binary data: {error}"))?;
    let len = usize::try_from(len)
        .map_err(|_| format!("v3 binary GameData {field} length does not fit usize"))?;
    if remaining.len() < len {
        return Err(format!(
            "v3 binary GameData {field} is truncated: declared {len} bytes, found {}",
            remaining.len()
        ));
    }
    let (value, tail) = (*remaining).split_at(len);
    *remaining = tail;
    Ok(value)
}

fn reject_duplicate<T>(slot: &Option<T>, field: &str) -> Result<(), String> {
    if slot.is_some() {
        Err(format!(
            "v3 binary GameData envelope contains duplicate field {field:?}"
        ))
    } else {
        Ok(())
    }
}

fn require_field<T>(slot: Option<T>, field: &str) -> Result<T, String> {
    slot.ok_or_else(|| format!("v3 binary GameData envelope is missing field {field:?}"))
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "binary_tests.rs"]
mod tests;
