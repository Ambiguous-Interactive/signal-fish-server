use super::*;
use uuid::Uuid;

/// RFC 2202, HMAC-SHA1 Test Case 2: key = "Jefe", data = "what do ya want for
/// nothing?" ⇒ HMAC-SHA1 hex `effcdf6ae5eb2fa2d27416d5f184df9c259a7c79`. The
/// base64 of those 20 bytes is `7/zfauXrL6LSdBbV8YTfnCWafHk=` — this anchors
/// our HMAC building block to a published vector so a crate swap can't silently
/// change the crypto.
#[test]
fn hmac_sha1_base64_matches_rfc2202_case2() {
    let got = hmac_sha1_base64(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(got.as_deref(), Some("7/zfauXrL6LSdBbV8YTfnCWafHk="));

    // Cross-check the base64 against the canonical hex digest, so the literal
    // above is provably the same 20 bytes RFC 2202 publishes.
    let raw = BASE64
        .decode(got.unwrap_or_default())
        .expect("our own base64 decodes");
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79");
}

#[test]
fn username_is_expiry_colon_player_id() {
    let player_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    let creds =
        mint_turn_credentials("secret", player_id, 1_700_000_000).expect("HMAC accepts any key");
    assert_eq!(
        creds.username,
        "1700000000:00000000-0000-0000-0000-000000000001"
    );
}

#[test]
fn minting_is_deterministic() {
    let player_id = Uuid::new_v4();
    let a = mint_turn_credentials("secret", player_id, 1_700_000_000).expect("mint");
    let b = mint_turn_credentials("secret", player_id, 1_700_000_000).expect("mint");
    assert_eq!(a, b);
}

#[test]
fn different_player_ids_differ_in_username_and_credential() {
    let p1 = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    let p2 = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
    let a = mint_turn_credentials("secret", p1, 1_700_000_000).expect("mint");
    let b = mint_turn_credentials("secret", p2, 1_700_000_000).expect("mint");
    assert_ne!(a.username, b.username);
    assert_ne!(a.credential, b.credential);
}

#[test]
fn different_expiry_differs_in_username_and_credential() {
    let player_id = Uuid::new_v4();
    let a = mint_turn_credentials("secret", player_id, 1_700_000_000).expect("mint");
    let b = mint_turn_credentials("secret", player_id, 1_700_000_001).expect("mint");
    assert_ne!(a.username, b.username);
    assert_ne!(a.credential, b.credential);
}

#[test]
fn different_secret_differs_in_credential_only() {
    // The username does not embed the secret, so it is unchanged; only the
    // HMAC-derived credential differs.
    let player_id = Uuid::new_v4();
    let a = mint_turn_credentials("secret-a", player_id, 1_700_000_000).expect("mint");
    let b = mint_turn_credentials("secret-b", player_id, 1_700_000_000).expect("mint");
    assert_eq!(a.username, b.username);
    assert_ne!(a.credential, b.credential);
}

#[test]
fn empty_secret_still_produces_output() {
    // HMAC allows an empty key, so minting succeeds (Some) and never
    // degrades to an unusable empty credential. The empty-secret case is
    // rejected at the config layer (TurnConfig::validate), not here.
    let player_id = Uuid::new_v4();
    let creds = mint_turn_credentials("", player_id, 1_700_000_000).expect("HMAC accepts any key");
    assert!(!creds.credential.is_empty());
}

#[test]
fn turn_expiry_saturates_instead_of_wrapping() {
    // A pathological TTL must never mint a past-dated credential.
    assert_eq!(turn_expiry_unix(1_000, 3_600), 4_600);
    assert_eq!(turn_expiry_unix(i64::MAX, 1), i64::MAX);
    assert_eq!(turn_expiry_unix(0, u64::MAX), i64::MAX);
}

fn enabled_static_turn() -> TurnConfig {
    TurnConfig {
        enabled: true,
        static_auth_secret: "super-secret".to_string(),
        urls: vec!["turn:turn.example.com:3478".to_string()],
        stun_urls: vec!["stun:stun.l.google.com:19302".to_string()],
        credential_ttl_secs: 3600,
    }
}

#[test]
fn build_ice_disabled_yields_only_stun() {
    let turn = TurnConfig {
        enabled: false,
        ..enabled_static_turn()
    };
    let servers = build_ice_servers(&turn, Uuid::new_v4(), 1_000);
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].urls, vec!["stun:stun.l.google.com:19302"]);
    assert!(servers[0].username.is_none());
    assert!(servers[0].credential.is_none());
}

