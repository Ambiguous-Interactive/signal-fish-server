use super::*;
use crate::protocol::ClientMessage;
use crate::security::token_binding::TokenBindingScheme;
use crate::security::CLIENT_FINGERPRINT_HEADER_CANDIDATES;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;
use std::sync::Arc;

fn proof(
    secret: &[u8],
    domain: &[u8],
    payload: &[u8],
    sequence: u64,
    fingerprint: Option<&str>,
) -> TokenBindingProof {
    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(secret).expect("create mac");
    mac.update(domain);
    mac.update(&sequence.to_be_bytes());
    mac.update(payload);
    if let Some(fingerprint) = fingerprint {
        mac.update(fingerprint.as_bytes());
    }
    TokenBindingProof {
        version: TOKEN_BINDING_VERSION,
        scheme: TokenBindingScheme::ServerNonceHkdfSha256,
        sequence,
        signature: BASE64_STANDARD.encode(mac.finalize().into_bytes()),
        fingerprint: fingerprint.map(str::to_string),
    }
}

fn signed_client_message(
    secret: &[u8],
    message: &ClientMessage,
    sequence: u64,
    fingerprint: Option<&str>,
) -> String {
    let mut value = serde_json::to_value(message).expect("serialize test message");
    let canonical = canonical_json(&value).expect("canonicalize test message");
    let proof = serde_json::to_value(proof(
        secret,
        TOKEN_BINDING_JSON_DOMAIN,
        &canonical,
        sequence,
        fingerprint,
    ))
    .expect("serialize proof");
    if let Value::Object(ref mut map) = value {
        map.insert("token_binding".to_string(), proof);
    }
    value.to_string()
}

fn handshake_with_secret(
    secret: Arc<[u8]>,
    require_fp: bool,
    fingerprint: Option<&str>,
) -> TokenBindingHandshake {
    let fp_struct = fingerprint.map(|fp| ClientCertificateFingerprint {
        fingerprint: Arc::<str>::from(fp.to_owned()),
        source_header: CLIENT_FINGERPRINT_HEADER_CANDIDATES[0],
    });
    TokenBindingHandshake {
        verifier: ActiveTokenBinding::new(
            secret,
            TokenBindingScheme::ServerNonceHkdfSha256,
            require_fp,
        ),
        fingerprint: fp_struct,
        challenge: TokenBindingChallenge {
            version: TOKEN_BINDING_VERSION,
            scheme: TokenBindingScheme::ServerNonceHkdfSha256,
            nonce: BASE64_STANDARD.encode([7_u8; 32]),
            first_sequence: 1,
        },
    }
}

// Regression #836: malformed values must not reach diagnostic output.
#[test]
fn rejected_frame_diagnostics_never_echo_client_values() {
    let secret = "private-credential-marker";
    let binding = handshake_with_secret(Arc::from([7_u8; 32]), false, None);
    let invalid_proof = json!({
        "type": "Ping",
        "token_binding": {
            "version": 2,
            "scheme": secret,
            "sequence": 1,
            "signature": secret,
        },
    });
    let invalid_binary = rmp_serde::to_vec_named(&json!({
        "token_binding": invalid_proof["token_binding"],
        "payload": [],
    }))
    .expect("encode malformed proof");
    let violations = [
        parse_client_message(&json!({"type": secret}).to_string(), None).unwrap_err(),
        parse_client_message(
            &json!({"type": "Authenticate", "data": {
                "app_id": "public", "protocol_version": secret,
            }})
            .to_string(),
            None,
        )
        .unwrap_err(),
        parse_client_message(&invalid_proof.to_string(), Some(&binding)).unwrap_err(),
        parse_client_message(
            &format!("{{\"{secret}\":1,\"{secret}\":2}}"),
            Some(&binding),
        )
        .unwrap_err(),
        parse_binary_message(&invalid_binary, &binding).unwrap_err(),
    ];
    for violation in violations {
        for diagnostic in [
            format!("{violation}"),
            format!("{violation:?}"),
            format!("{violation:#?}"),
        ] {
            assert!(
                !diagnostic.contains(secret),
                "client value leaked: {diagnostic}"
            );
            assert!(
                !diagnostic.contains("private-credential"),
                "client prefix leaked"
            );
            assert!(!diagnostic.is_empty(), "retain a safe error diagnostic");
        }
    }
}

#[test]
fn token_binding_accepts_signed_payload() {
    let secret: Arc<[u8]> = Arc::from(b"0123456789abcdef".to_vec().into_boxed_slice());
    let handshake = handshake_with_secret(secret.clone(), false, None);
    let raw = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, None);
    let parsed = parse_client_message(&raw, Some(&handshake)).expect("valid token binding");
    assert!(matches!(parsed, ClientMessage::Ping));
}

