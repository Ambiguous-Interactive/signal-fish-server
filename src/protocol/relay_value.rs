//! The `Value` decode of a relayed client payload (#1960).
//!
//! serde_json's own `Value` decode reads the string of a
//! `$serde_json::private::RawValue` key as embedded JSON, but only when it is
//! the first key of an object. In every other position the key is plain data.
//! The server writes object keys in sorted order, so a key that is plain data
//! at ingress can be the first key at the recipient. The recipient then reads
//! its text as JSON: it can refuse the frame, or decode a value that the
//! sender did not send.
//!
//! [`RelayValue`] builds the same `Value` as serde_json, and refuses every
//! serde_json private key at every position and depth.

use std::fmt;

use serde::de::value::MapDeserializer;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The prefix of every serde_json private key. With the `raw_value` feature,
/// the `Value` decode reads `$serde_json::private::RawValue` as embedded
/// JSON. Other features (`arbitrary_precision`) read more of these keys
/// specially, so the server refuses all of them.
const SERDE_JSON_PRIVATE_KEY_PREFIX: &str = "$serde_json::private::";

/// The key of a number when serde_json's `arbitrary_precision` feature is on.
const SERDE_JSON_NUMBER_KEY: &str = "$serde_json::private::Number";

/// Refuse a payload object key that serde_json reads specially.
pub(super) fn refuse_private_key<E>(key: &str) -> Result<(), E>
where
    E: de::Error,
{
    if key.starts_with(SERDE_JSON_PRIVATE_KEY_PREFIX) {
        return Err(E::custom("the payload uses a serde_json private key"));
    }
    Ok(())
}

/// Read the map that a decoder makes of each number when `arbitrary_precision`
/// is on. The server does not use this feature, but an application that embeds
/// the server can turn it on. Only serde_json knows, so its own decode decides:
/// it makes a number of this map only when the feature is on. If it does not,
/// the map comes from a client.
fn arbitrary_precision_number<E>(text: String) -> Result<Value, E>
where
    E: de::Error,
{
    let number = std::iter::once((SERDE_JSON_NUMBER_KEY, text));
    let value = Value::deserialize(MapDeserializer::new(number))?;
    if !value.is_number() {
        refuse_private_key(SERDE_JSON_NUMBER_KEY)?;
    }
    Ok(value)
}

/// Decode a relayed payload field. Use it with `#[serde(deserialize_with)]`.
pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    RelayValue::deserialize(deserializer).map(|RelayValue(value)| value)
}

/// A `Value` without serde_json private keys.
#[derive(Debug)]
pub(crate) struct RelayValue(pub(crate) Value);

impl<'de> Deserialize<'de> for RelayValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(RelayValueVisitor).map(Self)
    }
}

/// Builds each value as serde_json's `Value` visitor does. The JSON,
/// MessagePack and `Value` decoders call no other visitor method; serde
/// refuses the value if one does.
struct RelayValueVisitor;

