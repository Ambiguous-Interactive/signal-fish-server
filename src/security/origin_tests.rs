use super::*;

#[test]
fn origin_policy_matches_exact_configured_browser_origins() {
    let policy = OriginPolicy::parse("https://game.example, http://localhost:3000")
        .expect("parse explicit origin allowlist");

    for (origin, expected) in [
        (Some("https://game.example"), true),
        (Some("http://localhost:3000"), true),
        (Some("https://evil.example"), false),
        (None, true),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(origin) = origin {
            headers.insert(ORIGIN, HeaderValue::from_static(origin));
        }
        assert_eq!(
            policy.allows_upgrade(&headers),
            expected,
            "origin={origin:?}"
        );
    }
}

#[test]
fn wildcard_origin_policy_accepts_every_upgrade_origin() {
    let policy = OriginPolicy::parse("*").expect("parse wildcard policy");
    let mut headers = HeaderMap::new();
    headers.append(ORIGIN, HeaderValue::from_static("https://one.example"));
    headers.append(ORIGIN, HeaderValue::from_static("https://two.example"));

    assert!(policy.allows_upgrade(&headers));
}

#[test]
fn explicit_origin_policy_rejects_ambiguous_duplicate_headers() {
    let policy = OriginPolicy::parse("https://game.example").expect("parse policy");
    let mut headers = HeaderMap::new();
    headers.append(ORIGIN, HeaderValue::from_static("https://game.example"));
    headers.append(ORIGIN, HeaderValue::from_static("https://game.example"));

    assert!(!policy.allows_upgrade(&headers));
}

#[test]
fn opaque_null_origin_must_be_configured_explicitly() {
    let null_policy = OriginPolicy::parse("null").expect("parse opaque Origin policy");
    let http_policy = OriginPolicy::parse("https://game.example").expect("parse HTTP policy");
    let mut headers = HeaderMap::new();
    headers.insert(ORIGIN, HeaderValue::from_static("null"));

    assert!(null_policy.allows_upgrade(&headers));
    assert!(!http_policy.allows_upgrade(&headers));
}

#[test]
fn invalid_origin_configuration_fails_closed() {
    let out_of_range_port = format!("https://game.example:{}", u32::from(u16::MAX) + 1);
    assert!(
        OriginPolicy::parse(&out_of_range_port).is_err(),
        "out-of-range port: {out_of_range_port:?} must be rejected"
    );

    for (configured, reason) in [
        ("", "blank value"),
        ("https://game.example,", "blank list entry"),
        ("https://game.example,*", "mixed wildcard"),
        ("ws://game.example", "WebSocket rather than page scheme"),
        (
            "HTTPS://game.example",
            "uppercase scheme is not browser-canonical",
        ),
        ("https://game.example/path", "path"),
        ("https://game.example?query", "query"),
        ("https://user@game.example", "user information"),
        (
            "https://GAME.example",
            "uppercase host is not browser-canonical",
        ),
        (
            "https://game.example:443",
            "default port is omitted by browsers",
        ),
        (
            "http://game.example:80",
            "default port is omitted by browsers",
        ),
        ("https://game.example:", "empty trailing port"),
        ("http://127.1", "IPv4 shorthand"),
        ("http://0x7f000001", "hexadecimal IPv4"),
        ("http://[0:0:0:0:0:0:0:1]:3000", "uncompressed IPv6"),
    ] {
        assert!(
            OriginPolicy::parse(configured).is_err(),
            "{reason}: {configured:?} must be rejected"
        );
    }
}

#[test]
fn canonical_non_default_ports_and_ipv6_origins_are_accepted() {
    for configured in [
        "https://game.example:8443",
        "http://localhost:3000",
        "http://[::1]:3000",
    ] {
        assert!(
            OriginPolicy::parse(configured).is_ok(),
            "canonical serialized origin must be accepted: {configured:?}"
        );
    }
}

#[test]
fn invalid_configuration_fallback_rejects_originless_upgrades() {
    assert!(!OriginPolicy::deny_all_upgrades().allows_upgrade(&HeaderMap::new()));
}
