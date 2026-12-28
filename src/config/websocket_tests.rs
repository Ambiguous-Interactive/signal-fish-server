use super::*;

/// Data-driven validation coverage: each case mutates one field on an
/// otherwise-default config and states whether validation must accept it
/// (plus a substring the rejection message must contain, so error text
/// stays actionable).
#[test]
fn validate_accepts_and_rejects_expected_configurations() {
    struct Case {
        name: &'static str,
        mutate: fn(&mut WebSocketConfig),
        expect_ok: bool,
        expect_error_containing: &'static str,
    }

    let cases = [
        Case {
            name: "server ping disabled",
            mutate: |config| config.server_ping_interval_secs = 0,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "extreme idle timeout remains valid",
            mutate: |config| config.idle_timeout_secs = u64::MAX,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "pong timeout cannot be zero",
            mutate: |config| config.pong_timeout_secs = 0,
            expect_ok: false,
            expect_error_containing: "pong_timeout_secs must be greater than 0",
        },
        Case {
            name: "server ping interval above ceiling",
            mutate: |config| config.server_ping_interval_secs = 3_601,
            expect_ok: false,
            expect_error_containing: "server_ping_interval_secs must not exceed 3600",
        },
        Case {
            name: "pong timeout above ceiling",
            mutate: |config| config.pong_timeout_secs = 3_601,
            expect_ok: false,
            expect_error_containing: "pong_timeout_secs must not exceed 3600",
        },
        Case {
            name: "platform socket send buffer accepted",
            mutate: |config| config.socket_send_buffer_bytes = 0,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "socket send buffer above ceiling",
            mutate: |config| config.socket_send_buffer_bytes = 16 * 1_024 * 1_024 + 1,
            expect_ok: false,
            expect_error_containing: "socket_send_buffer_bytes must not exceed",
        },
        Case {
            name: "defaults are valid",
            mutate: |_config| {},
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "zero batch size rejected while batching enabled",
            mutate: |config| {
                config.enable_batching = true;
                config.batch_size = 0;
            },
            expect_ok: false,
            expect_error_containing: "batch_size must be greater than 0",
        },
        Case {
            name: "zero batch size accepted when batching disabled",
            mutate: |config| {
                config.enable_batching = false;
                config.batch_size = 0;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "batch size above allocation ceiling",
            mutate: |config| config.batch_size = MAX_BATCH_SIZE.saturating_add(1),
            expect_ok: false,
            expect_error_containing: "batch_size must not exceed",
        },
        Case {
            name: "auth timeout below floor",
            mutate: |config| config.auth_timeout_secs = 4,
            expect_ok: false,
            expect_error_containing: "auth_timeout_secs must be at least 5",
        },
        Case {
            name: "auth timeout above ceiling",
            mutate: |config| config.auth_timeout_secs = 61,
            expect_ok: false,
            expect_error_containing: "auth_timeout_secs must not exceed 60",
        },
        Case {
            name: "header read timeout rejected at zero",
            mutate: |config| config.http_header_read_timeout_secs = 0,
            expect_ok: false,
            expect_error_containing: "http_header_read_timeout_secs must be greater than 0",
        },
        Case {
            name: "header read timeout above ceiling",
            mutate: |config| config.http_header_read_timeout_secs = 61,
            expect_ok: false,
            expect_error_containing: "http_header_read_timeout_secs must not exceed 60",
        },
        Case {
            name: "zero batch interval rejected only while batching",
            mutate: |config| {
                config.enable_batching = true;
                config.batch_interval_ms = 0;
            },
            expect_ok: false,
            expect_error_containing: "batch_interval_ms must be greater than 0",
        },
        Case {
            name: "zero batch interval accepted when batching disabled",
            mutate: |config| {
                config.enable_batching = false;
                config.batch_interval_ms = 0;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "batch interval above coalescing ceiling",
            mutate: |config| {
                config.enable_batching = true;
                config.batch_interval_ms = MAX_BATCH_INTERVAL_MS + 1;
                config.max_sojourn_ms = MAX_BATCH_INTERVAL_MS * 2;
            },
            expect_ok: false,
            expect_error_containing: "batch_interval_ms must not exceed",
        },
        Case {
            name: "batch interval at coalescing ceiling",
            mutate: |config| {
                config.enable_batching = true;
                config.batch_interval_ms = MAX_BATCH_INTERVAL_MS;
                config.max_sojourn_ms = MAX_BATCH_INTERVAL_MS * 2;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "batch interval above ceiling accepted when batching disabled",
            mutate: |config| {
                config.enable_batching = false;
                config.batch_interval_ms = u64::MAX;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "zero send queue capacity",
            mutate: |config| config.send_queue_capacity = 0,
            expect_ok: false,
            expect_error_containing: "send_queue_capacity must be at least 1",
        },
        Case {
            name: "single-slot send queue is the floor",
            mutate: |config| config.send_queue_capacity = 1,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "zero control queue capacity",
            mutate: |config| config.control_queue_capacity = 0,
            expect_ok: false,
            expect_error_containing: "control_queue_capacity must be at least 2",
        },
        Case {
            name: "single-slot control queue cannot reserve a game-start transaction",
            mutate: |config| config.control_queue_capacity = 1,
            expect_ok: false,
            expect_error_containing: "control_queue_capacity must be at least 2",
        },
        Case {
            name: "two-slot control queue is the floor",
            mutate: |config| config.control_queue_capacity = 2,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "zero sojourn ceiling",
            mutate: |config| config.max_sojourn_ms = 0,
            expect_ok: false,
            expect_error_containing: "max_sojourn_ms must be greater than 0",
        },
        Case {
            name: "extreme sojourn ceiling remains valid without batching",
            mutate: |config| {
                config.enable_batching = false;
                config.max_sojourn_ms = u64::MAX;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "sojourn ceiling below batching interval",
            mutate: |config| {
                config.enable_batching = true;
                config.max_sojourn_ms = config.batch_interval_ms - 1;
            },
            expect_ok: false,
            expect_error_containing: "max_sojourn_ms",
        },
        Case {
            name: "sojourn ceiling equals batching interval",
            mutate: |config| {
                config.enable_batching = true;
                config.max_sojourn_ms = config.batch_interval_ms;
            },
            expect_ok: false,
            expect_error_containing: "max_sojourn_ms",
        },
        Case {
            name: "sojourn ceiling one millisecond above batching interval",
            mutate: |config| {
                config.enable_batching = true;
                config.max_sojourn_ms = config.batch_interval_ms + 1;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "batching-disabled sojourn ignores batch interval",
            mutate: |config| {
                config.enable_batching = false;
                config.batch_interval_ms = 100;
                config.max_sojourn_ms = 1;
            },
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "zero slow-consumer timeout",
            mutate: |config| config.slow_consumer_timeout_ms = 0,
            expect_ok: false,
            expect_error_containing: "slow_consumer_timeout_ms must be greater than 0",
        },
        Case {
            name: "slow-consumer timeout at ceiling",
            mutate: |config| config.slow_consumer_timeout_ms = 600_000,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "slow-consumer timeout above ceiling",
            mutate: |config| config.slow_consumer_timeout_ms = 600_001,
            expect_ok: false,
            expect_error_containing: "slow_consumer_timeout_ms must not exceed 600000",
        },
        Case {
            name: "delivery stats disabled (0) is the valid default",
            mutate: |config| config.delivery_stats_interval_secs = 0,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "delivery stats interval at ceiling",
            mutate: |config| config.delivery_stats_interval_secs = 3_600,
            expect_ok: true,
            expect_error_containing: "",
        },
        Case {
            name: "delivery stats interval above ceiling",
            mutate: |config| config.delivery_stats_interval_secs = 3_601,
            expect_ok: false,
            expect_error_containing: "delivery_stats_interval_secs must not exceed 3600",
        },
    ];

    for case in cases {
        let mut config = WebSocketConfig::default();
        (case.mutate)(&mut config);
        let result = config.validate();
        match (case.expect_ok, result) {
            (true, Ok(())) => {}
            (true, Err(err)) => panic!("case `{}` should validate, got: {err}", case.name),
            (false, Ok(())) => panic!("case `{}` should be rejected", case.name),
            (false, Err(err)) => {
                let message = err.to_string();
                assert!(
                    message.contains(case.expect_error_containing),
                    "case `{}`: rejection message `{message}` should contain `{}`",
                    case.name,
                    case.expect_error_containing
                );
            }
        }
    }
}

#[test]
fn defaults_match_documented_values() {
    let config = WebSocketConfig::default();
    assert!(
        !config.enable_batching,
        "batching is off by default so real-time relay traffic is not held by \
             the flush timer (issue #198); throughput deployments opt in"
    );
    assert_eq!(config.batch_size, 10);
    assert_eq!(config.batch_interval_ms, 16);
    assert_eq!(config.auth_timeout_secs, 10);
    assert_eq!(
        config.http_header_read_timeout_secs, 10,
        "pre-upgrade header-read deadline is armed by default (issue #518)"
    );
    assert_eq!(config.idle_timeout_secs, 300);
    assert_eq!(config.send_queue_capacity, 1024);
    assert_eq!(config.control_queue_capacity, 128);
    assert_eq!(config.slow_consumer_timeout_ms, 5_000);
    assert_eq!(config.max_sojourn_ms, 15_000);
    assert_eq!(
        config.delivery_stats_interval_secs, 0,
        "RelayStats emission is disabled by default"
    );
}
