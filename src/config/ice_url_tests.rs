use super::*;

#[test]
fn accepts_each_allowed_scheme_case_insensitively() {
    for url in [
        "stun:host",
        "STUN:host",
        "stuns:host",
        "turn:host:3478?transport=udp",
        "TURNS:host",
        "turn:[2001:db8::1]:3478",
    ] {
        assert!(
            check_url_scheme(url, ICE_SCHEMES).is_ok(),
            "{url:?} must be accepted"
        );
    }
}

#[test]
fn rejects_wrong_scheme_missing_colon_empty_remainder_and_space_in_scheme() {
    for url in [
        "http://example.com",
        "relay:foo",
        "no-colon",
        "stun:",
        "stun: ",
        "stun:\t",
        "turn: ",
        "stun :host",
    ] {
        assert!(
            check_url_scheme(url, ICE_SCHEMES).is_err(),
            "{url:?} must be rejected"
        );
    }
}

#[test]
fn rejects_whitespace_and_control_characters_inside_the_remainder() {
    // An embedded space, tab, newline, NUL, or other control character makes
    // the URL unparsable for every browser-side `RTCIceServer.urls` grammar
    // (RFC 3986/7065), so admitting it at startup would broadcast an entry
    // that can only fail at client gather time — exactly what this module
    // exists to prevent. Only whitespace-*only* remainders were rejected
    // before; embedded ones must be rejected too.
    for url in [
        "turn: host",
        "turn:host ",
        "turn:host\t",
        "turn:ho st",
        "turn:ho\nst",
        "turn:ho\u{0}st",
        "stun:ho\u{a0}st",
        "turns:\u{1f}host",
    ] {
        assert!(
            check_url_scheme(url, TURN_SCHEMES).is_err(),
            "{url:?} must be rejected by the TURN scheme list"
        );
        assert!(
            check_url_scheme(url, ICE_SCHEMES).is_err(),
            "{url:?} must be rejected by the ICE scheme list"
        );
    }
    // The documented happy paths stay green: query strings and IPv6
    // brackets carry no whitespace or control characters.
    assert!(check_url_scheme("turn:host:3478?transport=udp", TURN_SCHEMES).is_ok());
    assert!(check_url_scheme("turn:[2001:db8::1]:3478", TURN_SCHEMES).is_ok());
}

#[test]
fn scheme_lists_are_scoped_per_config_field() {
    assert!(check_url_scheme("stun:host", TURN_SCHEMES).is_err());
    assert!(check_url_scheme("turn:host", STUN_SCHEMES).is_err());
    assert!(check_url_scheme("turns:host", TURN_SCHEMES).is_ok());
    assert!(check_url_scheme("stuns:host", STUN_SCHEMES).is_ok());
}

#[test]
fn error_names_the_offending_url_and_the_allowed_schemes() {
    let err = check_url_scheme("relay:foo", TURN_SCHEMES).expect_err("rejected");
    assert!(err.contains("turn:, turns:"), "allowed list present: {err}");
    assert!(err.contains("relay:foo"), "offending URL present: {err}");
}

#[test]
fn duplicate_warning_is_a_warning_only() {
    // No panic, no error value — the helper only logs. Exercise both the
    // duplicate and the all-unique path for coverage of the gating branch.
    warn_on_duplicate_urls("test.block", ["a:1", "a:1", "b:2"]);
    warn_on_duplicate_urls("test.block", ["a:1", "b:2"]);
}
