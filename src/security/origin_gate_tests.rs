use super::*;
use axum::http::HeaderValue;

const CURRENT: &str = "current-origin-secret-0123456789";
const PREVIOUS: &str = "previous-origin-secret-012345678";

fn config(previous: Option<&str>, exempt_loopback: bool) -> OriginGateConfig {
    OriginGateConfig {
        enabled: true,
        secret: Some(CURRENT.to_owned()),
        previous_secret: previous.map(str::to_owned),
        exempt_loopback,
        ..OriginGateConfig::default()
    }
}

fn gate(previous: Option<&str>, exempt_loopback: bool) -> OriginGate {
    match OriginGate::from_config(&config(previous, exempt_loopback)) {
        Ok(Some(gate)) => gate,
        other => panic!("the test gate must build: {other:?}"),
    }
}

fn headers(values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(
            "x-signal-fish-origin",
            HeaderValue::from_str(value).expect("test header value"),
        );
    }
    headers
}

fn remote() -> Option<SocketAddr> {
    Some(SocketAddr::from(([203, 0, 113, 7], 443)))
}

fn loopback() -> Option<SocketAddr> {
    Some(SocketAddr::from(([127, 0, 0, 1], 50_000)))
}

#[test]
fn a_disabled_gate_builds_nothing() {
    let config = OriginGateConfig::default();
    assert!(matches!(OriginGate::from_config(&config), Ok(None)));
}

#[test]
fn an_enabled_gate_needs_a_secret() {
    let config = OriginGateConfig {
        enabled: true,
        ..OriginGateConfig::default()
    };
    assert!(matches!(
        OriginGate::from_config(&config),
        Err(OriginGateError::MissingSecret)
    ));
}

#[test]
fn the_current_and_the_previous_secret_pass() {
    let gate = gate(Some(PREVIOUS), false);
    assert!(gate.admits(&headers(&[CURRENT]), remote()));
    assert!(gate.admits(&headers(&[PREVIOUS]), remote()));
}

#[test]
fn a_missing_wrong_or_repeated_header_is_refused() {
    let gate = gate(Some(PREVIOUS), false);
    assert!(!gate.admits(&HeaderMap::new(), remote()));
    assert!(!gate.admits(&headers(&["wrong-origin-secret-0123456789ab"]), remote()));
    assert!(!gate.admits(&headers(&[""]), remote()));
    assert!(!gate.admits(&headers(&[CURRENT, CURRENT]), remote()));
    assert!(!gate.admits(&headers(&["other", CURRENT]), remote()));
}

#[test]
fn without_a_previous_secret_only_the_current_one_passes() {
    let gate = gate(None, false);
    assert!(gate.admits(&headers(&[CURRENT]), remote()));
    assert!(!gate.admits(&headers(&[PREVIOUS]), remote()));
}

#[test]
fn the_header_name_is_case_insensitive() {
    let gate = gate(None, false);
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-signal-fish-origin"),
        HeaderValue::from_static(CURRENT),
    );
    let config = OriginGateConfig {
        header: "X-Signal-Fish-Origin".to_owned(),
        ..config(None, false)
    };
    let mixed_case = OriginGate::from_config(&config)
        .ok()
        .flatten()
        .expect("a mixed-case header name builds");
    assert!(gate.admits(&headers, remote()));
    assert!(mixed_case.admits(&headers, remote()));
}

#[test]
fn loopback_passes_without_the_header_only_when_exempt() {
    let ipv6 = Some(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 50_000)));
    let mapped = Some(SocketAddr::from((
        std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
        50_000,
    )));
    let mapped_remote = Some(SocketAddr::from((
        std::net::Ipv4Addr::new(203, 0, 113, 7).to_ipv6_mapped(),
        443,
    )));
    assert!(!gate(None, false).admits(&HeaderMap::new(), loopback()));
    assert!(!gate(None, false).admits(&HeaderMap::new(), mapped));
    assert!(gate(None, true).admits(&HeaderMap::new(), loopback()));
    assert!(gate(None, true).admits(&HeaderMap::new(), ipv6));
    assert!(gate(None, true).admits(&HeaderMap::new(), mapped));
    assert!(!gate(None, true).admits(&HeaderMap::new(), mapped_remote));
    assert!(!gate(None, true).admits(&HeaderMap::new(), remote()));
    assert!(!gate(None, true).admits(&HeaderMap::new(), None));
}

