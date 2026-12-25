#![cfg(feature = "tls")]

use signal_fish_server::config::{ClientAuthMode, TlsCryptoProvider, TlsServerConfig};
use signal_fish_server::security::build_rustls_config;

#[test]
fn m_tls_config_uses_an_explicit_crypto_provider() {
    let workdir = tempfile::tempdir().expect("create TLS fixture directory");
    let cert_path = workdir.path().join("cert.pem");
    let key_path = workdir.path().join("key.pem");
    std::fs::write(&cert_path, include_bytes!("fixtures/tls/cert.pem"))
        .expect("write certificate fixture");
    std::fs::write(&key_path, include_bytes!("fixtures/tls/key.pem"))
        .expect("write private-key fixture");
    let tls = TlsServerConfig {
        enabled: true,
        certificate_path: Some(cert_path.to_string_lossy().into_owned()),
        private_key_path: Some(key_path.to_string_lossy().into_owned()),
        client_ca_cert_path: Some(cert_path.to_string_lossy().into_owned()),
        client_auth: ClientAuthMode::Require,
        crypto_provider: TlsCryptoProvider::Ring,
        lean_buffers: true,
    };

    build_rustls_config(&tls)
        .expect("explicit ring selection must work when the graph enables multiple providers");
}

/// A reload swaps in the files' new certificate; a failed reload keeps the
/// running one (#1975).
#[test]
fn reload_swaps_the_certificate_and_a_failed_reload_keeps_it() {
    use signal_fish_server::security::reload_rustls_config;
    use std::sync::Arc;

    let workdir = tempfile::tempdir().expect("create TLS fixture directory");
    let cert_path = workdir.path().join("fullchain.pem");
    let key_path = workdir.path().join("privkey.pem");
    std::fs::write(&cert_path, include_bytes!("fixtures/tls/server-cert.pem"))
        .expect("write certificate fixture");
    std::fs::write(&key_path, include_bytes!("fixtures/tls/server-key.pem"))
        .expect("write private-key fixture");
    let tls = TlsServerConfig {
        enabled: true,
        certificate_path: Some(cert_path.to_string_lossy().into_owned()),
        private_key_path: Some(key_path.to_string_lossy().into_owned()),
        client_ca_cert_path: None,
        client_auth: ClientAuthMode::None,
        crypto_provider: TlsCryptoProvider::Ring,
        lean_buffers: true,
    };
    let config = build_rustls_config(&tls).expect("the original certificate loads");
    let original = config.get_inner();

    std::fs::write(&cert_path, b"not a certificate").expect("corrupt the certificate");
    assert!(reload_rustls_config(&config, &tls).is_err());
    assert!(
        Arc::ptr_eq(&original, &config.get_inner()),
        "a failed reload must keep the running certificate"
    );

    std::fs::write(
        &cert_path,
        include_bytes!("fixtures/tls/server-renewed-cert.pem"),
    )
    .expect("write the renewed certificate");
    std::fs::write(
        &key_path,
        include_bytes!("fixtures/tls/server-renewed-key.pem"),
    )
    .expect("write the renewed private key");
    reload_rustls_config(&config, &tls).expect("the renewed certificate loads");
    assert!(
        !Arc::ptr_eq(&original, &config.get_inner()),
        "a successful reload must swap the configuration"
    );
}

/// The server certificate fixtures, copied into a temporary directory.
fn server_tls(provider: TlsCryptoProvider) -> (tempfile::TempDir, TlsServerConfig) {
    let workdir = tempfile::tempdir().expect("create TLS fixture directory");
    let cert_path = workdir.path().join("server-cert.pem");
    let key_path = workdir.path().join("server-key.pem");
    std::fs::write(&cert_path, include_bytes!("fixtures/tls/server-cert.pem"))
        .expect("write certificate fixture");
    std::fs::write(&key_path, include_bytes!("fixtures/tls/server-key.pem"))
        .expect("write private-key fixture");
    let tls = TlsServerConfig {
        enabled: true,
        certificate_path: Some(cert_path.to_string_lossy().into_owned()),
        private_key_path: Some(key_path.to_string_lossy().into_owned()),
        client_ca_cert_path: None,
        client_auth: ClientAuthMode::None,
        crypto_provider: provider,
        lean_buffers: true,
    };
    (workdir, tls)
}

/// What a finished handshake negotiated.
#[derive(Debug, PartialEq)]
struct Negotiated {
    protocol: Option<rustls::ProtocolVersion>,
    suite: Option<rustls::CipherSuite>,
    group: Option<rustls::NamedGroup>,
    kind: Option<rustls::HandshakeKind>,
}

