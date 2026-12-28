use super::*;
use ed25519_dalek::{Signer, SigningKey, Verifier};
use sha2::{Digest, Sha256};

/// Deterministic 32-byte test seed from a label.
fn seed(label: &[u8]) -> [u8; 32] {
    Sha256::digest(label).into()
}

/// RFC 8032 §7.1 TEST 1 constants. Pinning the reference vector keeps the
/// dependency's byte semantics anchored to the standard: if a dependency
/// upgrade ever changed signature or key encoding, this fails before any
/// deployment does.
const RFC8032_TEST1_SECRET: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const RFC8032_TEST1_PUBLIC: [u8; 32] = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];

fn mint(signing: &SigningKey, app_id: &str, exp: i64, nonce: &str) -> String {
    mint_with_payload(
        signing,
        &serde_json::json!({ "app_id": app_id, "exp": exp, "nonce": nonce }),
    )
}

fn mint_with_payload(signing: &SigningKey, payload: &serde_json::Value) -> String {
    let payload_json = serde_json::to_vec(payload).expect("payload serializes");
    mint_with_bytes(signing, &payload_json)
}

fn mint_with_bytes(signing: &SigningKey, payload: &[u8]) -> String {
    let payload_b64 = BASE64_URL_SAFE_NO_PAD.encode(payload);
    let signed = format!("{CONNECT_TOKEN_PREFIX}.{payload_b64}");
    let signature = signing.sign(signed.as_bytes());
    format!(
        "{signed}.{}",
        BASE64_URL_SAFE_NO_PAD.encode(signature.to_bytes())
    )
}

fn test_verifier(signing: &SigningKey) -> ConnectTokenVerifier {
    ConnectTokenVerifier::from_encoded_key(&BASE64_STANDARD.encode(signing.verifying_key()))
        .expect("test key parses")
}

