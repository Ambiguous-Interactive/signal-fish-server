#![cfg(feature = "tls")]

use signal_fish_server::config::{ClientAuthMode, TlsServerConfig};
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
