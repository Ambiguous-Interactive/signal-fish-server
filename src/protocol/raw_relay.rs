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
//!   the raw-value token (#1960).
//! - A payload object that repeats a key, also when the two spellings differ
//!   only in escapes. The typed `Value` decode keeps the last value, so the
//!   relay sends the key once. Sent as received, the repeated key would make
//!   a client that refuses duplicate keys, such as the Godot client, refuse
//!   the frame.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeStruct, Serializer};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::delivery::DeliveryClass;
use super::messages::deserialize_present_optional;
use super::types::{PlayerId, SessionGeneration};

/// Container levels that a relayed payload can nest.
///
/// serde_json refuses the 128th open container, so a document holds at most
/// 127. The envelope object and the content object use two of them.
const PAYLOAD_MAX_DEPTH: u8 = 125;

/// The prefix of every serde_json private key. With the `raw_value` feature,
/// the `Value` decode reads `$serde_json::private::RawValue` as embedded
/// JSON. Other features (`arbitrary_precision`) read more of these keys
/// specially, so the fast path refuses all of them.
const SERDE_JSON_PRIVATE_KEY_PREFIX: &str = "$serde_json::private::";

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

/// The serde name of serde_json's raw value. serde_json writes a struct with
/// this name, and a field with this name, as the field's text, byte for byte.
/// [`RawValue`] serializes through it, and so does [`RelayPayload`].
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

/// A relayed payload, kept as the JSON text that the client sent (#1929).
///
/// The text is one JSON value with no whitespace around it, which a fast
/// relay parse checked. It serializes exactly as [`RawValue`] does, so every
/// serializer writes the same output for both. It holds `Box<str>` and not
/// `Box<RawValue>` because serde_json makes a `Box<RawValue>` only after a
/// scan of its own, and the #1930 sonic-rs parse checks the text without
/// serde_json.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayPayload(Box<str>);

impl RelayPayload {
    /// The payload text, as the client sent it.
    pub fn get(&self) -> &str {
        &self.0
    }

    /// A payload from `json`, which serde_json checks as one JSON value. It
    /// drops whitespace around the value, as [`RawValue::from_string`] does.
    /// For fixtures and tests; the relay parses use
    /// [`parse_raw_game_data_owned`].
    ///
    /// # Errors
    ///
    /// When `json` is not one JSON value.
    pub fn from_json(json: String) -> Result<Self, serde_json::Error> {
        RawValue::from_string(json).map(|raw| Self::from(&*raw))
    }
}

impl From<&RawValue> for RelayPayload {
    fn from(raw: &RawValue) -> Self {
        Self(raw.get().into())
    }
}

impl fmt::Debug for RelayPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("RelayPayload")
            .field(&format_args!("{}", self.get()))
            .finish()
    }
}

impl Serialize for RelayPayload {
    /// The serialization of [`RawValue`] (serde_json 1.0.157, `raw.rs`).
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut raw = serializer.serialize_struct(RAW_VALUE_TOKEN, 1)?;
        raw.serialize_field(RAW_VALUE_TOKEN, self.get())?;
        raw.end()
    }
}

/// A `GameData` frame that the fast path takes, with its payload owned.
#[derive(Debug, Clone)]
pub struct RawGameData {
    /// The relayed payload.
    pub data: RelayPayload,
    /// The delivery class, if the frame names one.
    pub class: Option<DeliveryClass>,
    /// The coalescing key, if the frame names one.
    pub key: Option<u32>,
}

