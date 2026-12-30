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