/// The fast relay parse (#1929) serves only a connection without token
/// binding. A token-bound `GameData` frame keeps the typed parse, which
/// checks the proof over the canonical message, and an unsigned one is
/// still refused.
#[test]
fn text_frames_take_the_fast_relay_parse_only_without_token_binding() {
    let frame = r#"{"type":"GameData","data":{"data":{"b": 1.50,"a":2}}}"#;
    match parse_client_text_frame(frame, None).expect("unbound GameData") {
        ClientMessage::GameDataRaw { data, class, key } => {
            assert_eq!(data.get(), r#"{"b": 1.50,"a":2}"#);
            assert_eq!((class, key), (None, None));
        }
        other => panic!("expected GameDataRaw, got {other:?}"),
    }
    let signal = r#"{"type":"Signal","data":{"to":"00000000-0000-4000-8000-000000000001","generation":"00000000-0000-4000-8000-000000000002","signal":{"sdp":"v=0"}}}"#;
    assert!(matches!(
        parse_client_text_frame(signal, None).expect("unbound Signal"),
        ClientMessage::Signal { .. }
    ));

    let secret: Arc<[u8]> = Arc::from(b"0123456789abcdef".to_vec().into_boxed_slice());
    let handshake = handshake_with_secret(secret.clone(), false, None);
    assert!(parse_client_text_frame(frame, Some(&handshake)).is_err());
    let game_data = ClientMessage::GameData {
        data: json!({"b": 1, "a": 2}),
        class: None,
        key: None,
    };
    let signed = signed_client_message(secret.as_ref(), &game_data, 1, None);
    match parse_client_text_frame(&signed, Some(&handshake)).expect("signed GameData") {
        ClientMessage::GameData { data, .. } => {
            assert_eq!(data, json!({"a": 2, "b": 1}));
        }
        other => panic!("expected typed GameData, got {other:?}"),
    }
}

/// A signed-but-untypeable message consumes its sequence number while the
/// connection stays alive: the proof is verified (the frontier advances)
/// before the typed deserialization fails with the survivable
/// `InvalidJson` violation. The next frame must use the following
/// sequence, and the consumed one can never be replayed.
#[test]
fn verified_but_untypeable_message_consumes_the_sequence_and_survives() {
    let secret: Arc<[u8]> = Arc::from(b"0123456789abcdef".to_vec().into_boxed_slice());
    let handshake = handshake_with_secret(secret.clone(), false, None);

    let untypeable_value = json!({"type": "NotARealClientMessageType"});
    let canonical = canonical_json(&untypeable_value).expect("canonicalize untypeable value");
    let signed = json!({
        "type": "NotARealClientMessageType",
        "token_binding": proof(
            secret.as_ref(),
            TOKEN_BINDING_JSON_DOMAIN,
            &canonical,
            1,
            None,
        ),
    });
    let violation = parse_client_message(&signed.to_string(), Some(&handshake))
        .expect_err("an unknown type cannot deserialize");
    assert!(
        matches!(violation, TokenBindingViolation::InvalidJson(_)),
        "the proof verified, so the failure is survivable InvalidJson, got {violation:?}"
    );
    assert!(
        !violation.should_disconnect(),
        "InvalidJson is the documented survivable violation"
    );

    let followup = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 2, None);
    assert!(
        parse_client_message(&followup, Some(&handshake)).is_ok(),
        "the verified-but-untypeable message consumed sequence 1"
    );

    let replay = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, None);
    assert!(matches!(
        parse_client_message(&replay, Some(&handshake)),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::InvalidSequence {
                expected: 3,
                received: 1
            }
        ))
    ));
}

