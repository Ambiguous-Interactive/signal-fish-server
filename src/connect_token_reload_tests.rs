use base64::Engine as _;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use signal_fish_server::config;
use signal_fish_server::config::{
    AppRegistrationEntry, ConnectTokenConfig, CoordinationConfig, MetricsConfig, ProtocolConfig,
    RelayTypeConfig, SecurityConfig, SessionConfig, TransportSecurityConfig, TurnConfig,
};
use signal_fish_server::database::DatabaseConfig;
use signal_fish_server::server::{EnhancedGameServer, ServerConfig};
use std::sync::Arc;

use super::reload_allowed_apps_from_config;

fn seed(label: &[u8]) -> [u8; 32] {
    Sha256::digest(label).into()
}

fn key_config(signing: &SigningKey) -> ConnectTokenConfig {
    ConnectTokenConfig {
        public_key: base64::engine::general_purpose::STANDARD.encode(signing.verifying_key()),
        public_key_path: None,
        required: false,
    }
}

fn security_with(signing: &SigningKey) -> SecurityConfig {
    SecurityConfig {
        connect_token: Some(key_config(signing)),
        ..SecurityConfig::default()
    }
}

fn loaded_config(
    security: SecurityConfig,
) -> Result<anyhow::Result<config::Config>, tokio::task::JoinError> {
    let mut cfg = config::Config {
        security,
        ..config::Config::default()
    };
    // Default-on metrics auth with no token fails security validation;
    // the reload must pass that gate to reach the key swap.
    cfg.security.require_metrics_auth = false;
    Ok(Ok(cfg))
}

async fn test_server() -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig::default(),
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        SessionConfig::default(),
        TurnConfig::default(),
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("server constructs")
}

fn mint(signing: &SigningKey, app_id: &str, ttl_secs: i64) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs(),
    )
    .expect("unix seconds fit i64");
    let payload = serde_json::json!({ "app_id": app_id, "exp": now + ttl_secs, "nonce": "n" });
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let signed = format!("sfct_v1.{payload_b64}");
    let signature = signing.sign(signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
}

/// The SIGHUP glue (issue #517): a valid reload rotates the key, a
/// corrupt key keeps the running key verifying, a removed block disables
/// verification, and an allowlist-invalid config is skipped before the
/// key reload is even attempted.
#[tokio::test]
async fn sighup_reload_rotates_keeps_and_removes_the_connect_token_key() {
    let server = test_server().await;
    let first = SigningKey::from_bytes(&seed(b"reload-first"));
    let second = SigningKey::from_bytes(&seed(b"reload-second"));

    // Startup install of key one.
    assert!(server
        .install_connect_token_key(&security_with(&first))
        .expect("initial key installs"));

    // SIGHUP with key two: the rotation applies and old tokens stop
    // verifying.
    reload_allowed_apps_from_config(&server, loaded_config(security_with(&second))).await;
    assert!(server.connect_token_verification_enabled());
    assert!(server
        .verify_connect_token("app", &mint(&first, "app", 60))
        .is_err());
    server
        .verify_connect_token("app", &mint(&second, "app", 60))
        .expect("the reloaded key verifies fresh tokens");

    // SIGHUP with a corrupt key: the config validation gate rejects the
    // key before install, so the reload fails closed onto the
    // running key.
    let corrupt = SecurityConfig {
        connect_token: Some(ConnectTokenConfig {
            public_key: "not-a-key".to_string(),
            public_key_path: None,
            required: false,
        }),
        ..SecurityConfig::default()
    };
    reload_allowed_apps_from_config(&server, loaded_config(corrupt)).await;
    assert!(
        server.connect_token_verification_enabled(),
        "a corrupt reload must keep the running key"
    );
    server
        .verify_connect_token("app", &mint(&second, "app", 60))
        .expect("the running key survives the corrupt reload");

    // SIGHUP with the block removed: verification is disabled and
    // presented tokens are refused.
    reload_allowed_apps_from_config(&server, loaded_config(SecurityConfig::default())).await;
    assert!(!server.connect_token_verification_enabled());
    assert!(matches!(
        server.verify_connect_token("app", &mint(&second, "app", 60)),
        Err(signal_fish_server::security::connect_token::ConnectTokenError::NoKeyConfigured)
    ));
}

/// The enforcement posture (issue #574) reloads with the key on the
/// SIGHUP path: arming and disarming flow through the full
/// reload-allowed-apps pipeline, and a corrupt-key reload keeps the
/// running posture.
#[tokio::test]
async fn sighup_reload_swaps_the_enforcement_posture_with_the_key() {
    let server = test_server().await;
    let signing = SigningKey::from_bytes(&seed(b"posture-reload"));
    assert!(!server.connect_token_required());

    // Arm through a full SIGHUP reload.
    let mut required = security_with(&signing);
    required.connect_token.as_mut().expect("key set").required = true;
    reload_allowed_apps_from_config(&server, loaded_config(required)).await;
    assert!(server.connect_token_required());

    // A corrupt-key reload keeps the armed posture.
    let mut corrupt = security_with(&signing);
    corrupt.connect_token.as_mut().expect("key set").public_key = "not-a-key".to_string();
    corrupt.connect_token.as_mut().expect("key set").required = true;
    reload_allowed_apps_from_config(&server, loaded_config(corrupt)).await;
    assert!(
        server.connect_token_required(),
        "a corrupt reload must keep the running posture"
    );

    // Disarm through a reload with the flag off (key still configured).
    reload_allowed_apps_from_config(&server, loaded_config(security_with(&signing))).await;
    assert!(!server.connect_token_required());
}

