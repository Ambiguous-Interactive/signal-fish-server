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
///
/// Miri took 36 minutes for every pair at every length. It checks the
/// lengths next to the inline limit and the longest one, with the repeats
/// that have the first or the last key.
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
    let miri_lens = [0, 1, INLINE_OBJECT_KEYS, INLINE_OBJECT_KEYS + 1, 20];
    for len in (0..=20usize).filter(|len| !cfg!(miri) || miri_lens.contains(len)) {
        let keys: Vec<String> = (0..len).map(|index| format!("k{index}")).collect();
        let payload = object(&keys);
        assert!(
            fast_takes(&payload),
            "fast path refused {len} distinct keys"
        );
        assert!(!repeats_a_key(&payload));
        for first in 0..len {
            for second in first + 1..len {
                if cfg!(miri) && first != 0 && second != len - 1 {
                    continue;
                }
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
        // Rejected by the typed parse too.
        (game_data(&token_payload), false),
        (game_data(&late_token_payload), false),
        (signal(&token_payload), false),
        (signal(&late_token_payload), false),
        (game_data(r#"{"$serde_json::private::Number":"1"}"#), false),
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
                let payload_repeats_a_key = payload.iter().any(|text| repeats_a_key(text));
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
                (Just(members).prop_shuffle(), Just(payload_repeats_a_key))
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
                (members, payload_repeats_a_key),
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
                let complete = type_first && tag.is_relay_string() && !payload_repeats_a_key;
                Frame { text, complete }
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Each fast-path result has the typed parse's meaning. For a frame
    /// with `type` first, a string relay tag, object content, and no
    /// repeated payload key, the fast path accepts exactly what the typed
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