/// A signed payload with a serde_json private key is refused like an
/// unsigned one, with the key first or later in its object (#1960).
#[test]
fn signed_payloads_with_a_serde_json_private_key_are_refused() {
    let secret: Arc<[u8]> = Arc::from([8_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let payloads = [
        json!({"$serde_json::private::RawValue": "[1]"}),
        json!({"!": 1, "$serde_json::private::RawValue": "[1]"}),
        json!([{"a": {"$serde_json::private::RawValue": "not json"}}]),
    ];
    for (sequence, data) in (1..).zip(payloads) {
        let message = ClientMessage::GameData {
            data,
            class: None,
            key: None,
        };
        let signed = signed_client_message(secret.as_ref(), &message, sequence, None);
        let violation = parse_client_text_frame(&signed, Some(&handshake))
            .expect_err("a private key is refused");
        assert!(
            matches!(&violation, TokenBindingViolation::InvalidJson(error)
                if error.to_string().contains("serde_json private key")),
            "{signed}: {violation:?}"
        );
        assert!(!violation.should_disconnect());
    }
}

#[test]
fn token_binding_rfc8785_safe_integer_goldens_are_feature_independent() {
    for (input, expected) in [
        ("1", "1"),
        ("9007199254740991", "9007199254740991"),
        ("-9007199254740991", "-9007199254740991"),
    ] {
        let value: Value = serde_json::from_str(input).expect("numeric test vector parses");
        let canonical = canonical_json(&value).expect("numeric test vector canonicalizes");
        assert_eq!(
            std::str::from_utf8(&canonical).expect("canonical JSON is UTF-8"),
            expected,
            "RFC 8785 vector {input}"
        );
    }
}

#[test]
fn token_binding_v2_cross_language_golden_is_stable() {
    let nonce: Vec<u8> = (0_u8..32).collect();
    let secret = derive_server_nonce_secret("MDEyMzQ1Njc4OWFiY2RlZg==", &nonce)
        .expect("derive golden connection key");
    let secret_hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        secret_hex,
        "abb5860d3be9f16fad2763e718d0e9a038b7196fd136f24d62cb3ab6fc631da7"
    );

    let value: Value = serde_json::from_str(r#"{"zzz":{"y":2,"x":"é"},"type":"Ping","aaa":[3,1]}"#)
        .expect("parse golden payload");
    let canonical = canonical_json(&value).expect("canonicalize golden");
    assert_eq!(
        std::str::from_utf8(&canonical).expect("canonical JSON is UTF-8"),
        r#"{"aaa":[3,1],"type":"Ping","zzz":{"x":"é","y":2}}"#
    );
    let proof = proof(
        secret.as_ref(),
        TOKEN_BINDING_JSON_DOMAIN,
        &canonical,
        1,
        None,
    );
    assert_eq!(
        proof.signature,
        "HobFBjbmzHgNF/QoXXFpqNy5s4/InE7+tCYO56+Dqig="
    );
}

#[test]
fn token_binding_rejects_invalid_signature() {
    let secret: Arc<[u8]> = Arc::from(b"0123456789abcdef".to_vec().into_boxed_slice());
    let handshake = handshake_with_secret(secret, false, None);
    let mut value = serde_json::to_value(&ClientMessage::Ping).unwrap();
    if let Value::Object(ref mut map) = value {
        map.insert(
            "token_binding".to_string(),
            json!({"version":2,"scheme":"server_nonce_hkdf_sha256","sequence":1,"signature":"AAAA"}),
        );
    }
    let raw = value.to_string();
    assert!(matches!(
        parse_client_message(&raw, Some(&handshake)),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::InvalidSignature
        ))
    ));
}