#[test]
fn allowed_paths_answer_404_after_the_header_check() {
    let config = OriginGateConfig {
        allowed_paths: vec!["/v2/health".to_owned(), "/v2/ws".to_owned()],
        ..config(None, true)
    };
    let gate = OriginGate::from_config(&config)
        .ok()
        .flatten()
        .expect("the test gate builds");
    let with = headers(&[CURRENT]);
    let without = HeaderMap::new();
    assert_eq!(gate.decide(&with, "/v2/ws", remote()), GateDecision::Pass);
    assert_eq!(
        gate.decide(&with, "/v2/health", remote()),
        GateDecision::Pass
    );
    assert_eq!(
        gate.decide(&with, "/metrics", remote()),
        GateDecision::NotFound
    );
    assert_eq!(
        gate.decide(&with, "/v2/ws/", remote()),
        GateDecision::NotFound
    );
    assert_eq!(
        gate.decide(&with, "/v2/wsx", remote()),
        GateDecision::NotFound
    );
    // The header is checked first, as nginx does.
    assert_eq!(
        gate.decide(&without, "/metrics", remote()),
        GateDecision::Forbidden
    );
    assert_eq!(
        gate.decide(&without, "/v2/ws", remote()),
        GateDecision::Forbidden
    );
    // An exempt loopback peer reaches every path, as the loopback port does today.
    assert_eq!(
        gate.decide(&without, "/metrics", loopback()),
        GateDecision::Pass
    );
}

#[test]
fn without_allowed_paths_every_path_passes() {
    let gate = gate(None, false);
    assert_eq!(
        gate.decide(&headers(&[CURRENT]), "/anything", remote()),
        GateDecision::Pass
    );
}

fn source_gate(source: ClientIpSource) -> OriginGate {
    let config = OriginGateConfig {
        client_ip_source: Some(source),
        ..config(None, false)
    };
    match OriginGate::from_config(&config) {
        Ok(Some(gate)) => gate,
        other => panic!("the test gate must build: {other:?}"),
    }
}

fn named(name: &'static str, values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(
            name,
            HeaderValue::from_str(value).expect("test header value"),
        );
    }
    headers
}

#[test]
fn the_cloudfront_viewer_address_gives_the_client() {
    let gate = source_gate(ClientIpSource::CloudfrontViewerAddress);
    let name = "cloudfront-viewer-address";
    for (value, expected) in [
        ("198.51.100.10:46532", "198.51.100.10:46532"),
        ("2001:db8::1:46532", "[2001:db8::1]:46532"),
        ("[2001:db8::1]:46532", "[2001:db8::1]:46532"),
        (" 198.51.100.10:1 ", "198.51.100.10:1"),
    ] {
        let expected: SocketAddr = expected.parse().expect("test address");
        assert_eq!(
            gate.client_addr(&named(name, &[value])),
            Some(expected),
            "{value}"
        );
    }
    for bad in [
        &["198.51.100.10"][..],
        &["not-an-address:1"],
        &["198.51.100.10:99999"],
        &[],
    ] {
        assert_eq!(gate.client_addr(&named(name, bad)), None, "{bad:?}");
    }
    let twice = named(name, &["198.51.100.10:1", "198.51.100.11:2"]);
    assert_eq!(
        gate.client_addr(&twice),
        None,
        "a repeated header is not trusted"
    );
}

#[test]
fn x_forwarded_for_gives_the_last_entry() {
    let gate = source_gate(ClientIpSource::XForwardedFor);
    let name = "x-forwarded-for";
    let ip = |text: &str| Some(SocketAddr::new(text.parse().expect("test ip"), 0));
    assert_eq!(
        gate.client_addr(&named(name, &["198.51.100.10"])),
        ip("198.51.100.10")
    );
    // A client can write the earlier entries; the proxy appends the last.
    assert_eq!(
        gate.client_addr(&named(name, &["203.0.113.66, 198.51.100.10"])),
        ip("198.51.100.10")
    );
    assert_eq!(
        gate.client_addr(&named(name, &["203.0.113.66", "2001:db8::7"])),
        ip("2001:db8::7")
    );
    for bad in [&["198.51.100.10, junk"][..], &[""], &[]] {
        assert_eq!(gate.client_addr(&named(name, bad)), None, "{bad:?}");
    }
}

#[test]
fn without_a_source_there_is_no_client_address() {
    let headers = named("x-forwarded-for", &["198.51.100.10"]);
    assert_eq!(gate(None, false).client_addr(&headers), None);
}

#[test]
fn debug_never_shows_a_secret() {
    let shown = format!(
        "{:?} {:?}",
        gate(Some(PREVIOUS), false),
        config(Some(PREVIOUS), false)
    );
    assert!(!shown.contains(CURRENT), "{shown}");
    assert!(!shown.contains(PREVIOUS), "{shown}");
}
