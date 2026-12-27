//! Fast ingress parse for relayed JSON payloads (#1929).
//!
//! The server never reads inside `GameData.data` or `Signal.signal`. This
//! parser keeps those payloads as raw JSON text and builds no
//! `serde_json::Value` tree.
//!
//! It accepts a frame only when `serde_json::from_str::<ClientMessage>` also
//! accepts it, with the same meaning. For every other frame it returns `None`,
//! and the caller must use the typed parse. The typed parse therefore makes
//! every rejection decision and writes every error.
//!
//! The parser follows serde's adjacently tagged decode (serde_derive 1.0.229,
//! `de/enum_adjacently.rs`) for the case where `type` comes before `data`:
//!
//! - It skips unknown envelope keys with `IgnoredAny`, as serde does.
//! - It reads the content with the same field rules as the typed variant:
//!   the same field types, unknown fields skipped, and duplicates refused.
//! - It checks the payload with a visitor that builds nothing. That check
//!   applies the rules that the typed `Value` decode applies and the
//!   `RawValue` skip does not: the number range, lone surrogates, and the
//!   nesting depth. serde_json 1.0.157 also scans each borrowed `RawValue`
//!   once more when it creates it, so the payload is scanned three times.
//!
//! A byte check of the first key declines most other frames before serde
//! runs, so that a declined frame costs about what the typed parse costs.
//!
//! It leaves these cases to the typed parse:
//!
//! - `data` before `type`. serde then buffers the content through `Content`,
//!   which also checks the unknown content fields.
//! - An array envelope, and a tag that is not a JSON string.
//! - Any other message type.
//! - A payload object key that starts with `$serde_json::private::`, such as
//!   the raw-value token. The typed parse refuses it (#1960).
//! - A payload object that repeats a key, also when the two spellings differ
//!   only in escapes. The typed `Value` decode keeps the last value, so the
//!   relay sends the key once. Sent as received, the repeated key would make
//!   a client that refuses duplicate keys, such as the Godot client, refuse
//!   the frame.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::delivery::DeliveryClass;
use super::messages::deserialize_present_optional;
use super::relay_value::refuse_private_key;
use super::types::{PlayerId, SessionGeneration};

/// Container levels that a relayed JSON payload can nest.
///
/// serde_json refuses the 128th open container, so a document holds at most
/// 127. The envelope object and the content object use two of them. This
/// applies to text payloads and binary-to-JSON conversions, which use the
/// same `GameData` envelope.
pub(crate) const PAYLOAD_MAX_DEPTH: u8 = 125;

/// The number of keys that the payload check compares on the stack for each
/// object, before it moves the object's keys to a heap stack (#1929).
const INLINE_OBJECT_KEYS: usize = 8;

/// A `GameData` or `Signal` client frame with its payload kept as raw JSON.
#[derive(Debug, Clone, Copy)]
pub enum RawRelayMessage<'a> {
    /// `ClientMessage::GameData`, with `data` as sent.
    GameData {
        /// The relayed payload.
        data: &'a RawValue,
        /// The delivery class, if the frame names one.
        class: Option<DeliveryClass>,
        /// The coalescing key, if the frame names one.
        key: Option<u32>,
    },
    /// `ClientMessage::Signal`, with `signal` as sent.
    Signal {
        /// The receiving player.
        to: PlayerId,
        /// The receiving player's session generation.
        generation: SessionGeneration,
        /// The relayed signaling payload.
        signal: &'a RawValue,
    },
}

impl<'a> RawRelayMessage<'a> {
    /// The relayed payload, as the client sent it.
    pub fn payload(&self) -> &'a RawValue {
        match self {
            Self::GameData { data, .. } => data,
            Self::Signal { signal, .. } => signal,
        }
    }
}

/// Parse one client text frame on the fast path.
///
/// `None` means that the caller must parse the frame with `ClientMessage`.
pub fn parse_raw_relay(text: &str) -> Option<RawRelayMessage<'_>> {
    if declines_early(text, RELAY_TAGS) {
        return None;
    }
    parse_envelope(text)
}

/// [`parse_raw_relay`] for `GameData` frames only. It declines a `Signal`
/// frame with a plain tag before it reads the payload.
pub fn parse_raw_game_data(text: &str) -> Option<RawRelayMessage<'_>> {
    if declines_early(text, GAME_DATA_TAG) {
        return None;
    }
    parse_envelope(text).filter(|message| matches!(message, RawRelayMessage::GameData { .. }))
}