#[test]
fn token_binding_violation_error_codes_match_their_causes() {
    let secret: Arc<[u8]> = Arc::from([13_u8; 32]);
    let handshake = handshake_with_secret(secret, false, None);

    let invalid_json =
        parse_client_message("{", Some(&handshake)).expect_err("malformed JSON must be refused");
    assert!(matches!(
        invalid_json,
        TokenBindingViolation::InvalidJson(_)
    ));
    assert_eq!(invalid_json.error_code(), ErrorCode::InvalidInput);

    let malformed_envelope = parse_client_message("[]", Some(&handshake))
        .expect_err("a non-object envelope must be refused");
    assert!(matches!(
        malformed_envelope,
        TokenBindingViolation::MalformedEnvelope
    ));
    assert_eq!(malformed_envelope.error_code(), ErrorCode::InvalidInput);

    let missing_proof = parse_client_message(r#"{"type":"Ping"}"#, Some(&handshake))
        .expect_err("a missing proof must be refused");
    assert!(matches!(missing_proof, TokenBindingViolation::MissingProof));
    assert_eq!(missing_proof.error_code(), ErrorCode::Unauthorized);

    let mut invalid_signature = serde_json::to_value(&ClientMessage::Ping).unwrap();
    if let Value::Object(ref mut map) = invalid_signature {
        map.insert(
            "token_binding".to_string(),
            json!({"version":2,"scheme":"server_nonce_hkdf_sha256","sequence":1,"signature":"AAAA"}),
        );
    }
    let invalid_signature = parse_client_message(&invalid_signature.to_string(), Some(&handshake))
        .expect_err("an invalid signature must be refused");
    assert!(matches!(
        invalid_signature,
        TokenBindingViolation::Verification(TokenBindingError::InvalidSignature)
    ));
    assert_eq!(invalid_signature.error_code(), ErrorCode::Unauthorized);

    let invalid_binary = parse_binary_message(&[0xc1], &handshake)
        .expect_err("malformed MessagePack must be refused");
    assert!(matches!(
        invalid_binary,
        TokenBindingViolation::InvalidBinaryEnvelope(_)
    ));
    assert_eq!(invalid_binary.error_code(), ErrorCode::Unauthorized);
}

#[test]
fn token_binding_rejects_duplicate_json_members_before_verification() {
    let secret: Arc<[u8]> = Arc::from([4_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let signed = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, None);
    let duplicated = signed.replacen(r#""type":"Ping""#, r#""type":"Ping","type":"Ping""#, 1);
    assert!(matches!(
        parse_client_message(&duplicated, Some(&handshake)),
        Err(TokenBindingViolation::InvalidJson(_))
    ));
}

#[test]
fn token_binding_rejects_integers_outside_the_portable_json_range() {
    let secret: Arc<[u8]> = Arc::from([5_u8; 32]);
    for number in ["9007199254740992", "-9007199254740992"] {
        let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
        let raw = format!(
            r#"{{"type":"GameData","data":{{"number":{number}}},"token_binding":{{"version":2,"scheme":"server_nonce_hkdf_sha256","sequence":1,"signature":"AAAA"}}}}"#
        );
        assert!(matches!(
            parse_client_message(&raw, Some(&handshake)),
            Err(TokenBindingViolation::InvalidJson(_))
        ));
    }
}

#[test]
fn token_binding_rejects_non_integer_numeric_forms() {
    let secret: Arc<[u8]> = Arc::from([6_u8; 32]);
    for number in [
        "1.0",
        "1e0",
        "-0",
        "-0.0",
        "0.000001",
        "333333333.33333329",
        "1e30",
    ] {
        let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
        let raw = format!(
            r#"{{"type":"GameData","data":{{"number":{number}}},"token_binding":{{"version":2,"scheme":"server_nonce_hkdf_sha256","sequence":1,"signature":"AAAA"}}}}"#
        );
        assert!(
            matches!(
                parse_client_message(&raw, Some(&handshake)),
                Err(TokenBindingViolation::InvalidJson(_))
            ),
            "token-bound numeric syntax must be portable: {number}"
        );
    }
}

#[test]
fn token_binding_enforces_fingerprint_when_required() {
    let secret: Arc<[u8]> = Arc::from(b"abcdef0123456789".to_vec().into_boxed_slice());
    let fingerprint = "sha256/abcdef";
    let handshake = handshake_with_secret(secret.clone(), true, Some(fingerprint));
    let raw = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, Some(fingerprint));
    assert!(parse_client_message(&raw, Some(&handshake)).is_ok());

    let handshake_missing = handshake_with_secret(secret.clone(), true, Some(fingerprint));
    let raw_missing = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, None);
    assert!(matches!(
        parse_client_message(&raw_missing, Some(&handshake_missing)),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::MissingClientFingerprint
        ))
    ));
}

/// A *present* fingerprint that differs from the server-verified one must
/// fail with the specific mismatch error (not the missing-fingerprint arm
/// or a generic signature failure). The proof's signature validly covers
/// the wrong fingerprint, so only the equality comparison can reject it.
#[test]
fn token_binding_rejects_a_present_but_wrong_fingerprint() {
    let secret: Arc<[u8]> = Arc::from(b"abcdef0123456789".to_vec().into_boxed_slice());
    let verified_fingerprint = "sha256/verified";
    for presented in [
        "sha256/different",
        "sha256/",
        "",
        "SHA256/VERIFIED", // comparison is exact, not case-normalized
    ] {
        let handshake =
            handshake_with_secret(Arc::clone(&secret), true, Some(verified_fingerprint));
        let raw = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, Some(presented));
        assert!(
            matches!(
                parse_client_message(&raw, Some(&handshake)),
                Err(TokenBindingViolation::Verification(
                    TokenBindingError::FingerprintMismatch
                ))
            ),
            "presented {presented:?} must fail the fingerprint equality check"
        );
    }
}

#[test]
fn token_binding_rejects_replay_and_cross_connection_reuse() {
    let handshake_key = "MDEyMzQ1Njc4OWFiY2RlZg==";
    let secret_a = derive_server_nonce_secret(handshake_key, &[1_u8; 32])
        .expect("derive first connection key");
    let secret_b = derive_server_nonce_secret(handshake_key, &[2_u8; 32])
        .expect("derive fresh connection key from the same client key");
    let handshake_a = handshake_with_secret(Arc::clone(&secret_a), false, None);
    let handshake_b = handshake_with_secret(secret_b, false, None);
    let raw = signed_client_message(secret_a.as_ref(), &ClientMessage::Ping, 1, None);
    assert!(parse_client_message(&raw, Some(&handshake_a)).is_ok());
    assert!(matches!(
        parse_client_message(&raw, Some(&handshake_a)),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::InvalidSequence { .. }
        ))
    ));
    assert!(matches!(
        parse_client_message(&raw, Some(&handshake_b)),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::InvalidSignature
        ))
    ));
}