/// The fast `GameData` parse that the server runs, with the payload owned.
///
/// The default build reads the frame with serde_json
/// ([`parse_raw_game_data`]). With the `relay-sonic` feature, it reads the
/// frame with sonic-rs (#1930): an experiment for measurement, without the
/// differential fuzz parity that #1930 requires before any adoption.
/// `None` means that the caller must parse the frame with `ClientMessage`.
pub fn parse_raw_game_data_owned(text: &str) -> Option<RawGameData> {
    #[cfg(feature = "relay-sonic")]
    {
        sonic::parse_game_data(text)
    }
    #[cfg(not(feature = "relay-sonic"))]
    {
        match parse_raw_game_data(text)? {
            RawRelayMessage::GameData { data, class, key } => Some(RawGameData {
                data: RelayPayload::from(data),
                class,
                key,
            }),
            RawRelayMessage::Signal { .. } => None,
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

/// Check one payload object key and return it decoded. The typed `Value`
/// decode reads the raw-value token key as embedded JSON with its own rules,
/// so the fast path refuses that key, and every other serde_json private key,
/// anywhere.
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

impl PayloadKey {
    fn check<E>(key: &str) -> Result<(), E>
    where
        E: de::Error,
    {
        if key.starts_with(SERDE_JSON_PRIVATE_KEY_PREFIX) {
            return Err(E::custom("the payload uses a serde_json private key"));
        }
        Ok(())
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
        Self::check(key)?;
        Ok(Cow::Borrowed(key))
    }

    /// A key with an escape, decoded into serde_json's scratch buffer.
    fn visit_str<E>(self, key: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Self::check(key)?;
        Ok(Cow::Owned(key.to_owned()))
    }
}

/// The fast `GameData` parse read through sonic-rs (#1930, `relay-sonic`).
///
/// It runs the serde_json fast path's steps with sonic-rs: the same early
/// decline, the same envelope rules and content field rules, and the same
/// payload check. sonic-rs checks the payload syntax while it skips the
/// payload into a `LazyValue`, so it scans the payload twice, where
/// serde_json scans it three times. It takes only `GameData` frames.
#[cfg(feature = "relay-sonic")]
mod sonic {
    use std::marker::PhantomData;

    use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, Visitor};
    use serde::Deserialize;

    use super::{
        declines_early, next_relevant_key, EnvelopeKey, ObjectOnly, PayloadCheck, RawGameData,
        RelayKind, RelayKindSeed, RelayPayload, GAME_DATA_TAG, PAYLOAD_MAX_DEPTH,
    };
    use crate::protocol::delivery::DeliveryClass;
    use crate::protocol::messages::deserialize_present_optional;

    /// The `GameData` content, with the field rules of
    /// `ClientMessage::GameData` and the payload kept as sent.
    #[derive(Deserialize)]
    struct GameDataFields<'a> {
        #[serde(borrow)]
        data: sonic_rs::LazyValue<'a>,
        #[serde(default, deserialize_with = "deserialize_present_optional")]
        class: Option<DeliveryClass>,
        #[serde(default, deserialize_with = "deserialize_present_optional")]
        key: Option<u32>,
    }

    /// The envelope object, as [`super::Envelope`] reads it, for `GameData`
    /// only.
    struct Envelope;

    impl<'de> Visitor<'de> for Envelope {
        type Value = GameDataFields<'de>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a GameData client message object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            if !matches!(next_relevant_key(&mut map)?, Some(EnvelopeKey::Tag)) {
                return Err(de::Error::custom("the fast path needs `type` first"));
            }
            if !matches!(map.next_value_seed(RelayKindSeed)?, RelayKind::GameData) {
                return Err(de::Error::custom(
                    "the sonic-rs fast path takes GameData only",
                ));
            }
            if !matches!(next_relevant_key(&mut map)?, Some(EnvelopeKey::Content)) {
                return Err(de::Error::custom("the fast path needs `data` after `type`"));
            }
            let fields: GameDataFields<'de> = map.next_value_seed(ObjectOnly(PhantomData))?;
            if next_relevant_key(&mut map)?.is_some() {
                return Err(de::Error::custom("duplicate `type` or `data`"));
            }
            Ok(fields)
        }
    }

    /// [`super::parse_raw_game_data_owned`] with sonic-rs.
    pub(super) fn parse_game_data(text: &str) -> Option<RawGameData> {
        if declines_early(text, GAME_DATA_TAG) {
            return None;
        }
        let mut deserializer = sonic_rs::Deserializer::from_str(text);
        let fields = Deserializer::deserialize_map(&mut deserializer, Envelope).ok()?;
        deserializer.end().ok()?;
        let payload = fields.data.as_raw_str();
        let mut keys = Vec::new();
        let mut check = sonic_rs::Deserializer::from_str(payload);
        PayloadCheck {
            depth_left: PAYLOAD_MAX_DEPTH,
            keys: &mut keys,
        }
        .deserialize(&mut check)
        .ok()?;
        check.end().ok()?;
        Some(RawGameData {
            data: RelayPayload(payload.into()),
            class: fields.class,
            key: fields.key,
        })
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::Value;

    use super::*;
    use crate::protocol::ClientMessage;

    /// The object key that serde_json's `Value` decode reads as an embedded
    /// raw value instead of a member (serde_json `raw_value` feature).
    const SERDE_JSON_RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

    const TO: &str = "00000000-0000-4000-8000-000000000001";
    const GENERATION: &str = "00000000-0000-4000-8000-000000000002";

    fn typed(frame: &str) -> Result<ClientMessage, serde_json::Error> {
        serde_json::from_str::<ClientMessage>(frame)
    }

    /// Check that a fast-path result has the meaning of the typed result.
    fn same_meaning(fast: RawRelayMessage<'_>, typed: &ClientMessage) -> Result<(), TestCaseError> {
        let payload: Value = serde_json::from_str(fast.payload().get())
            .map_err(|error| TestCaseError::fail(format!("raw payload must parse: {error}")))?;
        match (fast, typed) {
            (
                RawRelayMessage::GameData { class, key, .. },
                ClientMessage::GameData {
                    data,
                    class: typed_class,
                    key: typed_key,
                },
            ) => {
                prop_assert_eq!(&payload, data);
                prop_assert_eq!(payload.to_string(), data.to_string());
                prop_assert_eq!(class, *typed_class);
                prop_assert_eq!(key, *typed_key);
            }
            (
                RawRelayMessage::Signal { to, generation, .. },
                ClientMessage::Signal {
                    to: typed_to,
                    generation: typed_generation,
                    signal,
                },
            ) => {
                prop_assert_eq!(&payload, signal);
                prop_assert_eq!(payload.to_string(), signal.to_string());
                prop_assert_eq!(to, *typed_to);
                prop_assert_eq!(generation, *typed_generation);
            }
            (fast, typed) => {
                return Err(TestCaseError::fail(format!(
                    "variant mismatch: fast {fast:?}, typed {}",
                    typed.type_name()
                )));
            }
        }
        Ok(())
    }

    fn game_data(payload: &str) -> String {
        format!(r#"{{"type":"GameData","data":{{"data":{payload}}}}}"#)
    }

    fn signal(payload: &str) -> String {
        format!(
            r#"{{"type":"Signal","data":{{"to":"{TO}","generation":"{GENERATION}","signal":{payload}}}}}"#
        )
    }

    /// Frames in the shapes that clients send take the fast path, and the
    /// payload keeps its key order, whitespace, and number spelling.
    #[test]
    fn fast_path_takes_relay_frames_and_keeps_the_payload_text() {
        let cases: &[(String, &str)] = &[
            (game_data(r#"{"b":1, "a":[1.50,2]}"#), r#"{"b":1, "a":[1.50,2]}"#),
            (game_data("null"), "null"),
            (game_data(r#""\u00e9""#), r#""\u00e9""#),
            (
                r#"{"type":"GameData","data":{"key":7,"class":"latest","data":[1e2]}}"#.to_owned(),
                "[1e2]",
            ),
            (
                r#" { "type" : "GameData" , "data" : { "data" : { "x" : 1 } , "class" : "volatile" } } "#
                    .to_owned(),
                r#"{ "x" : 1 }"#,
            ),
            (
                r#"{"type":"Game\u0044ata","data":{"data":1}}"#.to_owned(),
                "1",
            ),
            (
                r#"{"\u0074ype":"GameData","dat\u0061":{"dat\u0061":2}}"#.to_owned(),
                "2",
            ),
            (signal(r#"{"Offer":"v=0"}"#), r#"{"Offer":"v=0"}"#),
            (
                format!(
                    r#"{{"type":"Signal","data":{{"signal":[],"generation":"{GENERATION}","to":"{TO}"}}}}"#
                ),
                "[]",
            ),
        ];
        for (frame, payload) in cases {
            let fast =
                parse_raw_relay(frame).unwrap_or_else(|| panic!("the fast path must take {frame}"));
            assert_eq!(fast.payload().get(), *payload, "payload text of {frame}");
            let typed = typed(frame).expect("the typed parse accepts the frame");
            same_meaning(fast, &typed).expect("same meaning");
        }
    }

    /// The escaped test inputs keep their backslashes, so they test escapes
    /// and not the characters that the escapes stand for.
    #[test]
    fn escaped_test_inputs_keep_their_backslashes() {
        let tag = Tag::GameDataEscaped.text();
        assert!(tag.contains('\\'), "{tag} must keep its escape");
        assert!(
            include_str!("raw_relay.rs").is_ascii(),
            "this file must stay ASCII, so escapes cannot turn into characters"
        );
    }

    /// Unknown keys are skipped without the payload checks, as serde does
    /// when `type` comes first, even when they hold serde_json private keys.
    /// The fast path takes these frames too.
    #[test]
    fn fast_path_skips_unknown_keys_like_the_typed_parse() {
        let frames = [
            r#"{"x":1e400,"type":"GameData","y":"\ud800","data":{"data":1,"z":1e400},"w":[[[]]]}"#,
            r#"{"type":"GameData","data":{"q":"\udc00","data":{"a":1},"key":1,"class":"latest"}}"#,
            r#"{"type":"GameData","data":{"data":1},"meta":{"$serde_json::private::RawValue":"[2]"}}"#,
            r#"{"type":"GameData","data":{"data":1,"q":{"$serde_json::private::Number":"x"}}}"#,
        ];
        for frame in frames {
            let typed = typed(frame).expect("the typed parse skips unknown keys");
            let fast =
                parse_raw_relay(frame).unwrap_or_else(|| panic!("the fast path must take {frame}"));
            same_meaning(fast, &typed).expect("same meaning");
        }
    }

    /// The fast path leaves these frames to the typed parse. The second
    /// value records whether the typed parse accepts the frame.
    /// The early decline refuses only frames that the envelope parse also
    /// refuses, and it judges every frame it cannot read as plain bytes
    /// with the envelope parse.
    #[test]
    fn early_decline_refuses_only_frames_the_envelope_parse_refuses() {
        let declined = [
            "",
            "  ",
            r#"["GameData",{"data":1}]"#,
            r#""GameData""#,
            r#"{"data":{"data":1},"type":"GameData"}"#,
            " \t{\r\n \"data\" : {\"data\":1}, \"type\":\"GameData\"}",
            r#"{"type":"LeaveRoom"}"#,
            r#"{"type":"Authenticate","data":{}}"#,
            r#"{"type":"signal","data":{"to":1}}"#,
            r#"{"type":"GameDataX","data":{"data":1}}"#,
            r#"{"type":"Game","data":{"data":1}}"#,
            r#"{"type":"","data":{"data":1}}"#,
            r#"{"type":{"GameData":null},"data":{"data":1}}"#,
            r#"{"type":1,"data":{"data":1}}"#,
            r#"{"type" "GameData","data":{"data":1}}"#,
            r#"{"type""#,
        ];
        for frame in declined {
            assert!(
                declines_early(frame, RELAY_TAGS),
                "{frame:?} must decline early"
            );
            assert!(
                parse_envelope(frame).is_none(),
                "the envelope parse takes {frame:?}"
            );
        }
        let judged_by_the_envelope_parse = [
            (r#"{"type":"GameData","data":{"data":1}}"#, true),
            (" {\n \"type\" :\t\"Signal\" ,\"data\":{\"to\":\"00000000-0000-4000-8000-000000000001\",\"generation\":\"00000000-0000-4000-8000-000000000002\",\"signal\":1}}", true),
            (r#"{"type":"Game\u0044ata","data":{"data":1}}"#, true),
            (r#"{"\u0074ype":"GameData","data":{"data":1}}"#, true),
            (r#"{"x":1,"type":"GameData","data":{"data":1}}"#, true),
            (r#"{"\u0074ype":"LeaveRoom"}"#, false),
            (r#"{"x":1,"type":"LeaveRoom"}"#, false),
            (r#"{"type":"GameData"#, false),
            ("{}", false),
        ];
        let escaped = judged_by_the_envelope_parse
            .iter()
            .filter(|(frame, _)| frame.contains("\\u00"))
            .count();
        assert_eq!(
            escaped, 3,
            "the escaped keys and tags must keep their backslashes"
        );
        for (frame, taken) in judged_by_the_envelope_parse {
            assert!(
                !declines_early(frame, RELAY_TAGS),
                "{frame:?} must reach the envelope parse"
            );
            assert_eq!(
                parse_raw_relay(frame).is_some(),
                taken,
                "fast-path result for {frame:?}"
            );
        }
    }

    /// The fast path declines a payload object that repeats a key, also
    /// when one copy is escaped, at any depth; the typed parse then keeps the
    /// last value. A key may still appear once in each of several objects.
    #[test]
    fn payloads_that_repeat_an_object_key_take_the_typed_parse() {
        let repeated = [
            "{\"a\":1,\"a\":2}",
            "{\"a\":1,\"\\u0061\":2}",
            "{\"x\":{\"b\":1,\"c\":2,\"b\":3}}",
            "[1,{\"a\":[],\"a\":{}}]",
            "{\"\":1,\"\":1}",
        ];
        assert!(repeated.iter().any(|payload| payload.contains("\\u0061")));
        for payload in repeated {
            let frame = format!(r#"{{"type":"GameData","data":{{"data":{payload}}}}}"#);
            assert!(
                parse_raw_relay(&frame).is_none(),
                "fast path took {payload}"
            );
            assert!(typed(&frame).is_ok(), "typed parse refused {payload}");
            assert!(repeats_a_key(payload), "the test reading missed {payload}");
        }
        let distinct = [
            "{\"a\":{\"a\":1}}",
            "[{\"a\":1},{\"a\":2}]",
            "{\"a\":1,\"b\":{\"a\":2,\"b\":3},\"c\":[{\"a\":4}]}",
            "{\"a\":1,\"A\":2,\"\\u0061b\":3}",
        ];
        for payload in distinct {
            let frame = format!(r#"{{"type":"GameData","data":{{"data":{payload}}}}}"#);
            assert_eq!(
                parse_raw_relay(&frame).map(|message| message.payload().get()),
                Some(payload),
                "fast path refused {payload}"
            );
            assert!(
                !repeats_a_key(payload),
                "the test reading flagged {payload}"
            );
        }
    }

    /// The key check gives the same result for objects of 0 to 20 keys, on
    /// both sides of the inline limit: no repeat, or one repeated pair at
    /// any two positions. A nested object can use the keys of its parent.
    #[test]
    fn wide_payload_objects_are_checked_for_repeated_keys() {
        fn object(keys: &[String]) -> String {
            let members: Vec<String> = keys
                .iter()
                .map(|key| format!(r#""{key}":{{"{key}":1,"inner":[{{"{key}":2}}]}}"#))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        fn fast_takes(payload: &str) -> bool {
            let frame = format!(r#"{{"type":"GameData","data":{{"data":{payload}}}}}"#);
            assert!(typed(&frame).is_ok(), "typed parse refused {payload}");
            parse_raw_relay(&frame).is_some()
        }
        const { assert!(2 * INLINE_OBJECT_KEYS < 20) };
        for len in 0..=20usize {
            let keys: Vec<String> = (0..len).map(|index| format!("k{index}")).collect();
            let payload = object(&keys);
            assert!(
                fast_takes(&payload),
                "fast path refused {len} distinct keys"
            );
            assert!(!repeats_a_key(&payload));
            for first in 0..len {
                for second in first + 1..len {
                    let mut keys = keys.clone();
                    let repeat = keys.get(first).cloned().expect("first is in range");
                    *keys.get_mut(second).expect("second is in range") = repeat;
                    let payload = object(&keys);
                    assert!(
                        !fast_takes(&payload),
                        "fast path took a repeat of {first} at {second} in {len} keys"
                    );
                    assert!(repeats_a_key(&payload));
                }
            }
        }
        // Wide objects inside a wide object, with the same keys at each level.
        for len in [INLINE_OBJECT_KEYS + 1, 20] {
            let keys: Vec<String> = (0..len).map(|index| format!("k{index}")).collect();
            let inner = object(&keys);
            let members: Vec<String> = keys
                .iter()
                .map(|key| format!(r#""{key}":{inner}"#))
                .collect();
            let payload = format!("{{{}}}", members.join(","));
            assert!(
                fast_takes(&payload),
                "fast path refused nested wide objects of {len} keys"
            );
        }
    }

    /// The `GameData`-only parse declines a `Signal` frame with a plain tag
    /// before it reads the payload, and takes the same `GameData` frames as
    /// `parse_raw_relay`.
    #[test]
    fn game_data_parse_declines_signal_frames_early() {
        let signal = " {\n \"type\" :\t\"Signal\" ,\"data\":{\"to\":\"00000000-0000-4000-8000-000000000001\",\"generation\":\"00000000-0000-4000-8000-000000000002\",\"signal\":1}}";
        assert!(parse_raw_relay(signal).is_some());
        assert!(declines_early(signal, GAME_DATA_TAG));
        assert!(parse_raw_game_data(signal).is_none());
        let escaped_signal = signal.replacen("Signal", "Sign\\u0061l", 1);
        assert!(!declines_early(&escaped_signal, GAME_DATA_TAG));
        assert!(matches!(
            parse_raw_relay(&escaped_signal),
            Some(RawRelayMessage::Signal { .. })
        ));
        assert!(parse_raw_game_data(&escaped_signal).is_none());
        let game_data = r#"{"type":"GameData","data":{"data":{"b": 1.50,"a":2}}}"#;
        assert!(!declines_early(game_data, GAME_DATA_TAG));
        assert_eq!(
            parse_raw_game_data(game_data).map(|message| message.payload().get()),
            Some(r#"{"b": 1.50,"a":2}"#)
        );
    }

    #[test]
    fn fast_path_leaves_other_shapes_to_the_typed_parse() {
        let token_payload = format!(r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]"}}"#);
        let late_token_payload = format!(r#"{{"a":1,"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]"}}"#);
        let cases: &[(String, bool)] = &[
            // `data` first: serde buffers the content and checks more.
            (r#"{"data":{"data":1},"type":"GameData"}"#.to_owned(), true),
            (r#"["GameData",{"data":1}]"#.to_owned(), true),
            (
                r#"{"type":{"GameData":null},"data":{"data":1}}"#.to_owned(),
                true,
            ),
            (r#"{"type":"LeaveRoom"}"#.to_owned(), true),
            (
                r#"{"type":"AuthorityRequest","data":{"become_authority":true}}"#.to_owned(),
                true,
            ),
            // The typed parse reads the token's string as embedded JSON.
            (game_data(&token_payload), true),
            (game_data(&late_token_payload), true),
            (game_data(r#"{"$serde_json::private::Number":"1"}"#), true),
            // Rejected by the typed parse too.
            (
                game_data(&format!(
                    r#"{{"x":{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"1e400"}}}}"#
                )),
                false,
            ),
            (
                game_data(&format!(
                    r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]","a":2}}"#
                )),
                false,
            ),
            (game_data("1e400"), false),
            (game_data(r#"[-1e400]"#), false),
            (game_data(r#""\ud800""#), false),
            (game_data(r#"{"\udc00":1}"#), false),
            (signal(r#"{"Offer":"\ud83d"}"#), false),
            (game_data("1") + "x", false),
            (
                r#"{"type":"GameData","data":{"data":1},"data":{"data":2}}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","data":{"data":1},"type":"GameData"}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","type":"GameData","data":{"data":1}}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","data":{"data":1,"data":2}}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","data":{"data":1,"class":null}}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","data":{"data":1,"key":-1}}"#.to_owned(),
                false,
            ),
            (
                r#"{"type":"GameData","data":{"class":"latest"}}"#.to_owned(),
                false,
            ),
            (r#"{"type":"GameData","data":[1]}"#.to_owned(), false),
            (r#"{"type":"GameData","data":null}"#.to_owned(), false),
            (r#"{"type":"GameData"}"#.to_owned(), false),
            (r#"{"type":"gamedata","data":{"data":1}}"#.to_owned(), false),
            (signal("1").replace(TO, "not-a-uuid"), false),
            (
                format!(r#"{{"type":"Signal","data":["{TO}","{GENERATION}",{{"Offer":"x"}}]}}"#),
                false,
            ),
            (signal("1").replace(r#""Signal""#, r#""signal""#), false),
        ];
        for (frame, typed_accepts) in cases {
            assert!(
                parse_raw_relay(frame).is_none(),
                "the fast path must leave {frame} to the typed parse"
            );
            assert_eq!(
                typed(frame).is_ok(),
                *typed_accepts,
                "typed parse result for {frame}"
            );
        }
    }

    /// The typed `Value` decode reads the raw-value token key as embedded
    /// JSON. This pins that behavior and the token text, which the fast path
    /// refuses.
    #[test]
    fn serde_json_value_decode_reads_the_raw_value_token() {
        let embedded = format!(r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]"}}"#);
        let value: Value = serde_json::from_str(&embedded).expect("token object decodes");
        assert_eq!(value, serde_json::json!([1]));
    }

    fn nested(kind: char, depth: usize) -> String {
        nested_around(kind, depth, "0")
    }

    /// `depth` levels of arrays or objects around `leaf`.
    fn nested_around(kind: char, depth: usize, leaf: &str) -> String {
        let (open, close) = match kind {
            '[' => ("[", "]"),
            _ => (r#"{"a":"#, "}"),
        };
        format!("{}{leaf}{}", open.repeat(depth), close.repeat(depth))
    }

    /// The payload depth limit is the typed parse's limit: 125 levels inside
    /// the envelope and content objects. An empty array or object counts as
    /// a level, also at the innermost position.
    #[test]
    fn payload_depth_limit_matches_the_typed_parse() {
        for depth in 120..=130 {
            for kind in ['[', '{'] {
                for (leaf, leaf_levels) in [("0", 0), ("[]", 1), ("{}", 1)] {
                    let payload = nested_around(kind, depth, leaf);
                    for frame in [game_data(&payload), signal(&payload)] {
                        let typed_accepts = typed(&frame).is_ok();
                        assert_eq!(
                            typed_accepts,
                            depth + leaf_levels <= usize::from(PAYLOAD_MAX_DEPTH),
                            "typed depth limit at {depth} {kind} around {leaf}"
                        );
                        assert_eq!(
                            parse_raw_relay(&frame).is_some(),
                            typed_accepts,
                            "fast path at depth {depth} {kind} around {leaf}"
                        );
                    }
                }
            }
        }
    }

    fn whitespace() -> impl Strategy<Value = &'static str> {
        prop_oneof![Just(""), Just(" "), Just("\n"), Just("\t "), Just("\r\n")]
    }

    fn json_leaf() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => prop_oneof![
                Just("null".to_owned()),
                Just("true".to_owned()),
                Just("false".to_owned()),
                any::<i64>().prop_map(|value| value.to_string()),
                any::<u64>().prop_map(|value| value.to_string()),
                any::<f64>()
                    .prop_filter("finite", |value| value.is_finite())
                    .prop_map(|value| format!("{value:e}")),
                "[a-z]{0,6}".prop_map(|text| format!(r#""{text}""#)),
            ],
            1 => prop_oneof![
                Just("1e400".to_owned()),
                Just("-1e400".to_owned()),
                Just("1e-400".to_owned()),
                Just("-0".to_owned()),
                Just("1E+2".to_owned()),
                Just("0.50".to_owned()),
                Just("18446744073709551616".to_owned()),
                Just("123456789012345678901234567890".to_owned()),
                Just(r#""\ud800""#.to_owned()),
                Just(r#""\udc00\ud800""#.to_owned()),
                Just(r#""\ud83d\ude00""#.to_owned()),
                Just(r#""\u0000\n\"\\\/""#.to_owned()),
                Just(format!(r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]"}}"#)),
                Just(format!(r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"1e400"}}"#)),
                Just(format!(r#"{{"{SERDE_JSON_RAW_VALUE_TOKEN}":"[1]","a":2}}"#)),
                (118usize..=128).prop_map(|depth| nested('[', depth)),
                (118usize..=128).prop_map(|depth| nested('{', depth)),
                (118usize..=128).prop_map(|depth| nested_around('[', depth, "{}")),
                (118usize..=128).prop_map(|depth| nested_around('{', depth, "[]")),
            ],
        ]
    }

    /// True when some object in `text` repeats a key after escape decoding.
    /// It is a second reading, apart from `PayloadCheck`, for the property
    /// test. Text that serde_json refuses counts as no repeat.
    fn repeats_a_key(text: &str) -> bool {
        struct Repeats(bool);

        impl<'de> Deserialize<'de> for Repeats {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                deserializer.deserialize_any(RepeatsVisitor)
            }
        }

        struct RepeatsVisitor;

        impl<'de> Visitor<'de> for RepeatsVisitor {
            type Value = Repeats;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _value: bool) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_i64<E>(self, _value: i64) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_u64<E>(self, _value: u64) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_f64<E>(self, _value: f64) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_str<E>(self, _value: &str) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_unit<E>(self) -> Result<Repeats, E> {
                Ok(Repeats(false))
            }

            fn visit_seq<A>(self, mut items: A) -> Result<Repeats, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut repeats = false;
                while let Some(Repeats(item)) = items.next_element()? {
                    repeats |= item;
                }
                Ok(Repeats(repeats))
            }

            fn visit_map<A>(self, mut members: A) -> Result<Repeats, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut seen = std::collections::BTreeSet::new();
                let mut repeats = false;
                while let Some(key) = members.next_key::<String>()? {
                    repeats |= !seen.insert(key);
                    let Repeats(value) = members.next_value()?;
                    repeats |= value;
                }
                Ok(Repeats(repeats))
            }
        }

        serde_json::from_str::<Repeats>(text).is_ok_and(|Repeats(repeats)| repeats)
    }

    fn json_text() -> impl Strategy<Value = String> {
        json_leaf().prop_recursive(3, 24, 4, |inner| {
            let keys = prop_oneof![
                Just(r#""a""#),
                Just(r#""b""#),
                Just(r#""\u0061""#),
                Just(r#""\ud800""#),
                Just(r#""""#),
            ];
            prop_oneof![
                proptest::collection::vec((whitespace(), inner.clone()), 0..4).prop_map(|items| {
                    let items: Vec<String> = items
                        .into_iter()
                        .map(|(space, item)| format!("{space}{item}{space}"))
                        .collect();
                    format!("[{}]", items.join(","))
                }),
                proptest::collection::vec((whitespace(), keys, inner), 0..4).prop_map(|members| {
                    let members: Vec<String> = members
                        .into_iter()
                        .map(|(space, key, value)| format!("{space}{key}{space}:{value}"))
                        .collect();
                    format!("{{{}}}", members.join(","))
                }),
            ]
        })
    }

    fn object(members: Vec<(String, String)>, space: &str) -> String {
        let members: Vec<String> = members
            .into_iter()
            .map(|(key, value)| format!("{space}\"{key}\"{space}:{space}{value}{space}"))
            .collect();
        format!("{{{}}}", members.join(","))
    }

    #[derive(Debug, Clone, Copy)]
    enum Tag {
        GameData,
        GameDataEscaped,
        Signal,
        SignalLowercase,
        LeaveRoom,
        ObjectForm,
    }

    impl Tag {
        fn text(self) -> &'static str {
            match self {
                Self::GameData => r#""GameData""#,
                Self::GameDataEscaped => r#""Game\u0044ata""#,
                Self::Signal => r#""Signal""#,
                Self::SignalLowercase => r#""signal""#,
                Self::LeaveRoom => r#""LeaveRoom""#,
                Self::ObjectForm => r#"{"GameData":null}"#,
            }
        }

        fn is_relay_string(self) -> bool {
            matches!(self, Self::GameData | Self::GameDataEscaped | Self::Signal)
        }
    }

    /// An optional member. The first form is valid; it comes in about half
    /// of the present members.
    fn optional_member(
        name: &'static str,
        presence: f64,
        forms: &'static [&'static str],
    ) -> impl Strategy<Value = Vec<(String, String)>> {
        let form = prop_oneof![
            Just(forms.first().copied().unwrap_or("null")),
            proptest::sample::select(forms),
        ];
        proptest::option::weighted(presence, form).prop_map(move |form| {
            form.map(|form| (name.to_owned(), form.to_owned()))
                .into_iter()
                .collect()
        })
    }

    /// Content members for either relay variant, in a random order, with
    /// unknown members, optional duplicates, and a missing payload at times.
    /// The flag is true when the relay payload has a serde_json private key
    /// or repeats an object key: the fast path declines both by design.
    fn content_members() -> impl Strategy<Value = (Vec<(String, String)>, bool)> {
        let payload = proptest::option::weighted(0.95, json_text())
            .prop_map(|payload| payload.into_iter().collect::<Vec<_>>());
        (
            payload,
            optional_member(
                "class",
                0.5,
                &[
                    r#""reliable""#,
                    r#""latest""#,
                    r#""volatile""#,
                    "null",
                    r#""bogus""#,
                    "1",
                ],
            ),
            optional_member(
                "key",
                0.5,
                &[
                    "0",
                    "4294967295",
                    "4294967296",
                    "-1",
                    "null",
                    r#""7""#,
                    "1.5",
                ],
            ),
            optional_member(
                "to",
                0.9,
                &[
                    r#""00000000-0000-4000-8000-000000000001""#,
                    r#""00000000000040008000000000000001""#,
                    r#""not-a-uuid""#,
                    "null",
                ],
            ),
            optional_member(
                "generation",
                0.9,
                &[r#""00000000-0000-4000-8000-000000000002""#, "2"],
            ),
            proptest::collection::vec(json_text(), 0..2),
            proptest::bool::weighted(0.05),
        )
            .prop_flat_map(
                |(payload, class, key, to, generation, unknown, duplicate)| {
                    let payload_private = payload.iter().any(|text| {
                        text.contains(SERDE_JSON_PRIVATE_KEY_PREFIX) || repeats_a_key(text)
                    });
                    let mut members: Vec<(String, String)> = Vec::new();
                    for text in payload {
                        members.push(("data".to_owned(), text.clone()));
                        members.push(("signal".to_owned(), text));
                    }
                    members.extend(class);
                    members.extend(key);
                    members.extend(to);
                    members.extend(generation);
                    for (index, text) in unknown.into_iter().enumerate() {
                        members.push((format!("unknown{index}"), text));
                    }
                    if duplicate {
                        if let Some(first) = members.first().cloned() {
                            members.push(first);
                        }
                    }
                    (Just(members).prop_shuffle(), Just(payload_private))
                },
            )
    }

    #[derive(Debug, Clone)]
    struct Frame {
        text: String,
        /// The fast path must accept exactly what the typed parse accepts.
        complete: bool,
    }

    fn frames() -> impl Strategy<Value = Frame> {
        (
            proptest::sample::select(
                &[
                    Tag::GameData,
                    Tag::GameData,
                    Tag::GameData,
                    Tag::GameDataEscaped,
                    Tag::Signal,
                    Tag::Signal,
                    Tag::SignalLowercase,
                    Tag::LeaveRoom,
                    Tag::ObjectForm,
                ][..],
            ),
            content_members(),
            proptest::bool::weighted(0.85),
            proptest::bool::weighted(0.05),
            proptest::bool::weighted(0.05),
            proptest::collection::vec((0usize..3, json_text()), 0..2),
            whitespace(),
        )
            .prop_map(
                |(
                    tag,
                    (members, payload_private),
                    type_first,
                    content_array,
                    duplicate,
                    extra,
                    space,
                )| {
                    let content = if content_array {
                        let values: Vec<String> =
                            members.iter().map(|(_, value)| value.clone()).collect();
                        format!("[{}]", values.join(","))
                    } else {
                        object(members, space)
                    };
                    let mut keys = if type_first {
                        vec![
                            ("type".to_owned(), tag.text().to_owned()),
                            ("data".to_owned(), content),
                        ]
                    } else {
                        vec![
                            ("data".to_owned(), content),
                            ("type".to_owned(), tag.text().to_owned()),
                        ]
                    };
                    for (index, (position, value)) in extra.into_iter().enumerate() {
                        keys.insert(position.min(keys.len()), (format!("extra{index}"), value));
                    }
                    if duplicate {
                        let first = keys.first().cloned();
                        keys.extend(first);
                    }
                    let text = format!("{space}{}{space}", object(keys, space));
                    let complete = type_first && tag.is_relay_string() && !payload_private;
                    Frame { text, complete }
                },
            )
    }

    /// [`RelayPayload`] serializes as [`RawValue`] does, with serde_json and
    /// with MessagePack.
    #[test]
    fn relay_payload_serializes_like_raw_value() {
        for text in [
            r#"{"b":1, "a":[1.50,2]}"#,
            "null",
            r#""\u00e9""#,
            "[1e2]",
            "-0",
        ] {
            let raw = RawValue::from_string(text.to_owned()).expect("valid raw value");
            let payload = RelayPayload::from_json(text.to_owned()).expect("valid payload");
            assert_eq!(payload.get(), text);
            assert_eq!(
                serde_json::to_string(&payload).expect("payload encodes"),
                serde_json::to_string(&raw).expect("raw value encodes"),
            );
            assert_eq!(
                serde_json::to_string(&payload).expect("payload encodes"),
                text
            );
            assert_eq!(
                rmp_serde::to_vec_named(&payload).expect("payload encodes"),
                rmp_serde::to_vec_named(&raw).expect("raw value encodes"),
            );
        }
        assert_eq!(
            RelayPayload::from_json(" [1] ".to_owned())
                .expect("valid payload")
                .get(),
            "[1]"
        );
        assert!(RelayPayload::from_json("[1".to_owned()).is_err());
        assert!(RelayPayload::from_json("1 2".to_owned()).is_err());
    }

    /// The owned `GameData` parse that the default build runs: the payload
    /// text, the class, and the key.
    #[cfg(feature = "relay-sonic")]
    fn serde_json_game_data(text: &str) -> Option<(String, Option<DeliveryClass>, Option<u32>)> {
        match parse_raw_game_data(text)? {
            RawRelayMessage::GameData { data, class, key } => {
                Some((data.get().to_owned(), class, key))
            }
            RawRelayMessage::Signal { .. } => None,
        }
    }

    /// The same parse with the `relay-sonic` feature.
    #[cfg(feature = "relay-sonic")]
    fn sonic_game_data(text: &str) -> Option<(String, Option<DeliveryClass>, Option<u32>)> {
        sonic::parse_game_data(text)
            .map(|message| (message.data.get().to_owned(), message.class, message.key))
    }

    /// The owned parse keeps what the borrowed parse reads.
    #[test]
    fn owned_game_data_parse_keeps_the_payload_class_and_key() {
        let frame = r#"{"type":"GameData","data":{"key":7,"class":"latest","data":{ "x" : 1 }}}"#;
        let owned = parse_raw_game_data_owned(frame).expect("the fast path takes the frame");
        assert_eq!(owned.data.get(), r#"{ "x" : 1 }"#);
        assert_eq!(owned.class, Some(DeliveryClass::Latest));
        assert_eq!(owned.key, Some(7));
        assert!(parse_raw_game_data_owned(&signal("{}")).is_none());
    }

    /// Frames at the edges of the fast path's rules. The sonic-rs parse must
    /// take the frames that the serde_json parse takes, with the same payload
    /// text, class, and key, and decline the others.
    #[cfg(feature = "relay-sonic")]
    #[test]
    fn sonic_parse_matches_the_serde_json_parse_on_edge_frames() {
        let mut frames = vec![
            game_data(r#"{"b":1, "a":[1.50,2]}"#),
            game_data("null"),
            game_data(r#""\u00e9""#),
            game_data("1e400"),
            game_data("-1e400"),
            game_data("1e-400"),
            game_data("18446744073709551616"),
            game_data(r#""\ud800""#),
            game_data(r#""\udc00x""#),
            game_data(r#""\ud83d\ude00""#),
            game_data(r#"{"a":1,"a":2}"#),
            game_data(r#"{"a":1,"\u0061":2}"#),
            game_data(r#"{"$serde_json::private::RawValue":"[1]"}"#),
            game_data(r#"{"$serde_json::private::Number":"1"}"#),
            game_data("[1,]"),
            game_data("01"),
            game_data(r#""a\x""#),
            game_data("NaN"),
            game_data(&nested('[', 125)),
            game_data(&nested('[', 126)),
            game_data(&nested('{', 125)),
            game_data(&nested('{', 126)),
            r#"{"type":"GameData","data":{"key":7,"class":"latest","data":[1e2]}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"class":null}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"key":null}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"key":4294967296}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"key":-1}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"class":"loud"}}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1,"data":2}}"#.to_owned(),
            r#"{"type":"GameData","data":{"class":"latest"}}"#.to_owned(),
            r#"{"type":"GameData","data":[1]}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1},"type":"GameData"}"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1}} x"#.to_owned(),
            r#"{"type":"GameData","data":{"data":1}"#.to_owned(),
            r#"{"data":{"data":1},"type":"GameData"}"#.to_owned(),
            r#"{"type":"Game\u0044ata","data":{"data":1}}"#.to_owned(),
            r#"{"\u0074ype":"GameData","dat\u0061":{"dat\u0061":2}}"#.to_owned(),
            r#" { "type" : "GameData" , "data" : { "data" : { "x" : 1 } , "class" : "volatile" } } "#
                .to_owned(),
            r#"{"x":1e400,"type":"GameData","y":"\ud800","data":{"data":1,"z":1e400},"w":[[[]]]}"#
                .to_owned(),
            r#"{"type":"GameData","data":{"q":"\udc00","data":{"a":1},"key":1,"class":"latest"}}"#
                .to_owned(),
            r#"{"type":"Signal","data":{"data":1}}"#.to_owned(),
            r#"{"type":"Sign\u0061l","data":{"data":1}}"#.to_owned(),
            r#"{"type":1,"data":{"data":1}}"#.to_owned(),
            "[]".to_owned(),
            String::new(),
            signal(r#"{"Offer":"v=0"}"#),
        ];
        let wide: Vec<String> = (0..12)
            .map(|index| format!(r#""k{index}":{index}"#))
            .collect();
        frames.push(game_data(&format!("{{{}}}", wide.join(","))));
        frames.push(game_data(&format!("{{{},\"k3\":0}}", wide.join(","))));
        let mut differences = Vec::new();
        for frame in &frames {
            let expected = serde_json_game_data(frame);
            let found = sonic_game_data(frame);
            if found != expected {
                differences.push(format!(
                    "{frame}: serde_json {expected:?}, sonic-rs {found:?}"
                ));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// The sonic-rs parse takes the frames that the serde_json parse takes,
        /// with the same payload text, class, and key.
        #[cfg(feature = "relay-sonic")]
        #[test]
        #[cfg_attr(miri, ignore)]
        fn sonic_parse_matches_the_serde_json_parse(frame in frames()) {
            prop_assert_eq!(sonic_game_data(&frame.text), serde_json_game_data(&frame.text));
        }

        /// Each fast-path result has the typed parse's meaning. For a frame
        /// with `type` first, a string relay tag, object content, and no
        /// raw-value token, the fast path accepts exactly what the typed
        /// parse accepts.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn fast_path_matches_the_typed_parse(frame in frames()) {
            if declines_early(&frame.text, RELAY_TAGS) {
                prop_assert!(
                    parse_envelope(&frame.text).is_none(),
                    "the early decline refused a frame that the envelope parse takes"
                );
            }
            if declines_early(&frame.text, GAME_DATA_TAG) {
                prop_assert!(
                    !matches!(parse_envelope(&frame.text), Some(RawRelayMessage::GameData { .. })),
                    "the GameData early decline refused a GameData frame"
                );
            }
            let typed = typed(&frame.text);
            let fast = parse_raw_relay(&frame.text);
            prop_assert_eq!(
                parse_raw_game_data(&frame.text).map(|message| message.payload().get()),
                fast.as_ref()
                    .filter(|message| matches!(message, RawRelayMessage::GameData { .. }))
                    .map(|message| message.payload().get())
            );
            if let Some(fast) = fast {
                let typed = typed.as_ref().map_err(|error| {
                    TestCaseError::fail(format!("typed parse refused a fast-path frame: {error}"))
                })?;
                same_meaning(fast, typed)?;
            } else if frame.complete {
                prop_assert!(typed.is_err(), "the fast path refused a typed frame");
            }
        }
    }
}