fn app_entry(app_id: &str) -> AppRegistrationEntry {
    AppRegistrationEntry {
        app_id: app_id.to_string(),
        app_name: app_id.to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: None,
    }
}

async fn allowlist_test_server() -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        ServerConfig {
            app_id_allowlist_enabled: true,
            ..ServerConfig::default()
        },
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        SessionConfig::default(),
        TurnConfig::default(),
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("allowlist server constructs")
}

/// Re-applying a set reports an empty diff exactly when that set is the
/// running set, so the probe observes the allowlist through the public
/// reload API without a socket handshake.
async fn running_allowlist_is_exactly(server: &EnhancedGameServer, app_ids: &[&str]) -> bool {
    let applied: Vec<String> = app_ids.iter().map(|id| (*id).to_string()).collect();
    let entries = applied.iter().map(|id| app_entry(id)).collect();
    match server.reload_allowed_apps(entries) {
        Ok(diff) => diff.applied && diff.added.is_empty() && diff.removed.is_empty(),
        Err(_) => false,
    }
}

/// A SIGHUP config that fails security validation must apply nothing
/// (issue #647 reload-boundary review): the running allowlist, the
/// running key, and the running enforcement posture all survive, even
/// when the rejected config also carries a new key, an armed posture,
/// and a fresh allowlist set.
#[tokio::test]
async fn sighup_security_invalid_config_keeps_the_running_allowlist_and_key() {
    let server = allowlist_test_server().await;
    let first = SigningKey::from_bytes(&seed(b"reload-invalid-first"));
    let second = SigningKey::from_bytes(&seed(b"reload-invalid-second"));
    assert!(server
        .install_connect_token_key(&security_with(&first))
        .expect("initial key installs"));
    let initial = server
        .reload_allowed_apps(vec![app_entry("app-a")])
        .expect("startup set applies");
    assert!(initial.applied && initial.added == vec!["app-a".to_string()]);

    let mut duplicates = security_with(&second);
    duplicates.connect_token.as_mut().expect("key set").required = true;
    duplicates.allowed_apps = vec![app_entry("dup-app"), app_entry("dup-app")];
    let token_required_no_key = SecurityConfig {
        connect_token: None,
        allowed_apps: vec![AppRegistrationEntry {
            require_connect_token: Some(true),
            ..app_entry("tok-app")
        }],
        ..SecurityConfig::default()
    };
    // The duplicate-ID config keeps its key block, so the probe below
    // also proves a rejected config never installs its key. The
    // required-entry-without-key config drops the block entirely, so a
    // wrongly applied reload would disable verification instead.
    let mut identity = [0_u8; 32];
    identity[0] = 1;
    let mut weak_key = security_with(&second);
    let weak_config = weak_key.connect_token.as_mut().expect("key set");
    weak_config.public_key = base64::engine::general_purpose::STANDARD.encode(identity);
    weak_config.required = true;
    weak_key.allowed_apps = vec![app_entry("new-app")];
    assert!(
        server.install_connect_token_key(&weak_key).is_err(),
        "direct installation must also refuse a weak key"
    );
    let cases = vec![duplicates, token_required_no_key, weak_key];
    for invalid in cases {
        reload_allowed_apps_from_config(&server, loaded_config(invalid)).await;

        assert!(
            server.connect_token_verification_enabled(),
            "a rejected reload must keep the running key installed"
        );
        server
            .verify_connect_token("app-a", &mint(&first, "app-a", 60))
            .expect("the running key still verifies tokens after a rejected reload");
        assert!(
            server
                .verify_connect_token("app-a", &mint(&second, "app-a", 60))
                .is_err(),
            "the rejected config's key must not install"
        );
        assert!(
            !server.connect_token_required(),
            "the rejected config's armed posture must not install"
        );
        assert!(
            running_allowlist_is_exactly(&server, &["app-a"]).await,
            "a rejected reload must keep the running allowlist"
        );
    }
}

/// One valid SIGHUP applies the allowlist swap and the key swap together
/// (issue #647 reload-boundary review): revoked apps stop resolving,
/// added apps are live, and the rotated key replaces the old one in the
/// same pass.
#[tokio::test]
async fn sighup_reload_applies_allowlist_and_key_swaps_together() {
    let server = allowlist_test_server().await;
    let first = SigningKey::from_bytes(&seed(b"reload-both-first"));
    let second = SigningKey::from_bytes(&seed(b"reload-both-second"));
    assert!(server
        .install_connect_token_key(&security_with(&first))
        .expect("initial key installs"));
    let initial = server
        .reload_allowed_apps(vec![app_entry("app-a")])
        .expect("startup set applies");
    assert!(initial.applied && initial.added == vec!["app-a".to_string()]);

    let mut combined = security_with(&second);
    combined.allowed_apps = vec![app_entry("app-b")];
    reload_allowed_apps_from_config(&server, loaded_config(combined)).await;

    assert!(
        running_allowlist_is_exactly(&server, &["app-b"]).await,
        "the swapped set must be live: app-a revoked, app-b added"
    );
    server
        .verify_connect_token("app-b", &mint(&second, "app-b", 60))
        .expect("the swapped-in key verifies fresh tokens");
    assert!(
        server
            .verify_connect_token("app-a", &mint(&first, "app-a", 60))
            .is_err(),
        "the swapped-out key must stop verifying"
    );
    assert!(server.connect_token_verification_enabled());
    assert!(!server.connect_token_required());
}