#[test]
fn token_binding_authenticates_binary_envelope() {
    let secret: Arc<[u8]> = Arc::from([3_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let payload = vec![0x81, 0xa4, b'd', b'a', b't', b'a', 0x01];
    let frame = TokenBoundBinaryFrame {
        token_binding: proof(
            secret.as_ref(),
            TOKEN_BINDING_BINARY_DOMAIN,
            &payload,
            1,
            None,
        ),
        payload: payload.clone(),
    };
    let encoded = rmp_serde::to_vec_named(&frame).expect("encode binary envelope");
    assert_eq!(
        parse_binary_message(&encoded, &handshake).expect("verify binary envelope"),
        payload
    );
}

/// #2204: a token-bound binary envelope is one complete MessagePack map.
/// Bytes after the map must fail closed instead of being ignored while the
/// signed payload verifies.
#[test]
fn token_binding_refuses_binary_envelope_over_depth_and_truncation() {
    let secret: Arc<[u8]> = Arc::from([5_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let payload = vec![0x81, 0xa4, b'd', b'a', b't', b'a', 0x01];
    let frame = TokenBoundBinaryFrame {
        token_binding: proof(
            secret.as_ref(),
            TOKEN_BINDING_BINARY_DOMAIN,
            &payload,
            1,
            None,
        ),
        payload: payload.clone(),
    };
    let encoded = rmp_serde::to_vec_named(&frame).expect("encode binary envelope");

    let mut deep = vec![0x91u8; crate::protocol::MSGPACK_MAX_NESTING_DEPTH + 1];
    deep.push(0xc0);
    assert!(matches!(
        parse_binary_message(&deep, &handshake),
        Err(TokenBindingViolation::MalformedEnvelope)
    ));

    let truncated = &encoded[..encoded.len() - 1];
    assert!(matches!(
        parse_binary_message(truncated, &handshake),
        Err(TokenBindingViolation::InvalidBinaryEnvelope(_))
    ));
}

#[test]
fn token_binding_refuses_binary_envelope_trailing_bytes() {
    let secret: Arc<[u8]> = Arc::from([4_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let payload = vec![0x81, 0xa4, b'd', b'a', b't', b'a', 0x01];
    let frame = TokenBoundBinaryFrame {
        token_binding: proof(
            secret.as_ref(),
            TOKEN_BINDING_BINARY_DOMAIN,
            &payload,
            1,
            None,
        ),
        payload: payload.clone(),
    };
    let encoded = rmp_serde::to_vec_named(&frame).expect("encode binary envelope");
    assert_eq!(
        parse_binary_message(&encoded, &handshake).expect("valid envelope still verifies"),
        payload
    );
    let mut with_suffix = encoded;
    with_suffix.push(0x79);
    let error = parse_binary_message(&with_suffix, &handshake)
        .expect_err("envelope trailing bytes must fail closed");
    assert!(matches!(
        error,
        TokenBindingViolation::InvalidBinaryEnvelope(_)
    ));
    assert_eq!(error.user_message(), "Invalid token-bound binary frame");
    assert!(error.should_disconnect());
    assert!(!format!("{error}").contains("trailing bytes after MessagePack"));
}

/// In non-fingerprint mode, the signed payload must be exactly the
/// payload bytes. Moving a suffix of the payload into the proof's
/// optional fingerprint must not keep the same HMAC valid.
#[test]
fn token_binding_does_not_accept_a_payload_suffix_moved_into_the_fingerprint() {
    let secret: Arc<[u8]> = Arc::from([9_u8; 32]);
    let handshake = handshake_with_secret(Arc::clone(&secret), false, None);
    let payload = b"AAAA".to_vec();
    let original = TokenBoundBinaryFrame {
        token_binding: proof(
            secret.as_ref(),
            TOKEN_BINDING_BINARY_DOMAIN,
            &payload,
            1,
            None,
        ),
        payload,
    };
    let mut tampered = original.clone();
    tampered.token_binding.fingerprint = Some("A".to_string());
    tampered.payload.truncate(3);
    let encoded = rmp_serde::to_vec_named(&tampered).expect("encode tampered envelope");
    assert!(matches!(
        parse_binary_message(&encoded, &handshake),
        Err(TokenBindingViolation::Verification(
            TokenBindingError::InvalidSignature
        ))
    ));
    let original_encoded = rmp_serde::to_vec_named(&original).expect("encode original envelope");
    assert_eq!(
        parse_binary_message(&original_encoded, &handshake).expect("original still verifies"),
        b"AAAA"
    );
}

#[test]
fn token_binding_binary_cross_language_golden_is_stable() {
    fn decode_hex(raw: &str) -> Vec<u8> {
        raw.as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let digit = |byte: u8| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => 0xff,
                };
                let high = digit(pair[0]);
                let low = digit(pair[1]);
                assert!(high < 16 && low < 16, "golden hex must be valid");
                high * 16 + low
            })
            .collect()
    }

    let nonce: Vec<u8> = (0_u8..32).collect();
    let secret = derive_server_nonce_secret("MDEyMzQ1Njc4OWFiY2RlZg==", &nonce)
        .expect("derive golden binary connection key");
    let payload = decode_hex("81a46461746101");
    let frame = TokenBoundBinaryFrame {
        token_binding: proof(
            secret.as_ref(),
            TOKEN_BINDING_BINARY_DOMAIN,
            &payload,
            2,
            None,
        ),
        payload,
    };
    assert_eq!(
        frame.token_binding.signature,
        "7/4RSNk/Euc4JnPJqlrMVDqp1l8oLXl+A8jAqDZIt1A="
    );
    let encoded = rmp_serde::to_vec_named(&frame).expect("encode binary golden envelope");
    let expected = concat!(
        "82ad746f6b656e5f62696e64696e6785a776657273696f6e02a6736368656d65",
        "b87365727665725f6e6f6e63655f686b64665f736861323536a873657175656e",
        "636502a97369676e6174757265d92c372f3452534e6b2f457563344a6e504a71",
        "6c724d56447170316c386f4c586c2b41386a4171445a497431413dab66696e67",
        "65727072696e74c0a77061796c6f6164c40781a46461746101"
    );
    assert_eq!(encoded, decode_hex(expected));
}

#[test]
fn token_binding_negotiation_accepts_each_seed_header_and_fresh_proofs() {
    let config = crate::config::TokenBindingConfig {
        enabled: true,
        required: true,
        ..crate::config::TokenBindingConfig::default()
    };
    let seed = "MDEyMzQ1Njc4OWFiY2RlZg==";
    for header in ["sec-websocket-key", "x-signalfish-token-binding-key"] {
        let mut headers = HeaderMap::new();
        headers.insert(header, seed.parse().expect("seed header"));
        let first = negotiate_token_binding(&config, true, &headers, None)
            .expect("valid seed must negotiate binding")
            .expect("binding negotiated");
        let second = negotiate_token_binding(&config, true, &headers, None)
            .expect("same seed must negotiate another binding")
            .expect("binding negotiated");
        assert_ne!(first.challenge.nonce, second.challenge.nonce, "{header}");
        let nonce = BASE64_STANDARD
            .decode(&first.challenge.nonce)
            .expect("challenge Base64");
        assert_eq!(nonce.len(), 32, "{header}");
        assert_eq!(first.challenge.version, TOKEN_BINDING_VERSION);
        assert_eq!(first.challenge.scheme, config.scheme);
        assert_eq!(first.challenge.first_sequence, 1);
        let secret = derive_server_nonce_secret(seed, &nonce).expect("client key");
        let payload = br#"{"type":"Ping"}"#;
        let signed = proof(&secret, TOKEN_BINDING_JSON_DOMAIN, payload, 1, None);
        first
            .verifier
            .verify(&signed, TOKEN_BINDING_JSON_DOMAIN, payload, None)
            .expect("client proof must authenticate");
        assert!(matches!(
            first
                .verifier
                .verify(&signed, TOKEN_BINDING_JSON_DOMAIN, payload, None),
            Err(TokenBindingError::InvalidSequence { .. })
        ));
        assert!(matches!(
            second
                .verifier
                .verify(&signed, TOKEN_BINDING_JSON_DOMAIN, payload, None),
            Err(TokenBindingError::InvalidSignature)
        ));
    }
}

#[test]
fn token_binding_negotiation_rejects_ambiguous_seed_headers() {
    let config = crate::config::TokenBindingConfig {
        enabled: true,
        required: true,
        ..crate::config::TokenBindingConfig::default()
    };
    let seed = "MDEyMzQ1Njc4OWFiY2RlZg==";
    for names in [
        vec![],
        vec!["sec-websocket-key", "sec-websocket-key"],
        vec![
            "x-signalfish-token-binding-key",
            "x-signalfish-token-binding-key",
        ],
        vec!["sec-websocket-key", "x-signalfish-token-binding-key"],
    ] {
        let mut headers = HeaderMap::new();
        for name in &names {
            headers.append(*name, seed.parse().expect("seed header"));
        }
        let response = negotiate_token_binding(&config, true, &headers, None)
            .err()
            .expect("missing or ambiguous seeds must fail closed");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{names:?}");
    }
}

#[test]
fn token_binding_negotiation_rejects_invalid_seed_without_fallback() {
    let config = crate::config::TokenBindingConfig {
        enabled: true,
        required: true,
        ..crate::config::TokenBindingConfig::default()
    };
    let cases: Vec<(&str, axum::http::HeaderValue)> = vec![
        ("empty", "".parse().expect("empty header")),
        ("whitespace", " ".parse().expect("whitespace header")),
        (
            "invalid Base64",
            "not-base64".parse().expect("invalid Base64 header"),
        ),
        (
            "short seed",
            BASE64_STANDARD
                .encode([0_u8; 15])
                .parse()
                .expect("short header"),
        ),
        (
            "long seed",
            BASE64_STANDARD
                .encode([0_u8; 17])
                .parse()
                .expect("long header"),
        ),
        (
            "unpadded seed",
            "MDEyMzQ1Njc4OWFiY2RlZg".parse().expect("unpadded header"),
        ),
        (
            "non-ASCII",
            axum::http::HeaderValue::from_bytes(&[0xff]).expect("non-ASCII header"),
        ),
    ];
    for header in ["sec-websocket-key", "x-signalfish-token-binding-key"] {
        for (name, value) in &cases {
            let mut headers = HeaderMap::new();
            headers.insert(header, value.clone());
            let response = negotiate_token_binding(&config, true, &headers, None)
                .err()
                .expect("invalid seed must fail closed");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{header}: {name}"
            );
            if header == "x-signalfish-token-binding-key" {
                headers.insert(
                    SEC_WEBSOCKET_KEY,
                    "MDEyMzQ1Njc4OWFiY2RlZg==".parse().expect("legacy seed"),
                );
                let response = negotiate_token_binding(&config, true, &headers, None)
                    .err()
                    .expect("invalid application seed must not fall back");
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
            }
        }
    }
}

#[test]
fn fingerprint_binding_cannot_be_bypassed_by_omitting_subprotocol() {
    let config = crate::config::TokenBindingConfig {
        enabled: true,
        required: false,
        require_client_fingerprint: true,
        ..crate::config::TokenBindingConfig::default()
    };
    let fingerprint = ClientCertificateFingerprint {
        fingerprint: Arc::from("verified-fingerprint"),
        source_header: "rustls-peer-certificate",
    };

    let rejection_status =
        negotiate_token_binding(&config, false, &HeaderMap::new(), Some(&fingerprint))
            .err()
            .map(|response| response.status());
    assert_eq!(rejection_status, Some(StatusCode::BAD_REQUEST));
}

#[test]
fn disabled_binding_cannot_bypass_required_runtime_policy() {
    for config in [
        crate::config::TokenBindingConfig {
            enabled: false,
            required: true,
            ..crate::config::TokenBindingConfig::default()
        },
        crate::config::TokenBindingConfig {
            enabled: false,
            require_client_fingerprint: true,
            ..crate::config::TokenBindingConfig::default()
        },
    ] {
        let rejection_status = negotiate_token_binding(&config, false, &HeaderMap::new(), None)
            .err()
            .map(|response| response.status());
        assert_eq!(rejection_status, Some(StatusCode::INTERNAL_SERVER_ERROR));
    }
}

#[test]
fn token_binding_subprotocol_offers_are_case_sensitive_and_fail_closed() {
    let expected = "signalfish.tokenbinding.v2";
    let mut headers = HeaderMap::new();
    assert_eq!(
        client_token_binding_offer(&headers, expected),
        TokenBindingProtocolOffer::None
    );

    headers.append(
        SEC_WEBSOCKET_PROTOCOL,
        "ordinary.protocol"
            .parse()
            .expect("ordinary protocol header"),
    );
    headers.append(
        SEC_WEBSOCKET_PROTOCOL,
        "signalfish.tokenbinding.v1, signalfish.tokenbinding.v2"
            .parse()
            .expect("repeated protocol header"),
    );
    assert_eq!(
        client_token_binding_offer(&headers, expected),
        TokenBindingProtocolOffer::Supported
    );

    for unsupported in [
        "signalfish.tokenbinding.v1",
        "Signalfish.TokenBinding.V2",
        "signalfish.tokenbinding.v3",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            unsupported.parse().expect("unsupported protocol header"),
        );
        assert_eq!(
            client_token_binding_offer(&headers, expected),
            TokenBindingProtocolOffer::Unsupported
        );
    }
}

#[test]
fn negotiation_rejects_reserved_non_v2_config_when_validation_is_bypassed() {
    let config = crate::config::TokenBindingConfig {
        enabled: true,
        subprotocol: "signalfish.tokenbinding.v1".to_string(),
        ..crate::config::TokenBindingConfig::default()
    };
    let rejection_status = negotiate_token_binding(&config, true, &HeaderMap::new(), None)
        .err()
        .map(|response| response.status());
    assert_eq!(rejection_status, Some(StatusCode::INTERNAL_SERVER_ERROR));
}

#[test]
fn custom_token_binding_alias_negotiates_and_verifies_proofs() {
    for alias in ["game.binding-v2", "AZaz09!#$%&'*+-.^_`|~"] {
        let config = crate::config::TokenBindingConfig {
            enabled: true,
            subprotocol: alias.to_string(),
            ..crate::config::TokenBindingConfig::default()
        };
        let mut headers = HeaderMap::new();
        let key = "MDEyMzQ1Njc4OWFiY2RlZg==";
        headers.insert(SEC_WEBSOCKET_KEY, key.parse().unwrap());
        headers.append(SEC_WEBSOCKET_PROTOCOL, "ordinary.protocol".parse().unwrap());
        headers.append(SEC_WEBSOCKET_PROTOCOL, alias.parse().unwrap());
        let offer = client_token_binding_offer(&headers, alias);
        assert_eq!(offer, TokenBindingProtocolOffer::Supported, "{alias}");
        let handshake = negotiate_token_binding(
            &config,
            offer == TokenBindingProtocolOffer::Supported,
            &headers,
            None,
        )
        .unwrap()
        .expect("a valid custom alias negotiates binding");
        let nonce = BASE64_STANDARD.decode(&handshake.challenge.nonce).unwrap();
        let secret = derive_server_nonce_secret(key, &nonce).unwrap();
        let raw = signed_client_message(secret.as_ref(), &ClientMessage::Ping, 1, None);
        assert!(matches!(
            parse_client_message(&raw, Some(&handshake)),
            Ok(ClientMessage::Ping)
        ));
        assert!(parse_client_message(&raw, Some(&handshake)).is_err());
    }
}

#[test]
fn negotiation_refuses_invalid_aliases_even_when_validation_is_bypassed() {
    for alias in ["game,binding", "game binding", "game\nbinding", "game.绑定"] {
        for client_offered in [false, true] {
            let config = crate::config::TokenBindingConfig {
                enabled: true,
                subprotocol: alias.to_string(),
                ..crate::config::TokenBindingConfig::default()
            };
            let rejection =
                negotiate_token_binding(&config, client_offered, &HeaderMap::new(), None)
                    .err()
                    .expect("an invalid server alias fails before client negotiation");
            assert_eq!(rejection.status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
}

/// #2049: a compact frame's tag signs the next value of the sequence that
/// JSON and binary proofs share. A wrong or replayed tag is refused and
/// does not advance the sequence; fingerprint mode adds the fingerprint.
#[test]
fn compact_tag_shares_the_proof_sequence_and_refuses_bad_tags() {
    let secret: Arc<[u8]> = Arc::from([9_u8; 32]);
    let binding = handshake_with_secret(Arc::clone(&secret), false, None);
    let ping = signed_client_message(&secret, &ClientMessage::Ping, 1, None);
    parse_client_message(&ping, Some(&binding)).expect("JSON sequence 1");

    let frame = [0x05, 0x07, 0x81, 0xa1, 0x78, 0x01];
    let tagged = |sequence: u64, fingerprint: Option<&str>| {
        let mut wire = frame.to_vec();
        wire.extend_from_slice(
            &crate::security::token_binding::compact_token_binding_tag(
                &secret,
                sequence,
                &frame,
                fingerprint,
            )
            .expect("compact tag"),
        );
        wire
    };
    // Sequence 1 is spent by the JSON proof: replay is refused.
    assert!(parse_compact_binary_message(&tagged(1, None), &binding).is_err());
    let mut flipped = tagged(2, None);
    if let Some(last) = flipped.last_mut() {
        *last ^= 1;
    }
    assert!(parse_compact_binary_message(&flipped, &binding).is_err());
    assert!(
        parse_compact_binary_message(&frame, &binding).is_err(),
        "untagged"
    );
    // A refused frame did not advance the sequence: 2 is still next.
    assert_eq!(
        parse_compact_binary_message(&tagged(2, None), &binding).expect("sequence 2"),
        frame.len()
    );
    let pong = signed_client_message(&secret, &ClientMessage::Ping, 3, None);
    parse_client_message(&pong, Some(&binding)).expect("JSON sequence 3 follows");

    let fingerprint = "ab".repeat(32);
    let bound = handshake_with_secret(Arc::clone(&secret), true, Some(&fingerprint));
    assert!(parse_compact_binary_message(&tagged(1, None), &bound).is_err());
    assert_eq!(
        parse_compact_binary_message(&tagged(1, Some(&fingerprint)), &bound)
            .expect("fingerprint tag"),
        frame.len()
    );
}
