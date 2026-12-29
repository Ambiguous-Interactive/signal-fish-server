use super::EnhancedGameServer;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

/// Deterministic 32-byte test seed from a label.
fn seed(label: &[u8]) -> [u8; 32] {
    Sha256::digest(label).into()
}

fn key_config(signing: &SigningKey) -> crate::config::ConnectTokenConfig {
    crate::config::ConnectTokenConfig {
        public_key: base64::engine::general_purpose::STANDARD.encode(signing.verifying_key()),
        public_key_path: None,
        required: false,
    }
}

fn security_with_key(signing: &SigningKey) -> crate::config::SecurityConfig {
    crate::config::SecurityConfig {
        connect_token: Some(key_config(signing)),
        ..crate::config::SecurityConfig::default()
    }
}

fn mint(signing: &SigningKey, app_id: &str, exp: i64, nonce: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let payload = serde_json::json!({ "app_id": app_id, "exp": exp, "nonce": nonce });
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let signed = format!("sfct_v1.{payload_b64}");
    let signature = signing.sign(signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
}

/// Current Unix seconds, matching the wall clock the server verifies
/// against.
fn unix_now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs(),
    )
    .expect("unix seconds fit i64")
}

async fn test_server() -> anyhow::Result<std::sync::Arc<EnhancedGameServer>> {
    EnhancedGameServer::new(
        super::ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        crate::database::DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
}

/// Issue #517: install/verify round trip, fail-closed refusal before any
/// key is installed, and reload rotation + removal semantics.
#[tokio::test]
async fn connect_token_key_installs_verifies_rotates_and_removes() {
    let server = test_server().await.expect("server constructs");

    // Fail closed: a presented token without any configured key.
    assert!(matches!(
        server.verify_connect_token("app", "sfct_v1.A.B"),
        Err(crate::security::connect_token::ConnectTokenError::NoKeyConfigured)
    ));

    let signing = SigningKey::from_bytes(&seed(b"server-key"));
    assert!(server
        .install_connect_token_key(&security_with_key(&signing))
        .expect("valid key installs"));

    let now = unix_now();
    let token = mint(&signing, "mb_app_one", now + 120, "nonce-1");
    server
        .verify_connect_token("mb_app_one", &token)
        .expect("a freshly minted token for the right app verifies");
    // Expiry and binding failures surface as the one wire-relevant
    // rejection class.
    assert!(server.verify_connect_token("other-app", &token).is_err());
    assert!(server
        .verify_connect_token("mb_app_one", &mint(&signing, "mb_app_one", now - 1, "n"))
        .is_err());

    // Rotation: a new key verifies new tokens and refuses old ones.
    let rotated = SigningKey::from_bytes(&seed(b"rotated-key"));
    assert!(server
        .install_connect_token_key(&security_with_key(&rotated))
        .expect("rotated key installs"));
    assert!(server.verify_connect_token("mb_app_one", &token).is_err());
    let fresh = mint(&rotated, "mb_app_one", now + 120, "nonce-2");
    server
        .verify_connect_token("mb_app_one", &fresh)
        .expect("token minted by the rotated key verifies");

    // Removal refuses presented tokens again.
    let removed = crate::config::SecurityConfig {
        connect_token: None,
        ..crate::config::SecurityConfig::default()
    };
    assert!(!server
        .install_connect_token_key(&removed)
        .expect("removal applies"));
    assert!(matches!(
        server.verify_connect_token("mb_app_one", &fresh),
        Err(crate::security::connect_token::ConnectTokenError::NoKeyConfigured)
    ));
}

/// A corrupt configured key is rejected by the installer without
/// touching the running key (the SIGHUP fail-closed contract).
#[tokio::test]
async fn corrupt_key_is_refused_and_keeps_the_running_key() {
    let server = test_server().await.expect("server constructs");
    let signing = SigningKey::from_bytes(&seed(b"running-key"));
    server
        .install_connect_token_key(&security_with_key(&signing))
        .expect("valid key installs");

    let corrupt = crate::config::SecurityConfig {
        connect_token: Some(crate::config::ConnectTokenConfig {
            public_key: "not-a-valid-key".to_string(),
            public_key_path: None,
            required: false,
        }),
        ..crate::config::SecurityConfig::default()
    };
    let error = server
        .install_connect_token_key(&corrupt)
        .expect_err("corrupt key must be refused");
    assert!(
        error.to_string().contains("security.connect_token"),
        "the error must name the config seam: {error}"
    );

    // The running key still verifies.
    let now = unix_now();
    let token = mint(&signing, "app", now + 60, "n");
    server
        .verify_connect_token("app", &token)
        .expect("the running key survives the failed install");
}

/// The server-global enforcement posture (issue #574) installs with the
/// key and survives a failed install untouched, exactly like the key
/// itself.
#[tokio::test]
async fn enforcement_posture_installs_and_survives_failed_installs() {
    let server = test_server().await.expect("server constructs");
    assert!(
        !server.connect_token_required(),
        "no posture is armed on a fresh server"
    );

    let signing = SigningKey::from_bytes(&seed(b"posture-key"));
    let mut security = crate::config::SecurityConfig {
        connect_token: Some(key_config(&signing)),
        ..crate::config::SecurityConfig::default()
    };
    security.connect_token.as_mut().expect("key set").required = true;
    server
        .install_connect_token_key(&security)
        .expect("valid key installs");
    assert!(server.connect_token_required());

    // A corrupt install (required arm, but a broken key) is rejected
    // before either store is touched: the running posture stays armed.
    let mut corrupt = crate::config::SecurityConfig {
        connect_token: Some(key_config(&signing)),
        ..crate::config::SecurityConfig::default()
    };
    corrupt.connect_token.as_mut().expect("key set").public_key = "not-a-valid-key".to_string();
    corrupt.connect_token.as_mut().expect("key set").required = true;
    assert!(server.install_connect_token_key(&corrupt).is_err());
    assert!(server.connect_token_required());

    // Re-arming with the flag off (key still configured) disarms it.
    server
        .install_connect_token_key(&security_with_key(&signing))
        .expect("optional posture installs");
    assert!(!server.connect_token_required());

    // Removing the block disarms a formerly-required deployment too.
    let removed = crate::config::SecurityConfig {
        connect_token: None,
        ..crate::config::SecurityConfig::default()
    };
    server
        .install_connect_token_key(&removed)
        .expect("removal applies");
    assert!(!server.connect_token_required());
}
