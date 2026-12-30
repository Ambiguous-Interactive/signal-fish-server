use super::client_certificate_fingerprint;
use rustls_pki_types::CertificateDer;

#[cfg(feature = "tls-aws-lc-rs")]
#[test]
fn aws_lc_rs_offers_ring_suites_and_groups_in_ring_order() {
    let ring = super::ring_provider();
    let aws = super::aws_lc_rs_provider().expect("aws-lc-rs has every ring parameter");
    let suites = |provider: &rustls::crypto::CryptoProvider| {
        provider
            .cipher_suites
            .iter()
            .map(|suite| suite.suite())
            .collect::<Vec<_>>()
    };
    let groups = |provider: &rustls::crypto::CryptoProvider| {
        provider
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect::<Vec<_>>()
    };
    assert_eq!(suites(&aws), suites(&ring));
    assert_eq!(groups(&aws), groups(&ring));
    assert!(!suites(&ring).is_empty() && !groups(&ring).is_empty());
}

#[test]
fn certificate_fingerprint_is_lowercase_sha256_of_exact_der() {
    let certificate = CertificateDer::from(b"authenticated-leaf".to_vec());
    let fingerprint = client_certificate_fingerprint(&certificate);

    assert_eq!(
        fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.fingerprint.as_ref()),
        Some("8dd83ea96bac3f14faf9bf8815f141245166897c602eadbe5142f848521d3217")
    );
    assert_eq!(
        fingerprint.map(|fingerprint| fingerprint.source_header),
        Some("rustls-peer-certificate")
    );
}
