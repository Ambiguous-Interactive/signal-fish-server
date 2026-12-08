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

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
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
    if declines_early(text) {
        return None;
    }
    parse_envelope(text)
}

/// True when the envelope parse would decline the frame, as judged from its
/// first key alone: the frame is not an object, its first key is `data`, or
/// its first key is `type` with a value that is not a relay tag.
///
/// A declined envelope parse builds a serde_json error, which cost 75-120 ns
/// and four allocations per frame (#1929 part 2). This check builds nothing.
/// It returns false for every frame that it cannot judge from plain bytes,
/// such as an escaped key or tag; the envelope parse then decides.
fn declines_early(text: &str) -> bool {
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
            !matches!(tag.get(..end), Some(b"GameData" | b"Signal"))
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
    let mut deserializer = serde_json::Deserializer::from_str(payload.get());
    PayloadCheck {
        depth_left: PAYLOAD_MAX_DEPTH,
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

/// A visitor that checks one payload value and builds nothing.
///
/// serde_json's `Value` decode rejects a number out of the f64 range and a
/// lone surrogate escape. This check reads each value through the same
/// `deserialize_any` path, so it rejects the same text. `depth_left` is the
/// number of container levels that are still allowed here.
#[derive(Clone, Copy)]
struct PayloadCheck {
    depth_left: u8,
}

impl PayloadCheck {
    fn enter<E>(self) -> Result<Self, E>
    where
        E: de::Error,
    {
        self.depth_left
            .checked_sub(1)
            .map(|depth_left| Self { depth_left })
            .ok_or_else(|| E::custom("payload nests too deeply"))
    }
}

impl<'de> DeserializeSeed<'de> for PayloadCheck {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for PayloadCheck {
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

    fn visit_seq<A>(self, mut items: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        let item = self.enter()?;
        while items.next_element_seed(item)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut members: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let value = self.enter()?;
        while members.next_key_seed(PayloadKey)?.is_some() {
            members.next_value_seed(value)?;
        }
        Ok(())
    }
}

/// Check one payload object key. The typed `Value` decode reads the
/// raw-value token key as embedded JSON with its own rules, so the fast path
/// refuses that key, and every other serde_json private key, anywhere.
struct PayloadKey;

impl<'de> DeserializeSeed<'de> for PayloadKey {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for PayloadKey {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object key")
    }

    fn visit_str<E>(self, key: &str) -> Result<(), E>
    where
        E: de::Error,
    {
        if key.starts_with(SERDE_JSON_PRIVATE_KEY_PREFIX) {
            return Err(E::custom("the payload uses a serde_json private key"));
        }
        Ok(())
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
            assert!(declines_early(frame), "{frame:?} must decline early");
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
                !declines_early(frame),
                "{frame:?} must reach the envelope parse"
            );
            assert_eq!(
                parse_raw_relay(frame).is_some(),
                taken,
                "fast-path result for {frame:?}"
            );
        }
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
        let (open, close) = match kind {
            '[' => ("[", "]"),
            _ => (r#"{"a":"#, "}"),
        };
        format!("{}0{}", open.repeat(depth), close.repeat(depth))
    }

    /// The payload depth limit is the typed parse's limit: 125 levels inside
    /// the envelope and content objects.
    #[test]
    fn payload_depth_limit_matches_the_typed_parse() {
        for depth in 120..=130 {
            for kind in ['[', '{'] {
                let payload = nested(kind, depth);
                for frame in [game_data(&payload), signal(&payload)] {
                    let typed_accepts = typed(&frame).is_ok();
                    assert_eq!(
                        typed_accepts,
                        depth <= usize::from(PAYLOAD_MAX_DEPTH),
                        "typed depth limit at {depth} {kind}"
                    );
                    assert_eq!(
                        parse_raw_relay(&frame).is_some(),
                        typed_accepts,
                        "fast path at depth {depth} {kind}"
                    );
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
            ],
        ]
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
    /// The flag is true when the relay payload has a serde_json private key.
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
                    let payload_private = payload
                        .iter()
                        .any(|text| text.contains(SERDE_JSON_PRIVATE_KEY_PREFIX));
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

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// Each fast-path result has the typed parse's meaning. For a frame
        /// with `type` first, a string relay tag, object content, and no
        /// raw-value token, the fast path accepts exactly what the typed
        /// parse accepts.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn fast_path_matches_the_typed_parse(frame in frames()) {
            if declines_early(&frame.text) {
                prop_assert!(
                    parse_envelope(&frame.text).is_none(),
                    "the early decline refused a frame that the envelope parse takes"
                );
            }
            let typed = typed(&frame.text);
            let fast = parse_raw_relay(&frame.text);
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