/// Check the payload of a compact `enc=json` frame (#2049) and keep it as
/// raw JSON text.
///
/// The payload must be one UTF-8 JSON value that passes the fast relay
/// payload check: the number range, lone surrogates, the nesting depth, no
/// serde_json private key, and no repeated object key. The server splices
/// the payload into JSON frames as received, so a payload that the typed
/// parse would normalize is refused instead. Whitespace around the value is
/// not kept.
pub(crate) fn compact_json_payload(payload: &[u8]) -> Option<&RawValue> {
    let text = std::str::from_utf8(payload).ok()?;
    let raw: &RawValue = serde_json::from_str(text).ok()?;
    check_payload(raw).ok()?;
    Some(raw)
}

/// The plain tags of the frames that [`parse_raw_relay`] takes.
const RELAY_TAGS: &[&[u8]] = &[b"GameData", b"Signal"];
/// The plain tag of the frames that [`parse_raw_game_data`] takes.
const GAME_DATA_TAG: &[&[u8]] = &[b"GameData"];

/// True when the envelope parse would decline the frame, as judged from its
/// first key alone: the frame is not an object, its first key is `data`, or
/// its first key is `type` with a value that is not a relay tag.
///
/// A declined envelope parse builds a serde_json error, which cost 75-120 ns
/// and four allocations per frame (#1929 part 2). This check builds nothing.
/// It returns false for every frame that it cannot judge from plain bytes,
/// such as an escaped key or tag; the envelope parse then decides.
fn declines_early(text: &str, tags: &[&[u8]]) -> bool {
    let Some(object) = trim_whitespace_start(text.as_bytes()).strip_prefix(b"{") else {
        return true;
    };
    let first_key = trim_whitespace_start(object);
    if first_key.starts_with(b"\"data\"") {
        return true;
    }
    let Some(after_key) = first_key.strip_prefix(b"\"type\"") else {
        return false;
    };
    let Some(value) = trim_whitespace_start(after_key).strip_prefix(b":") else {
        return true;
    };
    let Some(tag) = trim_whitespace_start(value).strip_prefix(b"\"") else {
        return true;
    };
    match tag.iter().position(|&byte| byte == b'"' || byte == b'\\') {
        Some(end) if tag.get(end) == Some(&b'"') => {
            !tag.get(..end).is_some_and(|tag| tags.contains(&tag))
        }
        _ => false,
    }
}

/// `bytes` without its leading JSON whitespace.
fn trim_whitespace_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\n' | b'\t' | b'\r'))
        .unwrap_or(bytes.len());
    bytes.get(start..).unwrap_or_default()
}

/// The fast-path parse without the early decline.
fn parse_envelope(text: &str) -> Option<RawRelayMessage<'_>> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let message = Deserializer::deserialize_map(&mut deserializer, Envelope).ok()?;
    deserializer.end().ok()?;
    check_payload(message.payload()).ok()?;
    Some(message)
}

/// Check the payload with the rules of the typed `Value` decode, and build
/// nothing.
fn check_payload(payload: &RawValue) -> Result<(), serde_json::Error> {
    let mut keys = Vec::new();
    let mut deserializer = serde_json::Deserializer::from_str(payload.get());
    PayloadCheck {
        depth_left: PAYLOAD_MAX_DEPTH,
        keys: &mut keys,
    }
    .deserialize(&mut deserializer)?;
    deserializer.end()
}

/// The `GameData` content, with the field rules of `ClientMessage::GameData`.
#[derive(Deserialize)]
struct GameDataFields<'a> {
    #[serde(borrow)]
    data: &'a RawValue,
    #[serde(default, deserialize_with = "deserialize_present_optional")]
    class: Option<DeliveryClass>,
    #[serde(default, deserialize_with = "deserialize_present_optional")]
    key: Option<u32>,
}

/// The `Signal` content, with the field rules of `ClientMessage::Signal`.
#[derive(Deserialize)]
struct SignalFields<'a> {
    to: PlayerId,
    generation: SessionGeneration,
    #[serde(borrow)]
    signal: &'a RawValue,
}

#[derive(Clone, Copy)]
enum EnvelopeKey {
    Tag,
    Content,
    Other,
}

/// Reads one envelope key as an [`EnvelopeKey`].
struct EnvelopeKeySeed;

impl<'de> DeserializeSeed<'de> for EnvelopeKeySeed {
    type Value = EnvelopeKey;