#[test]
fn rfc8032_reference_keypair_verifies_through_the_public_config_path() {
    // The reference secret must derive the RFC public bytes ...
    let signing = SigningKey::from_bytes(&RFC8032_TEST1_SECRET);
    assert_eq!(signing.verifying_key().to_bytes(), RFC8032_TEST1_PUBLIC);
    // ... and the configured-key path must accept the reference public
    // bytes and verify a fresh signature over the exact signed head.
    let verifier =
        ConnectTokenVerifier::from_encoded_key(&BASE64_STANDARD.encode(RFC8032_TEST1_PUBLIC))
            .expect("RFC public key parses");
    let payload_b64 = BASE64_URL_SAFE_NO_PAD.encode(br#"{"app_id":"a","exp":1,"nonce":"n"}"#);
    let signed = format!("{CONNECT_TOKEN_PREFIX}.{payload_b64}");
    let signature = signing.sign(signed.as_bytes());
    let token = format!(
        "{signed}.{}",
        BASE64_URL_SAFE_NO_PAD.encode(signature.to_bytes())
    );
    let claims = verifier
        .verify(&token, "a", 0)
        .expect("RFC-signed token verifies");
    assert_eq!(claims.exp, 1);
    assert_eq!(claims.nonce, "n");
}

#[test]
fn valid_token_within_max_ttl_verifies_and_returns_claims() {
    let signing = SigningKey::from_bytes(&seed(b"seed"));
    let verifier = test_verifier(&signing);
    let claims = verifier
        .verify(
            &mint(&signing, "mb_app_one", 1_700_000_300, "n-1"),
            "mb_app_one",
            1_700_000_000,
        )
        .expect("valid token verifies");
    assert_eq!(claims.app_id, "mb_app_one");
    assert_eq!(claims.exp, 1_700_000_300);
    assert_eq!(claims.nonce, "n-1");
}

#[test]
fn signed_claims_require_a_json_object() {
    let signing = SigningKey::from_bytes(&seed(b"claim-shape"));
    let verifier = test_verifier(&signing);
    for payload in [
        r#"["app",1300,"n"]"#,
        " \n\t[\"app\",1300,\"n\"]",
        r#"null"#,
        r#""app""#,
        r#"1300"#,
        r#"true"#,
    ] {
        let token = mint_with_bytes(&signing, payload.as_bytes());
        assert!(
            matches!(
                verifier.verify(&token, "app", 1000),
                Err(ConnectTokenError::Malformed)
            ),
            "signed non-object claims must be refused: {payload}"
        );
    }
    for payload in [
        r#"{"app_id":"app","exp":1300,"nonce":"n"}"#,
        " \n\t{\"app_id\":\"app\",\"exp\":1300,\"nonce\":\"n\"}\r\n",
    ] {
        let token = mint_with_bytes(&signing, payload.as_bytes());
        assert!(
            verifier.verify(&token, "app", 1000).is_ok(),
            "valid object: {payload}"
        );
    }
}

#[test]
fn signed_claims_refuse_duplicate_fields_and_non_integer_expiry() {
    let signing = SigningKey::from_bytes(&seed(b"typed-claims"));
    let verifier = test_verifier(&signing);
    for (name, payload) in [
        (
            "duplicate app",
            r#"{"app_id":"other","app_id":"app","exp":1300,"nonce":"n"}"#,
        ),
        (
            "escaped duplicate app",
            r#"{"app_id":"app","app\u005fid":"app","exp":1300,"nonce":"n"}"#,
        ),
        (
            "duplicate expiry",
            r#"{"app_id":"app","exp":0,"exp":1300,"nonce":"n"}"#,
        ),
        (
            "duplicate nonce",
            r#"{"app_id":"app","exp":1300,"nonce":"n","nonce":"n"}"#,
        ),
        (
            "trailing object",
            r#"{"app_id":"app","exp":1300,"nonce":"n"}{}"#,
        ),
        (
            "malformed JSON",
            r#"{"app_id":"app","exp":1300,"nonce":"n""#,
        ),
    ] {
        let token = mint_with_bytes(&signing, payload.as_bytes());
        assert!(
            matches!(
                verifier.verify(&token, "app", 1000),
                Err(ConnectTokenError::Malformed)
            ),
            "{name}"
        );
    }
    for exp in [
        "1300.0",
        "1300.5",
        "1.3e3",
        "\"1300\"",
        "null",
        "true",
        "9223372036854775808",
        "-9223372036854775809",
    ] {
        let payload = format!(r#"{{"app_id":"app","exp":{exp},"nonce":"n"}}"#);
        let token = mint_with_bytes(&signing, payload.as_bytes());
        assert!(
            matches!(
                verifier.verify(&token, "app", 1000),
                Err(ConnectTokenError::Malformed)
            ),
            "expiry {exp}"
        );
    }
}

#[test]
fn signature_is_checked_before_signed_claim_shape_and_policy() {
    let signing = SigningKey::from_bytes(&seed(b"claim-order"));
    let rogue = SigningKey::from_bytes(&seed(b"claim-order-rogue"));
    let verifier = test_verifier(&signing);
    for payload in [
        r#"["app",1300,"n"]"#,
        r#"{"app_id":"app","exp":1300,"nonce":"n""#,
        r#"{"app_id":"other","exp":0,"nonce":"n"}"#,
    ] {
        let token = mint_with_bytes(&rogue, payload.as_bytes());
        assert!(
            matches!(
                verifier.verify(&token, "app", 1000),
                Err(ConnectTokenError::InvalidSignature)
            ),
            "unsigned claims must not reach parsing or policy: {payload}"
        );
    }
}

#[test]
fn unicode_claims_use_decoded_identity_and_nonce_byte_limits() {
    let signing = SigningKey::from_bytes(&seed(b"unicode-claims"));
    let verifier = test_verifier(&signing);
    let escaped = mint_with_bytes(
        &signing,
        br#"{"app_id":"\u0063\u0061\u0066\u00e9","exp":1300,"nonce":"n"}"#,
    );
    assert_eq!(
        verifier
            .verify(&escaped, "café", 1000)
            .expect("decoded identity")
            .app_id,
        "café"
    );
    for other in ["cafe\u{301}", "Café", "café "] {
        assert!(
            matches!(
                verifier.verify(&escaped, other, 1000),
                Err(ConnectTokenError::AppIdMismatch)
            ),
            "identity must match exactly: {other:?}"
        );
    }
    for nonce in ["é".repeat(64), "🐟".repeat(32)] {
        assert_eq!(nonce.len(), 128);
        let token = mint(&signing, "app", 1300, &nonce);
        assert_eq!(
            verifier
                .verify(&token, "app", 1000)
                .expect("128 bytes accepted")
                .nonce,
            nonce
        );
        let over = mint(&signing, "app", 1300, &format!("{nonce}n"));
        assert!(
            matches!(
                verifier.verify(&over, "app", 1000),
                Err(ConnectTokenError::Malformed)
            ),
            "129 UTF-8 bytes must be refused"
        );
    }
}

#[test]
fn replay_and_clock_steps_apply_remaining_validity_at_verification() {
    let signing = SigningKey::from_bytes(&seed(b"claim-clock"));
    let verifier = test_verifier(&signing);
    let token = mint(&signing, "app", 1361, "same-nonce");
    assert!(matches!(
        verifier.verify(&token, "app", 1000),
        Err(ConnectTokenError::TtlTooLong)
    ));
    for now in [1001, 1001, 1360, 1001] {
        assert!(
            verifier.verify(&token, "app", now).is_ok(),
            "replay within remaining validity at {now}"
        );
    }
    for now in [1361, 1362, i64::MAX] {
        assert!(
            matches!(
                verifier.verify(&token, "app", now),
                Err(ConnectTokenError::Expired)
            ),
            "expired at {now}"
        );
    }
    assert!(matches!(
        verifier.verify(&token, "app", i64::MIN),
        Err(ConnectTokenError::TtlTooLong)
    ));
}

#[test]
fn ttl_ceiling_constant_tracks_the_two_policy_constants() {
    assert_eq!(
        CONNECT_TOKEN_MAX_REMAINING_SECS,
        i128::from(CONNECT_TOKEN_MAX_TTL_SECS) + i128::from(CONNECT_TOKEN_CLOCK_SKEW_SECS),
        "the acceptance ceiling must stay max TTL plus the skew allowance"
    );
}

#[test]
fn ttl_ceiling_allows_max_ttl_plus_skew_and_refuses_beyond() {
    let signing = SigningKey::from_bytes(&seed(b"ttl"));
    let verifier = test_verifier(&signing);
    let now = 1_000_000;
    let at_limit = mint(
        &signing,
        "app",
        now + CONNECT_TOKEN_MAX_TTL_SECS + CONNECT_TOKEN_CLOCK_SKEW_SECS,
        "n",
    );
    assert!(
        verifier.verify(&at_limit, "app", now).is_ok(),
        "limit boundary passes"
    );
    let beyond = mint(
        &signing,
        "app",
        now + CONNECT_TOKEN_MAX_TTL_SECS + CONNECT_TOKEN_CLOCK_SKEW_SECS + 1,
        "n",
    );
    assert!(
        matches!(
            verifier.verify(&beyond, "app", now),
            Err(ConnectTokenError::TtlTooLong)
        ),
        "one second beyond the ceiling fails"
    );
}

#[test]
fn expiry_boundary_fails_at_and_below_now() {
    let signing = SigningKey::from_bytes(&seed(b"exp"));
    let verifier = test_verifier(&signing);
    let now = 5_000_000;
    assert!(matches!(
        verifier.verify(&mint(&signing, "app", now, "n"), "app", now),
        Err(ConnectTokenError::Expired)
    ));
    assert!(matches!(
        verifier.verify(&mint(&signing, "app", now - 1, "n"), "app", now),
        Err(ConnectTokenError::Expired)
    ));
}

#[test]
fn tampered_payload_or_wrong_key_fails_signature() {
    let signing = SigningKey::from_bytes(&seed(b"sig"));
    let other = SigningKey::from_bytes(&seed(b"other"));
    let verifier = test_verifier(&signing);
    // Wrong verifier key.
    assert!(matches!(
        verifier.verify(
            &mint(&other, "app", 1_700_000_300, "n"),
            "app",
            1_700_000_000
        ),
        Err(ConnectTokenError::InvalidSignature)
    ));
    // One flipped character inside the signed payload segment (still a
    // valid base64 character, so the failure is the signature, not the
    // encoding).
    let token = mint(&signing, "app", 1_700_000_300, "n");
    let payload_end = token.rfind('.').expect("token shape");
    let mut corrupted = token.clone();
    let last = corrupted.as_bytes()[payload_end - 1];
    let replacement = if last == b'A' { 'B' } else { 'A' };
    corrupted.replace_range(payload_end - 1..payload_end, &replacement.to_string());
    assert_ne!(corrupted, token, "the mutation must change the token");
    assert!(matches!(
        verifier.verify(&corrupted, "app", 1_700_000_000),
        Err(ConnectTokenError::InvalidSignature)
    ));
}

#[test]
fn app_id_mismatch_and_missing_key_fail_closed() {
    let signing = SigningKey::from_bytes(&seed(b"bind"));
    let verifier = test_verifier(&signing);
    let token = mint(&signing, "app", 1_700_000_300, "n");
    assert!(matches!(
        verifier.verify(&token, "other-app", 1_700_000_000),
        Err(ConnectTokenError::AppIdMismatch)
    ));
    let empty_state = ConnectTokenKeyState::default();
    assert!(matches!(
        empty_state
            .current()
            .ok_or(ConnectTokenError::NoKeyConfigured)
            .and_then(|v| v.verify(&token, "app", 1_700_000_000).map(|_| ())),
        Err(ConnectTokenError::NoKeyConfigured)
    ));
}

#[test]
fn malformed_shapes_are_refused_before_trusting_any_bytes() {
    let signing = SigningKey::from_bytes(&seed(b"mal"));
    let verifier = test_verifier(&signing);
    let good = mint(&signing, "app", 1_700_000_300, "n");
    // One byte short of / one byte past a 64-byte Ed25519 signature.
    let good_sig_b64 = &good[good.rfind('.').unwrap() + 1..];
    let sig_63 = format!(
        "{}.{}",
        &good[..good.rfind('.').unwrap()],
        &good_sig_b64[..84]
    );
    let sig_65 = format!("{}.{}x", &good[..good.rfind('.').unwrap()], good_sig_b64);
    for (name, bad) in [
        (
            "no prefix",
            good.replacen(CONNECT_TOKEN_PREFIX, "sfct_v2", 1),
        ),
        ("three parts in payload", format!("{good}.x")),
        ("empty payload", format!("{CONNECT_TOKEN_PREFIX}..abc")),
        (
            "not base64 payload",
            format!("{CONNECT_TOKEN_PREFIX}.!!!.abc"),
        ),
        (
            "short signature",
            format!("{}.abc", &good[..good.rfind('.').unwrap()]),
        ),
        ("63-byte signature", sig_63),
        ("65-byte signature", sig_65),
        (
            "oversized token",
            format!(
                "{CONNECT_TOKEN_PREFIX}.{}.{}",
                "A".repeat(2100),
                "B".repeat(86)
            ),
        ),
        (
            "one byte past the size cap",
            format!(
                "{CONNECT_TOKEN_PREFIX}.{}.{}",
                "A".repeat(1954),
                "B".repeat(86)
            ),
        ),
    ] {
        assert!(
            matches!(
                verifier.verify(&bad, "app", 1_700_000_000),
                Err(ConnectTokenError::Malformed)
            ),
            "{name} must be Malformed"
        );
    }
}

/// The size cap is inclusive (`>`): the largest reachable token length at
/// or under [`CONNECT_TOKEN_MAX_ENCODED_LENGTH`] reaches signature
/// verification and is accepted when it genuinely verifies, and anything
/// past the cap is refused before any byte is trusted.
#[test]
fn token_at_the_size_cap_boundary_verifies() {
    let signing = SigningKey::from_bytes(&seed(b"cap"));
    let verifier = test_verifier(&signing);
    // Widen the payload with a tolerated filler field; keep the last
    // candidate that still fits under the cap (a handful of iterations
    // from the computed starting point).
    let base_len = serde_json::to_vec(&serde_json::json!({
        "app_id": "app", "exp": 1_700_000_300, "nonce": "n"
    }))
    .expect("payload serializes")
    .len();
    let build = |filler: usize| {
        mint_with_payload(
            &signing,
            &serde_json::json!({
                "app_id": "app",
                "exp": 1_700_000_300,
                "nonce": "n",
                "pad": "p".repeat(filler),
            }),
        )
    };
    // ~1.33 encoded bytes per filler byte lands just under the cap.
    let mut filler = (CONNECT_TOKEN_MAX_ENCODED_LENGTH - 95 - base_len) * 3 / 4;
    while build(filler).len() > CONNECT_TOKEN_MAX_ENCODED_LENGTH {
        filler -= 1;
    }
    let token = build(filler);
    assert!(
        token.len() >= CONNECT_TOKEN_MAX_ENCODED_LENGTH - 4,
        "boundary search must reach the cap: {}",
        token.len()
    );
    assert!(verifier.verify(&token, "app", 1_700_000_000).is_ok());
}

/// `exp` extremes cannot wrap into a pass: the arithmetic is total in
/// `i128`, so an absurd remaining window fails the TTL ceiling and a
/// far-past instant fails `Expired`. (The at-expiry boundary is pinned by
/// `expiry_boundary_fails_at_and_below_now`.)
#[test]
fn exp_extremes_fail_closed() {
    let signing = SigningKey::from_bytes(&seed(b"ext"));
    let verifier = test_verifier(&signing);
    let now = 1_700_000_000i64;
    let max = mint(&signing, "app", i64::MAX, "n");
    assert!(matches!(
        verifier.verify(&max, "app", now),
        Err(ConnectTokenError::TtlTooLong)
    ));
    let min = mint(&signing, "app", i64::MIN, "n");
    assert!(matches!(
        verifier.verify(&min, "app", now),
        Err(ConnectTokenError::Expired)
    ));
}

/// The nonce cap is inclusive (accept at 128 bytes, refuse 129).
#[test]
fn nonce_boundary_is_inclusive() {
    let signing = SigningKey::from_bytes(&seed(b"nonce"));
    let verifier = test_verifier(&signing);
    let at_cap = mint(&signing, "app", 1_700_000_300, &"n".repeat(128));
    assert!(
        verifier.verify(&at_cap, "app", 1_700_000_000).is_ok(),
        "128-byte nonce is accepted"
    );
    let over_cap = mint(&signing, "app", 1_700_000_300, &"n".repeat(129));
    assert!(matches!(
        verifier.verify(&over_cap, "app", 1_700_000_000),
        Err(ConnectTokenError::Malformed)
    ));
}

#[test]
fn payload_extra_fields_are_bound_but_tolerated_and_empty_fields_refused() {
    let signing = SigningKey::from_bytes(&seed(b"extra"));
    let verifier = test_verifier(&signing);
    let token = mint_with_payload(
        &signing,
        &serde_json::json!({
            "app_id": "app",
            "exp": 1_700_000_300,
            "nonce": "n",
            "sid": "edge-session-anchor"
        }),
    );
    let claims = verifier
        .verify(&token, "app", 1_700_000_000)
        .expect("unknown payload fields are tolerated");
    assert_eq!(claims.nonce, "n");

    for payload in [
        serde_json::json!({ "app_id": "", "exp": 1_700_000_300, "nonce": "n" }),
        serde_json::json!({ "app_id": "app", "exp": 1_700_000_300, "nonce": "" }),
        serde_json::json!({ "app_id": "app", "exp": 1_700_000_300 }),
        serde_json::json!({ "app_id": "app", "nonce": "n" }),
        serde_json::json!({ "exp": 1_700_000_300, "nonce": "n" }),
    ] {
        let token = mint_with_payload(&signing, &payload);
        assert!(
            matches!(
                verifier.verify(&token, "app", 1_700_000_000),
                Err(ConnectTokenError::Malformed)
            ),
            "payload {payload} must be refused"
        );
    }
}

#[test]
fn weak_verification_keys_are_refused_in_every_config_encoding() {
    // Compressed Edwards identity and the order-two point are valid
    // curve encodings, but neither establishes a signing identity.
    let mut identity = [0_u8; 32];
    identity[0] = 1;
    let mut order_two = [0xff_u8; 32];
    order_two[0] = 0xec;
    order_two[31] = 0x7f;
    for bytes in [identity, order_two] {
        let key = VerifyingKey::from_bytes(&bytes).expect("valid curve point");
        assert!(key.is_weak());
        for encoded in [
            BASE64_STANDARD.encode(bytes),
            BASE64_URL_SAFE_NO_PAD.encode(bytes),
            BASE64_URL_SAFE.encode(bytes),
        ] {
            assert!(
                ConnectTokenVerifier::from_encoded_key(&encoded).is_err(),
                "weak key must be refused: {encoded}"
            );
        }
    }
}

#[test]
fn identity_key_cannot_accept_a_signature_forged_without_a_private_key() {
    let mut identity = [0_u8; 32];
    identity[0] = 1;
    let key = VerifyingKey::from_bytes(&identity).expect("valid curve point");
    // R = identity, S = zero satisfies ordinary verification for every
    // message under A = identity. No signing key is used here.
    let mut forged = [0_u8; 64];
    forged[0] = 1;
    let signature = Signature::from_bytes(&forged);
    let verifier = ConnectTokenVerifier { key };
    for app in ["tenant-one", "tenant-two"] {
        let payload = serde_json::json!({"app_id": app, "exp": 1300, "nonce": "n"});
        let head = format!(
            "{CONNECT_TOKEN_PREFIX}.{}",
            BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("JSON"))
        );
        assert!(
            key.verify(head.as_bytes(), &signature).is_ok(),
            "control proves forgery"
        );
        let token = format!("{head}.{}", BASE64_URL_SAFE_NO_PAD.encode(forged));
        assert!(
            matches!(
                verifier.verify(&token, app, 1000),
                Err(ConnectTokenError::InvalidSignature)
            ),
            "forged credential must not authorize {app}"
        );
    }
}

#[test]
fn key_state_swaps_atomically_and_removal_is_visible() {
    let signing = SigningKey::from_bytes(&seed(b"swap"));
    let state = ConnectTokenKeyState::default();
    assert!(state.current().is_none());
    let first = Arc::new(test_verifier(&signing));
    assert!(state.replace(Some(Arc::clone(&first))).is_none());
    assert!(Arc::ptr_eq(&state.current().expect("installed"), &first));
    assert!(state.replace(None).is_some());
    assert!(state.current().is_none());
}

#[test]
fn key_parsing_accepts_documented_encodings_and_rejects_bad_bytes() {
    // A real public key: `VerifyingKey::from_bytes` rejects non-curve
    // point bytes, so arbitrary byte patterns are not valid keys.
    let public = RFC8032_TEST1_PUBLIC;
    for encoded in [
        BASE64_STANDARD.encode(public),
        BASE64_URL_SAFE_NO_PAD.encode(public),
        BASE64_URL_SAFE.encode(public),
        format!("  {}\n", BASE64_STANDARD.encode(public)),
    ] {
        assert!(
            ConnectTokenVerifier::from_encoded_key(&encoded).is_ok(),
            "encoding must be accepted: {encoded}"
        );
    }
    for bad in [
        "not base64!",
        BASE64_STANDARD.encode([7_u8; 31]).as_str(),
        BASE64_STANDARD.encode([7_u8; 33]).as_str(),
        "",
    ] {
        assert!(
            ConnectTokenVerifier::from_encoded_key(bad).is_err(),
            "must fail: {bad}"
        );
    }
}