#[test]
fn build_ice_disabled_and_no_stun_yields_empty() {
    let turn = TurnConfig {
        enabled: false,
        stun_urls: Vec::new(),
        ..enabled_static_turn()
    };
    assert!(build_ice_servers(&turn, Uuid::new_v4(), 1_000).is_empty());
}

#[test]
fn build_ice_static_secret_yields_stun_then_turn() {
    let turn = enabled_static_turn();
    let player_id = Uuid::new_v4();
    let now = 1_700_000_000;
    let servers = build_ice_servers(&turn, player_id, now);

    assert_eq!(servers.len(), 2, "STUN entry followed by TURN entry");
    // STUN first, credential-less.
    assert_eq!(servers[0].urls, vec!["stun:stun.l.google.com:19302"]);
    assert!(servers[0].username.is_none());
    // TURN second, with minted creds for this expiry.
    assert_eq!(servers[1].urls, vec!["turn:turn.example.com:3478"]);
    let expected_expiry = now + 3600;
    let username = servers[1].username.as_ref().expect("turn has a username");
    assert!(username.starts_with(&format!("{expected_expiry}:")));
    assert_eq!(username, &format!("{expected_expiry}:{player_id}"));
    let credential = servers[1]
        .credential
        .as_ref()
        .expect("turn has a credential");
    assert!(!credential.is_empty());
    // Credential must be valid standard base64.
    assert!(BASE64.decode(credential).is_ok());
}

#[test]
fn build_ice_distinct_players_share_expiry_but_differ_in_creds() {
    let turn = enabled_static_turn();
    let now = 1_700_000_000;
    let p1 = Uuid::new_v4();
    let p2 = Uuid::new_v4();
    let a = build_ice_servers(&turn, p1, now);
    let b = build_ice_servers(&turn, p2, now);

    let a_user = a[1].username.as_ref().unwrap();
    let b_user = b[1].username.as_ref().unwrap();
    let expected_expiry = now + 3600;
    // Same expiry prefix (one `now` per finalize), distinct ids ⇒ distinct creds.
    assert!(a_user.starts_with(&format!("{expected_expiry}:")));
    assert!(b_user.starts_with(&format!("{expected_expiry}:")));
    assert_ne!(a_user, b_user);
    assert_ne!(a[1].credential, b[1].credential);
}

#[test]
fn build_ice_static_secret_without_turn_urls_yields_only_stun() {
    // Enabled static_secret but no TURN urls: contributes STUN only (the TURN
    // entry needs at least one url). `validate` rejects this at the config
    // layer, but the builder is defensive.
    let turn = TurnConfig {
        urls: Vec::new(),
        ..enabled_static_turn()
    };
    let servers = build_ice_servers(&turn, Uuid::new_v4(), 1_000);
    assert_eq!(servers.len(), 1);
    assert!(servers[0].username.is_none());
}

#[test]
fn build_ice_carries_all_stun_and_turn_urls() {
    let turn = TurnConfig {
        urls: vec![
            "turn:turn.example.com:3478".to_string(),
            "turns:turn.example.com:5349".to_string(),
        ],
        stun_urls: vec![
            "stun:stun.l.google.com:19302".to_string(),
            "stun:stun1.l.google.com:19302".to_string(),
        ],
        ..enabled_static_turn()
    };
    let servers = build_ice_servers(&turn, Uuid::new_v4(), 1_000);
    assert_eq!(servers[0].urls.len(), 2);
    assert_eq!(servers[1].urls.len(), 2);
}