    fn deserialize<D>(self, deserializer: D) -> Result<EnvelopeKey, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_identifier(self)
    }
}

impl Visitor<'_> for EnvelopeKeySeed {
    type Value = EnvelopeKey;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a client message field name")
    }

    fn visit_str<E>(self, key: &str) -> Result<EnvelopeKey, E>
    where
        E: de::Error,
    {
        Ok(match key {
            "type" => EnvelopeKey::Tag,
            "data" => EnvelopeKey::Content,
            _ => EnvelopeKey::Other,
        })
    }
}

/// Read keys until `type` or `data`, and skip the value of each other key,
/// as serde does.
fn next_relevant_key<'de, A>(map: &mut A) -> Result<Option<EnvelopeKey>, A::Error>
where
    A: MapAccess<'de>,
{
    while let Some(key) = map.next_key_seed(EnvelopeKeySeed)? {
        match key {
            EnvelopeKey::Other => {
                map.next_value::<IgnoredAny>()?;
            }
            relevant => return Ok(Some(relevant)),
        }
    }
    Ok(None)
}

#[derive(Clone, Copy)]
enum RelayKind {
    GameData,
    Signal,
}

/// Reads the `type` value as a [`RelayKind`]. Any other type is an error.
struct RelayKindSeed;

impl<'de> DeserializeSeed<'de> for RelayKindSeed {
    type Value = RelayKind;

    fn deserialize<D>(self, deserializer: D) -> Result<RelayKind, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for RelayKindSeed {
    type Value = RelayKind;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the GameData or Signal message type")
    }

    fn visit_str<E>(self, tag: &str) -> Result<RelayKind, E>
    where
        E: de::Error,
    {
        match tag {
            "GameData" => Ok(RelayKind::GameData),
            "Signal" => Ok(RelayKind::Signal),
            _ => Err(E::custom("not a relayed message type")),
        }
    }
}

/// Deserialize `T` from a JSON object only.
struct ObjectOnly<T>(PhantomData<T>);

impl<'de, T> DeserializeSeed<'de> for ObjectOnly<T>
where
    T: Deserialize<'de>,
{
    type Value = T;

    fn deserialize<D>(self, deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de, T> Visitor<'de> for ObjectOnly<T>
where
    T: Deserialize<'de>,
{
    type Value = T;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A>(self, map: A) -> Result<T, A::Error>
    where
        A: MapAccess<'de>,
    {
        T::deserialize(de::value::MapAccessDeserializer::new(map))
    }
}

/// The envelope object, read in serde's order for `type` before `data`.
struct Envelope;

impl<'de> Visitor<'de> for Envelope {
    type Value = RawRelayMessage<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a GameData or Signal client message object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        if !matches!(next_relevant_key(&mut map)?, Some(EnvelopeKey::Tag)) {
            return Err(de::Error::custom("the fast path needs `type` first"));
        }
        let kind = map.next_value_seed(RelayKindSeed)?;
        if !matches!(next_relevant_key(&mut map)?, Some(EnvelopeKey::Content)) {
            return Err(de::Error::custom("the fast path needs `data` after `type`"));
        }
        let message = match kind {
            RelayKind::GameData => {
                let fields: GameDataFields<'de> = map.next_value_seed(ObjectOnly(PhantomData))?;
                RawRelayMessage::GameData {
                    data: fields.data,
                    class: fields.class,
                    key: fields.key,
                }
            }
            RelayKind::Signal => {
                let fields: SignalFields<'de> = map.next_value_seed(ObjectOnly(PhantomData))?;
                RawRelayMessage::Signal {
                    to: fields.to,
                    generation: fields.generation,
                    signal: fields.signal,
                }
            }
        };
        if next_relevant_key(&mut map)?.is_some() {
            return Err(de::Error::custom("duplicate `type` or `data`"));
        }
        Ok(message)
    }
}

/// A visitor that checks one payload value and builds no value.
///
/// serde_json's `Value` decode rejects a number out of the f64 range and a
/// lone surrogate escape. This check reads each value through the same
/// `deserialize_any` path, so it rejects the same text. `depth_left` is the
/// number of container levels that are still allowed here. `keys` is one
/// stack of decoded object keys for the whole payload. An object with more
/// than [`INLINE_OBJECT_KEYS`] keys pushes its keys there, checks them for a
/// repeat, and removes them.
struct PayloadCheck<'k, 'de> {
    depth_left: u8,
    keys: &'k mut Vec<Cow<'de, str>>,
}

impl<'de> PayloadCheck<'_, 'de> {
    /// The levels left inside this container. A container counts as a level
    /// also when it is empty, as in the typed parse.
    fn inner_depth<E>(&self) -> Result<u8, E>
    where
        E: de::Error,
    {
        self.depth_left
            .checked_sub(1)
            .ok_or_else(|| E::custom("payload nests too deeply"))
    }

    /// One container level down, with the same key stack.
    fn child<E>(&mut self) -> Result<PayloadCheck<'_, 'de>, E>
    where
        E: de::Error,
    {
        let depth_left = self.inner_depth()?;
        Ok(PayloadCheck {
            depth_left,
            keys: &mut *self.keys,
        })
    }
}

