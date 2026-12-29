use super::{wait_for_ctrl_c_shutdown, websocket, Cli};
use clap::Parser;
use std::io;
use std::time::Duration;

#[test]
fn test_cli_default_no_flags() {
    let cli = Cli::try_parse_from(["signal-fish-server"]).unwrap();
    assert!(!cli.validate_config);
    assert!(!cli.print_config);
}

#[test]
fn test_cli_validate_config_long() {
    let cli = Cli::try_parse_from(["signal-fish-server", "--validate-config"]).unwrap();
    assert!(cli.validate_config);
    assert!(!cli.print_config);
}

#[test]
fn test_cli_validate_config_short() {
    let cli = Cli::try_parse_from(["signal-fish-server", "-c"]).unwrap();
    assert!(cli.validate_config);
    assert!(!cli.print_config);
}

#[test]
fn test_cli_print_config() {
    let cli = Cli::try_parse_from(["signal-fish-server", "--print-config"]).unwrap();
    assert!(!cli.validate_config);
    assert!(cli.print_config);
}

#[test]
fn config_evidence_flag_is_exclusive_and_hashes_secret_changes() {
    let cli = Cli::try_parse_from(["signal-fish-server", "--print-config-evidence"])
        .expect("config evidence flag");
    assert!(cli.print_config_evidence);
    for other in ["--print-config", "--validate-config", "-c"] {
        assert!(
            Cli::try_parse_from(["signal-fish-server", "--print-config-evidence", other]).is_err()
        );
    }
    let mut config = signal_fish_server::config::Config::default();
    let unset = super::config_evidence(&config).expect("unset evidence");
    assert_eq!(unset["effective_sha256"], unset["loaded_sha256"]);
    config.security.metrics_auth_token = Some("first-secret-marker".into());
    config.turn.static_auth_secret = "turn-secret-marker".into();
    config.session.ice_servers = vec![signal_fish_server::protocol::IceServer {
        urls: vec!["turn:example.invalid:3478".into()],
        username: Some("user".into()),
        credential: Some("ice-secret-marker".into()),
    }];
    let first = super::config_evidence(&config).expect("first evidence");
    config.security.metrics_auth_token = Some("second-secret-marker".into());
    let second = super::config_evidence(&config).expect("rotated evidence");
    assert_eq!(first["effective"], second["effective"]);
    assert_eq!(first["effective_sha256"], second["effective_sha256"]);
    assert_ne!(first["loaded_sha256"], second["loaded_sha256"]);
    assert_ne!(first["loaded_sha256"], first["effective_sha256"]);
    let bytes = serde_json::to_string(&first).expect("evidence JSON");
    for secret in [
        "first-secret-marker",
        "turn-secret-marker",
        "ice-secret-marker",
    ] {
        assert!(!bytes.contains(secret), "secret leaked in config evidence");
    }
    config.server.ping_timeout += 1;
    let changed = super::config_evidence(&config).expect("changed setting");
    assert_ne!(second["effective_sha256"], changed["effective_sha256"]);
    assert_ne!(second["loaded_sha256"], changed["loaded_sha256"]);
}

#[test]
fn test_cli_validate_and_print_config_conflict() {
    // --validate-config and --print-config are mutually exclusive
    let result = Cli::try_parse_from(["signal-fish-server", "--validate-config", "--print-config"]);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("cannot be used with"));
}

#[test]
fn test_cli_help_contains_flags() {
    // Verify help text mentions our flags
    let result = Cli::try_parse_from(["signal-fish-server", "--help"]);
    assert!(result.is_err()); // --help causes early exit which is an "error"
    let err = result.unwrap_err();
    let help_text = err.to_string();
    assert!(help_text.contains("--validate-config"));
    assert!(help_text.contains("--print-config"));
    assert!(help_text.contains("-c"));
}

#[test]
fn test_cli_version() {
    let result = Cli::try_parse_from(["signal-fish-server", "--version"]);
    assert!(result.is_err()); // --version causes early exit
}

#[test]
fn shutdown_connection_settle_timeout_covers_registered_close_sequence() {
    assert_eq!(
        websocket::registered_connection_shutdown_settle_timeout(),
        websocket::CONNECTION_CLOSE_WRITE_TIMEOUT
            .saturating_mul(websocket::REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS)
            .saturating_add(websocket::REGISTERED_SHUTDOWN_SETTLE_MARGIN)
    );
    assert_eq!(
        websocket::REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS,
        4,
        "registered shutdown close uses flush, final delivery report, semantic close, \
         and sink close budgets"
    );
    assert!(
        websocket::REGISTERED_SHUTDOWN_SETTLE_MARGIN > Duration::ZERO,
        "handler cleanup needs scheduling margin after the final write budget"
    );
}

#[tokio::test]
async fn ctrl_c_completion_allows_shutdown() {
    tokio::time::timeout(
        Duration::from_millis(100),
        wait_for_ctrl_c_shutdown(async { Ok(()) }),
    )
    .await
    .expect("successful Ctrl+C future should complete shutdown wait");
}

#[tokio::test]
async fn ctrl_c_install_error_waits_forever() {
    let result = tokio::time::timeout(
        Duration::from_millis(25),
        wait_for_ctrl_c_shutdown(async {
            Err(io::Error::other("synthetic Ctrl+C installation failure"))
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "Ctrl+C installation failure must not trigger shutdown"
    );
}

/// The CLI summary writer must place the value and the newline on the wire
/// byte-for-byte (the `--validate-config` summary is machine-scraped).
#[test]
fn cli_line_writer_writes_the_value_and_a_newline() {
    let mut buffer = Vec::new();
    super::write_line_to(&mut buffer, "Configuration validation passed")
        .expect("in-memory writer cannot fail");
    assert_eq!(buffer, b"Configuration validation passed\n");
}

/// Regression pin for the `println!`-panics-on-unwritable-stdout defect
/// (exit 101 from `--print-config > /dev/full`): the CLI writer reports a
/// broken sink as an `io::Error`, never a panic.
#[test]
fn cli_line_writer_reports_a_failing_writer_instead_of_panicking() {
    struct BrokenWriter;

    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(io::Error::other("synthetic broken stdout"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let result = super::write_line_to(&mut BrokenWriter, "payload");
    assert!(
        result.is_err(),
        "a broken stdout must surface as an error the CLI maps to a clean exit, \
         not as a panic"
    );
}

#[cfg(feature = "legacy-fullmesh")]
#[test]
fn legacy_fullmesh_addr_derives_the_sibling_port_and_refuses_the_top_port() {
    use std::net::SocketAddr;
    assert_eq!(
        super::legacy_fullmesh_addr(8080),
        Some(SocketAddr::from(([0, 0, 0, 0], 8081))),
        "the legacy listener must bind one port above the main listener"
    );
    assert_eq!(
        super::legacy_fullmesh_addr(u16::MAX),
        None,
        "a 65535 main port has no sibling port: saturating derivation would collide \
         with the main listener, so it must be refused instead"
    );
}