impl<'de> Visitor<'de> for RelayValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    /// A NaN or an infinity (MessagePack only) is `null`.
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut items: A) -> Result<Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(RelayValue(value)) = items.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut members: A) -> Result<Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::new();
        while let Some(key) = members.next_key::<String>()? {
            if values.is_empty() && key == SERDE_JSON_NUMBER_KEY {
                return arbitrary_precision_number(members.next_value()?);
            }
            refuse_private_key(&key)?;
            let RelayValue(value) = members.next_value()?;
            values.insert(key, value);
        }
        Ok(Value::Object(values))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

    fn arbitrary_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            any::<String>().prop_map(Value::from),
        ];
        leaf.prop_recursive(5, 48, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
                prop::collection::btree_map(any::<String>(), inner, 0..6)
                    .prop_map(|members| Value::Object(members.into_iter().collect())),
            ]
        })
    }

    proptest! {
        /// A payload without a private key decodes to serde_json's own value.
        #[test]
        #[cfg_attr(miri, ignore)]
        fn relay_value_equals_the_serde_json_value(value in arbitrary_value()) {
            let json = serde_json::to_vec(&value).expect("encode JSON");
            let expected: Value = serde_json::from_slice(&json).expect("serde_json decodes");
            let RelayValue(decoded) = serde_json::from_slice(&json).expect("the relay decodes");
            prop_assert_eq!(decoded, expected);

            let binary = rmp_serde::to_vec(&value).expect("encode MessagePack");
            let expected: Value = rmp_serde::from_slice(&binary).expect("serde_json decodes");
            let RelayValue(decoded) = rmp_serde::from_slice(&binary).expect("the relay decodes");
            prop_assert_eq!(decoded, expected);

            // A token-bound message is already a `Value`.
            let RelayValue(decoded) = serde_json::from_value(value.clone()).expect("the relay decodes");
            prop_assert_eq!(decoded, value);
        }
    }

    /// The two decodes also agree on number limits, repeated keys, and the
    /// text that both refuse.
    #[test]
    fn relay_value_follows_serde_json_at_the_edges() {
        let depth = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        for text in [
            "18446744073709551615".to_owned(),
            "18446744073709551616".to_owned(),
            "-9223372036854775808".to_owned(),
            "-9223372036854775809".to_owned(),
            "-0".to_owned(),
            "1e308".to_owned(),
            "1e400".to_owned(),
            r#"{"a":1,"b":2,"a":3}"#.to_owned(),
            "{}".to_owned(),
            r#""\ud800""#.to_owned(),
            "[1,]".to_owned(),
            depth(127),
            depth(128),
        ] {
            let expected = serde_json::from_str::<Value>(&text);
            let decoded = serde_json::from_str::<RelayValue>(&text);
            match (decoded, expected) {
                (Ok(RelayValue(decoded)), Ok(expected)) => {
                    assert_eq!(decoded, expected, "{text}");
                    assert_eq!(decoded.to_string(), expected.to_string(), "{text}");
                }
                (Err(decoded), Err(expected)) => {
                    assert_eq!(decoded.to_string(), expected.to_string(), "{text}");
                }
                (decoded, expected) => panic!("{text}: relay {decoded:?}, serde_json {expected:?}"),
            }
        }
        // MessagePack only: nil, float NaN and infinity, and an integer key.
        for wire in [
            &[0xc0][..],
            &[0xcb, 0x7f, 0xf8, 0, 0, 0, 0, 0, 0][..],
            &[0xcb, 0x7f, 0xf0, 0, 0, 0, 0, 0, 0][..],
            &[0x81, 0x01, 0x02][..],
        ] {
            let expected = rmp_serde::from_slice::<Value>(wire).ok();
            let decoded = rmp_serde::from_slice::<RelayValue>(wire).ok();
            assert_eq!(decoded.map(|RelayValue(value)| value), expected, "{wire:?}");
        }
        // A MessagePack byte array has no JSON value.
        let bytes = [0xc4, 0x01, 0x07];
        assert_eq!(
            rmp_serde::from_slice::<RelayValue>(&bytes)
                .expect_err("the relay refuses bytes")
                .to_string(),
            rmp_serde::from_slice::<Value>(&bytes)
                .expect_err("serde_json refuses bytes")
                .to_string()
        );
    }

    /// serde_json's own decode takes the key as embedded JSON or as data.
    /// The relay decode refuses it in both cases.
    #[test]
    fn relay_value_refuses_private_keys() {
        let first = format!(r#"{{"{RAW_VALUE_KEY}":"[1]"}}"#);
        let later = format!(r#"{{"a":1,"{RAW_VALUE_KEY}":"[1]"}}"#);
        let embedded: Value = serde_json::from_str(&first).expect("serde_json decodes");
        assert_eq!(
            embedded,
            serde_json::json!([1]),
            "the key is still special in serde_json; if not, reopen #1960"
        );
        let number = r#"{"$serde_json::private::Number":"1"}"#.to_owned();
        for text in [first, later, number] {
            let error = serde_json::from_str::<RelayValue>(&text).expect_err("refused");
            assert!(
                error.to_string().contains("serde_json private key"),
                "{error}"
            );
        }
    }
}