impl<'de> DeserializeSeed<'de> for PayloadCheck<'_, 'de> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for PayloadCheck<'_, 'de> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A>(mut self, mut items: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while items.next_element_seed(self.child()?)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(mut self, mut members: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        // Check the level before the first key: an empty object counts too.
        self.inner_depth::<A::Error>()?;
        // The first keys stay in `inline` and are compared one by one, so a
        // typical payload object allocates nothing. A wider object moves its
        // keys to the shared stack and sorts them at the end.
        let mut inline: [Option<Cow<'de, str>>; INLINE_OBJECT_KEYS] = Default::default();
        let mut inline_len = 0;
        let mut spilled = false;
        let start = self.keys.len();
        while let Some(key) = members.next_key_seed(PayloadKey)? {
            if spilled {
                self.keys.push(key);
            } else if let (seen, [slot, ..]) = inline.split_at_mut(inline_len) {
                if seen.iter().flatten().any(|seen| *seen == key) {
                    return Err(repeated_key());
                }
                *slot = Some(key);
                inline_len = inline_len.saturating_add(1);
            } else {
                self.keys.extend(inline.iter_mut().filter_map(Option::take));
                self.keys.push(key);
                spilled = true;
            }
            members.next_value_seed(self.child()?)?;
        }
        if !spilled {
            return Ok(());
        }
        // The nested objects removed their keys, so the keys from `start`
        // are this object's. Sorting finds a repeat in O(k log k).
        let object_keys = self
            .keys
            .get_mut(start..)
            .ok_or_else(|| de::Error::custom("payload key stack lost its object keys"))?;
        object_keys.sort_unstable();
        let repeated = object_keys
            .windows(2)
            .any(|pair| matches!(pair, [first, second] if first == second));
        self.keys.truncate(start);
        if repeated {
            return Err(repeated_key());
        }
        Ok(())
    }
}

fn repeated_key<E>() -> E
where
    E: de::Error,
{
    E::custom("the payload repeats an object key")
}

/// Check one payload object key and return it decoded. The typed parse
/// refuses every serde_json private key (#1960), so the fast path does too.
struct PayloadKey;

impl<'de> DeserializeSeed<'de> for PayloadKey {
    type Value = Cow<'de, str>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for PayloadKey {
    type Value = Cow<'de, str>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object key")
    }

    /// A key with no escape, borrowed from the payload text.
    fn visit_borrowed_str<E>(self, key: &'de str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        refuse_private_key(key)?;
        Ok(Cow::Borrowed(key))
    }

    /// A key with an escape, decoded into serde_json's scratch buffer.
    fn visit_str<E>(self, key: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        refuse_private_key(key)?;
        Ok(Cow::Owned(key.to_owned()))
    }
}

/// Bench-only access to the fast path for the #1930 SIMD JSON parser
/// bake-off. The `json_parser_bakeoff` benches run the same early decline and
/// the same payload check with other parsers' serde deserializers.
#[cfg(feature = "json-bakeoff")]
#[doc(hidden)]
pub mod bakeoff {
    use serde::de::{DeserializeSeed, Deserializer};

    /// True when [`super::parse_raw_game_data`] declines `text` from its first
    /// key alone.
    pub fn declines_early_game_data(text: &str) -> bool {
        super::declines_early(text, super::GAME_DATA_TAG)
    }

    /// The fast path's payload check, read through `deserializer`. The caller
    /// checks that the input ends after the value.
    pub fn check_payload<'de, D>(deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut keys = Vec::new();
        super::PayloadCheck {
            depth_left: super::PAYLOAD_MAX_DEPTH,
            keys: &mut keys,
        }
        .deserialize(deserializer)
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "raw_relay_tests.rs"]
mod tests;