/// Runs a full in-memory handshake against the server configuration with a
/// ring client that trusts the fixture CA and offers `groups` in this order.
/// The client sends a key share for the first group.
fn handshake(
    server: std::sync::Arc<rustls::ServerConfig>,
    groups: &[&'static dyn rustls::crypto::SupportedKxGroup],
) -> Result<Negotiated, rustls::Error> {
    use rustls_pki_types::{pem::PemObject, CertificateDer, ServerName};
    use std::sync::Arc;

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(include_bytes!("fixtures/tls/cert.pem")).unwrap())
        .unwrap();
    #[allow(deprecated)] // ring is the provider that the server uses.
    let provider = rustls::crypto::CryptoProvider {
        kx_groups: groups.to_vec(),
        ..rustls::crypto::ring::default_provider()
    };
    let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut client = rustls::ClientConnection::new(
        Arc::new(client_config),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut server = rustls::ServerConnection::new(server).unwrap();

    let mut rounds = 0;
    while client.is_handshaking() || server.is_handshaking() {
        rounds += 1;
        assert!(rounds < 16, "the handshake did not finish");
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let mut reader = wire.as_slice();
        while !reader.is_empty() {
            server.read_tls(&mut reader).unwrap();
        }
        server.process_new_packets()?;
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let mut reader = wire.as_slice();
        while !reader.is_empty() {
            client.read_tls(&mut reader).unwrap();
        }
        client.process_new_packets()?;
    }
    Ok(Negotiated {
        protocol: server.protocol_version(),
        suite: server.negotiated_cipher_suite().map(|suite| suite.suite()),
        group: server
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        kind: server.handshake_kind(),
    })
}

/// A client that sends an X25519 or P-256 key share connects in one round
/// trip, also when it lists P-384. rustls 0.23.49 servers prefer P-384 to the
/// share that the client sent, which costs one more round trip and a slower
/// key exchange for each connection.
#[test]
fn a_client_with_an_x25519_or_p256_share_needs_no_second_round_trip() {
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    use rustls::{HandshakeKind, NamedGroup};

    let (_workdir, tls) = server_tls(TlsCryptoProvider::Ring);
    let server = build_rustls_config(&tls).expect("ring builds").get_inner();
    for (client, groups, group, kind) in [
        (
            "browsers and OpenSSL",
            &[X25519, SECP256R1, SECP384R1][..],
            NamedGroup::X25519,
            HandshakeKind::Full,
        ),
        (
            "P-256 first",
            &[SECP256R1, X25519, SECP384R1],
            NamedGroup::secp256r1,
            HandshakeKind::Full,
        ),
        (
            "NIST curves only",
            &[SECP256R1, SECP384R1],
            NamedGroup::secp256r1,
            HandshakeKind::Full,
        ),
        (
            "rustls 0.23.49 defaults",
            &[SECP384R1, X25519, SECP256R1],
            NamedGroup::X25519,
            HandshakeKind::FullWithHelloRetryRequest,
        ),
    ] {
        let negotiated = handshake(server.clone(), groups).expect(client);
        assert_eq!(
            (negotiated.group, negotiated.kind),
            (Some(group), Some(kind)),
            "{client}"
        );
    }
    handshake(server, &[SECP384R1]).expect_err("the server does not offer P-384");
}

/// #2041: an aws-lc-rs server negotiates exactly what a ring server does.
#[cfg(feature = "tls-aws-lc-rs")]
#[test]
fn aws_lc_rs_server_negotiates_the_same_parameters_as_ring() {
    let mut negotiated = Vec::new();
    for (provider, key_provider) in [
        (TlsCryptoProvider::Ring, "Ring"),
        (TlsCryptoProvider::AwsLcRs, "AwsLcRs"),
    ] {
        let (_workdir, tls) = server_tls(provider);
        let server = build_rustls_config(&tls)
            .expect("the provider builds a server configuration")
            .get_inner();
        let used = format!("{:?}", server.crypto_provider().key_provider);
        assert!(
            used.contains(key_provider),
            "{provider}: key provider {used}"
        );
        let groups = rustls::crypto::ring::ALL_KX_GROUPS;
        let result = handshake(server, groups).expect("the handshake finishes");
        assert!(result.protocol.is_some() && result.suite.is_some() && result.group.is_some());
        negotiated.push(result);
    }
    assert_eq!(negotiated[0], negotiated[1]);
}

/// Without the `tls-aws-lc-rs` feature, the builder refuses aws-lc-rs, and
/// ring still completes a handshake.
#[cfg(not(feature = "tls-aws-lc-rs"))]
#[test]
fn aws_lc_rs_is_refused_without_its_cargo_feature() {
    let (_workdir, tls) = server_tls(TlsCryptoProvider::AwsLcRs);
    let error = build_rustls_config(&tls).expect_err("aws-lc-rs is not compiled in");
    assert!(
        error.to_string().contains("`tls-aws-lc-rs` Cargo feature"),
        "unexpected error: {error}"
    );

    let (_workdir, tls) = server_tls(TlsCryptoProvider::Ring);
    let server = build_rustls_config(&tls).expect("ring builds").get_inner();
    let groups = rustls::crypto::ring::ALL_KX_GROUPS;
    let negotiated = handshake(server, groups).expect("the handshake finishes");
    assert!(
        negotiated.protocol.is_some() && negotiated.suite.is_some() && negotiated.group.is_some()
    );
}
