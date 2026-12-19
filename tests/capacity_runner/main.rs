//! C2 capacity runner (`tests/capacity_runner/`): a standalone,
//! delivery-aware runner per the registered contract in
//! `docs/development/arm-capacity-audit.md` ("C2 first runner PR") and
//! issue #648.
//!
//! It spawns the real server binary as a separate process (or connects to an
//! external endpoint), drives deterministic scheduled relay traffic over
//! real WebSockets on ONE monotonic clock, and writes machine-readable
//! artifacts whose replay reproduces the outcome summary exactly.
//!
//! The tests here are the runner's own regression suite:
//!
//! - the small reliable relay scenario (the C2 acceptance gate),
//! - the latest/volatile delivery-class cells: policy loss with exact gap
//!   accounting over real sockets, in server-counter agreement,
//! - the reconnect-burst cell: a mid-run disconnect/rejoin storm whose
//!   streams must complete exactly once across the victims' new
//!   incarnations,
//! - the room-replacement cell: whole rooms cycling into fresh room-code
//!   generations per wave while other rooms keep serving, with the same
//!   exactly-once stream contract across the replacements' incarnations,
//! - the `v3-msgpack` cells: binary MessagePack ledgers that arrive in the
//!   server's v3 binary envelope and pass the same exact-delivery oracle,
//! - the `v3-compact` cells: the same MessagePack ledgers in compact frames,
//!   in every delivery class and across churn, whose sender indexes resolve
//!   through each session's index table to the same exact-delivery oracle,
//! - the unsupported-format contract experiment: the room's opaque `rkyv`
//!   sender reaches no cross-format recipient — every omission arrives as
//!   an exact `unsupported_format` gap report plus the rate-limited
//!   advisory, with no payload leak and the server counter in exact
//!   agreement,
//! - the negative controls: missing, duplicate, misrouted, and out-of-order
//!   deliveries, unreported lossy-class holes, gap-report violations,
//!   stale-epoch and below-tail deliveries across a storm, an unperformed
//!   storm, a paused generator, generator saturation, server termination,
//!   and a slow reader — each must invalidate the run with its explicit
//!   reason.
//!
//! Standalone use on a capacity host (release profile, external server):
//! `CAPACITY_RUNNER_*` environment variables shape a run — see
//! `config::RunConfig::from_env`.
//!
//! Live socket cells share `serial_test`'s lock for plain `cargo test`,
//! including coverage lanes. Nextest uses the `process-spawning` group.
//! This keeps child servers and scheduled generators from competing with
//! other live cells in this binary; oracle-only controls remain parallel.

#[path = "../websocket_test_helpers/mod.rs"]
mod websocket_test_helpers;

mod artifacts;
mod attempt_artifacts;
mod codec;
mod config;
mod corpus;
mod diagnostics;
mod game_model;
mod oracle;
mod partition_oracle;
mod received_counts;
mod records;
mod room_spool;
mod runner;
mod schedule;
mod snapshot_tails;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use config::{ChurnSchedule, DeliveryClass, Encoding, Experiment, RunConfig};
use records::{EventLog, GapEvent, ReceiptEvent, ReceiptName, RunRecords, SentEvent};
use schedule::{build_run_shape, ChurnPlan, SenderPlan};
use signal_fish_server::protocol::{DeliveryGapReason, ServerMessage};

#[tokio::test]
/// Byte-budget refusal must precede file and network side effects.
async fn raw_event_budget_refuses_work_before_artifacts_or_connections() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("refused");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut config = scenario_config(Encoding::V3Json);
    config.output_dir = output.clone();
    config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
    config.raw_event_budget_bytes = 1;
    let error = tokio::time::timeout(Duration::from_millis(100), runner::run(config))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("raw_event_budget_bytes is 1"), "{error}");
    assert!(!output.exists());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
/// #2015: the games-per-server limits refuse a run before any file or
/// connection exists.
async fn games_per_server_limits_refuse_work_before_artifacts_or_connections() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls/cert.pem");
    type Change = Box<dyn Fn(&mut RunConfig)>;
    let cases: Vec<(&str, Change)> = vec![
        (
            "rooms must be at most 34696",
            Box::new(|config| config.rooms = RunConfig::MAX_ROOMS + 1),
        ),
        (
            "room-replacement churn supports at most 999 rooms",
            Box::new(|config| {
                config.rooms = RunConfig::DECIMAL_ROOMS;
                config.churn = ChurnSchedule::RoomReplacement {
                    fraction_percent: 10,
                    start: Duration::from_millis(400),
                    window: Duration::from_millis(150),
                    interval: Duration::from_millis(600),
                };
            }),
        ),
        (
            "prepare_rooms must be at least 1",
            Box::new(|config| config.prepare_rooms = 0),
        ),
        (
            "a wss:// endpoint needs the CA file",
            Box::new(|config| {
                let endpoint = config.endpoint.take().unwrap();
                config.endpoint = Some(endpoint.replacen("ws://", "wss://", 1));
            }),
        ),
        (
            "the CA file needs a wss:// endpoint",
            Box::new(move |config| config.tls_ca_file = Some(fixture.clone())),
        ),
    ];
    for (expected, change) in cases {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("refused");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut config = scenario_config(Encoding::V3Json);
        config.output_dir = output.clone();
        config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        change(&mut config);
        let error = tokio::time::timeout(Duration::from_millis(100), runner::run(config))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains(expected), "{expected}: {error}");
        assert!(!output.exists(), "{expected}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{expected}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
/// #2015: a run past 999 rooms (letter-first room codes) with 1 Hz senders,
/// prepared many rooms at a time, delivers every message exactly once.
async fn a_run_past_999_rooms_with_one_hertz_senders_delivers_exactly() {
    let output = tempfile::tempdir().unwrap();
    let mut config = wire_correctness_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.rooms = 1_050;
    config.players_per_room = 2;
    config.send_rate_per_sender = 1.0;
    config.prepare_rooms = 64;
    let outcome = runner::run(config.clone())
        .await
        .expect("run past 999 rooms");
    assert!(
        outcome.summary.valid,
        "reasons: {:?}",
        outcome.summary.reasons
    );
    let sends = config.warmup_sends_per_sender() + config.measured_sends_per_sender();
    assert_eq!(
        outcome.summary.totals.receipts,
        u64::from(config.rooms) * 2 * sends,
        "every send reaches the room's other player once"
    );
    let replay = artifacts::replay(output.path()).expect("replay");
    assert_eq!(
        serde_json::to_value(replay).expect("replay JSON"),
        serde_json::to_value(outcome.summary).expect("summary JSON")
    );
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
/// #2015: against a server with its own TLS, peers and the metrics scrape
/// trust the run's CA file.
async fn a_wss_run_trusts_the_run_ca_file_for_peers_and_scrapes() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
    let output = tempfile::tempdir().unwrap();
    let mut config = wire_correctness_config(Encoding::V3Json);
    let mut overlay = config.server_overlay.clone();
    overlay["security"]["transport"] = serde_json::json!({
        "tls": {
            "enabled": true,
            "certificate_path": fixtures.join("server-cert.pem"),
            "private_key_path": fixtures.join("server-key.pem")
        }
    });
    let server = websocket_test_helpers::server_process::spawn_server(overlay).await;
    config.endpoint = Some(format!("wss://localhost:{}", server.port));
    // The fixture CA that issued `server-cert.pem`.
    config.tls_ca_file = Some(fixtures.join("cert.pem"));
    config.output_dir = output.path().to_path_buf();
    let outcome = runner::run(config.clone()).await.expect("wss run");
    assert!(
        outcome.summary.valid,
        "reasons: {:?}",
        outcome.summary.reasons
    );
    assert!(
        outcome.final_counters.is_some(),
        "the metrics scrape must succeed over HTTPS"
    );

    // A CA file that does not lead to the server's certificate fails every join.
    let refused = tempfile::tempdir().unwrap();
    config.tls_ca_file = Some(fixtures.join("client-101-cert.pem"));
    config.output_dir = refused.path().to_path_buf();
    let outcome = runner::run(config).await.expect("refused wss run");
    assert!(!outcome.summary.valid);
    assert!(
        outcome
            .summary
            .reasons
            .iter()
            .any(|reason| format!("{reason:?}").contains("JoinFailed")),
        "reasons: {:?}",
        outcome.summary.reasons
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
/// An exact byte budget must preserve complete live delivery and replay.
async fn exact_raw_event_budget_preserves_complete_delivery_and_replay() {
    let output = tempfile::tempdir().unwrap();
    let mut config = wire_correctness_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    let required = config.validate_raw_event_budget().unwrap();
    config.raw_event_budget_bytes = required;
    let outcome = runner::run(config).await.unwrap();
    assert!(outcome.summary.valid, "{:?}", outcome.summary.reasons);
    assert_eq!(
        artifacts::read_manifest(output.path())
            .unwrap()
            .config
            .raw_event_budget_bytes,
        required
    );
    let replay = artifacts::replay(output.path()).unwrap();
    assert_eq!(
        serde_json::to_value(outcome.summary).unwrap(),
        serde_json::to_value(replay).unwrap()
    );
}

#[tokio::test]
async fn planned_record_budget_refuses_large_work_before_artifacts_or_connections() {
    let parent = tempfile::tempdir().expect("output parent");
    let output = parent.path().join("refused");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("test listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let mut config = scenario_config(Encoding::V3Json);
    config.endpoint = Some(format!(
        "ws://{}",
        listener.local_addr().expect("test address")
    ));
    config.rooms = 999;
    config.players_per_room = 16;
    config.send_rate_per_sender = 60.0;
    config.warmup = Duration::from_secs(120);
    config.duration = Duration::from_secs(600);
    config.output_dir = output.clone();
    let error = runner::run(config)
        .await
        .expect_err("large workload refused");
    assert!(error.contains("11048652288"), "full offered count: {error}");
    assert!(
        error.contains("planned_record_budget is 32000000"),
        "{error}"
    );
    assert!(!output.exists(), "refusal must not create a run directory");
    assert_eq!(
        listener
            .accept()
            .expect_err("refusal must not connect")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn planned_record_budget_admits_the_long_cell_and_refuses_the_upper_shape() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 1;
    config.players_per_room = 16;
    config.send_rate_per_sender = 60.0;
    config.warmup = Duration::from_secs(120);
    config.duration = Duration::from_secs(600);
    let planned = config
        .validate_planned_record_budget()
        .expect("the one-room ten-minute cell must fit the default generator budget");
    assert_eq!(planned, 11_059_712);

    config.rooms = 999;
    let error = config
        .validate_planned_record_budget()
        .expect_err("the upper 999-room shape must be refused before allocation");
    assert!(error.contains("11048652288"), "full offered count: {error}");
    assert!(
        error.contains("planned_record_budget is 32000000"),
        "{error}"
    );
}

#[tokio::test]
async fn payload_budget_refuses_large_frames_before_artifacts_or_connections() {
    let parent = tempfile::tempdir().expect("output parent");
    let output = parent.path().join("refused");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("test listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let mut config = scenario_config(Encoding::V3Json);
    config.endpoint = Some(format!(
        "ws://{}",
        listener.local_addr().expect("test address")
    ));
    config.payload_bytes = u32::MAX;
    config.duration = Duration::from_millis(1);
    config.warmup = Duration::ZERO;
    config.output_dir = output.clone();
    let error = tokio::time::timeout(Duration::from_millis(100), runner::run(config))
        .await
        .expect("payload refusal must precede network waits")
        .expect_err("large payload workload refused");
    assert!(
        error.contains("17179869180"),
        "full payload byte count: {error}"
    );
    assert!(
        error.contains("sender_payload_budget_bytes is 67108864"),
        "{error}"
    );
    assert!(!output.exists(), "refusal must not create a run directory");
    assert_eq!(
        listener
            .accept()
            .expect_err("refusal must not connect")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// Exercise config -> live receipt collection -> bounded sidecar, while
/// keeping replay dependent only on the ordinary delivery artifacts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn opt_in_receipt_timings_write_complete_sidecar_without_changing_replay() {
    for sidecar_failure in [false, true] {
        let output = tempfile::tempdir().expect("receipt timing output");
        let mut config = wire_correctness_config(Encoding::V3Json);
        config.receipt_timings = true;
        config.output_dir = output.path().to_path_buf();
        let sidecar = output.path().join("receipt-timings.json");
        if sidecar_failure {
            std::fs::create_dir(&sidecar).expect("blocked sidecar path");
        }
        let result = runner::run(config).await;
        let summary: oracle::OutcomeSummary = serde_json::from_slice(
            &std::fs::read(output.path().join(artifacts::SUMMARY_FILE))
                .expect("primary summary survives"),
        )
        .expect("summary JSON");
        assert!(summary.valid, "{:?}", summary.reasons);
        assert!(output.path().join(artifacts::DELIVERIES_FILE).exists());
        if sidecar_failure {
            let error = result.expect_err("diagnostic write must fail");
            assert!(error.contains("receipt-timings.json"), "{error}");
            std::fs::remove_dir(sidecar).expect("remove blocked diagnostic path");
        } else {
            let outcome = result.expect("instrumented small scenario");
            let timings: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&sidecar).expect("diagnostic sidecar"))
                    .expect("sidecar JSON");
            assert_eq!(timings["enabled"], true);
            let epoch = timings["workload_epoch_offset_ns"]
                .as_u64()
                .expect("armed epoch anchor");
            assert!(timings.get("intern").is_none());
            assert!(timings.get("worst_intern").is_none());
            for stage in ["acquire_wait", "receipt_push", "measured_lock_hold"] {
                assert_eq!(
                    timings[stage]["count"].as_u64().expect("aggregate count"),
                    outcome.summary.totals.receipts,
                    "stage {stage}"
                );
                let worst = &timings[format!("worst_{stage}")];
                assert!(
                    worst["started_offset_ns"]
                        .as_u64()
                        .expect("worst timestamp")
                        >= epoch
                );
            }
            std::fs::remove_file(sidecar).expect("remove optional diagnostics");
        }
        assert!(
            artifacts::read_manifest(output.path())
                .expect("manifest")
                .config
                .receipt_timings
        );
        let replay = artifacts::replay(output.path()).expect("replay without sidecar");
        assert_eq!(
            serde_json::to_value(replay).expect("replayed summary"),
            serde_json::to_value(summary).expect("live summary")
        );
    }
}

/// The small scenario at the heart of the C2 acceptance gate: one room, four
/// v3 clients, reliable relay traffic over real sockets, artifacts written,
/// and a replay of those artifacts reproducing the recorded summary exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn small_reliable_relay_scenario_passes_and_artifacts_replay_to_the_same_summary() {
    let config = RunConfig {
        ..scenario_config(Encoding::V3Json)
    };

    let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
    assert_eq!(outcome.output_dir, output.path());
    assert!(
        outcome.summary.valid,
        "the small relay scenario must be valid, got reasons {:?}",
        outcome.summary.reasons
    );
    assert_eq!(
        outcome.summary.totals.scheduled,
        outcome.summary.totals.sent
    );
    assert_eq!(outcome.summary.totals.unsent, 0);
    assert_eq!(outcome.summary.totals.outstanding, 0);
    assert!(
        outcome.summary.latency_us.samples > 0,
        "the measured window must produce latency samples"
    );
    for recipient in &outcome.summary.per_recipient {
        assert!(recipient.connected_through);
        assert_eq!(recipient.missing, 0);
        assert_eq!(recipient.duplicates, 0);
        assert_eq!(recipient.misrouted, 0);
        assert_eq!(recipient.out_of_order, 0);
    }

    // Every contract artifact is on disk.
    for file in [
        artifacts::MANIFEST_FILE,
        artifacts::DELIVERIES_FILE,
        artifacts::INTERVALS_FILE,
        artifacts::SUMMARY_FILE,
        artifacts::HISTOGRAM_FILE,
    ] {
        assert!(output.path().join(file).exists(), "missing artifact {file}");
    }
    assert!(
        !output.path().join("receipt-timings.json").exists(),
        "ordinary runs must not write diagnostic sidecars"
    );
    // The manifest pins the run's identity and inputs.
    let manifest = artifacts::read_manifest(output.path()).expect("read manifest");
    assert_eq!(manifest.run_id, outcome.run_id);
    assert_eq!(manifest.config.seed, 1);
    assert_eq!(manifest.workload.senders, 4);
    assert!(manifest.server.binary_sha256.is_some());
    let manifest_json = serde_json::to_value(&manifest).expect("manifest JSON");
    assert!(
        manifest_json["server"]["config_provenance"]["effective"].is_object(),
        "the manifest must retain the full effective server configuration"
    );
    assert!(manifest.build.toolchain.is_some());
    assert!(manifest.server.config_provenance.has_config_evidence());
    manifest
        .validate_config_provenance()
        .expect("consistent provenance");
    let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
    for field in [
        "effective",
        "defaults",
        "harness_base",
        "overlay",
        "endpoint",
        "filebacked",
    ] {
        let mut altered = manifest_json.clone();
        match field {
            "effective" => {
                altered["server"]["config_provenance"]["effective"]["server"]["ping_timeout"] =
                    serde_json::json!(999)
            }
            "defaults" => {
                altered["server"]["config_provenance"]["defaults"] = serde_json::json!([])
            }
            "harness_base" => {
                altered["server"]["config_provenance"]["harness_base"]["server"]
                    ["reconnection_window"] = serde_json::json!(999)
            }
            "overlay" => {
                altered["config"]["server_overlay"]["server"]["ping_timeout"] =
                    serde_json::json!(999)
            }
            "endpoint" => {
                altered["server"]["endpoint"] =
                    serde_json::json!(format!("{}/different", manifest.server.endpoint))
            }
            "filebacked" => {
                altered["config"]["server_overlay"]["security"]["app_auth_path"] =
                    serde_json::json!("/missing/registry");
                altered["server"]["config_provenance"]["effective"]["security"]["app_auth_path"] =
                    serde_json::json!("/missing/registry");
                altered["server"]["config_overlay_sha256"] =
                    serde_json::json!(diagnostics::sha256_bytes(
                        &serde_json::to_vec(&altered["config"]["server_overlay"])
                            .expect("overlay bytes")
                    ));
                altered["server"]["config_provenance"]["effective_sha256"] =
                    serde_json::json!(diagnostics::sha256_bytes(
                        &serde_json::to_vec(&altered["server"]["config_provenance"]["effective"])
                            .expect("effective bytes")
                    ));
            }
            _ => unreachable!(),
        }
        artifacts::write_json(&manifest_path, &altered).expect("write altered manifest");
        assert!(
            artifacts::replay(output.path()).is_err(),
            "reject altered {field} evidence"
        );
    }
    artifacts::write_json(&manifest_path, &manifest).expect("restore manifest");

    // A replay of the raw events reproduces the recorded summary exactly.
    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    let recorded = serde_json::to_value(&outcome.summary).expect("serialize summary");
    let replayed = serde_json::to_value(&replayed).expect("serialize replay");
    assert_eq!(
        recorded, replayed,
        "replaying the artifacts must reproduce the outcome summary"
    );

    // The resource counters every C3 capacity claim reads from ride the
    // interval samples: the ingress/egress byte pair and the queue-posture
    // gauges. Unavailable counters are recorded as null (never omitted), but
    // the spawned binary exposes every one of them, so this run's samples
    // must carry real values: the byte counters must have advanced, and the
    // queue gauges must be present and finite.
    let intervals = artifacts::read_intervals(output.path()).expect("read interval samples");
    assert!(
        !intervals.is_empty(),
        "the run must record at least one interval sample"
    );
    for sample in &intervals {
        assert!(
            sample.scrape_error.is_none(),
            "every scrape of this run must succeed, got {:?}",
            sample.scrape_error
        );
        let timing = sample.timing.as_ref().expect("sampler phase evidence");
        let headers = timing.headers_received_us.expect("successful HTTP headers");
        let body = timing.body_received_us.expect("successful HTTP body");
        assert!(timing.wake_us >= timing.scheduled_us);
        assert!(headers >= timing.wake_us);
        assert!(body >= headers);
        assert!(timing.scrape_finished_us >= body);
        assert!(sample.t_us >= timing.scrape_finished_us);
        assert!(timing.resources_finished_us >= sample.t_us);
        for name in [
            "signal_fish_relay_bytes_total",
            "signal_fish_websocket_egress_bytes_total",
            "signal_fish_websocket_queue_depth",
            "signal_fish_websocket_queue_oldest_age_milliseconds",
        ] {
            assert!(
                sample
                    .counters
                    .get(name)
                    .is_some_and(serde_json::Value::is_u64),
                "{name} must be a recorded u64 in every interval sample, got {}",
                sample.counters
            );
        }
    }
    let last = intervals.last().expect("at least one interval sample");
    let relay_bytes = last
        .counters
        .get("signal_fish_relay_bytes_total")
        .and_then(serde_json::Value::as_u64)
        .expect("ingress bytes recorded");
    let egress_bytes = last
        .counters
        .get("signal_fish_websocket_egress_bytes_total")
        .and_then(serde_json::Value::as_u64)
        .expect("egress bytes recorded");
    assert!(
        relay_bytes > 0,
        "a reliable relay run must admit payload bytes, got {relay_bytes}"
    );
    assert!(
        egress_bytes > relay_bytes,
        "fan-out amplification must put more bytes on recipient sockets than \
         the senders admitted: ingress {relay_bytes}, egress {egress_bytes}"
    );

    // The CPU-time pair rides every interval sample beside RSS: the C3
    // capacity claims separate the generator's own cost from server
    // saturation, which needs both processes' consumed CPU. The sampler
    // reads `/proc/<pid>/stat`, so Linux records both counters and any
    // other host honestly records null (unavailable, never guessed):
    // every platform asserts present-implies-finite, and Linux — the
    // capacity host — additionally asserts the spawned binary's pair is
    // recorded in every sample and advanced by the relay run.
    for sample in &intervals {
        for (name, value) in [
            ("server_cpu_seconds", sample.server_cpu_seconds),
            ("generator_cpu_seconds", sample.generator_cpu_seconds),
        ] {
            #[cfg(target_os = "linux")]
            assert!(
                value.is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0),
                "{name} must be a recorded finite value in every interval sample, got {value:?}"
            );
            #[cfg(not(target_os = "linux"))]
            assert!(
                value.is_none_or(|seconds| seconds.is_finite() && seconds >= 0.0),
                "{name} must be finite whenever recorded, got {value:?}"
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        let first = intervals.first().expect("at least one interval sample");
        for (name, first_value, last_value) in [
            (
                "server_cpu_seconds",
                first.server_cpu_seconds,
                last.server_cpu_seconds,
            ),
            (
                "generator_cpu_seconds",
                first.generator_cpu_seconds,
                last.generator_cpu_seconds,
            ),
        ] {
            let (first_value, last_value) = (
                first_value.expect("first sample carries the CPU pair"),
                last_value.expect("last sample carries the CPU pair"),
            );
            assert!(
                last_value > first_value,
                "a relay run must burn CPU in both processes: {name} \
                 first {first_value}, last {last_value}"
            );
        }
    }

    // The live-state gauges and the maintenance-sweep pair ride every
    // interval sample beside the delivery counters: the C3 capacity claims
    // read occupancy and maintenance cost off these series. The spawned
    // binary renders them unconditionally (the in-memory backend always
    // answers, the sweep pair always exists), so every platform asserts
    // presence.
    for sample in &intervals {
        for name in [
            "signal_fish_rooms_live",
            "signal_fish_room_occupants_live",
            "signal_fish_cleanup_pending_publications",
            "signal_fish_reconnection_pending",
            "signal_fish_replay_rooms_retained",
            "signal_fish_replay_events_retained",
            "signal_fish_maintenance_sweeps_total",
            "signal_fish_maintenance_last_duration_milliseconds",
        ] {
            assert!(
                sample
                    .counters
                    .get(name)
                    .is_some_and(serde_json::Value::is_u64),
                "{name} must be a recorded u64 in every interval sample, got {}",
                sample.counters
            );
        }
    }

    // The socket-memory pair rides every interval sample beside RSS and
    // CPU: kernel socket-buffer accounting (`mem` pages from
    // `/proc/<pid>/net/sockstat`, TCP+TCP6 and UDP+UDP6) is the C3
    // socket-memory observable. The sampler reads procfs, so Linux records
    // both and any other host honestly records null (unavailable, never
    // guessed).
    for sample in &intervals {
        #[cfg(target_os = "linux")]
        {
            assert!(
                sample.server_socket_tcp_mem_pages.is_some(),
                "server_socket_tcp_mem_pages must be recorded on Linux in every \
                 interval sample, got {:?}",
                sample.server_socket_tcp_mem_pages
            );
            assert!(
                sample.server_socket_udp_mem_pages.is_some(),
                "server_socket_udp_mem_pages must be recorded on Linux in every \
                 interval sample, got {:?}",
                sample.server_socket_udp_mem_pages
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(sample.server_socket_tcp_mem_pages.is_none());
            assert!(sample.server_socket_udp_mem_pages.is_none());
        }
    }

    // The CPU split, server context switches, and socket counters ride every
    // interval sample, and the summary carries their run deltas (#1923).
    for sample in &intervals {
        for name in [
            "signal_fish_socket_writes_total",
            "signal_fish_socket_write_bytes_total",
            "signal_fish_socket_reads_total",
            "signal_fish_socket_read_bytes_total",
            "signal_fish_websocket_flush_frames_sum",
            "signal_fish_websocket_flush_frames_count",
        ] {
            assert!(
                sample
                    .counters
                    .get(name)
                    .is_some_and(serde_json::Value::is_u64),
                "{name} must be a recorded u64 in every interval sample, got {}",
                sample.counters
            );
        }
        #[cfg(target_os = "linux")]
        {
            let ticks = |seconds: Option<f64>| (seconds.expect("server CPU") * 100.0).round();
            assert_eq!(
                ticks(sample.server_user_cpu_seconds) + ticks(sample.server_system_cpu_seconds),
                ticks(sample.server_cpu_seconds),
                "user plus system CPU must equal the total from the same read"
            );
            let scheduling = sample.server_scheduling.as_ref().expect("server threads");
            assert!(
                scheduling
                    .threads
                    .iter()
                    .any(|thread| thread.context_switches.is_some()),
                "server thread context switches must be recorded: {scheduling:?}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        assert!(sample.server_scheduling.is_none());
    }
    let resources = outcome
        .summary
        .server_resources
        .as_ref()
        .expect("summary server resources");
    assert_eq!(resources.first_t_us, intervals[0].t_us);
    assert_eq!(resources.last_t_us, last.t_us);
    // The spawned server is fresh, so its lifetime counts cover every
    // receipt. The summary window starts at the first sample, one interval
    // after the epoch, so it can miss early warm-up receipts. One write can
    // carry several frames (#1928), so receipts are bounded by the frames
    // the live flushes carried, and each flush takes at least one write.
    let lifetime = |name: &str| last.counters[name].as_u64().expect(name);
    let lifetime_writes = lifetime("signal_fish_socket_writes_total");
    let flushes = lifetime("signal_fish_websocket_flush_frames_count");
    let flushed_frames = lifetime("signal_fish_websocket_flush_frames_sum");
    assert!(
        flushed_frames >= outcome.summary.totals.receipts,
        "each relayed frame rides one live flush: {flushed_frames} flushed frames, \
         {} receipts",
        outcome.summary.totals.receipts
    );
    assert!(
        lifetime_writes >= flushes,
        "each live flush takes at least one socket write: {lifetime_writes} writes, \
         {flushes} flushes"
    );
    let socket_writes = resources.socket_writes.expect("socket write delta");
    assert!(socket_writes > 0 && socket_writes <= lifetime_writes);
    // Socket bytes carry framing and HTTP on top of payload bytes. Compare
    // lifetime totals with lifetime totals.
    assert!(lifetime("signal_fish_socket_write_bytes_total") >= egress_bytes);
    assert!(lifetime("signal_fish_socket_read_bytes_total") >= relay_bytes);
    assert!(resources.socket_reads.expect("socket read delta") > 0);
    assert!(
        resources.socket_write_bytes.expect("write bytes")
            <= lifetime("signal_fish_socket_write_bytes_total")
    );
    #[cfg(target_os = "linux")]
    {
        let cpu_ms =
            resources.user_cpu_ms.expect("user CPU") + resources.system_cpu_ms.expect("system CPU");
        assert!(
            cpu_ms > 0,
            "a relay run must burn server CPU: {resources:?}"
        );
        let switches = resources.context_switches.expect("context switch delta");
        assert!(
            switches.voluntary > 0,
            "server workers must block between frames: {switches:?}"
        );
    }
    let recorded: serde_json::Value = serde_json::from_slice(
        &std::fs::read(output.path().join(artifacts::SUMMARY_FILE)).expect("summary file"),
    )
    .expect("summary JSON");
    assert_eq!(
        recorded["server_resources"],
        serde_json::to_value(resources).expect("resources JSON"),
        "summary.json must carry the resource deltas"
    );
}

/// #1925: tick-aligned senders with float-heavy payloads relay through a real
/// server. Every relayed frame is exactly as long as the canonical frame, so
/// the server's parse and re-serialization keep the payload text. The
/// manifest records both settings, and replay rebuilds the aligned schedule
/// from them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn tick_aligned_float_heavy_run_keeps_exact_bytes_and_replays() {
    let config = RunConfig {
        rooms: 3,
        payload_bytes: 256,
        payload_shape: config::PayloadShape::FloatHeavy,
        send_alignment: config::SendAlignment::TickAligned,
        ..wire_correctness_config(Encoding::V3Json)
    };
    let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
    let summary = &outcome.summary;
    assert!(summary.valid, "reasons: {:?}", summary.reasons);
    assert_eq!(summary.totals.scheduled, summary.totals.sent);
    assert_eq!(summary.totals.outstanding, 0);
    for phase in [
        &summary.payload_bytes.warmup,
        &summary.payload_bytes.measured,
    ] {
        for direction in [&phase.ingress, &phase.egress] {
            assert!(direction.application.samples > 0, "{phase:?}");
            assert_eq!(direction.application.min_bytes, 256, "{phase:?}");
            assert_eq!(direction.application.max_bytes, 256, "{phase:?}");
        }
    }
    let records = artifacts::read_records(output.path()).expect("raw events");
    assert_canonical_frame_bytes(
        &records,
        config::PayloadShape::FloatHeavy,
        256,
        Encoding::V3Json,
        (None, None),
    );
    let manifest = artifacts::read_manifest(output.path()).expect("read manifest");
    let recorded = serde_json::to_value(&manifest).expect("manifest JSON");
    assert_eq!(recorded["config"]["payload_shape"], "FloatHeavy");
    assert_eq!(recorded["config"]["send_alignment"], "TickAligned");
    let summary_json = serde_json::to_value(summary).expect("summary JSON");
    let replayed = artifacts::replay(output.path()).expect("replay aligned run");
    assert_eq!(
        serde_json::to_value(&replayed).expect("replay JSON"),
        summary_json
    );
    let mut jittered = recorded.clone();
    jittered["config"]["send_alignment"] = "Jittered".into();
    let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
    artifacts::write_json(&manifest_path, &jittered).expect("write jittered manifest");
    let replayed = artifacts::replay(output.path()).expect("replay as jittered");
    assert!(
        !replayed.valid,
        "replay must rebuild the recorded alignment"
    );
    assert!(
        serde_json::to_string(&replayed.reasons)
            .expect("reasons JSON")
            .contains("intended_time"),
        "{:?}",
        replayed.reasons
    );
}

/// #2016: tick-spread rooms relay through a real server, with room phases
/// across the whole period. The manifest records the alignment, and replay
/// rebuilds the spread schedule from it: a manifest edited to
/// `TickAligned` puts the rooms on other instants.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn tick_spread_run_stays_valid_and_replays_its_alignment() {
    let config = RunConfig {
        rooms: 3,
        payload_bytes: 256,
        send_alignment: config::SendAlignment::TickSpread,
        ..wire_correctness_config(Encoding::V3Json)
    };
    let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
    let summary = &outcome.summary;
    assert!(summary.valid, "reasons: {:?}", summary.reasons);
    assert_eq!(summary.totals.scheduled, summary.totals.sent);
    assert_eq!(summary.totals.outstanding, 0);
    let manifest = artifacts::read_manifest(output.path()).expect("read manifest");
    let recorded = serde_json::to_value(&manifest).expect("manifest JSON");
    assert_eq!(recorded["config"]["send_alignment"], "TickSpread");
    let replayed = artifacts::replay(output.path()).expect("replay spread run");
    assert_eq!(
        serde_json::to_value(&replayed).expect("replay JSON"),
        serde_json::to_value(summary).expect("summary JSON")
    );
    let mut aligned = recorded.clone();
    aligned["config"]["send_alignment"] = "TickAligned".into();
    let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
    artifacts::write_json(&manifest_path, &aligned).expect("write aligned manifest");
    let replayed = artifacts::replay(output.path()).expect("replay as tick-aligned");
    assert!(
        !replayed.valid,
        "replay must rebuild the recorded alignment"
    );
    assert!(
        serde_json::to_string(&replayed.reasons)
            .expect("reasons JSON")
            .contains("intended_time"),
        "{:?}",
        replayed.reasons
    );
}

/// A paused generator shows up as scheduled-send latency — the pause lands
/// in the send lag, not as reduced offered load: every scheduled message is
/// still emitted, and the run stays valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn injected_send_pause_lands_in_scheduled_send_latency_without_reducing_offered_load() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = scenario_config(Encoding::V2Json);
    config.output_dir = output.path().to_path_buf();
    config.players_per_room = 3;
    config.pause_sends = Some(config::SendPause {
        after_seq: 5,
        duration: Duration::from_millis(300),
    });
    // The pause must stay inside the generator bound for the run to remain
    // a measurement; a bigger pause is the saturation control's job.
    config.generator_lag_bound = Duration::from_secs(2);

    let outcome = runner::run(config).await.expect("pause run completes");
    assert!(
        outcome.summary.valid,
        "a bounded pause is not a fault: {:?}",
        outcome.summary.reasons
    );
    assert_eq!(
        outcome.summary.totals.unsent, 0,
        "a pause must not reduce offered load"
    );
    assert!(
        outcome.summary.generator_lag_us.max_us >= 250_000,
        "the pause must appear in scheduled-send lag, got max {:?}",
        outcome.summary.generator_lag_us
    );
    assert!(
        outcome.summary.latency_us.max_us >= 250_000,
        "the pause must appear in scheduled-send latency: {:?}",
        outcome.summary.latency_us
    );
    for recipient in &outcome.summary.per_recipient {
        assert!(
            recipient.latency_us.max_us >= 250_000,
            "every recipient must observe the scheduled delay: {recipient:?}"
        );
    }
    let replayed = artifacts::replay(output.path()).expect("replay pause run");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary")
    );
    let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
    let mut manifest = artifacts::read_manifest(output.path()).expect("read pause manifest");
    assert_eq!(manifest.schema_version, 14);
    manifest.schema_version = 8;
    std::fs::write(
        manifest_path,
        serde_json::to_vec(&manifest).expect("serialize old-schema manifest"),
    )
    .expect("write old-schema manifest");
    assert_eq!(
        artifacts::replay(output.path()).expect_err("reject old latency semantics"),
        "unsupported artifact schema 8 (expected 14)"
    );
}

/// A generator that falls past its schedule invalidates the run with the
/// recorded lag, bound, and unsent work — saturation is loud, never a
/// silently stretched schedule.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn generator_saturation_invalidates_the_run_with_the_recorded_lag_and_unsent_work() {
    // The functional wire/replay budget is still a hard bound. A slower
    // declared stall must invalidate either profile and survive replay.
    for bound in [
        Duration::from_millis(100),
        wire_correctness_config(Encoding::V2Json).generator_lag_bound,
    ] {
        let output = tempfile::tempdir().expect("create output tempdir");
        let mut config = scenario_config(Encoding::V2Json);
        config.output_dir = output.path().to_path_buf();
        config.players_per_room = 3;
        // Inject before the first send so host lag cannot stop a warmup
        // sender before it reaches the declared fault.
        config.warmup = Duration::ZERO;
        let stall = bound + Duration::from_millis(700);
        config.stall_senders = Some(stall);
        config.generator_lag_bound = bound;
        let declared_generator_fault = config.stall_senders.is_some();

        let outcome = runner::run(config).await.expect("stall run completes");
        assert!(!outcome.summary.valid);
        assert!(
            !should_retry_host_pause(
                &outcome.summary.reasons,
                &outcome.host_pause,
                declared_generator_fault,
            ),
            "a declared sender stall must not be retried as a host pause: {:?}",
            outcome.host_pause
        );
        let saturated = outcome.summary.reasons.iter().any(|reason| {
            matches!(reason, oracle::InvalidReason::GeneratorSaturated { max_lag_us, bound_us }
                if *max_lag_us >= config::micros(stall) && *bound_us == config::micros(bound))
        });
        assert!(
            saturated,
            "expected saturation above {bound:?} naming the {stall:?} stall, got {:?}",
            outcome.summary.reasons
        );
        assert!(
            outcome.summary.totals.unsent > 0,
            "stalled senders must leave explicit unsent work"
        );
        let replayed = artifacts::replay(output.path()).expect("replay artifacts");
        assert_eq!(
            serde_json::to_value(&replayed).expect("serialize replay"),
            serde_json::to_value(&outcome.summary).expect("serialize summary"),
        );
    }
}

/// A terminated server invalidates the run with its explicit reason, and
/// every recipient keeps a gap-free in-order prefix (loss is only ever the
/// loud tail cut off with the connection).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn server_termination_invalidates_the_run_and_preserves_gap_free_prefixes() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = scenario_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.kill_server_after = Some(Duration::from_millis(300));

    let outcome = runner::run(config).await.expect("kill run completes");
    assert!(!outcome.summary.valid);
    // The declared termination is the root fault. Its consequences are
    // disconnect tails (permitted), never silent holes or spurious extra
    // faults — those would mean the generator accounted the kill wrongly.
    assert!(outcome
        .summary
        .reasons
        .contains(&oracle::InvalidReason::ServerTerminated));
    for forbidden in [
        oracle::InvalidReason::MissingDeliveries {
            count: 0,
            first: oracle::DeliveryKey {
                recipient: String::new(),
                sender: String::new(),
                epoch: 0,
                seq: 0,
            },
        },
        oracle::InvalidReason::UnexpectedDisconnect { recipients: vec![] },
        oracle::InvalidReason::SendFailed {
            sender: String::new(),
            detail: String::new(),
        },
        oracle::InvalidReason::UnsentWork { count: 0 },
    ] {
        assert!(
            !outcome.summary.reasons.iter().any(|reason| {
                std::mem::discriminant(reason) == std::mem::discriminant(&forbidden)
            }),
            "termination must not surface as a silent hole or a spurious fault: {:?}",
            outcome.summary.reasons
        );
    }
    for recipient in &outcome.summary.per_recipient {
        assert!(
            !recipient.connected_through,
            "{}: every stream ends with the killed server",
            recipient.recipient
        );
        // The observed prefix is the whole truth: no missing (hole) count.
        assert_eq!(recipient.missing, 0);
    }
    assert!(
        outcome.summary.totals.receipts > 0,
        "deliveries before the kill must be recorded"
    );
    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary"),
    );
}

/// A reader that stops reading is evicted by the server's slow-consumer
/// path, the eviction is accounted by the server's counter, and the run is
/// invalidated as a declared non-measurement rather than silently
/// reporting partial delivery as capacity evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn a_slow_reader_is_evicted_recorded_and_accounted_by_the_server_counter() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = scenario_config(Encoding::V2Json);
    config.output_dir = output.path().to_path_buf();
    // Enough volume to wedge a 4 KiB-window reader well inside the 300 ms
    // eviction grace (the same recipe as the slow-consumer suites).
    config.payload_bytes = 16 * 1_024;
    config.send_rate_per_sender = 25.0;
    config.slow_reader = true;
    // Saturation is not under test here: the stalled room's fan-out parks
    // on the wedged recipient until eviction.
    config.generator_lag_bound = Duration::from_secs(5);
    config.server_overlay = serde_json::json!({
        "session": { "default_topology": "relay" },
        "rate_limit": { "max_room_creations": 1_000_000 },
        "security": {
            "max_connections": 100_000,
            "max_connections_per_ip": 100_000
        },
        "websocket": {
            "send_queue_capacity": 8,
            "slow_consumer_timeout_ms": 300
        }
    });

    let outcome = runner::run(config)
        .await
        .expect("slow-reader run completes");
    assert!(!outcome.summary.valid);
    assert_eq!(
        outcome
            .summary
            .reasons
            .iter()
            .filter(|reason| matches!(reason, oracle::InvalidReason::SlowConsumerDisconnect { .. }))
            .count(),
        1,
        "the declared slow-reader fault is the hook's reason: {:?}",
        outcome.summary.reasons
    );
    let slow_reader = outcome
        .summary
        .per_recipient
        .iter()
        .find(|recipient| recipient.recipient == "r0p0")
        .expect("slow reader is on the roster");
    assert_eq!(
        slow_reader.received.values().sum::<u64>(),
        0,
        "a reader that never reads receives nothing"
    );

    // The eviction is real and accounted: the server counted it (the run's
    // own last scrape, so the evidence dies with the server process).
    let counters = outcome
        .final_counters
        .as_ref()
        .expect("the run recorded at least one server scrape");
    let accounted = counters
        .get("signal_fish_websocket_slow_consumer_disconnects_total")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    assert!(
        accounted >= 1,
        "the slow-consumer eviction must be accounted by the server counter, got {counters}"
    );

    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary"),
    );
}

// ---------------------------------------------------------------------------
// Latest/volatile delivery-class cells (issue #648, second runner PR).
// ---------------------------------------------------------------------------

/// The server overlay for the lossy-class pressure cells: a tiny outbound
/// queue and a bounded kernel handoff limit the paused reader's outbound
/// buffering. The control lane holds the gap reports produced during the
/// pause. All overrides are recorded in the manifest and hashed.
fn pressure_overlay() -> serde_json::Value {
    serde_json::json!({
        "session": { "default_topology": "relay" },
        "rate_limit": { "max_room_creations": 1_000_000 },
        "security": {
            "max_connections": 100_000,
            "max_connections_per_ip": 100_000
        },
        "websocket": {
            "send_queue_capacity": 8,
            "control_queue_capacity": 4_096,
            "socket_send_buffer_bytes": 16_384
        }
    })
}

/// Regression for issue #783: the 96-byte control failed the
/// minimum-100-omission check on macOS. Both lossy classes use 16 KiB
/// application payloads. Pace about 600 offered frames across a three-second pause.
/// The slower declared rate reduces generator work during this pressure control.
/// Every omission must carry its exact gap report, the run must stay valid,
/// and the server counter must equal the oracle's gap coverage.
/// Wake and report edges can sit a few hundred microseconds outside the
/// heartbeat gap. The heartbeat sleeps every 5 ms; 10 ms admits that edge
/// jitter and still rejects a gap that covers only a small part of the lag.
const HOST_PAUSE_COVERAGE_SLACK_US: u64 = 10_000;

/// Runtime work during the window means the delay was not a process pause.
const HOST_PAUSE_RUNTIME_SLACK_US: u64 = 10_000;

/// Retry only when every invalidation is generator saturation, every
/// saturated send has a covering pause that accounts for its own lag, and
/// the aggregate saturation reason is explained by a recorded saturation.
/// A declared sender stall, runtime-only delay, or socket wait keeps the
/// original failure.
fn should_retry_host_pause(
    reasons: &[oracle::InvalidReason],
    evidence: &runner::HostPauseEvidence,
    declared_generator_fault: bool,
) -> bool {
    if declared_generator_fault
        || reasons.is_empty()
        || !reasons
            .iter()
            .all(|reason| matches!(reason, oracle::InvalidReason::GeneratorSaturated { .. }))
        || evidence.saturations_truncated
        || evidence.gaps_truncated
    {
        return false;
    }
    let max_reason_lag_us = reasons
        .iter()
        .filter_map(|reason| match reason {
            oracle::InvalidReason::GeneratorSaturated { max_lag_us, .. } => Some(*max_lag_us),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let Some(max_saturation_lag_us) = evidence
        .saturations
        .iter()
        .map(|saturation| saturation.lag_us)
        .max()
    else {
        return false;
    };
    max_reason_lag_us <= max_saturation_lag_us
        && evidence.saturations.iter().all(|saturation| {
            saturation
                .pause_us
                .saturating_add(HOST_PAUSE_COVERAGE_SLACK_US)
                >= saturation.lag_us
                && saturation.runtime_busy_us <= HOST_PAUSE_RUNTIME_SLACK_US
        })
}

/// Run one capacity cell. A whole-process pause invalidates the measurement;
/// retry once so an external host pause cannot fail a deterministic control.
/// The second attempt is final. A declared generator fault, runtime-only
/// delay, or socket wait keeps the original failure.
async fn run_cell_with_host_pause_retry(
    config: RunConfig,
) -> (
    runner::RunOutcome,
    tempfile::TempDir,
    Option<tempfile::TempDir>,
) {
    let mut first_attempt = None;
    for attempt in 0..2 {
        let output = tempfile::tempdir().expect("create output tempdir");
        let mut config = config.clone();
        config.output_dir = output.path().to_path_buf();
        let label = format!("{:?}/{:?}", config.encoding, config.delivery_class);
        // pause_reads is the pressure workload and slow_reader is a
        // reader-side hook; neither explains a sender's scheduled-send lag.
        let declared_generator_fault = config.pause_sends.is_some()
            || config.stall_senders.is_some()
            || config.kill_server_after.is_some();
        let outcome = runner::run(config)
            .await
            .unwrap_or_else(|error| panic!("{label} capacity run: {error}"));
        if attempt == 0
            && should_retry_host_pause(
                &outcome.summary.reasons,
                &outcome.host_pause,
                declared_generator_fault,
            )
        {
            eprintln!(
                "{label} capacity cell retried after a whole-process pause: {:?}; artifacts: {}",
                outcome.host_pause,
                output.path().display()
            );
            first_attempt = Some(output);
            continue;
        }
        return (outcome, output, first_attempt);
    }
    unreachable!("the capacity cell returns on its second attempt")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn lossy_pressure_preserves_exact_gap_accounting_and_replay() {
    const PAYLOAD_BYTES: u32 = 16 * 1_024;
    for (delivery_class, counter_name) in [
        (DeliveryClass::Latest, "class_outcome_superseded"),
        (DeliveryClass::Volatile, "class_outcome_dropped"),
    ] {
        let mut config = scenario_config(Encoding::V3Json);
        config.players_per_room = 2;
        config.delivery_class = delivery_class;
        config.latest_keys_per_sender = 1;
        config.payload_bytes = PAYLOAD_BYTES;
        config.send_rate_per_sender = 200.0;
        config.warmup = Duration::from_millis(50);
        config.duration = Duration::from_millis(3_500);
        config.pause_reads = Some(Duration::from_secs(3));
        config.generator_lag_bound = Duration::from_millis(500);
        config.drain_grace = Duration::from_secs(2);
        config.server_overlay = pressure_overlay();

        let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
        let summary = &outcome.summary;
        let diagnostic = format!(
            "class={delivery_class:?}, totals={:?}, payload_bytes={:?}",
            summary.totals, summary.payload_bytes
        );
        if !summary.valid {
            let records = artifacts::read_records(output.path()).expect("read failed-run records");
            let recent_sends: Vec<_> = records
                .sent
                .iter()
                .rev()
                .take(8)
                .map(|send| (&send.sender, send.seq, send.intended_us, send.sent_us))
                .collect();
            let intervals =
                artifacts::read_intervals(output.path()).expect("read failed-run interval samples");
            let recent_samples: Vec<_> = intervals
                .iter()
                .rev()
                .take(3)
                .map(|sample| (sample.t_us, &sample.scrape_error, &sample.counters))
                .collect();
            eprintln!("pressure failure timing: recent_sends={recent_sends:?}, recent_samples={recent_samples:?}");
        }
        assert!(
            summary.valid,
            "exact gap accounting must remain valid: {diagnostic}, reasons={:?}",
            summary.reasons
        );
        assert!(
            summary.totals.gap_covered >= 100,
            "the three-second read pause must produce at least 100 policy omissions: {diagnostic}"
        );
        assert!(
            summary.totals.receipts < summary.totals.scheduled,
            "policy loss must be visible in the totals: {diagnostic}"
        );
        let reader = summary
            .per_recipient
            .iter()
            .find(|recipient| recipient.recipient == "r0p0")
            .expect("the paused reader is on the roster");
        assert!(
            reader.gap_covered >= 100,
            "the paused reader must account for the policy loss: {diagnostic}, reader={reader:?}"
        );
        assert_eq!(
            reader.missing, 0,
            "every omission must be gap-covered: {diagnostic}, reader={reader:?}"
        );

        // Pin the observed application sizes, including ledger metadata.
        // The summary comes from actual sends and arrivals in both phases.
        for phase in [summary.payload_bytes.warmup, summary.payload_bytes.measured] {
            for direction in [phase.ingress, phase.egress] {
                let bytes = direction.application;
                assert!(bytes.samples > 0, "missing byte evidence: {diagnostic}");
                assert_eq!(bytes.min_bytes, u64::from(PAYLOAD_BYTES), "{diagnostic}");
                assert_eq!(bytes.max_bytes, u64::from(PAYLOAD_BYTES), "{diagnostic}");
                assert_eq!(
                    bytes.total_bytes,
                    bytes.samples * u64::from(PAYLOAD_BYTES),
                    "{diagnostic}"
                );
            }
        }

        let counters = outcome
            .final_counters
            .as_ref()
            .expect("the run recorded at least one server scrape");
        let policy_omissions = counters
            .get(counter_name)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("missing {counter_name}: {diagnostic}, counters={counters}"));
        assert_eq!(
            policy_omissions, summary.totals.gap_covered,
            "the server's {counter_name} counter must equal validated gap coverage: {diagnostic}"
        );

        let replayed = artifacts::replay(output.path()).expect("replay artifacts");
        assert_eq!(
            serde_json::to_value(&replayed).expect("serialize replay"),
            serde_json::to_value(summary).expect("serialize summary"),
            "{diagnostic}"
        );
    }
}

#[test]
fn host_pause_retry_requires_only_saturation_and_a_covering_whole_process_gap() {
    let saturation = |max_lag_us| oracle::InvalidReason::GeneratorSaturated {
        max_lag_us,
        bound_us: 500_000,
    };
    let observation = |lag_us, pause_us, runtime_busy_us| runner::HostPauseSaturation {
        lag_us,
        pause_us,
        runtime_busy_us,
    };
    let retry = |reasons: &[oracle::InvalidReason], evidence: &runner::HostPauseEvidence| {
        should_retry_host_pause(reasons, evidence, false)
    };
    let evidence = |saturations: Vec<runner::HostPauseSaturation>| runner::HostPauseEvidence {
        max_gap_us: saturations
            .iter()
            .map(|row| row.pause_us)
            .max()
            .unwrap_or(0),
        gaps: Vec::new(),
        saturations,
        gaps_truncated: false,
        saturations_truncated: false,
    };

    assert!(retry(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 700_000, 0)])
    ));
    assert!(retry(
        &[saturation(500_001), saturation(900_000)],
        &evidence(vec![
            observation(500_001, 500_001, 0),
            observation(900_000, 900_000, 0),
        ])
    ));
    assert!(retry(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 590_000, 0)])
    ));
    assert!(!retry(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 589_999, 0)])
    ));
    assert!(!retry(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 1, 0)])
    ));
    assert!(!retry(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 700_000, 600_000)])
    ));
    assert!(!retry(
        &[saturation(950_000)],
        &evidence(vec![observation(600_000, 700_000, 0)])
    ));
    assert!(!retry(
        &[saturation(800_000)],
        &evidence(vec![
            observation(600_000, 900_000, 0),
            observation(900_000, 0, 0),
        ])
    ));
    assert!(!retry(
        &[saturation(600_000), oracle::InvalidReason::ServerTerminated],
        &evidence(vec![observation(600_000, 700_000, 0)])
    ));
    assert!(!retry(
        &[],
        &evidence(vec![observation(600_000, 700_000, 0)])
    ));
    assert!(!retry(&[saturation(600_000)], &evidence(Vec::new())));
    assert!(!should_retry_host_pause(
        &[saturation(600_000)],
        &evidence(vec![observation(600_000, 700_000, 0)]),
        true,
    ));
    let truncated = runner::HostPauseEvidence {
        max_gap_us: 900_000,
        gaps: Vec::new(),
        saturations: vec![observation(600_000, 700_000, 0)],
        gaps_truncated: false,
        saturations_truncated: true,
    };
    assert!(!retry(&[saturation(600_000)], &truncated));
}

/// Distinct coalescing keys never coalesce: a latest run whose keys rotate
/// past every send delivers the complete stream — the key-composition half
/// of the latest contract, over real sockets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn latest_with_distinct_keys_delivers_every_message_without_policy_loss() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = wire_correctness_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.delivery_class = DeliveryClass::Latest;
    config.latest_keys_per_sender = 1_000_000;

    // Every scheduled send must reach every co-room peer exactly once.
    let expected_per_recipient =
        config.warmup_sends_per_sender() + config.measured_sends_per_sender();
    let expected_receipts = expected_per_recipient
        * u64::from(config.players_per_room)
        * u64::from(config.players_per_room - 1);

    let outcome = runner::run(config).await.expect("latest run completes");
    assert!(
        outcome.summary.valid,
        "distinct keys must coalesce nothing: {:?}",
        outcome.summary.reasons
    );
    assert_eq!(outcome.summary.totals.gap_covered, 0);
    assert_eq!(outcome.summary.totals.outstanding, 0);
    assert_eq!(outcome.summary.totals.receipts, expected_receipts);
}

/// The unsupported-format contract experiment over real sockets: peer 0 of
/// the room negotiates opaque `rkyv` and sends binary frames; the three
/// JSON observers receive NO payload from it — every omitted sequence
/// arrives as an exact `unsupported_format` gap report plus the
/// rate-limited advisory — while the text streams stay exactly-once for
/// every recipient, the opaque sender included. The server's
/// `unsupported_format` outcome counter must agree with the validated
/// coverage exactly, and the labeled artifacts must replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn unsupported_format_experiment_reports_cross_format_omissions_over_real_sockets() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = wire_correctness_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.experiment = Some(Experiment::UnsupportedFormat);
    config.server_overlay = RunConfig::unsupported_format_overlay();
    config.drain_grace = Duration::from_secs(2);

    let sends_per_sender = config.warmup_sends_per_sender() + config.measured_sends_per_sender();
    let observers = u64::from(config.players_per_room - 1);
    // Text receipts: the three JSON senders reach every co-room peer (the
    // text relay lane is format-blind); the opaque stream reaches nobody.
    let text_receipts = sends_per_sender
        * u64::from(config.players_per_room - 1)
        * u64::from(config.players_per_room - 1);

    let outcome = runner::run(config).await.expect("experiment run completes");
    let raw = artifacts::read_records(output.path()).expect("experiment byte records");
    for sent in &raw.sent {
        assert_eq!(sent.application_bytes, 96);
        if sent.sender == "r0p0" {
            assert_eq!(
                sent.encoded_frame_body_bytes, 96,
                "opaque ingress has no JSON envelope"
            );
        } else {
            assert!(sent.encoded_frame_body_bytes > 96);
        }
    }
    assert!(raw
        .receipts
        .iter()
        .all(|receipt| receipt.application_bytes == 96 && receipt.encoded_frame_body_bytes > 96));
    let summary = &outcome.summary;
    assert!(
        summary.valid,
        "the refusal path with exact reports is contract-legal: {:?}",
        summary.reasons
    );
    assert_eq!(
        summary.experiment.as_deref(),
        Some("unsupported-format"),
        "the summary carries its contract-experiment label"
    );
    assert_eq!(
        summary.totals.gap_covered,
        observers * sends_per_sender,
        "every opaque-stream omission must be gap-covered exactly: {:?}",
        summary.totals
    );
    assert_eq!(
        summary.totals.receipts, text_receipts,
        "the opaque stream must reach no cross-format recipient: {:?}",
        summary.totals
    );
    assert!(
        summary.unsupported_notices >= 1,
        "the rate-limited advisory path must be observable evidence"
    );
    for recipient in &summary.per_recipient {
        let expected = if recipient.recipient == "r0p0" {
            0
        } else {
            sends_per_sender
        };
        assert_eq!(
            recipient.gap_covered, expected,
            "each observer absorbs the opaque stream as exact reports: {recipient:?}"
        );
        assert_eq!(
            recipient.missing, 0,
            "no silent omissions anywhere: {recipient:?}"
        );
    }

    // Server-side accounting agrees exactly: every refused cross-format
    // fan-out lands in the reliable class's unsupported_format outcome.
    let counters = outcome
        .final_counters
        .as_ref()
        .expect("the run recorded at least one server scrape");
    let unsupported = counters
        .get("class_outcome_unsupported_format")
        .and_then(serde_json::Value::as_u64)
        .expect("class outcomes are recorded for an experiment run");
    assert_eq!(
        unsupported,
        observers * sends_per_sender,
        "the server's unsupported_format counter must equal the validated coverage"
    );

    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(summary).expect("serialize summary"),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn controlled_server_snapshot_matches_the_binary_loader() {
    use websocket_test_helpers::server_process;
    let overlay = serde_json::json!({
        "port": 1,
        "server": {"ping_timeout": 47},
        "security": {"require_websocket_auth": false, "authorized_apps": [{"app_id": "fixture", "app_name": "Fixture", "app_secret": "discarded-legacy-value"}]},
    });
    let server = server_process::spawn_server(overlay).await;
    assert_ne!(
        server.port, 1,
        "the reserved port overrides the declared port"
    );
    let snapshot = server.effective_config();
    assert_eq!(snapshot["port"], server.port);
    assert_eq!(snapshot["server"]["ping_timeout"], 47);
    assert_eq!(snapshot["server"]["reconnection_window"], 300);
    assert_eq!(snapshot["logging"]["enable_file_logging"], false);
    assert_eq!(snapshot["protocol"]["sdk_compatibility"]["enforce"], false);
    assert_ne!(
        server.binary_path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_signal-fish-server"))
    );
    let directory = server
        .binary_path()
        .parent()
        .expect("isolated binary directory");
    assert!(!directory.join("config.json").exists());
    let mut command = std::process::Command::new(server.binary_path());
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
        {
            command.env_remove(key);
        }
    }
    let printed = command
        .arg("--print-config")
        .current_dir(directory)
        .env(
            "SIGNAL_FISH_CONFIG_PATH",
            directory.join("server-config.json"),
        )
        .env("SIGNAL_FISH__PORT", server.port.to_string())
        .output()
        .expect("run the production config loader");
    assert!(
        printed.status.success(),
        "loader failed: {}",
        String::from_utf8_lossy(&printed.stderr)
    );
    let actual: serde_json::Value =
        serde_json::from_slice(&printed.stdout).expect("loaded config JSON");
    assert_eq!(
        &actual, snapshot,
        "the production loader must use the recorded settings"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn external_capacity_runs_keep_unknown_provenance_and_exact_replay() {
    let mut config = wire_correctness_config(Encoding::V3Json);
    let server =
        websocket_test_helpers::server_process::spawn_server(config.server_overlay.clone()).await;
    let output = tempfile::tempdir().expect("external output");
    config.endpoint = Some(format!("ws://127.0.0.1:{}", server.port));
    config.output_dir = output.path().to_path_buf();
    let outcome = runner::run(config).await.expect("external correctness run");
    assert!(outcome.summary.valid);
    let manifest = artifacts::read_manifest(output.path()).expect("external manifest");
    assert!(!manifest.server.config_provenance.has_config_evidence());
    assert!(matches!(
        manifest.server.config_provenance,
        artifacts::ConfigProvenance::UnknownExternal
    ));
    assert!(manifest.server.binary_sha256.is_none());
    let replay = artifacts::replay(output.path()).expect("external correctness replay");
    assert_eq!(
        serde_json::to_value(replay).expect("replay JSON"),
        serde_json::to_value(outcome.summary).expect("summary JSON")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn external_host_evidence_survives_file_removal_and_replays_exactly() {
    let mut config = wire_correctness_config(Encoding::V3Json);
    let host_inputs = tempfile::tempdir().expect("host-owned inputs");
    let registry = host_inputs.path().join("apps.json");
    std::fs::write(&registry, b"{\"apps\":[]}\n").expect("host app registry");
    config.server_overlay["security"]["app_auth_path"] =
        registry.to_string_lossy().to_string().into();
    let server =
        websocket_test_helpers::server_process::spawn_server(config.server_overlay.clone()).await;
    let directory = server.binary_path().parent().expect("server directory");
    let mut command = std::process::Command::new(server.binary_path());
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
        {
            command.env_remove(key);
        }
    }
    let printed = command
        .arg("--print-config-evidence")
        .current_dir(directory)
        .env(
            "SIGNAL_FISH_CONFIG_PATH",
            directory.join("server-config.json"),
        )
        .env("SIGNAL_FISH__PORT", server.port.to_string())
        .output()
        .expect("host binary evidence command");
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    let mut evidence: serde_json::Value =
        serde_json::from_slice(&printed.stdout).expect("config evidence");
    assert_eq!(&evidence["effective"], server.effective_config());
    assert_eq!(evidence["loaded_sha256"], evidence["effective_sha256"]);
    let (binary_sha256, binary_bytes) =
        diagnostics::sha256_file(server.binary_path()).expect("host binary hash");
    let endpoint = format!("ws://127.0.0.1:{}", server.port);
    evidence["endpoint"] = endpoint.clone().into();
    evidence["host"] = "isolated-arm-host".into();
    evidence["deployment"] = "external-process-1".into();
    evidence["collected_at_rfc3339"] = "2026-10-08T21:00:00Z".into();
    evidence["binary_sha256"] = binary_sha256.clone().into();
    evidence["binary_bytes"] = binary_bytes.into();
    evidence["file_sha256"] = serde_json::json!({
        "security.app_auth_path": diagnostics::sha256_bytes(b"{\"apps\":[]}\n"),
    });
    let output = tempfile::tempdir().expect("host output");
    let path = output.path().join("host.json");
    artifacts::write_json(&path, &evidence).expect("evidence file");
    #[cfg(unix)]
    {
        let sample_path = output.path().join("sample-host.json");
        let mut capture = std::process::Command::new("python3");
        capture
            .arg(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(".llm/code-samples/capacity/capture-host-evidence.py"),
            )
            .args(["--binary"])
            .arg(server.binary_path())
            .args([
                "--endpoint",
                &endpoint,
                "--host",
                "isolated-arm-host",
                "--deployment",
                "external-process-1",
                "--output",
            ])
            .arg(&sample_path)
            .current_dir(directory);
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
            {
                capture.env_remove(key);
            }
        }
        capture
            .env(
                "SIGNAL_FISH_CONFIG_PATH",
                directory.join("server-config.json"),
            )
            .env("SIGNAL_FISH__PORT", server.port.to_string());
        let captured = capture.output().expect("run documented host capture");
        assert!(
            captured.status.success(),
            "{}",
            String::from_utf8_lossy(&captured.stderr)
        );
        let sample: config::ExternalHostEvidence =
            serde_json::from_slice(&std::fs::read(&sample_path).expect("captured sample"))
                .expect("complete sample evidence");
        sample
            .validate(Some(&endpoint))
            .expect("valid host capture");
        assert_eq!(sample.binary_sha256, binary_sha256);
        assert_eq!(sample.binary_bytes, binary_bytes);
        assert_eq!(sample.effective, evidence["effective"]);
        assert_eq!(sample.loaded_sha256, evidence["loaded_sha256"]);
        assert_eq!(
            sample.file_sha256["security.app_auth_path"],
            diagnostics::sha256_bytes(b"{\"apps\":[]}\n")
        );
        assert!(
            !capture.output().expect("repeat capture").status.success(),
            "never overwrite an earlier capture"
        );
    }
    std::env::set_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE", &path);
    let inputs = RunConfig::from_env();
    std::env::remove_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE");
    config.external_host_evidence = inputs.expect("read host evidence").external_host_evidence;
    std::fs::remove_file(&path).expect("remove host input file");
    config.endpoint = Some(endpoint);
    config.output_dir = output.path().to_path_buf();
    let outcome = runner::run(config).await.expect("host-declared run");
    assert!(outcome.summary.valid, "{:?}", outcome.summary.reasons);
    let manifest = artifacts::read_manifest(output.path()).expect("host manifest");
    assert!(manifest.server.config_provenance.has_config_evidence());
    assert!(matches!(
        manifest.server.config_provenance,
        artifacts::ConfigProvenance::ExternalHostDeclared { .. }
    ));
    assert_eq!(manifest.server.binary_sha256, Some(binary_sha256));
    assert_eq!(manifest.server.binary_bytes, Some(binary_bytes));
    let replay = artifacts::replay(output.path()).expect("self-contained replay");
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(outcome.summary).unwrap()
    );
    let original = serde_json::to_value(&manifest).expect("manifest JSON");
    let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
    for field in [
        "snapshot",
        "hash",
        "loaded_hash",
        "file_hash",
        "binary",
        "bytes",
        "endpoint",
        "pid",
        "input",
        "downgrade",
        "schema",
    ] {
        let mut altered = original.clone();
        match field {
            "snapshot" => {
                altered["server"]["config_provenance"]["evidence"]["effective"]["server"]
                    ["ping_timeout"] = 999.into()
            }
            "hash" => {
                altered["server"]["config_provenance"]["evidence"]["effective_sha256"] =
                    "ab".repeat(32).into()
            }
            "loaded_hash" => {
                altered["server"]["config_provenance"]["evidence"]["loaded_sha256"] =
                    "invalid".into()
            }
            "file_hash" => {
                altered["server"]["config_provenance"]["evidence"]["file_sha256"] =
                    serde_json::json!({})
            }
            "binary" => altered["server"]["binary_sha256"] = "ab".repeat(32).into(),
            "bytes" => altered["server"]["binary_bytes"] = 0.into(),
            "endpoint" => {
                altered["server"]["endpoint"] = format!("{}/other", manifest.server.endpoint).into()
            }
            "pid" => altered["server"]["pid"] = 123.into(),
            "input" => altered["config"]["external_host_evidence"] = serde_json::Value::Null,
            "downgrade" => {
                altered["server"]["config_provenance"] =
                    serde_json::json!({"source":"unknown_external"});
                altered["server"]["binary_sha256"] = serde_json::Value::Null;
                altered["server"]["binary_bytes"] = serde_json::Value::Null;
            }
            "schema" => altered["schema_version"] = 9.into(),
            _ => unreachable!(),
        }
        artifacts::write_json(&manifest_path, &altered).expect("mutated manifest");
        assert!(
            artifacts::replay(output.path()).is_err(),
            "reject {field} drift"
        );
    }
    artifacts::write_json(&manifest_path, &original).expect("restore manifest");
}

#[tokio::test]
async fn capacity_provenance_refuses_file_backed_config_before_starting() {
    for overlay in [
        serde_json::json!({"security": {"app_auth_path": "/missing/registry"}}),
        serde_json::json!({"security": {"connect_token": {"public_key_path": "/missing/key", "public_key": ""}}}),
    ] {
        let output = tempfile::tempdir().expect("refused run output");
        let mut config = scenario_config(Encoding::V3Json);
        config.server_overlay = overlay;
        config.output_dir = output.path().join("not-created");
        let error = runner::run(config.clone())
            .await
            .expect_err("unsupported provenance");
        assert!(error.contains("file-backed"), "{error}");
        assert!(
            !config.output_dir.exists(),
            "reject before creating run artifacts"
        );
    }
}

#[test]
fn config_provenance_rejects_malformed_and_conflicting_overlays() {
    use websocket_test_helpers::server_process::effective_server_config;
    for overlay in [
        serde_json::json!(null),
        serde_json::json!([]),
        serde_json::json!(1),
        serde_json::json!({"security": {"require_websocket_auth": false, "enforce_app_id_allowlist": true}}),
    ] {
        assert!(
            effective_server_config(3536, &overlay).is_err(),
            "reject overlay {overlay}"
        );
    }
}

#[test]
#[serial_test::serial]
fn external_host_evidence_env_embeds_the_file_in_run_inputs() {
    // Issue #776: archival replay must not depend on a file on the host.
    let directory = tempfile::tempdir().expect("host evidence directory");
    let path = directory.path().join("host.json");
    let effective = websocket_test_helpers::server_process::effective_server_config(
        3536,
        &RunConfig::default_server_overlay(),
    )
    .expect("effective host config");
    let evidence = serde_json::json!({
        "endpoint": format!("ws://{}:{}", "127.0.0.1", 3536),
        "host": "capacity-arm-node",
        "deployment": "immutable-process-1",
        "collected_at_rfc3339": "2026-10-08T21:00:00Z",
        "effective": effective,
        "effective_sha256": diagnostics::sha256_bytes(&serde_json::to_vec(&effective).unwrap()),
        "loaded_sha256": diagnostics::sha256_bytes(&serde_json::to_vec(&effective).unwrap()),
        "binary_sha256": "ab".repeat(32),
        "binary_bytes": 12345,
        "file_sha256": {},
    });
    artifacts::write_json(&path, &evidence).expect("host evidence");
    std::env::set_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE", &path);
    let result = RunConfig::from_env();
    std::env::remove_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE");
    let inputs = serde_json::to_value(result.expect("read evidence")).expect("run inputs");
    assert_eq!(inputs["external_host_evidence"], evidence);
}

fn host_evidence_fixture() -> config::ExternalHostEvidence {
    let effective = websocket_test_helpers::server_process::effective_server_config(
        3536,
        &RunConfig::default_server_overlay(),
    )
    .expect("host config");
    let hash = diagnostics::sha256_bytes(&serde_json::to_vec(&effective).unwrap());
    config::ExternalHostEvidence {
        endpoint: format!("ws://{}:{}", "127.0.0.1", 3536),
        host: "arm-host".into(),
        deployment: "fixed-deployment".into(),
        collected_at_rfc3339: "2026-10-08T21:00:00Z".into(),
        effective,
        effective_sha256: hash.clone(),
        loaded_sha256: hash,
        binary_sha256: "ab".repeat(32),
        binary_bytes: 12345,
        file_sha256: BTreeMap::new(),
    }
}

#[test]
fn external_host_evidence_requires_rfc3339_collection_time() {
    let mut evidence = host_evidence_fixture();
    for (timestamp, accepted) in [
        ("2024-06-19T15:22:45.100Z", true),
        ("2024-06-19T15:22:45-04:00", true),
        ("2024-06-19T15:22:45.1234567891Z", true),
        ("2024-06-19T15:22:45-04:00[America/New_York]", false),
        ("2024-06-19T15:22:45-04", false),
        ("2024-06-19T15:22:45+24:00", false),
    ] {
        evidence.collected_at_rfc3339 = timestamp.into();
        assert_eq!(
            evidence.validate(Some(&evidence.endpoint)).is_ok(),
            accepted,
            "collection timestamp {timestamp}"
        );
    }
}

#[tokio::test]
async fn external_host_evidence_refuses_invalid_inputs_before_artifacts_or_connections() {
    let valid = host_evidence_fixture();
    for case in [
        "missing_endpoint",
        "wrong_endpoint",
        "empty_host",
        "control_host",
        "large_deployment",
        "empty_deployment",
        "bad_binary_hash",
        "uppercase_hash",
        "bad_loaded_hash",
        "bad_collection_time",
        "zero_bytes",
        "altered_snapshot",
        "partial_snapshot",
        "unknown_config_key",
        "raw_secret",
        "unknown_field",
        "invalid_type",
    ] {
        let mut config = scenario_config(Encoding::V3Json);
        config.endpoint = Some(valid.endpoint.clone());
        let mut value = serde_json::to_value(&valid).unwrap();
        match case {
            "missing_endpoint" => config.endpoint = None,
            "wrong_endpoint" => config.endpoint = Some(format!("{}/other", valid.endpoint)),
            "empty_host" => value["host"] = "  ".into(),
            "control_host" => value["host"] = "host\nforged".into(),
            "large_deployment" => value["deployment"] = "x".repeat(513).into(),
            "empty_deployment" => value["deployment"] = "".into(),
            "bad_binary_hash" => value["binary_sha256"] = "g".repeat(64).into(),
            "uppercase_hash" => value["binary_sha256"] = "AB".repeat(32).into(),
            "bad_loaded_hash" => value["loaded_sha256"] = "abc".into(),
            "bad_collection_time" => value["collected_at_rfc3339"] = "yesterday".into(),
            "zero_bytes" => value["binary_bytes"] = 0.into(),
            "altered_snapshot" => value["effective"]["port"] = 1234.into(),
            "partial_snapshot" => {
                value["effective"]
                    .as_object_mut()
                    .unwrap()
                    .remove("logging");
            }
            "unknown_config_key" => value["effective"]["unknown"] = true.into(),
            "raw_secret" => {
                value["effective"]["security"]["metrics_auth_token"] =
                    "secret-must-not-archive".into()
            }
            "unknown_field" => value["extra"] = true.into(),
            "invalid_type" => value["effective"]["port"] = "bad-port".into(),
            _ => unreachable!(),
        }
        // Recompute the snapshot digest: missing/defaulted fields and plaintext
        // secrets must fail independently of the hash check.
        if matches!(
            case,
            "partial_snapshot" | "unknown_config_key" | "raw_secret"
        ) {
            value["effective_sha256"] =
                diagnostics::sha256_bytes(&serde_json::to_vec(&value["effective"]).unwrap()).into();
        }
        let evidence = serde_json::from_value(value);
        if case == "unknown_field" {
            assert!(evidence.is_err(), "strict evidence shape");
            continue;
        }
        config.external_host_evidence = Some(evidence.expect("well-shaped evidence"));
        let output = tempfile::tempdir().expect("refused output");
        config.output_dir = output.path().join("not-created");
        let error = runner::run(config.clone()).await.expect_err(case);
        assert!(
            !error.contains("secret-must-not-archive"),
            "do not echo rejected secrets"
        );
        assert!(
            !config.output_dir.exists(),
            "{case}: refuse before output or connections"
        );
    }
}

#[test]
fn external_host_evidence_endpoint_and_redaction_boundaries() {
    for (endpoint, accepted) in [
        (format!("ws://{}:{}", "example.invalid", 80), true),
        (format!("wss://{}:{}", "example.invalid", 443), true),
        (format!("ws://[{}]:{}", "::1", 3536), true),
        (format!("https://{}:{}", "example.invalid", 3536), false),
        (format!("ws://{}", "example.invalid"), false),
        (format!("ws://{}:{}", "example.invalid", 0), false),
        (format!("ws://{}:{}/path", "example.invalid", 3536), false),
        (format!("ws://{}:{}/", "example.invalid", 3536), false),
        (
            format!("ws://{}:{}?secret=hidden", "example.invalid", 3536),
            false,
        ),
        (
            format!("ws://{}:{}#fragment", "example.invalid", 3536),
            false,
        ),
        (
            format!("ws://user:secret@{}:{}", "example.invalid", 3536),
            false,
        ),
    ] {
        let mut evidence = host_evidence_fixture();
        evidence.endpoint = endpoint;
        assert_eq!(
            evidence.validate(Some(&evidence.endpoint)).is_ok(),
            accepted,
            "endpoint {}",
            evidence.endpoint
        );
    }
    let mut evidence = host_evidence_fixture();
    evidence.host = "鱼".repeat(170); // 510 bytes: identifiers are byte-bounded.
    evidence.deployment = "x".repeat(512);
    evidence.effective["security"]["metrics_auth_token"] = "<redacted>".into();
    evidence.effective_sha256 =
        diagnostics::sha256_bytes(&serde_json::to_vec(&evidence.effective).unwrap());
    evidence.loaded_sha256 = "cd".repeat(32);
    evidence
        .validate(Some(&evidence.endpoint))
        .expect("redacted loaded config with distinct full hash");
    evidence.host.push('鱼');
    assert!(evidence.validate(Some(&evidence.endpoint)).is_err());
}

#[test]
fn external_host_evidence_requires_exact_referenced_file_hashes() {
    for field in [
        "security.app_auth_path",
        "security.connect_token.public_key_path",
        "security.transport.tls.certificate_path",
        "security.transport.tls.private_key_path",
        "security.transport.tls.client_ca_cert_path",
    ] {
        let mut evidence = host_evidence_fixture();
        let mut typed: signal_fish_server::config::Config =
            serde_json::from_value(evidence.effective).unwrap();
        let path = Some("host-owned-file".to_string());
        match field {
            "security.app_auth_path" => typed.security.app_auth_path = path,
            "security.connect_token.public_key_path" => {
                typed.security.connect_token =
                    Some(signal_fish_server::config::ConnectTokenConfig {
                        public_key: String::new(),
                        public_key_path: path,
                        required: false,
                    })
            }
            "security.transport.tls.certificate_path" => {
                typed.security.transport.tls.enabled = true;
                typed.security.transport.tls.certificate_path = path;
            }
            "security.transport.tls.private_key_path" => {
                typed.security.transport.tls.enabled = true;
                typed.security.transport.tls.private_key_path = path;
            }
            "security.transport.tls.client_ca_cert_path" => {
                typed.security.transport.tls.enabled = true;
                typed.security.transport.tls.client_ca_cert_path = path;
            }
            _ => unreachable!(),
        }
        evidence.effective = serde_json::to_value(typed).unwrap();
        evidence.effective_sha256 =
            diagnostics::sha256_bytes(&serde_json::to_vec(&evidence.effective).unwrap());
        assert!(
            evidence.validate(Some(&evidence.endpoint)).is_err(),
            "{field}: missing host hash"
        );
        evidence.file_sha256.insert(field.into(), "ab".repeat(32));
        evidence
            .validate(Some(&evidence.endpoint))
            .expect("referenced file covered");
        evidence
            .file_sha256
            .insert("unused".into(), "cd".repeat(32));
        assert!(
            evidence.validate(Some(&evidence.endpoint)).is_err(),
            "reject unrelated evidence"
        );
        evidence.file_sha256.remove("unused");
        evidence.file_sha256.insert(field.into(), "invalid".into());
        assert!(
            evidence.validate(Some(&evidence.endpoint)).is_err(),
            "reject bad file hash"
        );
    }
    let mut evidence = host_evidence_fixture();
    evidence.effective["security"]["transport"]["tls"]["private_key_path"] =
        "unused-disabled-tls-key".into();
    evidence.effective_sha256 =
        diagnostics::sha256_bytes(&serde_json::to_vec(&evidence.effective).unwrap());
    evidence
        .validate(Some(&evidence.endpoint))
        .expect("disabled TLS does not read its files");
}

#[test]
#[serial_test::serial]
fn external_host_evidence_env_rejects_missing_and_malformed_files() {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("host.json");
    for document in [
        None,
        Some("{"),
        Some("[]"),
        Some("{}"),
        Some("{\"host\":\"a\",\"host\":\"b\"}"),
    ] {
        if let Some(document) = document {
            std::fs::write(&path, document).unwrap();
        }
        std::env::set_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE", &path);
        let result = RunConfig::from_env();
        std::env::remove_var("CAPACITY_RUNNER_EXTERNAL_HOST_EVIDENCE");
        assert!(result.is_err(), "refuse {document:?}");
    }
}

/// #2058: `CAPACITY_RUNNER_CODEC` names a codec arm and gives a spawned
/// `v3-compact` server the codec switch; `none` and an unset variable keep
/// plain frames, and an unknown name is refused.
#[test]
#[serial_test::serial]
fn codec_env_names_an_arm() {
    let parse = |codec: Option<&str>| {
        std::env::set_var("CAPACITY_RUNNER_ENCODING", "v3-compact");
        if let Some(codec) = codec {
            std::env::set_var("CAPACITY_RUNNER_CODEC", codec);
        }
        let result = RunConfig::from_env();
        std::env::remove_var("CAPACITY_RUNNER_CODEC");
        std::env::remove_var("CAPACITY_RUNNER_ENCODING");
        result
    };
    for (raw, arm) in [
        ("zstd", config::CodecArm::Zstd),
        ("zstd_stream", config::CodecArm::ZstdStream),
    ] {
        let config = parse(Some(raw)).expect("codec arm");
        assert_eq!(config.game_data_codec, Some(arm));
        assert_eq!(config.server_overlay, RunConfig::codec_overlay());
    }
    for raw in [Some("none"), None] {
        let config = parse(raw).expect("no codec");
        assert_eq!(config.game_data_codec, None);
        assert_eq!(config.server_overlay, RunConfig::compact_overlay());
    }
    let error = parse(Some("xor_zstd")).expect_err("unknown codec");
    assert!(error.contains("CAPACITY_RUNNER_CODEC"), "{error}");
}

/// #2058: `CAPACITY_RUNNER_PAYLOAD_MODEL` names a preset; an unknown name is
/// refused, and an unset variable keeps the ledger payloads.
#[test]
#[serial_test::serial]
fn payload_model_env_names_a_preset() {
    for preset in game_model::ModelPreset::ALL {
        std::env::set_var("CAPACITY_RUNNER_PAYLOAD_MODEL", preset.name());
        let result = RunConfig::from_env();
        std::env::remove_var("CAPACITY_RUNNER_PAYLOAD_MODEL");
        assert_eq!(result.expect("preset").payload_model, Some(preset));
    }
    std::env::set_var("CAPACITY_RUNNER_PAYLOAD_MODEL", "padding");
    let result = RunConfig::from_env();
    std::env::remove_var("CAPACITY_RUNNER_PAYLOAD_MODEL");
    let error = result.expect_err("unknown preset");
    assert!(error.contains("CAPACITY_RUNNER_PAYLOAD_MODEL"), "{error}");
    assert_eq!(RunConfig::from_env().expect("default").payload_model, None);
}

#[test]
fn exact_application_payload_includes_metadata_at_sequence_boundaries() {
    for bytes in [96, 1024] {
        for sender in ["r0p0", "r998p15", "r\"鱼\\"] {
            for seq in [0, 9, 10, 99, 100, 43_201, u64::MAX] {
                let data = runner::ledger_application_data(
                    config::PayloadShape::Padding,
                    sender,
                    seq,
                    bytes,
                )
                .expect("exact payload");
                assert_eq!(
                    serde_json::to_vec(&data).expect("application JSON").len(),
                    config::count_usize(bytes)
                );
                assert_eq!(data["ledger_sender"], sender);
                assert_eq!(data["seq"], seq);
            }
        }
    }
    let nine = runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", 9, 96)
        .expect("seq 9");
    let ten = runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", 10, 96)
        .expect("seq 10");
    assert_eq!(
        nine["padding"].as_str().expect("padding").len(),
        ten["padding"].as_str().expect("padding").len() + 1
    );
}

#[tokio::test]
async fn undersized_application_payload_is_refused_before_run_effects() {
    let output = tempfile::tempdir().expect("refused output");
    let mut config = scenario_config(Encoding::V3Json);
    config.payload_bytes = 45;
    runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", 0, 45)
        .expect("the initial sequence fits");
    config.output_dir = output.path().join("not-created");
    let error = runner::run(config.clone())
        .await
        .expect_err("metadata cannot fit");
    assert!(error.contains("ledger metadata size"), "{error}");
    assert!(!config.output_dir.exists());
}

/// Every send and receipt carries exactly the configured application bytes,
/// and its frame body is exactly as long as the canonical protocol frame.
/// The receipt check sees any server change to the relayed payload text,
/// even when the runner's own parse would hide it.
fn assert_canonical_frame_bytes(
    records: &RunRecords,
    shape: config::PayloadShape,
    bytes: u32,
    encoding: Encoding,
    (class, key): (
        Option<signal_fish_server::protocol::DeliveryClass>,
        Option<u32>,
    ),
) {
    use signal_fish_server::protocol::{ClientMessage, PlayerId};
    assert!(!records.sent.is_empty() && !records.receipts.is_empty());
    for sent in &records.sent {
        assert_eq!(sent.application_bytes, u64::from(bytes));
        let data = runner::ledger_application_data(shape, &sent.sender, sent.seq, bytes)
            .expect("sent data");
        let expected = serde_json::to_vec(&ClientMessage::GameData { data, class, key })
            .expect("ingress body");
        assert_eq!(
            sent.encoded_frame_body_bytes,
            config::count_u64(expected.len())
        );
    }
    for receipt in &records.receipts {
        assert_eq!(receipt.application_bytes, u64::from(bytes));
        let (id, _) = records
            .registry
            .iter()
            .find(|(_, (name, epoch))| {
                name.as_str() == receipt.sender.as_str() && *epoch == receipt.epoch
            })
            .expect("sender identity");
        let data = runner::ledger_application_data(shape, &receipt.sender, receipt.seq, bytes)
            .expect("received data");
        let v3 = encoding == Encoding::V3Json;
        let expected = serde_json::to_vec(&ServerMessage::GameData {
            from_player: id.parse::<PlayerId>().expect("player ID"),
            data,
            seq: v3.then_some(receipt.server_seq),
            epoch: v3.then_some(1),
            class,
            key,
            sender_index: None,
        })
        .expect("egress body");
        assert_eq!(
            receipt.encoded_frame_body_bytes,
            config::count_u64(expected.len()),
            "{receipt:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn exact_payload_cells_record_actual_ingress_and_egress_sizes_and_replay() {
    use signal_fish_server::protocol::DeliveryClass as WireClass;
    for (encoding, delivery_class) in [
        (Encoding::V2Json, DeliveryClass::Reliable),
        (Encoding::V3Json, DeliveryClass::Reliable),
        (Encoding::V3Json, DeliveryClass::Latest),
        (Encoding::V3Json, DeliveryClass::Volatile),
    ] {
        for bytes in [96, 1024] {
            let mut config = wire_correctness_config(encoding);
            config.payload_bytes = bytes;
            // Explicitly admit the exact sender payload total. Replay must
            // retain this host override for every wire/delivery-class cell.
            config.sender_payload_budget_bytes =
                u64::from(config.rooms) * u64::from(config.players_per_room) * u64::from(bytes);
            let expected_payload_budget = config.sender_payload_budget_bytes;
            config.delivery_class = delivery_class;
            let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
            assert_eq!(
                artifacts::read_manifest(output.path())
                    .expect("cell manifest")
                    .config
                    .sender_payload_budget_bytes,
                expected_payload_budget
            );
            assert!(
                outcome.summary.valid,
                "{encoding:?}/{delivery_class:?}/{bytes}: {:?}",
                outcome.summary.reasons
            );
            let records = artifacts::read_records(output.path()).expect("raw events");
            let (class, key) = match delivery_class {
                DeliveryClass::Reliable => (None, None),
                DeliveryClass::Latest => (Some(WireClass::Latest), Some(0)),
                DeliveryClass::Volatile => (Some(WireClass::Volatile), None),
            };
            assert_canonical_frame_bytes(
                &records,
                config::PayloadShape::Padding,
                bytes,
                encoding,
                (class, key),
            );
            let evidence = &outcome.summary.payload_bytes;
            for (phase, actual) in [
                (schedule::Phase::Warmup, &evidence.warmup),
                (schedule::Phase::Measured, &evidence.measured),
            ] {
                let sends = records
                    .sent
                    .iter()
                    .filter(|sent| sent.phase == phase)
                    .collect::<Vec<_>>();
                let receipts = records
                    .receipts
                    .iter()
                    .filter(|receipt| {
                        records.sent.iter().any(|sent| {
                            sent.sender == receipt.sender.as_str()
                                && sent.seq == receipt.seq
                                && sent.phase == phase
                        })
                    })
                    .collect::<Vec<_>>();
                assert!(!sends.is_empty());
                assert!(!receipts.is_empty());
                assert_eq!(
                    actual.ingress.application.samples,
                    config::count_u64(sends.len())
                );
                assert_eq!(
                    actual.ingress.application.total_bytes,
                    config::count_u64(sends.len()) * u64::from(bytes)
                );
                assert_eq!(
                    actual.egress.application.total_bytes,
                    config::count_u64(receipts.len()) * u64::from(bytes)
                );
                assert_eq!(
                    actual.ingress.encoded_frame_body.total_bytes,
                    sends
                        .iter()
                        .map(|event| event.encoded_frame_body_bytes)
                        .sum::<u64>()
                );
                assert_eq!(
                    actual.egress.encoded_frame_body.total_bytes,
                    receipts
                        .iter()
                        .map(|event| event.encoded_frame_body_bytes)
                        .sum::<u64>()
                );
            }
            assert_eq!(evidence.unmatched_egress.application.samples, 0);
            let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
            let manifest = artifacts::read_manifest(output.path()).expect("exact-size manifest");
            assert_eq!(
                manifest.config.generator_lag_bound,
                wire_correctness_config(encoding).generator_lag_bound
            );
            let mut impossible = manifest.clone();
            impossible.config.payload_bytes = 45;
            artifacts::write_json(&manifest_path, &impossible).expect("alter target size");
            assert!(artifacts::replay(output.path())
                .expect_err("reject impossible archived target")
                .contains("ledger metadata size"));
            artifacts::write_json(&manifest_path, &manifest).expect("restore target size");
            let replay = artifacts::replay(output.path()).expect("exact-size replay");
            assert_eq!(
                serde_json::to_value(replay).expect("replay JSON"),
                serde_json::to_value(outcome.summary).expect("summary JSON")
            );
        }
    }
}

/// #2042: a live `v3-msgpack` cell sends each game-data message as one
/// binary MessagePack ledger of exactly `payload_bytes`. Each delivery
/// arrives in the server's v3 binary envelope, passes the same exact-delivery
/// oracle as the JSON cells, and the replay reproduces the summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn v3_msgpack_cells_deliver_exact_binary_frames_and_replay() {
    use signal_fish_server::protocol::{GameDataEncoding, PlayerId, V3BinaryGameDataFrame};
    for bytes in [96, 1024] {
        let mut config = wire_correctness_config(Encoding::V3MessagePack);
        config.payload_bytes = bytes;
        let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
        assert!(
            outcome.summary.valid,
            "v3-msgpack/{bytes}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        assert_eq!(manifest.config.encoding, Encoding::V3MessagePack);
        let records = artifacts::read_records(output.path()).expect("raw events");
        let fan_out = manifest.config.players_per_room - 1;
        assert!(!records.sent.is_empty());
        assert_eq!(
            records.receipts.len(),
            records.sent.len() * config::count_usize(fan_out)
        );
        for sent in &records.sent {
            // The binary message body is the MessagePack payload itself.
            assert_eq!(sent.application_bytes, u64::from(bytes));
            assert_eq!(sent.encoded_frame_body_bytes, u64::from(bytes));
        }
        for receipt in &records.receipts {
            assert_eq!(receipt.application_bytes, u64::from(bytes));
            let (id, _) = records
                .registry
                .iter()
                .find(|(_, (name, epoch))| {
                    name.as_str() == receipt.sender.as_str() && *epoch == receipt.epoch
                })
                .expect("sender identity");
            let envelope = rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
                from_player: id.parse::<PlayerId>().expect("player ID"),
                encoding: GameDataEncoding::MessagePack,
                payload: vec![0; config::count_usize(bytes)],
                seq: receipt.server_seq,
                epoch: 1,
            })
            .expect("egress envelope");
            assert_eq!(
                receipt.encoded_frame_body_bytes,
                config::count_u64(envelope.len()),
                "{receipt:?}"
            );
        }
        let measured = &outcome.summary.payload_bytes.measured;
        assert_eq!(
            measured.egress.application.total_bytes,
            measured.egress.application.samples * u64::from(bytes)
        );
        assert_eq!(
            outcome
                .summary
                .payload_bytes
                .unmatched_egress
                .application
                .samples,
            0
        );
        let replay = artifacts::replay(output.path()).expect("MessagePack replay");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(outcome.summary).expect("summary JSON")
        );
    }
}

/// #2049: a live `v3-compact` cell sends each game-data message as one
/// compact client frame around a MessagePack ledger of exactly
/// `payload_bytes`, in every delivery class. Each delivery arrives as a
/// compact server frame whose sender index the peer's table resolves. It
/// passes the same exact-delivery oracle as the other encodings, and the
/// replay reproduces the summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn v3_compact_cells_deliver_exact_compact_frames_and_replay() {
    use signal_fish_server::protocol::compact::{
        CompactClientFrame, CompactDelivery, CompactServerFrame,
    };
    use signal_fish_server::protocol::GameDataEncoding;
    for (delivery_class, bytes) in [
        (DeliveryClass::Reliable, 96),
        (DeliveryClass::Reliable, 1024),
        (DeliveryClass::Latest, 96),
        (DeliveryClass::Volatile, 96),
    ] {
        let label = format!("v3-compact/{delivery_class:?}/{bytes}");
        let mut config = wire_correctness_config(Encoding::V3Compact);
        config.payload_bytes = bytes;
        config.delivery_class = delivery_class;
        let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
        assert!(
            outcome.summary.valid,
            "{label}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        assert_eq!(manifest.config.encoding, Encoding::V3Compact);
        assert_eq!(
            manifest.config.server_overlay["protocol"]["enable_compact_game_data"],
            true
        );
        let records = artifacts::read_records(output.path()).expect("raw events");
        assert!(!records.sent.is_empty() && !records.receipts.is_empty());
        if delivery_class == DeliveryClass::Reliable {
            let fan_out = manifest.config.players_per_room - 1;
            assert_eq!(
                records.receipts.len(),
                records.sent.len() * config::count_usize(fan_out)
            );
        }
        // One latest key per sender: every latest frame carries key 0.
        let delivery = match delivery_class {
            DeliveryClass::Reliable => CompactDelivery::Reliable,
            DeliveryClass::Latest => CompactDelivery::Latest { key: 0 },
            DeliveryClass::Volatile => CompactDelivery::Volatile,
        };
        let payload = vec![0; config::count_usize(bytes)];
        for sent in &records.sent {
            assert_eq!(sent.application_bytes, u64::from(bytes));
            let frame = CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::MessagePack,
                delivery,
                codec: None,
                payload: &payload,
            };
            assert_eq!(
                sent.encoded_frame_body_bytes,
                config::count_u64(frame.encoded_len()),
                "{label}: {sent:?}"
            );
        }
        for receipt in &records.receipts {
            assert_eq!(receipt.application_bytes, u64::from(bytes));
            // The indexes of a four-peer room are one-byte varints, as 0 is.
            let frame = CompactServerFrame::Broadcast {
                encoding: GameDataEncoding::MessagePack,
                delivery,
                sender_index: 0,
                seq: receipt.server_seq,
                codec: None,
                payload: &payload,
            };
            assert_eq!(
                receipt.encoded_frame_body_bytes,
                config::count_u64(frame.encoded_len()),
                "{label}: {receipt:?}"
            );
        }
        let measured = &outcome.summary.payload_bytes.measured;
        assert_eq!(
            measured.egress.application.total_bytes,
            measured.egress.application.samples * u64::from(bytes)
        );
        assert_eq!(
            outcome
                .summary
                .payload_bytes
                .unmatched_egress
                .application
                .samples,
            0
        );
        let replay = artifacts::replay(output.path()).expect("compact replay");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(outcome.summary).expect("summary JSON"),
            "{label}"
        );
    }
}

/// #2058: a payload-model cell sends each sender's model frames in compact
/// frames, the host at the host period and the players at the player
/// period. Sizes vary per send; each receipt carries exactly its own send's
/// bytes, the summary reports frames and bytes per room-second, and replay
/// reproduces it. A receipt whose size differs from its send invalidates the
/// replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn payload_model_cells_deliver_model_frames_and_replay() {
    use game_model::ModelPreset;
    for preset in [ModelPreset::Static, ModelPreset::Active] {
        let label = preset.name();
        let mut config = wire_correctness_config(Encoding::V3Compact);
        config.payload_model = Some(preset);
        config.duration = Duration::from_secs(2);
        // A model run ignores the send rate and the payload size, even
        // values that are not valid.
        config.send_rate_per_sender = 0.0;
        config.payload_bytes = 0;
        let (outcome, output, _first_attempt) =
            run_cell_with_host_pause_retry(config.clone()).await;
        assert!(
            outcome.summary.valid,
            "{label}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        assert_eq!(manifest.schema_version, 16, "{label}");
        assert_eq!(manifest.config.payload_model, Some(preset));
        let recorded: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.path().join(artifacts::MANIFEST_FILE)).expect("manifest bytes"),
        )
        .expect("manifest JSON");
        assert_eq!(recorded["config"]["payload_model"], label);
        let records = artifacts::read_records(output.path()).expect("raw events");
        // The host and each player send at their role's period.
        for player in 0..config.players_per_room {
            let name = RunConfig::peer_name(0, player);
            let sends = records
                .sent
                .iter()
                .filter(|sent| sent.sender == name)
                .count();
            assert_eq!(
                config::count_u64(sends),
                config.warmup_sends_for(player) + config.measured_sends_for(player),
                "{label}: {name}"
            );
        }
        assert!(config.period_micros_for(0) < config.period_micros_for(1));
        // The manifest records each role's counts.
        let per_player = &manifest.workload.per_player;
        assert_eq!(
            per_player.len(),
            config::count_usize(config.players_per_room)
        );
        for (player, sends) in (0..).zip(per_player) {
            assert_eq!(sends.player, player, "{label}");
            assert_eq!(
                sends.scheduled_sends,
                sends.warmup_sends + sends.measured_sends,
                "{label}"
            );
            assert_eq!(sends.measured_sends, config.measured_sends_for(player));
        }
        assert!(per_player[0].scheduled_sends > per_player[1].scheduled_sends);
        let fan_out = config::count_usize(config.players_per_room - 1);
        assert_eq!(records.receipts.len(), records.sent.len() * fan_out);
        let sizes: std::collections::BTreeSet<u64> = records
            .sent
            .iter()
            .map(|sent| sent.application_bytes)
            .collect();
        // States, tiny events, JSON events, loot tables and snapshots.
        assert!(sizes.len() >= 5, "{label}: sizes {sizes:?}");
        // The host's snapshots are kilobytes; the smallest frame is a tiny
        // event in a bin8 value.
        assert!(sizes.last().is_some_and(|max| *max > 4_000), "{label}");
        assert_eq!(sizes.first(), Some(&26), "{label}");
        let sent_size: BTreeMap<(&str, u64), u64> = records
            .sent
            .iter()
            .map(|sent| ((sent.sender.as_str(), sent.seq), sent.application_bytes))
            .collect();
        for receipt in &records.receipts {
            assert_eq!(
                Some(&receipt.application_bytes),
                sent_size.get(&(receipt.sender.as_str(), receipt.seq)),
                "{label}: {receipt:?}"
            );
        }
        let rates = outcome.summary.room_rates.expect("room rates");
        assert_eq!(rates.rooms, 1);
        let measured = &outcome.summary.payload_bytes.measured;
        assert_eq!(
            measured.egress.application.samples,
            measured.ingress.application.samples * config::count_u64(fan_out)
        );
        assert!(
            (rates.egress.frames_per_room_second - rates.ingress.frames_per_room_second * 3.0)
                .abs()
                < 1e-9
        );
        // The room sends at the sum of its senders' rates.
        #[allow(clippy::cast_precision_loss)]
        let room_rate: f64 = (0..config.players_per_room)
            .map(|player| 1e6 / config.period_micros_for(player) as f64)
            .sum();
        assert!(
            (rates.ingress.frames_per_room_second / room_rate - 1.0).abs() < 0.1,
            "{label}: {rates:?}, room rate {room_rate}"
        );
        let replay = artifacts::replay(output.path()).expect("model replay");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(&outcome.summary).expect("summary JSON"),
            "{label}"
        );

        // Tamper: one receipt one byte longer than its send.
        let tampered = tempfile::tempdir().expect("tampered run");
        std::fs::copy(
            output.path().join(artifacts::MANIFEST_FILE),
            tampered.path().join(artifacts::MANIFEST_FILE),
        )
        .expect("copy manifest");
        let mut changed = records.clone();
        changed.receipts[0].application_bytes += 1;
        artifacts::write_deliveries(tampered.path(), &changed).expect("tampered deliveries");
        let replay = artifacts::replay(tampered.path()).expect("tampered replay");
        assert!(!replay.valid, "{label}");
        assert!(
            replay.reasons.iter().any(|reason| matches!(
                reason,
                oracle::InvalidReason::PayloadSizeMismatch { count: 1, .. }
            )),
            "{label}: {:?}",
            replay.reasons
        );
        // The configured-size rule refuses the same run: its sizes vary.
        let (plans, churn) = build_run_shape(&manifest.config).expect("shape");
        let roster: Vec<(String, u32)> = plans
            .iter()
            .map(|plan| (plan.name.clone(), plan.room))
            .collect();
        let fixed = oracle::summarize(
            &plans,
            &roster,
            &records,
            config::micros(manifest.config.generator_lag_bound),
            manifest.config.payload_bytes,
            manifest.config.delivery_class,
            &churn,
            None,
        );
        assert!(!fixed.valid, "{label}");
    }
}

/// #2058: a corpus cell replays a captured session. Player `p` sends the
/// frames of track `p % tracks` in order, from the start again at the end,
/// at the track's mean rate, with and without a codec. Replay needs only the
/// recorded config, not the capture; a run whose capture changed since its
/// config was recorded is refused before any spawn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn corpus_cells_replay_captured_frames() {
    let capture_dir = tempfile::tempdir().expect("capture directory");
    let capture = capture_dir.path().join("capture.jsonl");
    // Two tracks of 12 frames, one every 100 ms: a 2-second cell wraps.
    std::fs::write(&capture, corpus::synthetic_capture(2, 12, 100_000)).expect("capture");
    let loaded = corpus::load(&capture, &[], None).expect("load capture");
    for codec in [None, Some(config::CodecArm::ZstdStream)] {
        let label = format!("{codec:?}");
        let mut config = wire_correctness_config(Encoding::V3Compact);
        config.payload_corpus = Some(loaded.spec.clone());
        config.duration = Duration::from_secs(2);
        config.send_rate_per_sender = 0.0;
        config.payload_bytes = 0;
        if codec.is_some() {
            config.game_data_codec = codec;
            config.server_overlay = RunConfig::codec_overlay();
        }
        let (outcome, output, _first_attempt) =
            run_cell_with_host_pause_retry(config.clone()).await;
        assert!(
            outcome.summary.valid,
            "{label}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        assert_eq!(manifest.schema_version, 16, "{label}");
        assert_eq!(manifest.config.payload_corpus.as_ref(), Some(&loaded.spec));
        let records = artifacts::read_records(output.path()).expect("raw events");
        for player in 0..config.players_per_room {
            assert_eq!(config.period_micros_for(player), 100_000);
            let name = RunConfig::peer_name(0, player);
            let track = loaded.track_of(player).expect("track");
            let mut sends: Vec<_> = records
                .sent
                .iter()
                .filter(|sent| sent.sender == name)
                .collect();
            sends.sort_by_key(|sent| sent.seq);
            assert_eq!(
                config::count_u64(sends.len()),
                config.warmup_sends_for(player) + config.measured_sends_for(player),
                "{label}: {name}"
            );
            assert!(sends.len() > track.len(), "{label}: the track must wrap");
            let recorded = &manifest.workload.per_player[usize::try_from(player).expect("player")];
            assert_eq!(
                recorded.scheduled_sends,
                config::count_u64(sends.len()),
                "{label}: {name}"
            );
            // Each send is its track frame in a bin8 value (2 header bytes).
            for sent in sends {
                let frame = &track[usize::try_from(sent.seq).expect("seq") % track.len()];
                assert_eq!(
                    sent.application_bytes,
                    config::count_u64(frame.len()) + 2,
                    "{label}: {name} seq {}",
                    sent.seq
                );
            }
        }
        let fan_out = config::count_usize(config.players_per_room - 1);
        assert_eq!(records.receipts.len(), records.sent.len() * fan_out);
        assert!(outcome.summary.room_rates.is_some(), "{label}");
        // Replay needs no capture.
        let moved = capture_dir.path().join("moved.jsonl");
        std::fs::rename(&capture, &moved).expect("move capture");
        let replay = artifacts::replay(output.path()).expect("corpus replay");
        std::fs::rename(&moved, &capture).expect("restore capture");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(&outcome.summary).expect("summary JSON"),
            "{label}"
        );
    }

    // A changed capture, or a run with both a model and a corpus, is
    // refused before any spawn.
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut config = scenario_config(Encoding::V3Compact);
    config.output_dir = probe.path().join("not-created");
    config.payload_corpus = Some(loaded.spec.clone());
    std::fs::write(&capture, corpus::synthetic_capture(2, 13, 100_000)).expect("change capture");
    let error = runner::run(config.clone())
        .await
        .expect_err("changed capture");
    assert!(
        error.contains("changed since the run config recorded it"),
        "{error}"
    );
    let mut both = config.clone();
    both.payload_model = Some(game_model::ModelPreset::Static);
    let error = runner::run(both).await.expect_err("model and corpus");
    assert!(error.contains("not both"), "{error}");
    let mut message_pack = config;
    message_pack.encoding = Encoding::V3MessagePack;
    let error = runner::run(message_pack)
        .await
        .expect_err("corpus on MessagePack");
    assert!(error.contains("a corpus run requires encoding"), "{error}");
    assert!(!probe.path().join("not-created").exists());
}

/// #2058: `CAPACITY_RUNNER_PAYLOAD_CORPUS` loads a capture and records its
/// digest and tracks; `CAPACITY_RUNNER_PAYLOAD_CORPUS_EXCLUDE_TAGS` skips
/// tags; a missing file is refused.
#[test]
#[serial_test::serial]
fn payload_corpus_env_loads_a_capture() {
    let capture_dir = tempfile::tempdir().expect("capture directory");
    let capture = capture_dir.path().join("capture.jsonl");
    std::fs::write(&capture, corpus::synthetic_capture(3, 30, 50_000)).expect("capture");
    let parse = |file: &std::path::Path, exclude: Option<&str>| {
        std::env::set_var("CAPACITY_RUNNER_ENCODING", "v3-compact");
        std::env::set_var("CAPACITY_RUNNER_PAYLOAD_CORPUS", file);
        if let Some(exclude) = exclude {
            std::env::set_var("CAPACITY_RUNNER_PAYLOAD_CORPUS_EXCLUDE_TAGS", exclude);
        }
        let result = RunConfig::from_env();
        std::env::remove_var("CAPACITY_RUNNER_PAYLOAD_CORPUS_EXCLUDE_TAGS");
        std::env::remove_var("CAPACITY_RUNNER_PAYLOAD_CORPUS");
        std::env::remove_var("CAPACITY_RUNNER_ENCODING");
        result
    };
    let config = parse(&capture, None).expect("corpus");
    config
        .validate_planned_record_budget()
        .expect("a loaded corpus admits its schedule");
    // A replayed manifest can record any spec: one that no capture can
    // produce is refused before the schedule is built.
    for (broken_track, wanted) in [(None, "has no tracks"), (Some(1), "track 1 has no frames")] {
        let mut broken = config.clone();
        let spec = broken.payload_corpus.as_mut().expect("corpus spec");
        match broken_track {
            None => spec.tracks.clear(),
            Some(index) => spec.tracks[index].frames = 0,
        }
        let error = broken
            .validate_planned_record_budget()
            .expect_err("a broken corpus spec");
        assert!(error.contains(wanted), "{wanted}: {error}");
    }
    let bytes = std::fs::read(&capture).expect("capture bytes");
    let spec = config.payload_corpus.expect("corpus spec");
    assert_eq!(spec.tracks.len(), 3);
    assert_eq!(spec.tracks[0].frames, 30);
    // The digest names the bytes that supplied the frames.
    assert_eq!(spec.sha256, diagnostics::sha256_bytes(&bytes));
    let config = parse(&capture, Some(" EHS4 ,")).expect("corpus without EHS4");
    let spec = config.payload_corpus.expect("corpus spec");
    assert_eq!(spec.exclude_tags, vec!["EHS4".to_string()]);
    assert_eq!(spec.tracks[0].frames, 20);
    let error = parse(&capture_dir.path().join("missing.jsonl"), None).expect_err("missing");
    assert!(error.contains("CAPACITY_RUNNER_PAYLOAD_CORPUS"), "{error}");
}

/// #2058: a codec cell sends every payload in a codec frame. Receivers
/// decode each body; each decoded receipt's digest equals its send's, so the
/// receipt holds the send's exact bytes. Model payloads compress to a small
/// share of their size, the summary reports rates per room-second, and
/// replay reproduces it. A receipt with other bytes invalidates the replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn codec_cells_deliver_exact_decoded_payloads_and_replay() {
    use config::CodecArm;
    use game_model::ModelPreset;
    for (codec, model) in [
        (CodecArm::Zstd, None),
        (CodecArm::ZstdStream, None),
        (CodecArm::Zstd, Some(ModelPreset::Static)),
        (CodecArm::ZstdStream, Some(ModelPreset::Static)),
    ] {
        let label = format!("{codec:?}/{model:?}");
        let mut config = wire_correctness_config(Encoding::V3Compact);
        config.game_data_codec = Some(codec);
        config.server_overlay = RunConfig::codec_overlay();
        config.payload_model = model;
        config.payload_bytes = 1_024;
        config.duration = Duration::from_secs(2);
        let (outcome, output, _first_attempt) =
            run_cell_with_host_pause_retry(config.clone()).await;
        assert!(
            outcome.summary.valid,
            "{label}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        assert_eq!(manifest.schema_version, 16, "{label}");
        assert_eq!(manifest.config.game_data_codec, Some(codec));
        let records = artifacts::read_records(output.path()).expect("raw events");
        let fan_out = config::count_usize(config.players_per_room - 1);
        assert_eq!(records.receipts.len(), records.sent.len() * fan_out);
        let digests: BTreeMap<(&str, u64), u64> = records
            .sent
            .iter()
            .map(|sent| ((sent.sender.as_str(), sent.seq), sent.payload_digest))
            .collect();
        assert!(digests.values().all(|digest| *digest != 0), "{label}");
        for receipt in &records.receipts {
            assert_eq!(
                Some(&receipt.payload_digest),
                digests.get(&(receipt.sender.as_str(), receipt.seq)),
                "{label}: {receipt:?}"
            );
        }
        let measured = &outcome.summary.payload_bytes.measured;
        let application = measured.egress.application.total_bytes;
        let encoded = measured.egress.encoded_frame_body.total_bytes;
        // Padding and model frames both compress: a stream of static
        // snapshots to a few percent, one zstd frame each to about 15%.
        let bound = match (codec, model) {
            (CodecArm::ZstdStream, Some(_)) => application / 10,
            (CodecArm::Zstd, Some(_)) => application / 4,
            (_, None) => application / 5,
        };
        assert!(
            encoded < bound,
            "{label}: {encoded} encoded of {application} bytes"
        );
        let rates = outcome.summary.room_rates.expect("room rates");
        assert_eq!(rates.rooms, 1, "{label}");
        let replay = artifacts::replay(output.path()).expect("codec replay");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(&outcome.summary).expect("summary JSON"),
            "{label}"
        );

        // Tamper: one receipt with other decoded bytes.
        let tampered = tempfile::tempdir().expect("tampered run");
        std::fs::copy(
            output.path().join(artifacts::MANIFEST_FILE),
            tampered.path().join(artifacts::MANIFEST_FILE),
        )
        .expect("copy manifest");
        // One receipt with other bytes, one receipt whose digest is gone,
        // and a run whose digests are all gone: each is invalid.
        let mut other_bytes = records.clone();
        other_bytes.receipts[0].payload_digest ^= 1;
        let mut dropped = records.clone();
        dropped.receipts[0].payload_digest = 0;
        let mut stripped = records.clone();
        for sent in &mut stripped.sent {
            sent.payload_digest = 0;
        }
        for receipt in &mut stripped.receipts {
            receipt.payload_digest = 0;
        }
        let events = config::count_u64(records.sent.len() + records.receipts.len());
        for (case, changed, count) in [
            ("other bytes", other_bytes, 1),
            ("dropped digest", dropped, 1),
            ("stripped digests", stripped, events),
        ] {
            artifacts::write_deliveries(tampered.path(), &changed).expect("tampered deliveries");
            let replay = artifacts::replay(tampered.path()).expect("tampered replay");
            assert!(!replay.valid, "{label}: {case}");
            assert!(
                replay.reasons.iter().any(|reason| matches!(
                    reason,
                    oracle::InvalidReason::PayloadDigestMismatch { count: found, .. }
                        if *found == count
                )),
                "{label}: {case}: {:?}",
                replay.reasons
            );
        }
    }
}

/// #2050: a batch cell sends each tick of a corpus track as one batch
/// frame, with both codecs. Each send is one tick: its payload is the
/// tick's batch body, the frame sets the batch bit (a recipient refuses a
/// frame without it), each receipt holds the send's exact bytes, and the
/// send period is the track's tick period. Replay reproduces the summary.
/// A batch run without a codec or without ticks, and ticks without a batch
/// run, are refused before any spawn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn batch_cells_send_each_tick_as_one_frame_and_replay() {
    use config::{BatchArm, CodecArm};
    let capture_dir = tempfile::tempdir().expect("capture directory");
    let capture = capture_dir.path().join("capture.jsonl");
    // Two tracks of 8 ticks of 3 frames, one tick every 100 ms: a 2-second
    // cell wraps.
    std::fs::write(&capture, corpus::synthetic_tick_capture(2, 8, 3, 100_000)).expect("capture");
    let loaded = corpus::load(&capture, &[], Some(corpus::TICK_GAP_US)).expect("load ticks");
    for codec in [CodecArm::Zstd, CodecArm::ZstdStream] {
        let label = format!("{codec:?}");
        let mut config = wire_correctness_config(Encoding::V3Compact);
        config.payload_corpus = Some(loaded.spec.clone());
        config.duration = Duration::from_secs(2);
        config.send_rate_per_sender = 0.0;
        config.payload_bytes = 0;
        config.game_data_codec = Some(codec);
        config.game_data_batch = Some(BatchArm::Ticks);
        config.server_overlay = RunConfig::codec_overlay();
        let (outcome, output, _first_attempt) =
            run_cell_with_host_pause_retry(config.clone()).await;
        assert!(
            outcome.summary.valid,
            "{label}: {:?}",
            outcome.summary.reasons
        );
        let manifest = artifacts::read_manifest(output.path()).expect("manifest");
        // A batch run writes schema 18, which a runner from before #2050
        // refuses.
        assert_eq!(manifest.schema_version, 18, "{label}");
        assert_eq!(manifest.config.game_data_batch, Some(BatchArm::Ticks));
        assert_eq!(manifest.config.payload_corpus.as_ref(), Some(&loaded.spec));
        let records = artifacts::read_records(output.path()).expect("raw events");
        for player in 0..config.players_per_room {
            let spec = loaded.spec.track_of(player).expect("track spec");
            let ticks = spec.ticks.as_ref().expect("ticks");
            // Ticks go on the track's message grid (#2050).
            assert_eq!(config.period_micros_for(player), spec.period_us);
            assert_eq!(ticks.sizes, [3; 8]);
            let name = RunConfig::peer_name(0, player);
            let track = loaded.track_of(player).expect("track");
            let tick_ranges = loaded.ticks_of(player).expect("tick ranges");
            let mut sends: Vec<_> = records
                .sent
                .iter()
                .filter(|sent| sent.sender == name)
                .collect();
            sends.sort_by_key(|sent| sent.seq);
            assert_eq!(
                config::count_u64(sends.len()),
                config.warmup_sends_for(player) + config.measured_sends_for(player),
                "{label}: {name}"
            );
            assert!(
                sends.len() > tick_ranges.len(),
                "{label}: the ticks must wrap"
            );
            // Each send is its tick's batch body.
            for sent in sends {
                let tick =
                    &tick_ranges[usize::try_from(sent.seq).expect("seq") % tick_ranges.len()];
                let body: usize = track[tick.clone()]
                    .iter()
                    .map(|frame| game_model::batch_message_bytes(frame.len()))
                    .sum();
                assert_eq!(
                    sent.application_bytes,
                    config::count_u64(body),
                    "{label}: {name} seq {}",
                    sent.seq
                );
            }
        }
        let fan_out = config::count_usize(config.players_per_room - 1);
        assert_eq!(records.receipts.len(), records.sent.len() * fan_out);
        let digests: BTreeMap<(&str, u64), u64> = records
            .sent
            .iter()
            .map(|sent| ((sent.sender.as_str(), sent.seq), sent.payload_digest))
            .collect();
        assert!(digests.values().all(|digest| *digest != 0), "{label}");
        for receipt in &records.receipts {
            assert_eq!(
                Some(&receipt.payload_digest),
                digests.get(&(receipt.sender.as_str(), receipt.seq)),
                "{label}: {receipt:?}"
            );
        }
        let replay = artifacts::replay(output.path()).expect("batch replay");
        assert_eq!(
            serde_json::to_value(replay).expect("replay JSON"),
            serde_json::to_value(&outcome.summary).expect("summary JSON"),
            "{label}"
        );
        // Schema 16 with a batch config, or schema 18 without one, is
        // refused.
        let manifest_path = output.path().join(artifacts::MANIFEST_FILE);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).expect("read manifest"))
                .expect("manifest JSON");
        let mut as_plain = written.clone();
        as_plain["schema_version"] = 16.into();
        let mut unbatched = written.clone();
        unbatched["config"]
            .as_object_mut()
            .expect("config")
            .remove("game_data_batch");
        for (case, altered) in [("schema 16", as_plain), ("no batch arm", unbatched)] {
            std::fs::write(&manifest_path, serde_json::to_vec(&altered).expect("JSON"))
                .expect("write manifest");
            let error = artifacts::replay(output.path()).expect_err(case);
            assert!(
                error.contains("unsupported artifact schema"),
                "{case}: {error}"
            );
        }
        std::fs::write(&manifest_path, serde_json::to_vec(&written).expect("JSON"))
            .expect("restore manifest");
    }

    let plain = corpus::load(&capture, &[], None).expect("load without ticks");
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut batch = scenario_config(Encoding::V3Compact);
    batch.output_dir = probe.path().join("not-created");
    batch.send_rate_per_sender = 0.0;
    batch.payload_bytes = 0;
    batch.server_overlay = RunConfig::codec_overlay();
    batch.game_data_codec = Some(CodecArm::ZstdStream);
    batch.game_data_batch = Some(BatchArm::Ticks);
    batch.payload_corpus = Some(loaded.spec.clone());
    let mut no_codec = batch.clone();
    no_codec.game_data_codec = None;
    let mut no_ticks = batch.clone();
    no_ticks.payload_corpus = Some(plain.spec.clone());
    let mut no_batch = batch.clone();
    no_batch.game_data_batch = None;
    for (case, config, wanted) in [
        ("no codec", no_codec, "a batch run requires a codec arm"),
        (
            "no ticks",
            no_ticks,
            "a batch run requires a payload corpus with ticks",
        ),
        (
            "no batch",
            no_batch,
            "a payload corpus with ticks requires a batch run",
        ),
    ] {
        let error = runner::run(config).await.expect_err(case);
        assert!(error.contains(wanted), "{case}: {error}");
    }
    assert!(!probe.path().join("not-created").exists());
}

/// #2058: a codec run needs `v3-compact`, the codec switch, and for
/// `zstd_stream` the reliable class and churn none; any other setting is
/// refused before a spawn. An external server without the switch refuses
/// the codec in the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn codec_mismatches_are_refused() {
    use config::CodecArm;
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut config = scenario_config(Encoding::V3Compact);
    config.output_dir = probe.path().join("not-created");
    config.game_data_codec = Some(CodecArm::ZstdStream);
    config.server_overlay = RunConfig::codec_overlay();
    let refuse = |mismatch: RunConfig, wanted: &'static str| async move {
        let error = runner::run(mismatch).await.expect_err(wanted);
        assert!(error.contains(wanted), "{error}");
    };
    let mut mismatch = config.clone();
    mismatch.encoding = Encoding::V3MessagePack;
    mismatch.server_overlay = RunConfig::default_server_overlay();
    refuse(mismatch, "a codec run requires encoding \"v3-compact\"").await;
    let mut mismatch = config.clone();
    mismatch.delivery_class = DeliveryClass::Latest;
    refuse(
        mismatch,
        "a zstd_stream run requires delivery class \"reliable\"",
    )
    .await;
    let mut mismatch = config.clone();
    mismatch.churn = ChurnSchedule::reconnect_burst_default();
    refuse(mismatch, "a zstd_stream run requires churn none").await;
    let mut mismatch = config.clone();
    mismatch.server_overlay = RunConfig::compact_overlay();
    refuse(mismatch, "protocol.enable_game_data_codecs").await;
    let mut mismatch = config.clone();
    mismatch.rooms = 200;
    mismatch.players_per_room = 16;
    refuse(mismatch, "zstd_stream codec state").await;
    assert!(!probe.path().join("not-created").exists());

    // The external server has compact frames but no codecs (on by default
    // since #2051, so the overlay turns them off).
    let mut no_codecs = RunConfig::compact_overlay();
    no_codecs["protocol"]["enable_game_data_codecs"] = false.into();
    let server = websocket_test_helpers::server_process::spawn_server(no_codecs).await;
    let output = tempfile::tempdir().expect("output");
    let mut config = wire_correctness_config(Encoding::V3Compact);
    config.endpoint = Some(format!("ws://127.0.0.1:{}", server.port));
    config.output_dir = output.path().to_path_buf();
    config.game_data_codec = Some(CodecArm::Zstd);
    let outcome = runner::run(config)
        .await
        .unwrap_or_else(|error| panic!("the run must reach the handshake: {error}"));
    assert!(!outcome.summary.valid);
    let failures = outcome
        .summary
        .reasons
        .iter()
        .find_map(|reason| match reason {
            oracle::InvalidReason::JoinFailed { failures } => Some(failures.join("\n")),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no join failure: {:?}", outcome.summary.reasons));
    assert!(
        failures.contains("did not accept the requested game-data codec")
            && failures.contains("SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS=true"),
        "{failures}"
    );
}

/// #2058: a payload-model run needs `v3-compact`, jittered sends and the
/// default contract; any other setting is refused before a spawn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payload_model_mismatches_are_refused_before_any_spawn() {
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut config = scenario_config(Encoding::V3Compact);
    config.output_dir = probe.path().join("not-created");
    config.payload_model = Some(game_model::ModelPreset::Static);
    for encoding in [Encoding::V3Json, Encoding::V3MessagePack] {
        let mut mismatch = config.clone();
        mismatch.encoding = encoding;
        mismatch.server_overlay = RunConfig::server_overlay_for(encoding, None);
        let error = runner::run(mismatch)
            .await
            .expect_err("model on another wire");
        assert!(
            error.contains("a payload-model run requires encoding \"v3-compact\""),
            "{error}"
        );
    }
    // Both tick alignments: a model's host and players send at different
    // periods, so one room phase bound would not fit every sender.
    for alignment in [
        config::SendAlignment::TickAligned,
        config::SendAlignment::TickSpread,
    ] {
        let mut mismatch = config.clone();
        mismatch.send_alignment = alignment;
        let error = runner::run(mismatch).await.expect_err("tick model run");
        assert!(
            error.contains("needs jittered sends"),
            "{alignment:?}: {error}"
        );
    }
    let mut mismatch = config.clone();
    mismatch.payload_shape = config::PayloadShape::FloatHeavy;
    let error = runner::run(mismatch)
        .await
        .expect_err("float-heavy model run");
    assert!(error.contains("replaces the payload shape"), "{error}");
    // A model run ignores a finite rate, but the manifest records the rate,
    // and JSON has no non-finite number.
    for rate in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut mismatch = config.clone();
        mismatch.send_rate_per_sender = rate;
        let error = runner::run(mismatch)
            .await
            .expect_err("non-finite rate in a model run");
        assert!(
            error.contains("send_rate_per_sender must be finite"),
            "{error}"
        );
    }
    assert!(!probe.path().join("not-created").exists());
}

/// #2049: churn on the compact wire. Every rejoin is a fresh connection: its
/// snapshot starts a new sender-index table, the seated peers learn the
/// rejoined member's new index from `PlayerJoined`, and they retire the
/// departed index after `PlayerLeft`. Every stream completes exactly once
/// across a reconnect burst and a room replacement, and each replay
/// reproduces its summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn v3_compact_churn_completes_every_stream_across_new_sender_indexes() {
    let burst = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_millis(400),
        window: Duration::from_millis(300),
    };
    let replacement = ChurnSchedule::RoomReplacement {
        fraction_percent: 50,
        start: Duration::from_millis(400),
        window: Duration::from_millis(200),
        interval: Duration::from_millis(500),
    };
    for (churn, rooms, players, rejoins) in [(burst, 1, 4, 2), (replacement, 2, 2, 4)] {
        let mut config = scenario_config(Encoding::V3Compact);
        config.rooms = rooms;
        config.players_per_room = players;
        config.churn = churn;
        config.generator_lag_bound = Duration::from_millis(500);
        config.drain_grace = Duration::from_secs(2);
        let (outcome, output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
        let summary = &outcome.summary;
        assert!(summary.valid, "{churn:?}: {:?}", summary.reasons);
        assert_eq!(summary.totals.unsent, 0, "{churn:?}");
        assert_eq!(summary.totals.outstanding, 0, "{churn:?}");
        for recipient in &summary.per_recipient {
            assert!(recipient.connected_through, "{}", recipient.recipient);
            assert_eq!(recipient.missing, 0, "{}", recipient.recipient);
            assert_eq!(recipient.duplicates, 0, "{}", recipient.recipient);
            assert_eq!(recipient.misrouted, 0, "{}", recipient.recipient);
        }
        let records = artifacts::read_records(output.path()).expect("churn records");
        let rejoined: Vec<_> = records
            .churn
            .iter()
            .filter(|event| event.phase == records::ChurnPhase::Rejoined)
            .collect();
        assert_eq!(rejoined.len(), rejoins, "{:?}", records.churn);
        assert!(
            rejoined
                .iter()
                .all(|event| event.epoch.is_some_and(|epoch| epoch >= 2)),
            "{rejoined:?}"
        );
        // Each rejoined incarnation's stream reached the peers through its
        // new index.
        assert!(
            records.receipts.iter().any(|receipt| receipt.epoch >= 2),
            "{churn:?}: no delivery from a rejoined incarnation"
        );
        let replayed = artifacts::replay(output.path()).expect("replay churn artifacts");
        assert_eq!(
            serde_json::to_value(&replayed).expect("serialize replay"),
            serde_json::to_value(&outcome.summary).expect("serialize summary"),
            "{churn:?}"
        );
    }
}

/// #2049: a server with `protocol.enable_compact_game_data` off never
/// echoes the capability. A `v3-compact` run against it fails at setup and
/// names the switch, instead of measuring another wire. The switch is on by
/// default, so the server's overlay turns it off. The evidence must come
/// from the handshake: the runner applies no overlay to an external server,
/// so its preflight does not refuse the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn v3_compact_runs_fail_loudly_without_the_server_switch() {
    let mut switch_off = RunConfig::default_server_overlay();
    switch_off["protocol"]["enable_compact_game_data"] = false.into();
    let server = websocket_test_helpers::server_process::spawn_server(switch_off).await;
    let output = tempfile::tempdir().expect("output");
    let mut config = wire_correctness_config(Encoding::V3Compact);
    config.endpoint = Some(format!("ws://127.0.0.1:{}", server.port));
    config.output_dir = output.path().to_path_buf();
    config.server_overlay = RunConfig::default_server_overlay();
    let outcome = runner::run(config)
        .await
        .unwrap_or_else(|error| panic!("the run must reach the handshake: {error}"));
    assert!(!outcome.summary.valid);
    let failures = outcome
        .summary
        .reasons
        .iter()
        .find_map(|reason| match reason {
            oracle::InvalidReason::JoinFailed { failures } => Some(failures.join("\n")),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no join failure: {:?}", outcome.summary.reasons));
    assert!(
        failures.contains("the server did not echo the requested \"compact_game_data\"")
            && failures.contains("SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA=true"),
        "{failures}"
    );
}

/// #2049: an external server with the compact switch on runs a
/// `v3-compact` cell. The runner applies no overlay to an external server,
/// so a recorded overlay without the switch does not refuse the run; the
/// server's handshake decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn v3_compact_runs_reach_an_external_compact_server() {
    let server =
        websocket_test_helpers::server_process::spawn_server(RunConfig::compact_overlay()).await;
    let mut config = wire_correctness_config(Encoding::V3Compact);
    config.endpoint = Some(format!("ws://127.0.0.1:{}", server.port));
    config.server_overlay = RunConfig::default_server_overlay();
    let (outcome, _output, _first_attempt) = run_cell_with_host_pause_retry(config).await;
    assert!(outcome.summary.valid, "{:?}", outcome.summary.reasons);
    assert!(outcome
        .summary
        .per_recipient
        .iter()
        .all(|recipient| recipient.missing == 0 && recipient.duplicates == 0));
}

#[test]
fn payload_size_validation_retains_wrong_warmup_duplicate_and_unknown_arrivals() {
    let context = unit_context();
    for case in ["send", "warmup", "duplicate", "unknown", "body", "overflow"] {
        let mut records = complete_records(&context.plans);
        match case {
            "send" => records.sent[0].application_bytes = 97,
            "warmup" => {
                records.sent[0].phase = schedule::Phase::Warmup;
                records.sent[0].application_bytes = 97;
            }
            "duplicate" => {
                let mut extra = records.receipts[0].clone();
                extra.application_bytes = 97;
                records.receipts.push(extra);
            }
            "unknown" => {
                let mut extra = records.receipts[0].clone();
                extra.sender = "unknown".into();
                extra.application_bytes = 97;
                records.receipts.push(extra);
            }
            "body" => records.receipts[0].encoded_frame_body_bytes = 0,
            "overflow" => {
                records.receipts[0].encoded_frame_body_bytes = u64::MAX;
                records.receipts[1].encoded_frame_body_bytes = u64::MAX;
            }
            _ => unreachable!(),
        }
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            DeliveryClass::Reliable,
            &ChurnPlan::default(),
            None,
        );
        assert!(!summary.valid, "invalidate {case}");
        assert!(
            summary.reasons.iter().any(|reason| match case {
                "body" => matches!(
                    reason,
                    oracle::InvalidReason::InvalidEncodedFrameBodySize { .. }
                ),
                "overflow" => matches!(
                    reason,
                    oracle::InvalidReason::PayloadByteTotalOverflow { .. }
                ),
                _ => matches!(reason, oracle::InvalidReason::PayloadSizeMismatch { .. }),
            }),
            "name {case}: {:?}",
            summary.reasons
        );
        let expected_receipts = if matches!(case, "duplicate" | "unknown") {
            49
        } else {
            48
        };
        assert_eq!(
            summary.payload_bytes.warmup.egress.application.samples
                + summary.payload_bytes.measured.egress.application.samples
                + summary.payload_bytes.unmatched_egress.application.samples,
            expected_receipts
        );
        let json = serde_json::to_value(&summary).expect("lossless summary JSON");
        let decoded: oracle::OutcomeSummary =
            serde_json::from_value(json.clone()).expect("summary round trip");
        assert_eq!(serde_json::to_value(decoded).expect("decoded JSON"), json);
    }
}

#[tokio::test]
async fn unidentified_game_data_keeps_byte_evidence_without_invented_receipts() {
    use signal_fish_server::protocol::PlayerId;
    use tokio_tungstenite::tungstenite::Message;
    let player = PlayerId::new_v4();
    let registry: runner::SenderRegistry =
        Arc::new(dashmap::DashMap::from_iter([(player, ("r0p0".into(), 1))]));
    let epoch = tokio::time::Instant::now();
    for (case, data, from_player, seq) in [
        (
            "missing ledger",
            serde_json::json!({"padding": "invalid"}),
            player,
            Some(1),
        ),
        (
            "unknown player",
            runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", 0, 96)
                .expect("data"),
            PlayerId::new_v4(),
            Some(1),
        ),
        (
            "forged sender",
            runner::ledger_application_data(config::PayloadShape::Padding, "r0p1", 0, 96)
                .expect("data"),
            player,
            Some(1),
        ),
        (
            "v2 overflow",
            runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", u64::MAX, 96)
                .expect("data"),
            player,
            None,
        ),
    ] {
        let application = config::count_u64(serde_json::to_vec(&data).expect("application").len());
        let frame = serde_json::to_string(&ServerMessage::GameData {
            from_player,
            data,
            seq,
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
        })
        .expect("frame");
        let encoded = config::count_u64(frame.len());
        let log = Arc::new(EventLog::new());
        assert!(
            runner::handle_inbound(
                &"r0p1".into(),
                Ok(Message::Text(frame.into())),
                &registry,
                epoch,
                &log,
                runner::ExperimentContext {
                    active: false,
                    opaque_sender: false,
                    message_pack: false
                }
            )
            .await
        );
        let records = log.take_records();
        assert!(records.receipts.is_empty(), "{case}");
        assert!(records.faults.iter().any(|fault| matches!(fault, oracle::InvalidReason::UnidentifiedGameData { application_bytes, encoded_frame_body_bytes, .. } if *application_bytes == application && *encoded_frame_body_bytes == encoded)), "{case}: {:?}", records.faults);
        let context = unit_context();
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            DeliveryClass::Reliable,
            &ChurnPlan::default(),
            None,
        );
        assert!(!summary.valid);
        assert_eq!(
            summary
                .payload_bytes
                .unmatched_egress
                .application
                .total_bytes,
            application
        );
        assert_eq!(
            summary
                .payload_bytes
                .unmatched_egress
                .encoded_frame_body
                .total_bytes,
            encoded
        );
    }
    let data = runner::ledger_application_data(config::PayloadShape::Padding, "r0p0", u64::MAX, 96)
        .expect("max ledger");
    let frame = serde_json::to_string(&ServerMessage::GameData {
        from_player: player,
        data,
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
        sender_index: None,
    })
    .expect("v3 frame");
    let log = Arc::new(EventLog::new());
    assert!(
        runner::handle_inbound(
            &"r0p1".into(),
            Ok(Message::Text(frame.into())),
            &registry,
            epoch,
            &log,
            runner::ExperimentContext {
                active: false,
                opaque_sender: false,
                message_pack: false
            }
        )
        .await
    );
    assert_eq!(
        log.take_records().receipts[0].seq,
        u64::MAX,
        "a v3 stamp avoids the v2 fallback overflow"
    );
}

// ---------------------------------------------------------------------------
// Oracle negative controls (deterministic, no server): the detector must
// catch each contract violation with its exact, named reason.
// ---------------------------------------------------------------------------

#[test]
fn borrowed_ledger_fields_keep_exact_identity_without_copying() {
    for data in [
        serde_json::Value::Null,
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!({"ledger_sender": "r0p0"}),
        serde_json::json!({"ledger_sender": 4, "seq": 0}),
        serde_json::json!({"ledger_sender": "r0p0", "seq": -1}),
        serde_json::json!({"ledger_sender": "r0p0", "seq": 1.5}),
        serde_json::json!({"ledger_sender": "r0p0", "seq": "1"}),
        serde_json::json!({"ledger_sender": "", "seq": 0}),
        serde_json::json!({"ledger_sender": "r0p0", "seq": u64::MAX}),
        serde_json::json!({"ledger_sender": "未知\"\\\n", "seq": 1, "padding": null}),
    ] {
        let expected = (|| {
            let sender = data.get("ledger_sender")?.as_str()?.to_string();
            let seq = data.get("seq")?.as_u64()?;
            Some((sender, seq))
        })();
        let borrowed = websocket_test_helpers::delivery_ledger::extract_borrowed(&data);
        assert_eq!(
            borrowed.map(|(sender, seq)| (sender.to_string(), seq)),
            expected,
            "{data}"
        );
        assert_eq!(
            websocket_test_helpers::delivery_ledger::extract(&data),
            expected,
            "owned extraction: {data}"
        );
        if let Some((sender, _)) = borrowed {
            assert!(std::ptr::eq(
                sender,
                data["ledger_sender"].as_str().expect("source identity")
            ));
        }
    }
}

/// Profile real event collection and oracle scratch in a fresh process.
/// This synthetic complete workload measures the generator, not the server.
/// CAPACITY_MEMORY_PROBE_WRITE_DIR writes fixtures outside measured replay processes.
/// CAPACITY_MEMORY_PROBE_REPLAY_DIR loads those fixtures before oracle evaluation.
/// Capture child peak RSS with the host profiler; set
/// CAPACITY_MEMORY_PROBE_SENDS to 100, 1000, or 5000 for increasing fan-out.
/// CAPACITY_MEMORY_PROBE_PLAYERS selects 2..=128 peers (default 16).
/// CAPACITY_MEMORY_PROBE_REORDERED shuffles raw sends before summary timing.
#[test]
#[ignore = "generator memory profile; run in a fresh process"]
fn generator_memory_profile_on_complete_fanout() {
    let sends = std::env::var("CAPACITY_MEMORY_PROBE_SENDS")
        .unwrap_or_else(|_| "1000".to_string())
        .parse::<u64>()
        .expect("probe send count is a u64");
    assert!(
        (1..=5000).contains(&sends),
        "probe is capped at 5000 sends per peer"
    );
    let mut config = scenario_config(Encoding::V3Json);
    config.players_per_room = std::env::var("CAPACITY_MEMORY_PROBE_PLAYERS")
        .unwrap_or_else(|_| "16".to_string())
        .parse()
        .expect("probe player count is an integer");
    assert!((2..=128).contains(&config.players_per_room));
    let players = u64::from(config.players_per_room);
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_micros(sends);
    config.send_rate_per_sender = 1_000_000.0;
    let (plans, churn) = build_run_shape(&config).expect("probe shape");
    let roster = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect::<Vec<_>>();
    let collection_started = std::time::Instant::now();
    let mut records = match std::env::var_os("CAPACITY_MEMORY_PROBE_REPLAY_DIR") {
        Some(path) => artifacts::read_records(std::path::Path::new(&path))
            .expect("read memory probe artifact"),
        None => {
            let log = if std::env::var_os("CAPACITY_MEMORY_PROBE_PLANNED_CAPACITY").is_some() {
                EventLog::for_plans(&plans, false).expect("reserve probe records")
            } else {
                EventLog::new()
            };
            complete_records_into(&plans, log)
        }
    };
    let collection_elapsed = collection_started.elapsed();
    if let Some(path) = std::env::var_os("CAPACITY_MEMORY_PROBE_WRITE_DIR") {
        artifacts::write_deliveries(std::path::Path::new(&path), &records)
            .expect("write memory probe artifact");
    }
    assert_eq!(config::count_u64(records.sent.len()), players * sends);
    assert_eq!(
        config::count_u64(records.receipts.len()),
        players * (players - 1) * sends
    );
    // Replays may retain arbitrary append order. Keep every event unchanged.
    let reordered = std::env::var_os("CAPACITY_MEMORY_PROBE_REORDERED").is_some();
    if reordered {
        let mut state = 1_u64;
        for end in (1..records.sent.len()).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let other = usize::try_from(state % u64::try_from(end + 1).unwrap()).unwrap();
            records.sent.swap(end, other);
        }
    }
    let collected_rss = diagnostics::resident_memory_bytes(std::process::id());
    let started = std::time::Instant::now();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1000,
        96,
        DeliveryClass::Reliable,
        &churn,
        None,
    );
    let elapsed = started.elapsed();
    assert!(
        summary.valid,
        "probe must retain exact delivery checks: {:?}",
        summary.reasons
    );
    assert_eq!(summary.totals.outstanding, 0);
    assert_eq!(summary.latency_us.samples, players * (players - 1) * sends);
    println!(
        "{}",
        serde_json::json!({
            "sends_per_peer": sends,
            "reordered": reordered,
            "players": players,
            "receipts": records.receipts.len(),
            "sent_capacity": records.sent.capacity(),
            "receipt_capacity": records.receipts.capacity(),
            "retained_event_capacity_bytes": records.sent.capacity() * std::mem::size_of::<SentEvent>()
                + records.receipts.capacity() * std::mem::size_of::<ReceiptEvent>(),
            "collected_rss_bytes": collected_rss,
            "collection_elapsed_us": collection_elapsed.as_micros(),
            "after_oracle_rss_bytes": diagnostics::resident_memory_bytes(std::process::id()),
            "oracle_elapsed_us": elapsed.as_micros(),
            "summary": summary,
        })
    );
}

/// Each recipient keeps its own tail; the aggregate includes observed
/// duplicates even though the delivery verdict rejects them.
#[test]
fn latency_statistics_keep_recipient_tails_and_invalid_arrivals_distinct() {
    for duplicate in [false, true] {
        let context = unit_context();
        let mut records = complete_records(&context.plans);
        let expected = [
            ("r0p0", 8),
            ("r0p1", 80_008),
            ("r0p2", 400_008),
            ("r0p3", 70_000_008),
        ];
        for receipt in &mut records.receipts {
            let latency = expected
                .iter()
                .find(|(name, _)| *name == receipt.recipient.as_str())
                .expect("known recipient")
                .1;
            receipt.received_us += latency - 8;
        }
        if duplicate {
            let mut extra = records
                .receipts
                .iter()
                .find(|receipt| receipt.recipient == "r0p0")
                .expect("first recipient frame")
                .clone();
            extra.received_us = 180_000_008
                + records
                    .sent
                    .iter()
                    .find(|sent| sent.sender == extra.sender.as_str() && sent.seq == extra.seq)
                    .expect("matching send")
                    .intended_us;
            records.receipts.push(extra);
        }
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            DeliveryClass::Reliable,
            &ChurnPlan::default(),
            None,
        );
        assert_eq!(summary.valid, !duplicate);
        if duplicate {
            assert!(summary
                .reasons
                .iter()
                .any(|reason| matches!(reason, oracle::InvalidReason::DuplicateDeliveries { .. })));
        }
        let mut aggregate = hdrhistogram::Histogram::<u64>::new_with_bounds(1, 180_000_008, 3)
            .expect("expected histogram");
        for (name, latency) in expected {
            let mut histogram = hdrhistogram::Histogram::<u64>::new_with_bounds(1, 180_000_008, 3)
                .expect("expected recipient histogram");
            for _ in 0..12 {
                histogram.record(latency).expect("expected latency");
                aggregate
                    .record(latency)
                    .expect("expected aggregate latency");
            }
            let has_duplicate = duplicate && name == "r0p0";
            if has_duplicate {
                histogram.record(180_000_008).expect("duplicate latency");
                aggregate
                    .record(180_000_008)
                    .expect("aggregate duplicate latency");
            }
            let actual = &summary
                .per_recipient
                .iter()
                .find(|peer| peer.recipient == name)
                .expect("recipient outcome")
                .latency_us;
            assert_eq!(actual.samples, if has_duplicate { 13 } else { 12 });
            assert_eq!(
                actual.max_us,
                if has_duplicate { 180_000_008 } else { latency }
            );
            assert_eq!(actual.p50_us, histogram.value_at_quantile(0.5));
            assert_eq!(actual.p95_us, histogram.value_at_quantile(0.95));
            assert_eq!(actual.p99_us, histogram.value_at_quantile(0.99));
        }
        assert_eq!(summary.latency_us.samples, if duplicate { 49 } else { 48 });
        assert_eq!(
            summary.latency_us.max_us,
            if duplicate { 180_000_008 } else { 70_000_008 }
        );
        assert_eq!(summary.latency_us.p50_us, aggregate.value_at_quantile(0.5));
        assert_eq!(summary.latency_us.p95_us, aggregate.value_at_quantile(0.95));
        assert_eq!(summary.latency_us.p99_us, aggregate.value_at_quantile(0.99));
    }
}

/// Leaked opaque deliveries still occupy exact coverage and arrival history.
#[test]
fn opaque_leaks_preserve_gap_overlap_duplicate_and_order_checks() {
    let context = unit_context_with_experiment();
    for case in ["isolated", "gap", "duplicate", "out_of_order"] {
        let mut records = complete_records(&context.plans);
        let first = records
            .receipts
            .iter()
            .position(|receipt| receipt.sender == "r0p0")
            .unwrap();
        let key = oracle::DeliveryKey {
            recipient: records.receipts[first].recipient.to_string(),
            sender: "r0p0".into(),
            epoch: 1,
            seq: 1,
        };
        match case {
            "isolated" => {}
            "gap" => records.gaps.push(GapEvent {
                recipient: key.recipient.clone().into(),
                sender: key.sender.clone().into(),
                epoch: 1,
                from_seq: 1,
                to_seq: 1,
                reason: DeliveryGapReason::UnsupportedFormat,
            }),
            "duplicate" => records.receipts.push(records.receipts[first].clone()),
            "out_of_order" => records.receipts.swap(first, first + 1),
            _ => unreachable!(),
        }
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            DeliveryClass::Reliable,
            &ChurnPlan::default(),
            context.experiment,
        );
        assert!(!summary.valid);
        let mut leak_key = key.clone();
        if case == "out_of_order" {
            leak_key.seq = 2;
        }
        assert!(
            summary
                .reasons
                .contains(&oracle::InvalidReason::UnsupportedFormatLeak {
                    count: 3,
                    first: leak_key,
                }),
            "{case}: {:?}",
            summary.reasons
        );
        assert_eq!(
            summary.totals.outstanding, 0,
            "{case}: leaked deliveries still occupy coverage"
        );
        assert_eq!(
            summary.reasons.len(),
            if case == "isolated" { 1 } else { 2 },
            "{case}: {:?}",
            summary.reasons
        );
        match case {
            "gap" => assert!(
                summary.reasons.iter().any(|reason| matches!(reason,
                    oracle::InvalidReason::InvalidGapReports { count: 1, first }
                    if first.recipient == key.recipient && first.sender == key.sender
                        && first.detail.contains("overlaps an already-covered sequence")
                )),
                "{:?}",
                summary.reasons
            ),
            "duplicate" => {
                assert!(summary
                    .reasons
                    .contains(&oracle::InvalidReason::DuplicateDeliveries {
                        count: 1,
                        first: key,
                    }))
            }
            "out_of_order" => {
                assert!(summary
                    .reasons
                    .contains(&oracle::InvalidReason::OutOfOrderDeliveries {
                        count: 1,
                        first: key,
                    }))
            }
            _ => {}
        }
    }
}

/// Relay coordinates cannot certify the wrong application ledger message.
#[test]
fn receipt_ledger_sequence_must_match_the_server_stream_position() {
    for class in [
        DeliveryClass::Reliable,
        DeliveryClass::Latest,
        DeliveryClass::Volatile,
    ] {
        for replacement in [1, u64::MAX] {
            let context = unit_context_with_class(class);
            let mut records = complete_records(&context.plans);
            let changed = &mut records.receipts[0];
            assert_eq!(changed.seq, 0);
            changed.seq = replacement;
            let expected = oracle::DeliveryKey {
                recipient: changed.recipient.to_string(),
                sender: changed.sender.to_string(),
                epoch: changed.epoch,
                seq: changed.server_seq,
            };
            let summary = oracle::summarize(
                &context.plans,
                &context.roster,
                &records,
                1000,
                96,
                class,
                &ChurnPlan::default(),
                None,
            );
            assert!(
                !summary.valid,
                "class={class:?}, replacement={replacement}: wrong ledger must fail"
            );
            assert!(
                summary
                    .reasons
                    .contains(&oracle::InvalidReason::MisroutedDeliveries {
                        count: 1,
                        first: expected,
                    }),
                "class={class:?}: {:?}",
                summary.reasons
            );
            assert_eq!(summary.totals.receipts, 48);
        }
    }
}

/// Epoch-local stream positions map to the continuing application ledger.
#[test]
fn rejoined_receipt_ledger_cannot_name_a_previous_epoch_send() {
    for class in [
        DeliveryClass::Reliable,
        DeliveryClass::Latest,
        DeliveryClass::Volatile,
    ] {
        let (context, churn) = churn_context(class);
        let mut records = churned_records(&context, &churn);
        let receipt = records
            .receipts
            .iter_mut()
            .find(|receipt| receipt.epoch == 2)
            .unwrap();
        assert_ne!(receipt.seq + 1, receipt.server_seq);
        receipt.seq = 0;
        let expected = oracle::DeliveryKey {
            recipient: receipt.recipient.to_string(),
            sender: receipt.sender.to_string(),
            epoch: 2,
            seq: receipt.server_seq,
        };
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            class,
            &churn,
            None,
        );
        assert!(!summary.valid);
        assert!(
            summary
                .reasons
                .contains(&oracle::InvalidReason::MisroutedDeliveries {
                    count: 1,
                    first: expected,
                }),
            "{class:?}: {:?}",
            summary.reasons
        );
    }
}

/// The public artifact replay path must reject false-valid delivery and send ledgers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn artifact_replay_rejects_invalid_delivery_and_send_ledgers() {
    let output = tempfile::tempdir().expect("replay output");
    let config = RunConfig {
        output_dir: output.path().to_path_buf(),
        // Replay ledger validation uses the shared functional fixture budget.
        ..wire_correctness_config(Encoding::V3Json)
    };
    let outcome = runner::run(config).await.expect("valid live history");
    assert!(outcome.summary.valid, "{:?}", outcome.summary.reasons);
    let original = artifacts::read_records(output.path()).expect("read complete history");
    for unknown in [true, false] {
        let mut records = original.clone();
        let receipt = if unknown {
            let mut extra = records.receipts[0].clone();
            extra.recipient = "outside-the-roster".into();
            records.receipts.push(extra);
            records.receipts.last_mut().unwrap()
        } else {
            let receipt = &mut records.receipts[0];
            receipt.seq = u64::MAX;
            receipt
        };
        let expected = oracle::DeliveryKey {
            recipient: receipt.recipient.to_string(),
            sender: receipt.sender.to_string(),
            epoch: receipt.epoch,
            seq: receipt.server_seq,
        };
        artifacts::write_deliveries(output.path(), &records).expect("write changed history");
        let replay = artifacts::replay(output.path()).expect("replay changed history");
        assert!(!replay.valid);
        assert!(
            replay
                .reasons
                .contains(&oracle::InvalidReason::MisroutedDeliveries {
                    count: 1,
                    first: expected,
                }),
            "unknown={unknown}: {:?}",
            replay.reasons
        );
        assert_eq!(
            replay.totals.receipts,
            config::count_u64(records.receipts.len())
        );
        assert_eq!(replay.totals.sent, outcome.summary.totals.sent);
        assert_eq!(replay.totals.outstanding, 0);
        assert_eq!(
            replay.payload_bytes.warmup.egress.application.samples
                + replay.payload_bytes.measured.egress.application.samples
                + replay.payload_bytes.unmatched_egress.application.samples,
            config::count_u64(records.receipts.len())
        );
    }
    for mismatch in [
        oracle::SendPlanMismatch::Room,
        oracle::SendPlanMismatch::Phase,
    ] {
        let mut records = original.clone();
        let sent = &mut records.sent[0];
        match mismatch {
            oracle::SendPlanMismatch::Room => sent.room += 1,
            oracle::SendPlanMismatch::Phase => {
                sent.phase = match sent.phase {
                    schedule::Phase::Warmup => schedule::Phase::Measured,
                    schedule::Phase::Measured => schedule::Phase::Warmup,
                };
            }
            _ => unreachable!(),
        }
        let first = oracle::ScheduledSendViolation {
            sender: sent.sender.to_string(),
            seq: sent.seq,
            mismatch,
        };
        artifacts::write_deliveries(output.path(), &records).expect("write changed send plan");
        let replay = artifacts::replay(output.path()).expect("replay changed send plan");
        assert!(!replay.valid, "{mismatch:?}");
        assert!(
            replay
                .reasons
                .contains(&oracle::InvalidReason::InvalidScheduledSends { count: 1, first }),
            "{:?}",
            replay.reasons
        );
        assert_eq!(replay.totals.unsent, 1);
        assert_eq!(replay.totals.sent, outcome.summary.totals.sent);
        assert_eq!(replay.totals.receipts, outcome.summary.totals.receipts);
        assert_eq!(replay.totals.outstanding, 0);
    }
    artifacts::write_deliveries(output.path(), &original).expect("restore original history");
    let replay = artifacts::replay(output.path()).expect("replay original history");
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(outcome.summary).unwrap()
    );
}

/// A receipt outside the roster is still evidence and must invalidate the run.
#[test]
fn unknown_recipient_deliveries_are_misroutes() {
    for context in [
        unit_context_with_class(DeliveryClass::Reliable),
        unit_context_with_class(DeliveryClass::Latest),
        unit_context_with_class(DeliveryClass::Volatile),
        unit_context_with_experiment(),
    ] {
        let class = context.delivery_class;
        let mut records = if context.experiment.is_some() {
            experiment_complete_records(&context.plans)
        } else {
            complete_records(&context.plans)
        };
        let before = records.receipts.len();
        let mut extra = records.receipts[0].clone();
        extra.recipient = "outside-the-roster".into();
        let expected = oracle::DeliveryKey {
            recipient: extra.recipient.to_string(),
            sender: extra.sender.to_string(),
            epoch: extra.epoch,
            seq: extra.server_seq,
        };
        records.receipts.push(extra.clone());
        records.receipts.push(extra);
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            1000,
            96,
            class,
            &ChurnPlan::default(),
            context.experiment,
        );
        assert!(
            !summary.valid,
            "class={class:?}: unknown recipients must fail"
        );
        assert!(
            summary
                .reasons
                .contains(&oracle::InvalidReason::MisroutedDeliveries {
                    count: 2,
                    first: expected,
                }),
            "class={class:?}: {:?}",
            summary.reasons
        );
        assert_eq!(summary.totals.receipts, config::count_u64(before + 2));
        assert_eq!(summary.totals.outstanding, 0);
        assert_eq!(summary.per_recipient.len(), context.roster.len());
    }
}

#[test]
fn warmup_only_deliveries_have_empty_latency_statistics() {
    let mut config = scenario_config(Encoding::V3Json);
    config.warmup = Duration::from_millis(400);
    config.duration = Duration::ZERO;
    config.send_rate_per_sender = 10.0;
    let (plans, churn) = build_run_shape(&config).expect("warmup plan");
    let roster = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect::<Vec<_>>();
    let records = complete_records(&plans);
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1000,
        96,
        DeliveryClass::Reliable,
        &churn,
        None,
    );
    assert!(
        summary.valid,
        "warmup delivery checks still apply: {:?}",
        summary.reasons
    );
    assert_eq!(summary.totals.receipts, 48);
    let empty = serde_json::to_value(oracle::LatencyStats::default()).expect("empty statistics");
    for actual in std::iter::once(&summary.latency_us)
        .chain(summary.per_recipient.iter().map(|peer| &peer.latency_us))
    {
        assert_eq!(serde_json::to_value(actual).expect("statistics"), empty);
    }
    let output = tempfile::tempdir().expect("histogram directory");
    artifacts::write_histogram(output.path(), &records).expect("write empty histogram");
    let raw = std::fs::read(output.path().join(artifacts::HISTOGRAM_FILE)).expect("read histogram");
    let histogram: hdrhistogram::Histogram<u64> = hdrhistogram::serialization::Deserializer::new()
        .deserialize(&mut std::io::Cursor::new(raw))
        .expect("decode histogram");
    assert_eq!(histogram.len(), 0);
}

/// Generator delay belongs in every latency view, including delays beyond
/// the old histogram ceiling. The actual send may finish after receipt.
#[test]
fn scheduled_latency_includes_generator_delay_in_every_view() {
    for class in [
        DeliveryClass::Reliable,
        DeliveryClass::Latest,
        DeliveryClass::Volatile,
    ] {
        for delay in [0, 40_000, 80_000, 70_000_000] {
            let mut context = unit_context_with_class(class);
            let mut config = scenario_config(Encoding::V3Json);
            config.warmup = Duration::from_millis(400);
            config.duration = Duration::ZERO;
            config.send_rate_per_sender = 10.0;
            let (warmup_plans, _) = build_run_shape(&config).expect("warmup sender plan");
            context.plans[0].sends = warmup_plans[0].sends.clone();
            let mut records = complete_records(&context.plans);
            for sent in &mut records.sent {
                sent.sent_us += delay + 20;
            }
            for receipt in &mut records.receipts {
                receipt.received_us += delay;
                if receipt.sender == "r0p0" {
                    receipt.received_us += 1_000;
                }
            }
            let samples = oracle::latency_samples(&records);
            // Three measured senders each send four frames to three peers.
            assert_eq!(samples.len(), 36);
            assert!(
                samples.iter().all(|sample| *sample == delay + 8),
                "class={class:?}, delay={delay}, samples={samples:?}"
            );
            let summary = oracle::summarize(
                &context.plans,
                &context.roster,
                &records,
                100_000_000,
                96,
                class,
                &ChurnPlan::default(),
                None,
            );
            assert!(summary.valid, "{class:?}: {:?}", summary.reasons);
            assert_eq!(summary.latency_us.samples, 36);
            for recipient in &summary.per_recipient {
                // Peer 0 receives all three measured streams; the others
                // receive two measured streams and one excluded warmup stream.
                let expected = if recipient.recipient == "r0p0" { 12 } else { 8 };
                assert_eq!(recipient.latency_us.samples, expected, "{recipient:?}");
            }
            let output = tempfile::tempdir().expect("histogram directory");
            artifacts::write_histogram(output.path(), &records).expect("write histogram");
            let raw = std::fs::read(output.path().join(artifacts::HISTOGRAM_FILE))
                .expect("read histogram");
            let histogram: hdrhistogram::Histogram<u64> =
                hdrhistogram::serialization::Deserializer::new()
                    .deserialize(&mut std::io::Cursor::new(raw))
                    .expect("decode histogram");
            for stats in std::iter::once(&summary.latency_us)
                .chain(summary.per_recipient.iter().map(|peer| &peer.latency_us))
            {
                assert_eq!(stats.max_us, delay + 8);
                assert_eq!(stats.p50_us, histogram.value_at_quantile(0.5));
                assert_eq!(stats.p95_us, histogram.value_at_quantile(0.95));
                assert_eq!(stats.p99_us, histogram.value_at_quantile(0.99));
            }
            assert_eq!(histogram.len(), 36);
            assert!(histogram.equivalent(histogram.max(), delay + 8));
        }
    }
}

/// A missing delivery invalidates the run naming the exact first gap.
#[test]
fn a_missing_delivery_invalidates_the_run_with_the_exact_first_gap() {
    let context = unit_context();
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 2);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 3,
                },
            }),
        "expected the exact first gap, got {:?}",
        summary.reasons
    );
    // The pristine baseline these mutations start from is valid.
    let baseline = oracle::summarize(
        &context.plans,
        &context.roster,
        &complete_records(&context.plans),
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(
        baseline.valid,
        "baseline must be valid: {:?}",
        baseline.reasons
    );
}

/// A duplicate delivery invalidates the run naming the duplicate.
#[test]
fn a_duplicate_delivery_invalidates_the_run_naming_the_duplicate() {
    let context = unit_context();
    let mut records = complete_records(&context.plans);
    let duplicate = ReceiptEvent {
        application_bytes: 96,
        encoded_frame_body_bytes: 250,
        recipient: "r0p0".into(),
        sender: "r0p1".into(),
        seq: 1,
        epoch: 1,
        server_seq: 2,
        received_us: 999,
        payload_digest: 0,
    };
    records.receipts.push(duplicate);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::DuplicateDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 2,
                },
            }),
        "expected the duplicate reason, got {:?}",
        summary.reasons
    );
}

/// A cross-room (out-of-roster) delivery is a misroute with a named key.
#[test]
fn a_misrouted_cross_room_delivery_invalidates_the_run() {
    let context = unit_context();
    let mut records = complete_records(&context.plans);
    records.receipts.push(ReceiptEvent {
        application_bytes: 96,
        encoded_frame_body_bytes: 250,
        recipient: "r0p0".into(),
        sender: "r9p9".into(),
        seq: 0,
        epoch: 1,
        server_seq: 1,
        received_us: 999,
        payload_digest: 0,
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MisroutedDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r9p9".to_string(),
                    epoch: 1,
                    seq: 1,
                },
            }),
        "expected the misroute reason, got {:?}",
        summary.reasons
    );
}

/// An out-of-order per-sender stream invalidates the run naming the first
/// inversion.
#[test]
fn an_out_of_order_stream_invalidates_the_run() {
    let context = unit_context();
    let mut records = complete_records(&context.plans);
    // Swap the arrival order of one stream's seqs 1 and 2.
    let swap = |records: &mut RunRecords| {
        let mut first: Option<usize> = None;
        let mut second: Option<usize> = None;
        for (index, receipt) in records.receipts.iter().enumerate() {
            let key = (
                receipt.recipient.as_str(),
                receipt.sender.as_str(),
                receipt.seq,
            );
            if key == ("r0p0", "r0p1", 1) {
                first = Some(index);
            }
            if key == ("r0p0", "r0p1", 2) {
                second = Some(index);
            }
        }
        let (first, second) = (
            first.expect("seq 1 receipt exists"),
            second.expect("seq 2 receipt exists"),
        );
        records.receipts.swap(first, second);
    };
    swap(&mut records);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::OutOfOrderDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 2,
                },
            }),
        "expected the out-of-order reason at the first inversion, got {:?}",
        summary.reasons
    );
}

// ---------------------------------------------------------------------------
// Lossy-class oracle controls (deterministic, no server): the coverage
// detector must require exact gap accounting and reject every violation.
// ---------------------------------------------------------------------------

/// A helper: one exact single-sequence gap for `recipient` missing `seq`
/// from `sender` (the server stamps 1-based, so ledger `seq` is `seq + 1`).
fn gap_for(recipient: &str, sender: &str, seq: u64, reason: DeliveryGapReason) -> GapEvent {
    GapEvent {
        recipient: recipient.into(),
        sender: sender.into(),
        epoch: 1,
        from_seq: seq + 1,
        to_seq: seq + 1,
        reason,
    }
}

/// In a latest run, an omission with no gap report is silent loss.
#[test]
fn a_latest_omission_without_a_gap_report_is_missing_work() {
    let context = unit_context_with_class(DeliveryClass::Latest);
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 2);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 3,
                },
            }),
        "expected the exact first hole, got {:?}",
        summary.reasons
    );
}

/// The same omission with its exact gap report is contract-legal, and the
/// coverage lands in the totals.
#[test]
fn a_gap_reported_latest_omission_is_valid_and_accounted() {
    let context = unit_context_with_class(DeliveryClass::Latest);
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 2);
    records.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::LatestSuperseded,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(
        summary.valid,
        "supersession with its exact report is legal: {:?}",
        summary.reasons
    );
    assert_eq!(summary.totals.gap_covered, 1);
    let reader = summary
        .per_recipient
        .iter()
        .find(|recipient| recipient.recipient == "r0p0")
        .expect("recipient on roster");
    assert_eq!(reader.gap_covered, 1);
    assert_eq!(reader.missing, 0);
}

/// A gap range overlapping an already-delivered sequence double-covers the
/// stream and is a violation.
#[test]
fn a_gap_overlapping_a_delivery_is_invalid() {
    let context = unit_context_with_class(DeliveryClass::Latest);
    let mut records = complete_records(&context.plans);
    records.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::LatestSuperseded,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary.reasons.iter().any(|reason| matches!(
            reason,
            oracle::InvalidReason::InvalidGapReports { count: 1, .. }
        )),
        "expected the invalid-gap reason, got {:?}",
        summary.reasons
    );

    // A rejected range covers nothing: drop seq 3 and report a range
    // spanning the delivered seq 2 and the missing seq 3 — the overlap
    // rejects the whole range, so seq 3 stays an uncovered hole.
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 3);
    let mut spanning = gap_for("r0p0", "r0p1", 2, DeliveryGapReason::LatestSuperseded);
    spanning.to_seq = 4; // server range 3..=4 = ledger seqs 2..=3
    records.gaps.push(spanning);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert_eq!(summary.totals.gap_covered, 0);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 4,
                },
            }),
        "the rejected range must not cover seq 3, got {:?}",
        summary.reasons
    );
}

/// A reason the run's class cannot produce is a violation: volatile
/// eviction never supersedes, so a volatile run cannot carry
/// `latest_superseded`.
#[test]
fn a_gap_reason_the_class_cannot_produce_is_invalid() {
    let context = unit_context_with_class(DeliveryClass::Volatile);
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 2);
    records.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::LatestSuperseded,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "expected the invalid-gap reason, got {:?}",
        summary.reasons
    );
}

/// A gap range reaching beyond the sender's sent stream is a violation.
#[test]
fn a_gap_beyond_the_sent_stream_is_invalid() {
    let context = unit_context_with_class(DeliveryClass::Volatile);
    let mut records = complete_records(&context.plans);
    let mut beyond = gap_for("r0p0", "r0p1", 2, DeliveryGapReason::VolatileDropped);
    beyond.to_seq = 900; // ledger seqs only reach 3
    records.gaps.push(beyond);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "expected the invalid-gap reason, got {:?}",
        summary.reasons
    );
}

/// Reliable delivery permits no loss: any gap report at all is a violation,
/// even for an otherwise complete stream.
#[test]
fn any_gap_in_a_reliable_run_is_invalid() {
    let context = unit_context();
    let mut records = complete_records(&context.plans);
    records.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::VolatileDropped,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "expected the invalid-gap reason, got {:?}",
        summary.reasons
    );
}

/// A disconnected recipient's uncovered tail is permitted, but a hole below
/// the covered prefix is silent loss even for a disconnected recipient.
#[test]
fn a_disconnected_recipient_may_lose_only_the_uncovered_tail() {
    let context = unit_context_with_class(DeliveryClass::Volatile);
    // Permitted: seq 2 is gap-covered, seq 3 is the loud tail after the
    // disconnect.
    let tail_permitted = |records: &RunRecords| {
        oracle::summarize(
            &context.plans,
            &context.roster,
            records,
            1_000,
            96,
            context.delivery_class,
            &ChurnPlan::default(),
            context.experiment,
        )
    };
    let mut records = complete_records(&context.plans);
    drop_receipt(&mut records, "r0p0", "r0p1", 2);
    drop_receipt(&mut records, "r0p0", "r0p1", 3);
    records.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::VolatileDropped,
    ));
    records.disconnects.push(records::DisconnectEvent {
        recipient: "r0p0".to_string(),
        observation: records::DisconnectObservation::StreamEnded,
    });
    let permitted = tail_permitted(&records);
    // r0p1's own stream (from r0p0, r0p2, r0p3) is untouched and
    // connected-through; only r0p0's stream ends.
    let reader = permitted
        .per_recipient
        .iter()
        .find(|outcome| outcome.recipient == "r0p0")
        .expect("recipient on roster");
    assert_eq!(reader.undelivered_at_disconnect, 1);
    assert_eq!(reader.missing, 0);

    // Forbidden: a second, UNreported hole below the covered position.
    let mut holed = complete_records(&context.plans);
    drop_receipt(&mut holed, "r0p0", "r0p1", 1);
    drop_receipt(&mut holed, "r0p0", "r0p1", 3);
    holed.gaps.push(gap_for(
        "r0p0",
        "r0p1",
        2,
        DeliveryGapReason::VolatileDropped,
    ));
    holed.disconnects.push(records::DisconnectEvent {
        recipient: "r0p0".to_string(),
        observation: records::DisconnectObservation::StreamEnded,
    });
    let summary = tail_permitted(&holed);
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 2,
                },
            }),
        "expected the hole at seq 1, got {:?}",
        summary.reasons
    );

    // Forbidden: an unreported hole at the HEAD of the stream, named exactly
    // at seq 0 (the head is below every covered value, so the span scan must
    // not miss it).
    let mut head = complete_records(&context.plans);
    drop_receipt(&mut head, "r0p0", "r0p1", 0);
    head.disconnects.push(records::DisconnectEvent {
        recipient: "r0p0".to_string(),
        observation: records::DisconnectObservation::StreamEnded,
    });
    let summary = tail_permitted(&head);
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 1,
                },
            }),
        "expected the head hole at seq 0, got {:?}",
        summary.reasons
    );
}

/// A gap naming the recipient as its own sender is a violation in every
/// class: the server never reports a connection's own sends to itself.
#[test]
fn a_self_referential_gap_is_invalid() {
    let context = unit_context_with_class(DeliveryClass::Volatile);
    let mut records = complete_records(&context.plans);
    records.gaps.push(gap_for(
        "r0p1",
        "r0p1",
        2,
        DeliveryGapReason::VolatileDropped,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "expected the invalid-gap reason, got {:?}",
        summary.reasons
    );
}

// ---------------------------------------------------------------------------
// Unsupported-format experiment controls (deterministic, no server): the
// cross-format refusal contract — exact `unsupported_format` coverage, no
// payload leak, a bounded advisory cadence — with its scope pinned shut.
// ---------------------------------------------------------------------------

/// The contract-legal event set for the experiment baseline: the opaque
/// sender's (`r0p0`) stream reaches nobody — every sequence is covered by
/// an exact `unsupported_format` gap at every co-room peer — every text
/// stream delivers exactly once, and each observer records one advisory.
fn experiment_complete_records(plans: &[SenderPlan]) -> RunRecords {
    let log = EventLog::new();
    let opaque = plans
        .iter()
        .find(|plan| plan.player == 0)
        .expect("peer 0 is the opaque sender");
    for plan in plans {
        let sent_name = ReceiptName::from(plan.name.as_str());
        for send in &plan.sends {
            log.push_sent(SentEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 150,
                sender: sent_name.clone(),
                room: plan.room,
                seq: send.seq,
                epoch: 1,
                intended_us: send.intended_us,
                sent_us: send.intended_us + 5,
                phase: send.phase,
                payload_digest: 0,
            });
        }
    }
    let receipt_names: Vec<ReceiptName> =
        plans.iter().map(|plan| plan.name.as_str().into()).collect();
    for (plan, recipient_name) in plans.iter().zip(&receipt_names) {
        for (other, sender_name) in plans.iter().zip(&receipt_names) {
            if other.room != plan.room || other.name == plan.name || other.player == 0 {
                continue;
            }
            for send in &other.sends {
                log.push_receipt(ReceiptEvent {
                    application_bytes: 96,
                    encoded_frame_body_bytes: 250,
                    recipient: recipient_name.clone(),
                    sender: sender_name.clone(),
                    seq: send.seq,
                    epoch: 1,
                    server_seq: send.seq + 1,
                    received_us: send.intended_us + 8,
                    payload_digest: 0,
                });
            }
        }
    }
    for plan in plans {
        if plan.name == opaque.name {
            continue;
        }
        for send in &opaque.sends {
            log.push_gap(GapEvent {
                recipient: plan.name.clone().into(),
                sender: opaque.name.clone().into(),
                epoch: 1,
                from_seq: send.seq + 1,
                to_seq: send.seq + 1,
                reason: DeliveryGapReason::UnsupportedFormat,
            });
        }
        log.push_unsupported_notice(records::UnsupportedNoticeEvent {
            recipient: plan.name.clone(),
            at_us: 0,
        });
    }
    log.take_records()
}

/// The advisory cadence bound the oracle enforces (see
/// `oracle::summarize`'s notice-cadence check — keep the two formulas in
/// lockstep): one immediate notice per opaque sender, the span's per-second
/// cadence ceiling, one boundary slot, one drain slot.
fn notice_bound(records: &RunRecords) -> u64 {
    let span_us = records
        .sent
        .iter()
        .map(|sent| sent.sent_us)
        .max()
        .unwrap_or(0);
    1 + span_us.div_ceil(1_000_000) + 1 + 1
}

/// The experiment's valid baseline: full gap coverage, zero receipts from
/// the opaque sender, the labeled summary, and the accounted notices.
#[test]
fn the_unsupported_format_experiment_baseline_is_valid() {
    let context = unit_context_with_experiment();
    let records = experiment_complete_records(&context.plans);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(
        summary.valid,
        "exact reports for the opaque stream are contract-legal: {:?}",
        summary.reasons
    );
    assert_eq!(
        summary.experiment.as_deref(),
        Some("unsupported-format"),
        "the summary carries its contract-experiment label"
    );
    let opaque_sends = u64::try_from(
        context
            .plans
            .iter()
            .find(|plan| plan.player == 0)
            .expect("peer 0")
            .sends
            .len(),
    )
    .expect("send count fits u64");
    let observers = u64::try_from(context.roster.len() - 1).expect("count fits u64");
    assert_eq!(
        summary.totals.gap_covered,
        observers * opaque_sends,
        "every opaque-stream omission is accounted: {:?}",
        summary.totals
    );
    assert_eq!(summary.unsupported_notices, observers);
}

/// One opaque-stream omission without its report is a hole, named exactly.
#[test]
fn an_unreported_opaque_omission_is_a_hole() {
    let context = unit_context_with_experiment();
    let mut records = experiment_complete_records(&context.plans);
    records
        .gaps
        .retain(|gap| !(gap.recipient == "r0p1" && gap.sender == "r0p0" && gap.from_seq == 3));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p1".to_string(),
                    sender: "r0p0".to_string(),
                    epoch: 1,
                    seq: 3,
                },
            }),
        "the unreported opaque omission must be a named hole, got {:?}",
        summary.reasons
    );
}

/// A payload from the opaque sender that DID reach a cross-format recipient
/// is the leak class — the one outcome the cell exists to catch.
#[test]
fn a_payload_from_the_opaque_sender_is_the_leak_class() {
    let context = unit_context_with_experiment();
    let mut records = experiment_complete_records(&context.plans);
    // Sequence 3 was reported AND delivered: the contract is broken twice —
    // the report covers what must not have been omitted, and the payload
    // crossed formats. Remove the report so the leak is the isolated fault.
    records
        .gaps
        .retain(|gap| !(gap.recipient == "r0p1" && gap.sender == "r0p0" && gap.from_seq == 3));
    records.receipts.push(ReceiptEvent {
        application_bytes: 96,
        encoded_frame_body_bytes: 250,
        recipient: "r0p1".into(),
        sender: "r0p0".into(),
        seq: 2,
        epoch: 1,
        server_seq: 3,
        received_us: 10,
        payload_digest: 0,
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::UnsupportedFormatLeak {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p1".to_string(),
                    sender: "r0p0".to_string(),
                    epoch: 1,
                    seq: 3,
                },
            }),
        "the payload crossing formats must be named as the leak, got {:?}",
        summary.reasons
    );
}

/// An opaque-stream omission covered with a foreign reason is a violation:
/// the refusal family has exactly one reason.
#[test]
fn an_opaque_gap_with_a_foreign_reason_is_invalid() {
    let context = unit_context_with_experiment();
    let mut records = experiment_complete_records(&context.plans);
    for gap in &mut records.gaps {
        if gap.recipient == "r0p1" && gap.sender == "r0p0" && gap.from_seq == 3 {
            gap.reason = DeliveryGapReason::VolatileDropped;
        }
    }
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "a foreign reason on the opaque stream must be an invalid gap, got {:?}",
        summary.reasons
    );
}

/// The experiment widens the gap contract ONLY on the opaque streams: a
/// gap report on a text stream (JSON sender -> observer) is still the
/// reliable-run violation it always was.
#[test]
fn an_unsupported_format_gap_on_a_text_stream_stays_invalid() {
    let context = unit_context_with_experiment();
    let mut records = experiment_complete_records(&context.plans);
    drop_receipt(&mut records, "r0p2", "r0p1", 2);
    records.gaps.push(gap_for(
        "r0p2",
        "r0p1",
        2,
        DeliveryGapReason::UnsupportedFormat,
    ));
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::InvalidGapReports { .. })),
        "the reliable text streams keep their no-gaps contract, got {:?}",
        summary.reasons
    );
}

/// The advisory cadence is bounded: the boundary count is valid, one more
/// notice is the flood class with the exact count and bound.
#[test]
fn the_notice_cadence_bound_is_exact() {
    let context = unit_context_with_experiment();
    let records = experiment_complete_records(&context.plans);
    let bound = notice_bound(&records);
    assert!(
        bound >= 1,
        "the unit run's span bounds at least one notice per observer"
    );

    // At the bound: valid.
    let mut at_bound = records.clone();
    while u64::try_from(
        at_bound
            .unsupported_notices
            .iter()
            .filter(|notice| notice.recipient == "r0p1")
            .count(),
    )
    .unwrap_or(0)
        < bound
    {
        at_bound
            .unsupported_notices
            .push(records::UnsupportedNoticeEvent {
                recipient: "r0p1".to_string(),
                at_us: 0,
            });
    }
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &at_bound,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(
        summary.valid,
        "notices at the cadence bound are legal: {:?}",
        summary.reasons
    );

    // One past the bound at one observer: the flood reason, naming the
    // recipient with its exact per-recipient count and bound.
    let mut flooded = records.clone();
    let r0p1_notices = |records: &RunRecords| -> u64 {
        u64::try_from(
            records
                .unsupported_notices
                .iter()
                .filter(|notice| notice.recipient == "r0p1")
                .count(),
        )
        .expect("notice count fits u64")
    };
    while r0p1_notices(&flooded) <= bound {
        flooded
            .unsupported_notices
            .push(records::UnsupportedNoticeEvent {
                recipient: "r0p1".to_string(),
                at_us: 0,
            });
    }
    let count = r0p1_notices(&flooded);
    assert_eq!(count, bound + 1, "the flood is one notice past its bound");
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &flooded,
        1_000,
        96,
        context.delivery_class,
        &ChurnPlan::default(),
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::UnsupportedNoticeFlood {
                recipient: "r0p1".to_string(),
                count,
                bound,
            }),
        "the flood must be named with its exact count and bound, got {:?}",
        summary.reasons
    );
}

/// The inbound classification under the experiment: a binary frame is the
/// leak class, an advisory at a cross-format observer is a recorded notice,
/// the same advisory at the opaque sender is a rejection, and any other
/// error code stays a rejection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn experiment_inbound_classification_is_exact() {
    use signal_fish_server::protocol::ErrorCode;
    let registry: runner::SenderRegistry = Arc::new(dashmap::DashMap::new());
    let epoch = tokio::time::Instant::now();
    let observer = runner::ExperimentContext {
        active: true,
        opaque_sender: false,
        message_pack: false,
    };
    let opaque = runner::ExperimentContext {
        active: true,
        opaque_sender: true,
        message_pack: false,
    };
    let advisory = |code: ErrorCode| {
        let frame = serde_json::to_string(&ServerMessage::Error {
            message: "Undeliverable game data from player 1 (rkyv payload cannot be converted \
                      for this connection)"
                .to_string(),
            error_code: Some(code),
        })
        .expect("serialize the advisory");
        Ok(tokio_tungstenite::tungstenite::Message::Text(frame.into()))
    };

    // A binary frame at an observer: the leak class, recorded as evidence.
    let log = Arc::new(EventLog::new());
    let survived = runner::handle_inbound(
        &"r0p1".into(),
        Ok(tokio_tungstenite::tungstenite::Message::Binary(
            Vec::new().into(),
        )),
        &registry,
        epoch,
        &log,
        observer,
    )
    .await;
    assert!(survived, "the leak is evidence; the session keeps reading");
    let records = log.take_records();
    assert!(
        records
            .faults
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::UnsupportedFormatLeak { .. })),
        "a binary frame under the experiment is the leak class, got {:?}",
        records.faults
    );

    // The advisory at a cross-format observer: a permitted notice.
    let log = Arc::new(EventLog::new());
    let survived = runner::handle_inbound(
        &"r0p1".into(),
        advisory(ErrorCode::UnsupportedGameDataFormat),
        &registry,
        epoch,
        &log,
        observer,
    )
    .await;
    assert!(survived);
    let records = log.take_records();
    assert!(
        records.faults.is_empty(),
        "the advisory is not a rejection: {:?}",
        records.faults
    );
    assert_eq!(records.unsupported_notices.len(), 1);

    // The same advisory at the opaque sender: a rejection (it converts for
    // nobody; nobody sends opaque TO it).
    let log = Arc::new(EventLog::new());
    let survived = runner::handle_inbound(
        &"r0p0".into(),
        advisory(ErrorCode::UnsupportedGameDataFormat),
        &registry,
        epoch,
        &log,
        opaque,
    )
    .await;
    assert!(survived);
    let records = log.take_records();
    assert!(
        records.unsupported_notices.is_empty()
            && records
                .faults
                .iter()
                .any(|reason| matches!(reason, oracle::InvalidReason::ServerRejected { .. })),
        "an advisory at the opaque sender stays a fault, got {:?}",
        records.faults
    );

    // Any other error code at an observer stays a rejection.
    let log = Arc::new(EventLog::new());
    let survived = runner::handle_inbound(
        &"r0p1".into(),
        advisory(ErrorCode::InvalidInput),
        &registry,
        epoch,
        &log,
        observer,
    )
    .await;
    assert!(survived);
    let records = log.take_records();
    assert!(
        records.unsupported_notices.is_empty()
            && records
                .faults
                .iter()
                .any(|reason| matches!(reason, oracle::InvalidReason::ServerRejected { .. })),
        "a non-advisory error stays a fault, got {:?}",
        records.faults
    );

    // Outside the experiment, the same frame is the plain rejection it
    // always was (the scope stays pinned shut).
    let log = Arc::new(EventLog::new());
    let survived = runner::handle_inbound(
        &"r0p1".into(),
        advisory(ErrorCode::UnsupportedGameDataFormat),
        &registry,
        epoch,
        &log,
        runner::ExperimentContext {
            active: false,
            opaque_sender: false,
            message_pack: false,
        },
    )
    .await;
    assert!(survived);
    let records = log.take_records();
    assert!(
        records.unsupported_notices.is_empty()
            && records
                .faults
                .iter()
                .any(|reason| matches!(reason, oracle::InvalidReason::ServerRejected { .. })),
        "outside the experiment an advisory is a rejection, got {:?}",
        records.faults
    );
}

/// Standalone invocation path: the environment parser accepts the small
/// default scenario and rejects unknown enum values loudly.
#[test]
fn the_environment_parser_shapes_a_run_and_rejects_unknown_values() {
    // Defaults parse (no env vars set in the test process for these keys).
    let config = RunConfig::from_env().expect("default env config parses");
    assert!(config.rooms >= 1);
    assert!(config.players_per_room >= 2);
    assert!(config.send_rate_per_sender > 0.0);

    for (raw, expected) in [
        ("1234", Some(1234)),
        ("0", Some(0)),
        ("-1", None),
        ("abc", None),
    ] {
        std::env::set_var("CAPACITY_RUNNER_PLANNED_RECORD_BUDGET", raw);
        let result = RunConfig::from_env();
        match expected {
            Some(expected) => assert_eq!(
                result.expect("budget parses").planned_record_budget,
                expected
            ),
            None => assert!(result
                .expect_err("invalid budget")
                .contains("PLANNED_RECORD_BUDGET")),
        }
    }
    std::env::remove_var("CAPACITY_RUNNER_PLANNED_RECORD_BUDGET");

    for (raw, expected) in [
        ("1234", Some(1234)),
        ("0", Some(0)),
        ("-1", None),
        ("abc", None),
    ] {
        std::env::set_var("CAPACITY_RUNNER_SENDER_PAYLOAD_BUDGET_BYTES", raw);
        let result = RunConfig::from_env();
        match expected {
            Some(expected) => assert_eq!(
                result
                    .expect("payload budget parses")
                    .sender_payload_budget_bytes,
                expected
            ),
            None => assert!(result
                .expect_err("invalid payload budget")
                .contains("SENDER_PAYLOAD_BUDGET_BYTES")),
        }
    }
    std::env::remove_var("CAPACITY_RUNNER_SENDER_PAYLOAD_BUDGET_BYTES");

    for (raw, expected) in [
        ("1234", Some(1234)),
        ("0", Some(0)),
        ("-1", None),
        ("abc", None),
    ] {
        std::env::set_var("CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES", raw);
        match (RunConfig::from_env(), expected) {
            (Ok(config), Some(expected)) => assert_eq!(config.raw_event_budget_bytes, expected),
            (Err(error), None) => assert!(error.contains("RAW_EVENT_BUDGET_BYTES")),
            (result, expected) => panic!("raw={raw} expected={expected:?} result={result:?}"),
        }
    }
    std::env::remove_var("CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES");

    // Unknown enum values fail loudly, naming the accepted values.
    std::env::set_var("CAPACITY_RUNNER_ENCODING", "cbor");
    assert!(RunConfig::from_env().is_err());
    std::env::set_var("CAPACITY_RUNNER_ENCODING", "v3-json");
    std::env::set_var("CAPACITY_RUNNER_CLASS", "lossy");
    assert!(RunConfig::from_env().is_err());
    std::env::set_var("CAPACITY_RUNNER_CLASS", "reliable");
    std::env::set_var("CAPACITY_RUNNER_CHURN", "rejoin-storm");
    assert!(RunConfig::from_env().is_err());
    std::env::remove_var("CAPACITY_RUNNER_ENCODING");
    std::env::remove_var("CAPACITY_RUNNER_CLASS");
    std::env::remove_var("CAPACITY_RUNNER_CHURN");
    assert!(RunConfig::from_env().is_ok());

    // The lossy classes and their key knob parse.
    std::env::set_var("CAPACITY_RUNNER_CLASS", "latest");
    std::env::set_var("CAPACITY_RUNNER_LATEST_KEYS", "8");
    let config = RunConfig::from_env().expect("latest env config parses");
    assert_eq!(config.delivery_class, DeliveryClass::Latest);
    assert_eq!(config.latest_keys_per_sender, 8);
    std::env::set_var("CAPACITY_RUNNER_CLASS", "volatile");
    std::env::remove_var("CAPACITY_RUNNER_LATEST_KEYS");
    let config = RunConfig::from_env().expect("volatile env config parses");
    assert_eq!(config.delivery_class, DeliveryClass::Volatile);
    std::env::remove_var("CAPACITY_RUNNER_CLASS");
    assert!(RunConfig::from_env().is_ok());

    // The room-replacement shape parses with its own interval knob, and the
    // per-field overrides substitute into the shared default shape.
    std::env::set_var("CAPACITY_RUNNER_CHURN", "room-replacement");
    let config = RunConfig::from_env().expect("bare replacement env config parses");
    assert_eq!(
        config.churn,
        ChurnSchedule::room_replacement_default(),
        "bare CHURN=room-replacement is the shared default shape"
    );
    std::env::set_var("CAPACITY_RUNNER_CHURN_FRACTION_PERCENT", "25");
    std::env::set_var("CAPACITY_RUNNER_CHURN_START_MS", "400");
    std::env::set_var("CAPACITY_RUNNER_CHURN_WINDOW_MS", "150");
    std::env::set_var("CAPACITY_RUNNER_CHURN_INTERVAL_MS", "600");
    let config = RunConfig::from_env().expect("shaped replacement env config parses");
    assert_eq!(
        config.churn,
        ChurnSchedule::RoomReplacement {
            fraction_percent: 25,
            start: Duration::from_millis(400),
            window: Duration::from_millis(150),
            interval: Duration::from_millis(600),
        }
    );
    std::env::remove_var("CAPACITY_RUNNER_CHURN");
    std::env::remove_var("CAPACITY_RUNNER_CHURN_FRACTION_PERCENT");
    std::env::remove_var("CAPACITY_RUNNER_CHURN_START_MS");
    std::env::remove_var("CAPACITY_RUNNER_CHURN_WINDOW_MS");
    std::env::remove_var("CAPACITY_RUNNER_CHURN_INTERVAL_MS");
    let config = RunConfig::from_env().expect("cleared churn env parses");
    assert_eq!(config.churn, ChurnSchedule::None);

    // The experiment label parses and selects its overlay; an unknown value
    // fails loudly.
    std::env::set_var("CAPACITY_RUNNER_EXPERIMENT", "teleport");
    assert!(RunConfig::from_env().is_err());
    std::env::set_var("CAPACITY_RUNNER_EXPERIMENT", "unsupported-format");
    let config = RunConfig::from_env().expect("experiment env config parses");
    assert_eq!(config.experiment, Some(Experiment::UnsupportedFormat));
    assert_eq!(
        config.server_overlay["protocol"]["enable_rkyv_game_data"],
        serde_json::Value::Bool(true),
        "the experiment env config carries its overlay knob"
    );
    std::env::remove_var("CAPACITY_RUNNER_EXPERIMENT");
    let config = RunConfig::from_env().expect("cleared experiment env parses");
    assert_eq!(config.experiment, None);

    // #2042: the MessagePack encoding parses and keeps the default overlay,
    // because the server advertises MessagePack game data by default.
    std::env::set_var("CAPACITY_RUNNER_ENCODING", "v3-msgpack");
    let config = RunConfig::from_env().expect("MessagePack env config parses");
    assert_eq!(config.encoding, Encoding::V3MessagePack);
    assert_eq!(config.server_overlay, RunConfig::default_server_overlay());

    // #2049: the compact encoding parses with every class, and its spawned
    // server turns the compact switch on.
    std::env::set_var("CAPACITY_RUNNER_ENCODING", "v3-compact");
    for (raw, class) in [
        ("reliable", DeliveryClass::Reliable),
        ("latest", DeliveryClass::Latest),
        ("volatile", DeliveryClass::Volatile),
    ] {
        std::env::set_var("CAPACITY_RUNNER_CLASS", raw);
        let config = RunConfig::from_env().expect("compact env config parses");
        assert_eq!(config.encoding, Encoding::V3Compact);
        assert_eq!(config.delivery_class, class);
        assert_eq!(config.server_overlay, RunConfig::compact_overlay());
    }
    std::env::remove_var("CAPACITY_RUNNER_CLASS");
    std::env::remove_var("CAPACITY_RUNNER_ENCODING");
}

/// #2042: a `v3-msgpack` run is a reliable, padding-shaped, default-contract
/// cell. Binary frames carry no delivery class, the binary ledger has no
/// float-heavy layout, and an overlay that turns MessagePack off would leave
/// nothing to measure. Each refusal comes before any spawn or write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_msgpack_mismatches_are_refused_before_any_spawn() {
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut config = scenario_config(Encoding::V3MessagePack);
    config.output_dir = probe.path().join("not-created");
    for class in [DeliveryClass::Latest, DeliveryClass::Volatile] {
        let mut mismatch = config.clone();
        mismatch.delivery_class = class;
        let error = runner::run(mismatch).await.expect_err("classed binary run");
        assert!(
            error.contains("\"v3-msgpack\"") && error.contains("\"reliable\""),
            "{error}"
        );
    }
    let mut mismatch = config.clone();
    mismatch.payload_shape = config::PayloadShape::FloatHeavy;
    mismatch.payload_bytes = 1_024;
    let error = runner::run(mismatch)
        .await
        .expect_err("float-heavy binary run");
    assert!(error.contains("\"padding\""), "{error}");
    let mut mismatch = config.clone();
    mismatch.experiment = Some(Experiment::UnsupportedFormat);
    mismatch.server_overlay = RunConfig::unsupported_format_overlay();
    let error = runner::run(mismatch)
        .await
        .expect_err("experiment binary run");
    assert!(error.contains("\"v3-json\""), "{error}");
    let mut mismatch = config.clone();
    mismatch.server_overlay["protocol"]["enable_message_pack_game_data"] = false.into();
    let error = runner::run(mismatch)
        .await
        .expect_err("MessagePack disabled");
    assert!(error.contains("enable_message_pack_game_data"), "{error}");
    let mut mismatch = config.clone();
    mismatch.payload_bytes = 41;
    let error = runner::run(mismatch)
        .await
        .expect_err("undersized binary ledger");
    assert!(error.contains("ledger metadata size"), "{error}");
    assert!(!config.output_dir.exists());
}

/// #2049: a `v3-compact` run is a padding-shaped, default-contract cell
/// whose overlay keeps MessagePack and turns the compact switch on. Compact
/// frames carry the delivery class, so every class is admitted. Each
/// refusal comes before any spawn or write. The padding check also refuses
/// a run against an external server. The unsupported-format experiment
/// names its own encoding requirement, also with the overlay that the
/// environment parser gives it (no compact switch).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_compact_mismatches_are_refused_before_any_spawn() {
    let probe = tempfile::tempdir().expect("refusal probe");
    let mut config = scenario_config(Encoding::V3Compact);
    config.output_dir = probe.path().join("not-created");
    assert_eq!(config.server_overlay, RunConfig::compact_overlay());
    // A bound port that serves nothing: the refusal comes before any dial.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let external = format!("ws://{}", listener.local_addr().expect("listener address"));
    for endpoint in [None, Some(external)] {
        let mut mismatch = config.clone();
        mismatch.endpoint = endpoint;
        mismatch.payload_shape = config::PayloadShape::FloatHeavy;
        mismatch.payload_bytes = 1_024;
        let error = runner::run(mismatch)
            .await
            .expect_err("float-heavy compact run");
        assert!(
            error.contains("\"v3-compact\"") && error.contains("\"padding\""),
            "{error}"
        );
    }
    let mut with_rkyv = RunConfig::compact_overlay();
    with_rkyv["protocol"]["enable_rkyv_game_data"] = true.into();
    let parsed =
        RunConfig::server_overlay_for(Encoding::V3Compact, Some(Experiment::UnsupportedFormat));
    for overlay in [with_rkyv, parsed] {
        let mut mismatch = config.clone();
        mismatch.experiment = Some(Experiment::UnsupportedFormat);
        mismatch.server_overlay = overlay;
        let error = runner::run(mismatch)
            .await
            .expect_err("experiment compact run");
        assert!(
            error.contains("the unsupported-format experiment requires encoding \"v3-json\""),
            "{error}"
        );
    }
    let mut mismatch = config.clone();
    mismatch.server_overlay["protocol"]["enable_message_pack_game_data"] = false.into();
    let error = runner::run(mismatch)
        .await
        .expect_err("MessagePack disabled");
    assert!(error.contains("enable_message_pack_game_data"), "{error}");
    for overlay in [RunConfig::default_server_overlay(), {
        let mut overlay = RunConfig::compact_overlay();
        overlay["protocol"]["enable_compact_game_data"] = false.into();
        overlay
    }] {
        let mut mismatch = config.clone();
        mismatch.server_overlay = overlay;
        let error = runner::run(mismatch).await.expect_err("compact switch off");
        assert!(
            error.contains("protocol.enable_compact_game_data")
                && error.contains("SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA=true"),
            "{error}"
        );
    }
    let mut mismatch = config.clone();
    mismatch.payload_bytes = 41;
    let error = runner::run(mismatch)
        .await
        .expect_err("undersized compact ledger");
    assert!(error.contains("ledger metadata size"), "{error}");
    assert!(!config.output_dir.exists());
}

/// Hook/class mismatches are refused before anything is spawned or written:
/// each fault hook belongs to exactly one delivery contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hook_and_class_mismatches_are_refused_before_any_spawn() {
    let probe = std::env::temp_dir().join("signal-fish-capacity-refusal-probe");
    let mut config = scenario_config(Encoding::V3Json);
    config.output_dir = probe.clone();
    let _ = std::fs::remove_dir_all(&probe);

    let mut mismatch = config.clone();
    mismatch.pause_reads = Some(Duration::from_millis(10));
    assert!(
        runner::run(mismatch).await.is_err(),
        "pause_reads is a latest/volatile hook"
    );

    let mut mismatch = config.clone();
    mismatch.delivery_class = DeliveryClass::Latest;
    mismatch.slow_reader = true;
    assert!(
        runner::run(mismatch).await.is_err(),
        "slow_reader is a reliable hook"
    );

    let mut mismatch = config.clone();
    mismatch.delivery_class = DeliveryClass::Latest;
    mismatch.latest_keys_per_sender = 0;
    assert!(
        runner::run(mismatch).await.is_err(),
        "latest needs at least one key"
    );

    let mut mismatch = config;
    mismatch.delivery_class = DeliveryClass::Reliable;
    mismatch.latest_keys_per_sender = 4;
    assert!(
        runner::run(mismatch).await.is_err(),
        "a reliable run coalesces nothing"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.delivery_class = DeliveryClass::Volatile;
    assert!(
        runner::run(mismatch).await.is_err(),
        "delivery classes require the v3 wire"
    );

    // Churn runs on the v3 wire alone, and never composes with the hooks
    // that own the designated peer's socket or the generator's timing.
    let churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_millis(300),
        window: Duration::from_millis(200),
    };
    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.churn = churn;
    assert!(
        runner::run(mismatch).await.is_err(),
        "churn requires the v3 wire's per-epoch stamps"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = churn;
    mismatch.slow_reader = true;
    assert!(
        runner::run(mismatch).await.is_err(),
        "slow_reader and churn both own the designated socket"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = churn;
    mismatch.pause_reads = Some(Duration::from_millis(10));
    assert!(
        runner::run(mismatch).await.is_err(),
        "pause_reads and churn both own the designated socket"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = churn;
    mismatch.pause_sends = Some(config::SendPause {
        after_seq: 1,
        duration: Duration::from_millis(10),
    });
    assert!(
        runner::run(mismatch).await.is_err(),
        "generator-latency hooks do not compose with churn"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = churn;
    mismatch.kill_server_after = Some(Duration::from_millis(500));
    assert!(
        runner::run(mismatch).await.is_err(),
        "kill_server_after and churn are both run-level faults"
    );

    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_millis(300),
        window: Duration::from_millis(400),
    };
    // The default lag bound is 250 ms: a 400 ms stagger window would let a
    // boundary race inflate a send's lag past it.
    assert!(
        runner::run(mismatch).await.is_err(),
        "the stagger window must stay below the generator-lag bound"
    );

    // A storm outside the scheduled-send span would strand its reconnects
    // past quiescence.
    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.encoding = Encoding::V3Json;
    mismatch.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_secs(2),
        window: Duration::from_secs(2),
    };
    assert!(
        runner::run(mismatch).await.is_err(),
        "the storm must complete inside the scheduled-send span"
    );

    // The unsupported-format experiment is a v3, reliable, churn-free cell
    // whose overlay must enable the opaque knob it negotiates — anything
    // else would measure a different (or empty) contract.
    let mut mismatch = scenario_config(Encoding::V2Json);
    mismatch.output_dir = probe.clone();
    mismatch.experiment = Some(Experiment::UnsupportedFormat);
    assert!(
        runner::run(mismatch).await.is_err(),
        "the experiment requires the v3 wire's DeliveryReports"
    );

    let mut mismatch = scenario_config(Encoding::V3Json);
    mismatch.output_dir = probe.clone();
    mismatch.experiment = Some(Experiment::UnsupportedFormat);
    mismatch.delivery_class = DeliveryClass::Latest;
    assert!(
        runner::run(mismatch).await.is_err(),
        "binary frames carry no delivery class; the opaque lane is the reliable lane"
    );

    let mut mismatch = scenario_config(Encoding::V3Json);
    mismatch.output_dir = probe.clone();
    mismatch.experiment = Some(Experiment::UnsupportedFormat);
    mismatch.churn = churn;
    assert!(
        runner::run(mismatch).await.is_err(),
        "the experiment does not compose with churn"
    );

    let mut mismatch = scenario_config(Encoding::V3Json);
    mismatch.output_dir = probe.clone();
    mismatch.experiment = Some(Experiment::UnsupportedFormat);
    // The overlay keeps its default shape (no rkyv knob): the negotiation
    // would silently downgrade to JSON and the cell would measure nothing.
    assert!(
        runner::run(mismatch).await.is_err(),
        "the experiment requires the overlay to enable rkyv game data"
    );

    assert!(
        !probe.exists(),
        "a refused config must not poison an output directory"
    );
}

/// Preserve the first attempt before a host-pause retry. The preserved
/// directory is a sibling of the configured output directory, so the final
/// attempt keeps the caller's path and both evidence sets survive.
fn preserve_first_attempt(output_dir: &Path) -> Result<PathBuf, String> {
    let name = output_dir
        .file_name()
        .ok_or_else(|| format!("output directory {} has no file name", output_dir.display()))?;
    let preserved = output_dir.with_file_name(format!("{}.attempt-1", name.to_string_lossy()));
    if preserved.exists() {
        return Err(format!(
            "refusing to overwrite preserved attempt {}",
            preserved.display()
        ));
    }
    std::fs::rename(output_dir, &preserved).map_err(|error| {
        format!(
            "preserve first attempt {} -> {}: {error}",
            output_dir.display(),
            preserved.display()
        )
    })?;
    Ok(preserved)
}

/// Standalone entry point for a capacity host: configure the run entirely
/// through `CAPACITY_RUNNER_*` environment variables (see
/// `config::RunConfig::from_env`), e.g. against a release-profile server:
///
/// ```text
/// CAPACITY_RUNNER_OUTPUT_DIR=/tmp/cap-run \
/// cargo test --release --test capacity_runner \
///   a_standalone_env_configured_run_writes_artifacts_and_replays -- --ignored
/// ```
///
/// Set `CAPACITY_RUNNER_WORKERS` to vary the generator's Tokio worker
/// count. The default is four. The manifest records the actual count.
#[test]
#[serial_test::serial]
#[ignore = "standalone capacity-host entry point: shape via CAPACITY_RUNNER_*"]
fn a_standalone_env_configured_run_writes_artifacts_and_replays() {
    let config = RunConfig::from_env().expect("CAPACITY_RUNNER_* env is valid");
    let output_dir = config.output_dir.clone();
    // The standalone entry point has no declared fault hook. Keep the same
    // predicate as the scoped cells so a future hook cannot retry.
    let declared_generator_fault = config.pause_sends.is_some()
        || config.stall_senders.is_some()
        || config.kill_server_after.is_some();
    let spool_budget = match std::env::var("CAPACITY_RUNNER_ROOM_SPOOL_BYTES") {
        Ok(value) => Some(
            value
                .parse::<u64>()
                .expect("room spool byte budget is an integer"),
        ),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => panic!("invalid CAPACITY_RUNNER_ROOM_SPOOL_BYTES: {error}"),
    };
    let workers = match std::env::var("CAPACITY_RUNNER_WORKERS") {
        Ok(value) => value
            .parse::<std::num::NonZeroUsize>()
            .expect("CAPACITY_RUNNER_WORKERS is a positive integer")
            .get(),
        Err(std::env::VarError::NotPresent) => 4,
        Err(error) => panic!("invalid CAPACITY_RUNNER_WORKERS: {error}"),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("build standalone capacity runtime");
    let mut first_attempt = None;
    let outcome = loop {
        let outcome = runtime
            .block_on(runner::run_with_capture(config.clone(), spool_budget))
            .expect("run completes");
        if first_attempt.is_none()
            && should_retry_host_pause(
                &outcome.summary.reasons,
                &outcome.host_pause,
                declared_generator_fault,
            )
        {
            let preserved = preserve_first_attempt(&output_dir).expect("preserve first attempt");
            eprintln!(
                "standalone capacity run retried after a whole-process pause: {:?}; first attempt: {}",
                outcome.host_pause,
                preserved.display()
            );
            first_attempt = Some(preserved);
            continue;
        }
        break outcome;
    };
    drop(runtime);
    println!(
        "run {} valid: {}{}",
        outcome.run_id,
        outcome.summary.valid,
        first_attempt
            .as_ref()
            .map(|path| format!(
                " (retried after a whole-process pause; first attempt: {})",
                path.display()
            ))
            .unwrap_or_default()
    );
    println!("host_pause: {:?}", outcome.host_pause);
    for reason in &outcome.summary.reasons {
        println!("reason: {reason:?}");
    }
    println!(
        "latency_us: {:#?}\ntotals: {:#?}",
        outcome.summary.latency_us, outcome.summary.totals
    );
    let replayed = artifacts::replay(&outcome.output_dir).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary"),
        "replaying the artifacts must reproduce the outcome summary"
    );
    if first_attempt.is_some() {
        assert!(
            outcome.summary.valid,
            "a host-pause retry must produce a valid run"
        );
    }
    if spool_budget.is_some() {
        assert!(outcome.summary.valid, "room capture run invalidated");
    }
}

#[test]
fn standalone_retry_preserves_the_first_attempt_artifacts() {
    let root = tempfile::tempdir().expect("attempt root");
    let output = root.path().join("capacity-run");
    std::fs::create_dir(&output).expect("create output");
    std::fs::write(output.join("summary.json"), b"first").expect("write marker");

    let preserved = preserve_first_attempt(&output).expect("preserve first attempt");
    assert_eq!(preserved, root.path().join("capacity-run.attempt-1"));
    assert_eq!(
        std::fs::read_to_string(preserved.join("summary.json")).expect("read marker"),
        "first"
    );
    assert!(!output.exists(), "the retry output path must be free");

    std::fs::create_dir(&output).expect("create retry output");
    let error = preserve_first_attempt(&output).expect_err("refuse overwrite");
    assert!(error.contains("refusing"), "{error}");
    assert!(
        output.exists(),
        "the refused source directory stays in place"
    );
}

// ---------------------------------------------------------------------------
// Churn schedule controls (deterministic, no server): the offline-window
// shift is the mechanism that keeps a scheduled gap out of the generator's
// lag accounting, so it is pinned exactly.
// ---------------------------------------------------------------------------

/// Every victim's post-disconnect sends move past its reconnect instant with
/// count and spacing preserved; non-victims keep their exact timeline; and
/// the whole storm lands inside the scheduled-send span.
#[test]
fn the_churn_shift_moves_victim_sends_past_their_reconnect_without_changing_the_workload() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 2;
    config.warmup = Duration::from_millis(200);
    config.duration = Duration::from_millis(1_000);
    config.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_millis(400),
        window: Duration::from_millis(200),
    };

    // The unshifted timeline is the reference workload shape.
    let mut plain = config.clone();
    plain.churn = ChurnSchedule::None;
    let (reference, _) = build_run_shape(&plain).expect("reference shape");

    let (plans, churn) = build_run_shape(&config).expect("churn shape");
    assert_eq!(churn.cycles.len(), 1);
    let cycle = &churn.cycles[0];
    assert_eq!(cycle.peers.len(), 4, "half of the eight peers");

    let ChurnSchedule::ReconnectBurst { start, window, .. } = config.churn else {
        panic!("the burst shape is set");
    };
    let storm_end_us = crate::config::micros(start + window);
    let span_us = reference
        .iter()
        .map(|plan| plan.sends.last().map(|send| send.intended_us).unwrap_or(0))
        .max()
        .unwrap_or(0);
    assert!(
        storm_end_us <= span_us,
        "the storm must complete inside the scheduled-send span"
    );

    for plan in &plans {
        let reference = reference
            .iter()
            .find(|other| other.name == plan.name)
            .expect("same roster");
        assert_eq!(
            plan.sends.len(),
            reference.sends.len(),
            "{}: the shift preserves the offered workload",
            plan.name
        );
        match cycle.reconnects_us.get(&plan.name) {
            Some(&reconnect_us) => {
                let mut previous = None;
                for (send, reference) in plan.sends.iter().zip(&reference.sends) {
                    assert_eq!(send.seq, reference.seq);
                    if reference.intended_us >= cycle.disconnect_us {
                        assert!(
                            send.intended_us >= reconnect_us,
                            "{} send {}: a shifted send must fire at or after its reconnect \
                             instant",
                            plan.name,
                            send.seq
                        );
                        // Spacing is preserved: every shifted send moved by
                        // the same offline duration.
                        let shift = send.intended_us - reference.intended_us;
                        assert_eq!(
                            shift,
                            reconnect_us - cycle.disconnect_us,
                            "{} send {}: the offline window shifts every late send by the \
                             same amount",
                            plan.name,
                            send.seq
                        );
                    } else {
                        assert_eq!(
                            send.intended_us, reference.intended_us,
                            "{} send {}: early sends keep their timeline",
                            plan.name, send.seq
                        );
                    }
                    if let Some(previous) = previous {
                        assert!(
                            send.intended_us > previous,
                            "{}: the shifted schedule never folds sends together",
                            plan.name
                        );
                    }
                    previous = Some(send.intended_us);
                }
            }
            None => {
                assert_eq!(
                    plan.sends, reference.sends,
                    "{}: a non-victim keeps its exact timeline",
                    plan.name
                );
            }
        }
    }
}

/// A storm that would outlive the scheduled-send span is refused before
/// anything is spawned: its reconnects could land past quiescence.
#[test]
fn a_churn_storm_beyond_the_scheduled_span_is_refused() {
    let mut config = scenario_config(Encoding::V3Json);
    config.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_secs(5),
        window: Duration::from_secs(5),
    };
    assert!(
        build_run_shape(&config).is_err(),
        "the storm must complete inside the scheduled-send span"
    );
    // Absurd env scalars are refused, not panics.
    let mut config = scenario_config(Encoding::V3Json);
    config.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_secs(u64::MAX / 2_000_000),
        window: Duration::from_secs(u64::MAX / 2_000_000),
    };
    assert!(
        build_run_shape(&config).is_err(),
        "start + window overflow must be a refusal"
    );
}

/// A replacement wave replaces WHOLE rooms: every cycle's peers are exactly
/// the full member set of seed-chosen rooms (that wave's untouched rooms
/// never appear in it), reconnects stagger inside the wave window, and
/// identical configs build identical plans.
#[test]
fn a_room_replacement_plan_replaces_whole_rooms_per_wave() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 4;
    config.players_per_room = 2;
    config.warmup = Duration::from_millis(200);
    config.duration = Duration::from_millis(1_000);
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 50,
        start: Duration::from_millis(300),
        window: Duration::from_millis(150),
        interval: Duration::from_millis(300),
    };
    let (plans, churn) = build_run_shape(&config).expect("replacement shape");
    let mut members_of_room: BTreeMap<u32, Vec<String>> =
        plans.iter().fold(BTreeMap::new(), |mut acc, plan| {
            acc.entry(plan.room).or_default().push(plan.name.clone());
            acc
        });
    for members in members_of_room.values_mut() {
        members.sort();
    }

    // Waves fire at start + k * interval while they fit the span
    // (300 + 150, 600 + 150, 900 + 150 all land inside ~1.2 s).
    assert_eq!(churn.cycles.len(), 3, "three waves fit the span");
    for (wave, cycle) in churn.cycles.iter().enumerate() {
        let wave_offset = u32::try_from(wave).unwrap_or(0);
        let wave_us = crate::config::micros(
            Duration::from_millis(300) + Duration::from_millis(300) * wave_offset,
        );
        assert_eq!(
            cycle.disconnect_us, wave_us,
            "wave {wave} fires on schedule"
        );
        assert_eq!(cycle.peers.len(), 4, "half of the eight peers: whole rooms");
        // The cycle's peers are exactly two whole rooms.
        let mut cycle_rooms: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for plan in &plans {
            if cycle.peers.contains(&plan.name) {
                cycle_rooms
                    .entry(plan.room)
                    .or_default()
                    .push(plan.name.clone());
            }
        }
        for members in cycle_rooms.values_mut() {
            members.sort();
        }
        assert_eq!(
            cycle_rooms.len(),
            2,
            "wave {wave} victimizes two rooms, not a mix of members"
        );
        for (room, members) in &cycle_rooms {
            assert_eq!(
                Some(members),
                members_of_room.get(room),
                "wave {wave}: room {room} cycles as a whole"
            );
        }
        // Every victim rejoins inside the wave window; the map's keys are
        // exactly the cycle's peers.
        assert_eq!(cycle.reconnects_us.len(), cycle.peers.len());
        for reconnect in cycle.reconnects_us.values() {
            assert!(
                *reconnect >= wave_us
                    && *reconnect < wave_us + crate::config::micros(Duration::from_millis(150)),
                "wave {wave}: rejoin {reconnect} must stagger inside the wave window"
            );
        }
    }
    // Identical configs build identical plans.
    let (_, churn_again) = build_run_shape(&config).expect("deterministic shape");
    assert_eq!(
        churn, churn_again,
        "the plan is a pure function of the config"
    );
}

/// A replacement schedule that cannot fit its waves is refused before
/// anything is spawned: a first wave past the span, overlapping waves, and
/// a wave count that would exhaust a room's code generations are all
/// refusals, and clock overflow is a refusal, not a panic.
#[test]
fn a_replacement_wave_beyond_its_bounds_is_refused() {
    let base = |interval: Duration, start: Duration| {
        let mut config = scenario_config(Encoding::V3Json);
        config.churn = ChurnSchedule::RoomReplacement {
            fraction_percent: 100,
            start,
            window: Duration::from_millis(100),
            interval,
        };
        config
    };
    let config = base(Duration::from_millis(300), Duration::from_secs(5));
    assert!(
        build_run_shape(&config).is_err(),
        "the first wave must complete inside the scheduled-send span"
    );
    let config = base(Duration::from_millis(100), Duration::from_millis(300));
    assert!(
        build_run_shape(&config).is_err(),
        "the window must stay below the interval so waves never overlap"
    );
    let mut config = base(Duration::from_millis(300), Duration::from_millis(300));
    if let ChurnSchedule::RoomReplacement { window, .. } = config.churn {
        config.churn = ChurnSchedule::RoomReplacement {
            fraction_percent: 100,
            start: Duration::from_secs(u64::MAX / 2_000_000),
            window,
            interval: Duration::from_secs(u64::MAX / 2_000_000),
        };
    }
    assert!(
        build_run_shape(&config).is_err(),
        "wave-instant overflow must be a refusal"
    );
    // A short interval over a long run would replace a room more often than
    // its code generations allow.
    let mut config = scenario_config(Encoding::V3Json);
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_secs(3_600);
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 100,
        start: Duration::from_millis(100),
        window: Duration::from_millis(50),
        interval: Duration::from_millis(100),
    };
    assert!(
        build_run_shape(&config).is_err(),
        "a room replaced past the code space must be a refusal"
    );
    // The C3 churn shape — many waves over many rooms at a low fraction —
    // builds: the generation cap rides each room's own victimization count,
    // not the wave count.
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 200;
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_secs(60);
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 1,
        start: Duration::from_secs(1),
        window: Duration::from_millis(200),
        interval: Duration::from_secs(1),
    };
    let (_, churn) = build_run_shape(&config).expect("the C3 churn shape builds");
    assert_eq!(churn.cycles.len(), 59, "every wave that fits the span");
}

/// Across repeated replacement waves, a victim's sends shift by the TOTAL
/// offline time of every wave whose disconnect they were due past — and by
/// nothing else: a send due between two waves keeps only the earlier wave's
/// shift, and early sends keep their timeline.
#[test]
fn the_replacement_shift_moves_each_send_by_the_offline_time_of_every_wave_past_its_due() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 1;
    config.players_per_room = 2;
    config.warmup = Duration::from_millis(200);
    config.duration = Duration::from_millis(1_000);
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 100,
        start: Duration::from_millis(400),
        window: Duration::from_millis(150),
        interval: Duration::from_millis(300),
    };

    // The unshifted timeline is the reference workload shape.
    let mut plain = config.clone();
    plain.churn = ChurnSchedule::None;
    let (reference, _) = build_run_shape(&plain).expect("reference shape");

    let (plans, churn) = build_run_shape(&config).expect("replacement shape");
    assert_eq!(churn.cycles.len(), 3);
    for plan in &plans {
        let reference = reference
            .iter()
            .find(|other| other.name == plan.name)
            .expect("same roster");
        assert_eq!(
            plan.sends.len(),
            reference.sends.len(),
            "{}: the shift preserves the offered workload",
            plan.name
        );
        // The peer's victim instants, in wave order.
        let instants = churn.victim_instants(&plan.name);
        assert_eq!(
            instants.len(),
            3,
            "{}: the whole room churns every wave",
            plan.name
        );
        for (send, reference) in plan.sends.iter().zip(&reference.sends) {
            let expected_shift: u64 = instants
                .iter()
                .filter(|(disconnect_us, _)| reference.intended_us >= *disconnect_us)
                .map(|(disconnect_us, reconnect_us)| reconnect_us - disconnect_us)
                .sum();
            assert_eq!(
                send.intended_us,
                reference.intended_us + expected_shift,
                "{} send {}: shifted by exactly the offline time of every wave past its due",
                plan.name,
                send.seq
            );
            if expected_shift == 0 {
                assert_eq!(
                    send.intended_us, reference.intended_us,
                    "{} send {}: a send due before every wave keeps its timeline",
                    plan.name, send.seq
                );
            }
        }
    }
}

/// Replacement generations give every (room, generation) pair its own
/// six-character alphanumeric code under the run prefix. Generation 0 is
/// byte-identical to the decimal room code the initial join uses; every
/// later generation starts with a lowercase letter, a character class the
/// decimal generation-0 suffixes never start with, so no generation code
/// can alias a live room's initial code.
#[test]
fn replacement_generations_get_distinct_alphanumeric_room_codes() {
    let prefix = "F0a";
    assert_eq!(
        RunConfig::room_code_for_generation(Some(prefix), 7, 0),
        format!("{prefix}007"),
        "generation 0 is the decimal room code"
    );
    let mut config = scenario_config(Encoding::V3Json);
    config.room_code_prefix = Some(prefix.to_string());
    assert_eq!(
        config.room_code(7),
        RunConfig::room_code_for_generation(Some(prefix), 7, 0),
        "room_code is the generation-0 code"
    );
    // Every (room, generation) pair in the enforced domain holds exactly
    // one code: six alphanumeric characters under the prefix, and no two
    // pairs share it.
    let mut seen = std::collections::BTreeSet::new();
    for room in 0..1000u32 {
        for generation in 0..=RunConfig::MAX_ROOM_GENERATION {
            let code = RunConfig::room_code_for_generation(Some(prefix), room, generation);
            assert_eq!(code.len(), 6, "room {room} gen {generation}: {code}");
            assert!(
                code.chars().all(|c| c.is_ascii_alphanumeric()),
                "room {room} gen {generation}: {code} must be alphanumeric"
            );
            assert!(
                code.starts_with(prefix),
                "room {room} gen {generation}: {code} must carry the run prefix"
            );
            assert!(
                seen.insert(code),
                "room {room} gen {generation}: code reuse across the space"
            );
        }
    }
    // Disjointness is structural: a generation code starts with a letter,
    // an initial code starts with a decimal digit.
    for room in 0..1000u32 {
        let initial = RunConfig::room_code_for_generation(Some(prefix), room, 0);
        let third_char = initial.as_bytes()[3];
        assert!(
            third_char.is_ascii_digit(),
            "initial code {initial} must start its suffix with a decimal digit"
        );
        for generation in 1..=RunConfig::MAX_ROOM_GENERATION {
            let code = RunConfig::room_code_for_generation(Some(prefix), room, generation);
            let third_char = code.as_bytes()[3];
            assert!(
                third_char.is_ascii_lowercase(),
                "generation code {code} must start its suffix with a lowercase letter"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Churn oracle controls (deterministic, no server): the reconnect contract
// — new epochs are distinct streams, the away window is loud in snapshot
// tails, and a storm that never fires is not a churn measurement.
// ---------------------------------------------------------------------------

/// A unit context whose sender `r0p1` churns mid-run: sends ledger 0..=1 in
/// epoch 1, disconnects at 300 µs, rejoins at 400 µs (epoch 2), and sends
/// ledger 2..=3 in epoch 2. The recipient `r0p0` stays seated; `r0p2` and
/// `r0p3` are passive roster members.
fn churn_context(delivery_class: DeliveryClass) -> (UnitContext, ChurnPlan) {
    let mut config = scenario_config(Encoding::V3Json);
    config.players_per_room = 4;
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    config.delivery_class = delivery_class;
    config.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 25,
        start: Duration::from_millis(250),
        window: Duration::from_millis(100),
    };
    let (mut plans, churn) = build_run_shape(&config).expect("churn shape");
    // Keep only the churning sender's schedule for send events; the other
    // plans stay in the roster for room membership.
    plans.retain(|plan| plan.name == "r0p1");
    let roster = vec![
        ("r0p0".to_string(), 0),
        ("r0p1".to_string(), 0),
        ("r0p2".to_string(), 0),
        ("r0p3".to_string(), 0),
    ];
    (
        UnitContext {
            plans,
            roster,
            delivery_class,
            experiment: None,
        },
        churn,
    )
}

/// The complete valid event set for [`churn_context`]: the sender's
/// epoch-1 stream (ledger 0..=1 -> server 1..=2), its epoch-2 stream
/// (ledger 2..=3 -> server 1..=2), the recipient's receipts, and the
/// sender's disconnect/rejoin churn events.
fn churned_records(context: &UnitContext, churn: &ChurnPlan) -> RunRecords {
    let log = EventLog::new();
    let plan = &context.plans[0];
    let disconnect_us = churn.cycles[0].disconnect_us;
    let reconnect_us = churn.cycles[0].reconnects_us["r0p1"];
    log.push_churn(records::ChurnEvent {
        recipient: "r0p1".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: disconnect_us,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    log.push_churn(records::ChurnEvent {
        recipient: "r0p1".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: reconnect_us,
        epoch: Some(2),
        tails: BTreeMap::from([
            ("r0p0".to_string(), ("id-r0p0".to_string(), 0)),
            ("r0p1".to_string(), ("id-r0p1b".to_string(), 0)),
            ("r0p2".to_string(), ("id-r0p2".to_string(), 0)),
            ("r0p3".to_string(), ("id-r0p3".to_string(), 0)),
        ])
        .into(),
    });
    let mut epoch_positions: BTreeMap<u32, u64> = BTreeMap::new();
    let sent_name = ReceiptName::from(plan.name.as_str());
    for send in &plan.sends {
        let epoch = u32::from(send.intended_us >= reconnect_us) + 1;
        let epoch_ledger = *epoch_positions.get(&epoch).unwrap_or(&0);
        *epoch_positions.entry(epoch).or_insert(0) += 1;
        log.push_sent(SentEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 150,
            sender: sent_name.clone(),
            room: plan.room,
            seq: send.seq,
            epoch,
            intended_us: send.intended_us,
            sent_us: send.intended_us + 5,
            phase: send.phase,
            payload_digest: 0,
        });
        // Every co-room peer receives every send exactly once, one after the
        // next, stamped with the sender's per-epoch stream coordinates.
        for recipient in ["r0p0", "r0p2", "r0p3"] {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: recipient.to_string().into(),
                sender: plan.name.clone().into(),
                seq: send.seq,
                epoch,
                server_seq: epoch_ledger + 1,
                received_us: send.intended_us + 8,
                payload_digest: 0,
            });
        }
    }
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p1b".to_string(), ("r0p1".to_string(), 2)),
        ("id-r0p2".to_string(), ("r0p2".to_string(), 1)),
        ("id-r0p3".to_string(), ("r0p3".to_string(), 1)),
    ]));
    log.take_records()
}

/// Across a sender's rejoin, every stream must complete exactly once: the
/// epoch-1 prefix and the epoch-2 resumption are distinct, complete streams.
#[test]
fn a_reconnect_run_completes_every_stream_exactly_once_across_epochs() {
    let (context, churn) = churn_context(DeliveryClass::Reliable);
    let records = churned_records(&context, &churn);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(
        summary.valid,
        "a clean reconnect run is contract-legal: {:?}",
        summary.reasons
    );
    // Both epochs of the churning sender arrived at the seated recipient.
    let reader = summary
        .per_recipient
        .iter()
        .find(|outcome| outcome.recipient == "r0p0")
        .expect("recipient on roster");
    assert_eq!(reader.received.get("r0p1"), Some(&4));
    assert_eq!(reader.missing, 0);
    assert_eq!(reader.duplicates, 0);
    assert_eq!(reader.misrouted, 0);
}

/// A delivery for a stream its sender already rejoined past (a stale epoch
/// arriving after the rejoin) is a misroute.
#[test]
fn a_stale_epoch_delivery_after_the_senders_rejoin_is_a_misroute() {
    let (context, churn) = churn_context(DeliveryClass::Reliable);
    let mut records = churned_records(&context, &churn);
    let reconnect_us = churn.cycles[0].reconnects_us["r0p1"];
    records.receipts.push(ReceiptEvent {
        application_bytes: 96,
        encoded_frame_body_bytes: 250,
        recipient: "r0p0".into(),
        sender: "r0p1".into(),
        seq: 0,
        epoch: 1,
        server_seq: 1,
        received_us: reconnect_us + 10,
        payload_digest: 0,
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::MisroutedDeliveries { .. })),
        "the stale-epoch redelivery must be a misroute, got {:?}",
        summary.reasons
    );
}

/// A recipient that rejoins owes nothing at or below its snapshot tail —
/// the away window is permitted and loud — but everything above the tail is
/// still owed exactly once.
#[test]
fn a_rejoining_recipient_owes_nothing_below_its_tail_and_all_above_it() {
    let (context, mut churn) = churn_context(DeliveryClass::Volatile);
    let mut records = churned_records(&context, &churn);
    // The recipient r0p0 disconnects at 250 µs, missing the rest of the
    // sender's epoch-1 stream (its snapshot tells it that stream is already
    // at tail 2), rejoins at 260 µs, and receives only the fresh epoch-2
    // stream.
    records
        .receipts
        .retain(|receipt| receipt.recipient != "r0p0" || receipt.epoch == 2);
    records.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 250_000,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    records.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 260_000,
        epoch: Some(2),
        tails: BTreeMap::from([
            ("r0p1".to_string(), ("id-r0p1".to_string(), 2)),
            ("r0p0".to_string(), ("id-r0p0b".to_string(), 0)),
            ("r0p2".to_string(), ("id-r0p2".to_string(), 0)),
            ("r0p3".to_string(), ("id-r0p3".to_string(), 0)),
        ])
        .into(),
    });
    churn
        .cycles
        .extend(snapshot_churn_plan(&[("r0p0", 250_000, 260_000)]).cycles);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(
        summary.valid,
        "the away window (the whole epoch-1 stream) is accounted by the snapshot \
         tail, and the fresh epoch-2 stream delivered: {:?}",
        summary.reasons
    );
    let reader = summary
        .per_recipient
        .iter()
        .find(|outcome| outcome.recipient == "r0p0")
        .expect("recipient on roster");
    assert_eq!(reader.received.get("r0p1"), Some(&2));
    assert_eq!(reader.missing, 0);

    // Forbidden: an unreported hole in the fresh epoch-2 stream is silent
    // loss — the tail covers only what the snapshot accounted.
    let mut holed = churned_records(&context, &churn);
    holed.receipts.retain(|receipt| {
        receipt.recipient != "r0p0" || receipt.epoch == 2 && receipt.server_seq >= 2
    });
    holed.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 250_000,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    holed.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 260_000,
        epoch: Some(2),
        tails: BTreeMap::from([
            ("r0p1".to_string(), ("id-r0p1".to_string(), 2)),
            ("r0p0".to_string(), ("id-r0p0b".to_string(), 0)),
            ("r0p2".to_string(), ("id-r0p2".to_string(), 0)),
            ("r0p3".to_string(), ("id-r0p3".to_string(), 0)),
        ])
        .into(),
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &holed,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 2,
                    seq: 1,
                },
            }),
        "the hole above the tail must be named at the first owed sequence, got {:?}",
        summary.reasons
    );
}

/// A delivery at or below the rejoin snapshot's tail must never arrive at
/// the new seat: replaying accounted sequences is a misroute.
#[test]
fn a_below_tail_delivery_after_the_recipients_rejoin_is_a_misroute() {
    let (context, churn) = churn_context(DeliveryClass::Volatile);
    let mut records = churned_records(&context, &churn);
    records.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 200,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    records.churn.push(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 210,
        epoch: Some(2),
        tails: BTreeMap::from([
            ("r0p1".to_string(), ("id-r0p1".to_string(), 2)),
            ("r0p0".to_string(), ("id-r0p0b".to_string(), 0)),
            ("r0p2".to_string(), ("id-r0p2".to_string(), 0)),
            ("r0p3".to_string(), ("id-r0p3".to_string(), 0)),
        ])
        .into(),
    });
    // The server replays an already-accounted sequence to the new seat.
    records.receipts.push(ReceiptEvent {
        application_bytes: 96,
        encoded_frame_body_bytes: 250,
        recipient: "r0p0".into(),
        sender: "r0p1".into(),
        seq: 1,
        epoch: 1,
        server_seq: 2,
        received_us: 300,
        payload_digest: 0,
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::MisroutedDeliveries { .. })),
        "the replayed below-tail delivery must be a misroute, got {:?}",
        summary.reasons
    );
}

/// A churn run whose storm never fires is not the churn measurement its
/// manifest claims: every planned victim must have acted.
#[test]
fn a_churn_run_whose_storm_never_fires_is_invalid() {
    let (context, churn) = churn_context(DeliveryClass::Reliable);
    let records = churned_records(&context, &churn);
    let mut records = records;
    records.churn.clear();
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::ChurnNotPerformed {
                peer: "r0p1".to_string(),
            }),
        "the unperformed storm must be named, got {:?}",
        summary.reasons
    );
}

// ---------------------------------------------------------------------------
// Room-replacement oracle controls (deterministic, no server): a replaced
// room's fresh generation is a fresh set of streams under the same member
// roster — every stream completes exactly once across the generation, a
// wave whose rejoin half never runs is not churn evidence, and a stale-
// generation frame is a misroute.
// ---------------------------------------------------------------------------

/// A two-peer room replaced once: both members disconnect at the wave
/// instant and rejoin at their staggered instants into the room's next
/// generation. `interval` is huge, so exactly one wave fits the span.
fn replacement_context() -> (UnitContext, ChurnPlan) {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 1;
    config.players_per_room = 2;
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    config.delivery_class = DeliveryClass::Reliable;
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 100,
        start: Duration::from_millis(150),
        window: Duration::from_millis(100),
        interval: Duration::from_secs(60),
    };
    let (plans, churn) = build_run_shape(&config).expect("replacement shape");
    let roster: Vec<(String, u32)> = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect();
    (
        UnitContext {
            plans,
            roster,
            delivery_class: DeliveryClass::Reliable,
            experiment: None,
        },
        churn,
    )
}

/// The complete valid event set for a replaced room: both members' sends
/// split across their pre- and post-replacement incarnations, receipts only
/// for frames each seat could actually observe (frames fanned out to a dead
/// or not-yet-seated member are the away window, accounted by the later
/// seat's rejoin snapshot tail), and the churn cycle per member with the
/// fresh-room snapshots.
fn replacement_records(plans: &[SenderPlan], churn: &ChurnPlan) -> RunRecords {
    let cycle = &churn.cycles[0];
    let disconnect_us = cycle.disconnect_us;
    let reconnects = &cycle.reconnects_us;
    // Per (sender, incarnation): the sender's stream coordinates are
    // recipient-independent, assigned in schedule order.
    let mut stream_coords: BTreeMap<(&str, u32), u64> = BTreeMap::new();
    let mut sends: Vec<(&SenderPlan, u32, u64, u64)> = Vec::new();
    for plan in plans {
        let reconnect = reconnects[&plan.name];
        for send in &plan.sends {
            let epoch = u32::from(send.intended_us >= reconnect) + 1;
            let coord = stream_coords
                .entry((plan.name.as_str(), epoch))
                .or_insert(0);
            *coord += 1;
            sends.push((plan, epoch, *coord, send.intended_us));
        }
    }
    let sent_us = |intended_us: u64| intended_us + 5;

    let log = EventLog::new();
    // Disconnect halves in roster order, then rejoin halves in seat order,
    // with the fresh-room snapshots: a seat names the members that rejoined
    // before it (their current incarnation, tailed at what the room fanned
    // out before the seat); the first seat's snapshot is empty — the room
    // starts fresh.
    for plan in plans {
        log.push_churn(records::ChurnEvent {
            recipient: plan.name.clone(),
            phase: records::ChurnPhase::Disconnect,
            at_us: disconnect_us,
            epoch: None,
            tails: BTreeMap::new().into(),
        });
    }
    let mut seat_order: Vec<&str> = plans.iter().map(|plan| plan.name.as_str()).collect();
    seat_order.sort_by_key(|name| reconnects[*name]);
    for (seat_index, name) in seat_order.iter().enumerate() {
        let reconnect = reconnects[*name];
        let mut tails: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for earlier in &seat_order[..seat_index] {
            // The earlier seat's epoch-2 sends fanned out before this seat.
            let tail = sends
                .iter()
                .filter(|(plan, epoch, _, intended)| {
                    plan.name == **earlier && *epoch == 2 && sent_us(*intended) <= reconnect
                })
                .count() as u64;
            let seat_id = format!("id-{earlier}b");
            tails.insert((*earlier).to_string(), (seat_id, tail));
        }
        log.push_churn(records::ChurnEvent {
            recipient: (*name).to_string(),
            phase: records::ChurnPhase::Rejoined,
            at_us: reconnect,
            epoch: Some(2),
            tails: tails.into(),
        });
    }
    // Sends and receipts: a frame is delivered iff its fanout found the
    // recipient seated (before their disconnect or from their rejoin on);
    // frames fanned to a dead seat are the away window, not deliveries.
    for (plan, epoch, coord, intended_us) in &sends {
        let fanout_us = sent_us(*intended_us);
        let scheduled = plan
            .sends
            .iter()
            .find(|send| send.intended_us == *intended_us)
            .expect("send belongs to its plan");
        log.push_sent(SentEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 150,
            sender: plan.name.clone().into(),
            room: plan.room,
            seq: scheduled.seq,
            epoch: *epoch,
            intended_us: *intended_us,
            sent_us: fanout_us,
            phase: scheduled.phase,
            payload_digest: 0,
        });
        for recipient in plans {
            if recipient.name == plan.name {
                continue;
            }
            let recipient_reconnect = reconnects[&recipient.name];
            let seated = fanout_us < disconnect_us || fanout_us >= recipient_reconnect;
            if !seated {
                continue;
            }
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: recipient.name.clone().into(),
                sender: plan.name.clone().into(),
                seq: scheduled.seq,
                epoch: *epoch,
                server_seq: *coord,
                received_us: fanout_us + 3,
                payload_digest: 0,
            });
        }
    }
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p1b".to_string(), ("r0p1".to_string(), 2)),
    ]));
    log.take_records()
}

/// Across a room replacement, every member's two incarnations are distinct,
/// complete streams: the pre-replacement epoch finishes before the wave,
/// the fresh generation resumes exactly once, and both seats observe the
/// full owed window.
#[test]
fn a_room_replacement_completes_every_stream_across_the_generation() {
    let (context, churn) = replacement_context();
    let records = replacement_records(&context.plans, &churn);
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(
        summary.valid,
        "a clean room replacement is contract-legal: {:?}",
        summary.reasons
    );
    // Both members reached their second incarnation, and both observed
    // post-replacement deliveries.
    for recipient in &summary.per_recipient {
        assert!(
            recipient.connected_through,
            "{}: the seat is back after the replacement",
            recipient.recipient
        );
        assert_eq!(recipient.missing, 0, "{}", recipient.recipient);
        assert_eq!(recipient.duplicates, 0, "{}", recipient.recipient);
        assert_eq!(recipient.misrouted, 0, "{}", recipient.recipient);
    }
    let records = replacement_records(&context.plans, &churn);
    for peer in ["r0p0", "r0p1"] {
        assert!(
            records
                .receipts
                .iter()
                .any(|receipt| receipt.recipient == peer && receipt.epoch == 2),
            "{peer} must observe fresh-generation deliveries"
        );
    }
}

/// A wave whose rejoin half never ran is not churn evidence: every planned
/// victimization needs its own rejoin, so a two-wave plan with one rejoin
/// per member is named invalid per member.
#[test]
fn a_replacement_wave_whose_rejoin_never_fires_is_invalid() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 1;
    config.players_per_room = 2;
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 100,
        start: Duration::from_millis(100),
        window: Duration::from_millis(50),
        interval: Duration::from_millis(150),
    };
    let (plans, churn) = build_run_shape(&config).expect("two-wave replacement shape");
    assert_eq!(churn.cycles.len(), 2, "both waves fit the span");
    let roster: Vec<(String, u32)> = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect();
    // Only the first wave's rejoin half runs; the second wave's members
    // disconnect and never come back.
    let first = &churn.cycles[0];
    let log = EventLog::new();
    for peer in first.peers.clone() {
        log.push_churn(records::ChurnEvent {
            recipient: peer.clone(),
            phase: records::ChurnPhase::Disconnect,
            at_us: first.disconnect_us,
            epoch: None,
            tails: BTreeMap::new().into(),
        });
        log.push_churn(records::ChurnEvent {
            recipient: peer,
            phase: records::ChurnPhase::Rejoined,
            at_us: first.reconnects_us.values().copied().next().unwrap_or(0),
            epoch: Some(2),
            tails: BTreeMap::new().into(),
        });
    }
    let second = &churn.cycles[1];
    for peer in second.peers.clone() {
        log.push_churn(records::ChurnEvent {
            recipient: peer,
            phase: records::ChurnPhase::Disconnect,
            at_us: second.disconnect_us,
            epoch: None,
            tails: BTreeMap::new().into(),
        });
    }
    let records = log.take_records();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &churn,
        None,
    );
    assert!(!summary.valid);
    for peer in ["r0p0", "r0p1"] {
        assert!(
            summary
                .reasons
                .contains(&oracle::InvalidReason::ChurnNotPerformed {
                    peer: peer.to_string(),
                }),
            "the missing second-wave rejoin must be named for {peer}, got {:?}",
            summary.reasons
        );
    }
}

/// A stale-generation frame — a delivery for a member's pre-replacement
/// stream that arrives after the member rejoined the fresh generation — is
/// a misroute, the same contract a reconnect burst enforces.
#[test]
fn a_stale_generation_delivery_after_the_replacement_is_a_misroute() {
    let (context, churn) = replacement_context();
    let mut records = replacement_records(&context.plans, &churn);
    let cycle = &churn.cycles[0];
    let sender_reconnect = cycle.reconnects_us["r0p1"];
    // r0p1's epoch-1 stream was already delivered to r0p0 before the wave;
    // the synthetic copy arrives after the sender's rejoin instant.
    let original = records
        .receipts
        .iter()
        .find(|receipt| {
            receipt.recipient == "r0p0" && receipt.sender == "r0p1" && receipt.epoch == 1
        })
        .cloned()
        .expect("the pre-wave delivery exists");
    records.receipts.push(ReceiptEvent {
        received_us: sender_reconnect + 10,
        ..original
    });
    let summary = oracle::summarize(
        &context.plans,
        &context.roster,
        &records,
        1_000,
        96,
        context.delivery_class,
        &churn,
        context.experiment,
    );
    assert!(
        !summary.valid,
        "a stale-generation frame invalidates the run"
    );
    assert!(
        summary
            .per_recipient
            .iter()
            .any(|outcome| outcome.recipient == "r0p0" && outcome.misrouted >= 1),
        "the stale frame must land as a misroute, got {:?}",
        summary.per_recipient
    );
}

// ---------------------------------------------------------------------------
// Reconnect-burst cell over real sockets (issue #648, third runner PR): the
// C3 reconnect storm with reliable delivery.
// ---------------------------------------------------------------------------

/// Half of a four-peer room disconnects mid-run and rejoins under fresh
/// incarnation epochs while the others keep sending. Every stream must
/// complete exactly once across the storm: the rejoining senders' new
/// epochs are fresh streams the seated peers owe in full, and the
/// rejoining peers' away windows are accounted by their rejoin snapshot
/// tails. The artifacts must replay to the same summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn a_reconnect_burst_delivers_every_stream_exactly_once_across_the_storm() {
    let output = tempfile::tempdir().expect("create output tempdir");
    let mut config = scenario_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.warmup = Duration::from_millis(200);
    config.duration = Duration::from_millis(1_200);
    config.churn = ChurnSchedule::ReconnectBurst {
        fraction_percent: 50,
        start: Duration::from_millis(400),
        window: Duration::from_millis(300),
    };
    config.generator_lag_bound = Duration::from_millis(500);
    config.drain_grace = Duration::from_secs(2);

    let outcome = runner::run(config).await.expect("storm run completes");
    assert!(
        outcome.summary.valid,
        "the reconnect storm must deliver exactly once across epochs: {:?}",
        outcome.summary.reasons
    );
    assert_eq!(
        outcome.summary.totals.unsent, 0,
        "the shifted schedule must still fire every send"
    );
    assert_eq!(outcome.summary.totals.outstanding, 0);
    for recipient in &outcome.summary.per_recipient {
        assert!(
            recipient.connected_through,
            "{}: every peer is seated again after the storm",
            recipient.recipient
        );
        assert_eq!(recipient.missing, 0);
        assert_eq!(recipient.duplicates, 0);
        assert_eq!(recipient.misrouted, 0);
    }

    // The storm actually happened: two victims disconnected and rejoined
    // under a bumped incarnation epoch.
    let records = artifacts::read_records(output.path()).expect("read the run's event log");
    let rejoined: Vec<_> = records
        .churn
        .iter()
        .filter(|event| event.phase == records::ChurnPhase::Rejoined)
        .collect();
    assert_eq!(
        rejoined.len(),
        2,
        "half of the four peers rejoined: {:?}",
        records.churn
    );
    assert!(
        rejoined
            .iter()
            .all(|event| event.epoch.is_some_and(|epoch| epoch >= 2)),
        "a rejoin bumps the incarnation epoch: {rejoined:?}"
    );
    // At least one rejoining peer's new epoch produced deliveries the
    // others observed, and every rejoin snapshot named the member tails.
    assert!(rejoined.iter().all(|event| !event.tails.is_empty()));

    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary"),
        "replaying the artifacts must reproduce the outcome summary"
    );

    for mutation in ["missing_disconnect", "missing_epoch"] {
        let mut changed = records.clone();
        match mutation {
            "missing_disconnect" => changed
                .churn
                .retain(|event| event.phase != records::ChurnPhase::Disconnect),
            _ => {
                changed
                    .churn
                    .iter_mut()
                    .find(|event| event.phase == records::ChurnPhase::Rejoined)
                    .unwrap()
                    .epoch = None
            }
        }
        artifacts::write_deliveries(output.path(), &changed).expect("write malformed churn");
        let invalid = artifacts::replay(output.path()).expect("replay malformed churn");
        assert!(!invalid.valid, "{mutation}");
        assert!(
            invalid
                .reasons
                .iter()
                .any(|reason| matches!(reason, oracle::InvalidReason::InvalidChurnEvents { .. })),
            "{mutation}: {:?}",
            invalid.reasons
        );
    }

    let mut records = records;
    let snapshot = records
        .churn
        .iter_mut()
        .find(|event| event.phase == records::ChurnPhase::Rejoined && !event.tails.is_empty())
        .expect("real rejoin snapshot");
    let (member, (player_id, _)) = snapshot.tails.first_key_value().unwrap();
    let member = member.clone();
    let wrong_id = records
        .registry
        .iter()
        .find(|(_, (registered, _))| registered != &member)
        .map(|(id, _)| id.clone())
        .expect("another registered member");
    assert_ne!(player_id, &wrong_id);
    snapshot.tails.get_mut(&member).unwrap().0 = wrong_id.into();
    artifacts::write_deliveries(output.path(), &records).expect("write malformed snapshot");
    let invalid = artifacts::replay(output.path()).expect("replay malformed snapshot");
    assert!(!invalid.valid);
    assert!(
        invalid.reasons.iter().any(|reason| matches!(reason,
            oracle::InvalidReason::InvalidSnapshotTails { first, .. }
            if matches!(first.mismatch, oracle::SnapshotTailMismatch::WrongPlayer { .. })
        )),
        "{:?}",
        invalid.reasons
    );
}

// ---------------------------------------------------------------------------
// Room-replacement cell over real sockets (issue #648): the C3 churn cell —
// whole rooms cycle into fresh generations while other rooms keep serving.
// ---------------------------------------------------------------------------

/// Half of the run's rooms are replaced per wave: every member disconnects
/// at the wave instant and rejoins, staggered, into the room's next
/// generation (a fresh room), while the other rooms keep serving. Every
/// stream must complete exactly once across the generations, the fresh
/// generations must be real rooms (new incarnations with snapshot tails),
/// and the artifacts must replay to the same summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
/// Require exact delivery, tracker continuity and replay through room replacement.
async fn a_room_replacement_cycles_whole_rooms_while_others_keep_serving() {
    let output = attempt_artifacts::AttemptDirectory::replacement();
    let mut config = scenario_config(Encoding::V3Json);
    config.output_dir = output.path().to_path_buf();
    config.rooms = 2;
    config.players_per_room = 2;
    config.warmup = Duration::from_millis(200);
    config.duration = Duration::from_millis(1_200);
    config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 50,
        start: Duration::from_millis(400),
        window: Duration::from_millis(200),
        interval: Duration::from_millis(500),
    };
    config.generator_lag_bound = Duration::from_millis(500);
    config.drain_grace = Duration::from_secs(2);

    let outcome = runner::run(config)
        .await
        .expect("replacement run completes");
    assert!(
        outcome.summary.valid,
        "the room replacement must deliver exactly once across generations: {:?}",
        outcome.summary.reasons
    );
    assert_eq!(
        outcome.summary.totals.unsent, 0,
        "the shifted schedule must still fire every send"
    );
    assert_eq!(outcome.summary.totals.outstanding, 0);
    for recipient in &outcome.summary.per_recipient {
        assert!(
            recipient.connected_through,
            "{}: every peer is seated again after its room's replacement",
            recipient.recipient
        );
        assert_eq!(recipient.missing, 0, "{}", recipient.recipient);
        assert_eq!(recipient.duplicates, 0, "{}", recipient.recipient);
        assert_eq!(
            recipient.misrouted, 0,
            "{}: no cross-room leakage",
            recipient.recipient
        );
    }

    // The replacement actually happened: two waves, one room each, every
    // victimization with its rejoin under a bumped incarnation epoch and a
    // fresh-room snapshot.
    let records = artifacts::read_records(output.path()).expect("read the run's event log");
    let disconnects = records
        .churn
        .iter()
        .filter(|event| event.phase == records::ChurnPhase::Disconnect)
        .count();
    let rejoined: Vec<_> = records
        .churn
        .iter()
        .filter(|event| event.phase == records::ChurnPhase::Rejoined)
        .collect();
    assert_eq!(disconnects, 4, "two waves replace one two-peer room each");
    assert_eq!(
        rejoined.len(),
        4,
        "every planned victimization rejoined: {:?}",
        records.churn
    );
    assert!(
        rejoined
            .iter()
            .all(|event| event.epoch.is_some_and(|epoch| epoch >= 2)),
        "a replacement rejoin bumps the incarnation epoch: {rejoined:?}"
    );
    assert!(
        rejoined
            .iter()
            .any(|event| event.epoch.is_some_and(|epoch| epoch >= 3)),
        "some room was replaced twice across the two waves, so its members \
         reached a third incarnation: {rejoined:?}"
    );

    let progress: serde_json::Value = serde_json::from_slice(
        &std::fs::read(output.path().join("peer-progress.json")).expect("peer lifecycle artifact"),
    )
    .expect("peer lifecycle JSON");
    assert_eq!(progress.as_object().expect("planned peers").len(), 4);
    for (name, row) in progress.as_object().expect("planned peers") {
        let incarnation = rejoined
            .iter()
            .filter(|event| event.recipient == *name)
            .filter_map(|event| event.epoch)
            .max()
            .unwrap_or(1);
        assert_eq!(row["incarnation"], incarnation);
        assert_eq!(row["clock"], "workload");
        assert_eq!(row["task_returned"], true);
        let polls = &row["polls"];
        let started = polls["started"].as_u64().expect("observed peer polls");
        assert!(started > 0, "{name}: workload must be observed");
        assert_eq!(polls["completed"], started);
        assert_eq!(polls["pending_returns"], started - 1);
        assert!(
            polls["last_finished_preparation_us"].as_u64().unwrap()
                >= polls["last_started_preparation_us"].as_u64().unwrap()
        );
        let last_send = records
            .sent
            .iter()
            .filter(|event| event.sender.as_str() == name)
            .max_by_key(|event| event.seq)
            .expect("every peer sends");
        assert_eq!(row["last_completed_send"]["seq"], last_send.seq);
        assert_eq!(row["last_completed_send"]["incarnation"], last_send.epoch);
        assert!(row["last_completed_send"]["at_us"].as_u64().unwrap() >= last_send.sent_us);

        if incarnation == 1 {
            assert_eq!(row["last_completed_stage"], "prepared");
            assert_eq!(row["last_completed_clock"], "preparation");
        }
    }

    let replayed = artifacts::replay(output.path()).expect("replay artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&outcome.summary).expect("serialize summary"),
        "replaying the artifacts must reproduce the outcome summary"
    );
}

/// #1352: the same full room-replacement run under the legacy five-second
/// margin and under the full reconnect budget. One room's peers are delayed
/// 8 s after the wave; the legacy run aborts before the rejoin with the
/// historical deadline shape, while the full-budget run completes with exact
/// delivery and replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn a_delayed_rejoin_reproduces_the_historical_deadline_shape_and_the_full_budget_recovers_it()
{
    let legacy_output = tempfile::tempdir().unwrap();
    let mut legacy_config = scenario_config(Encoding::V3Json);
    legacy_config.rooms = 2;
    legacy_config.players_per_room = 2;
    legacy_config.warmup = Duration::from_millis(100);
    legacy_config.duration = Duration::from_millis(200);
    legacy_config.send_rate_per_sender = 20.0;
    legacy_config.drain_grace = Duration::from_secs(2);
    legacy_config.generator_lag_bound = Duration::from_millis(500);
    legacy_config.churn = ChurnSchedule::RoomReplacement {
        fraction_percent: 50,
        start: Duration::from_millis(150),
        window: Duration::from_millis(50),
        interval: Duration::from_secs(60),
    };
    legacy_config.reconnect_delay = Some(Duration::from_secs(8));
    legacy_config.legacy_reconnect_deadline = true;
    legacy_config.output_dir = legacy_output.path().to_path_buf();

    let legacy = runner::run(legacy_config.clone())
        .await
        .expect("legacy run completes");
    assert!(!legacy.summary.valid, "{:?}", legacy.summary.reasons);
    assert!(
        legacy
            .summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::RunnerDeadlineExceeded { .. })),
        "the legacy margin must abort the delayed rejoin: {:?}",
        legacy.summary.reasons
    );
    assert!(
        legacy
            .summary
            .reasons
            .iter()
            .any(|reason| matches!(reason, oracle::InvalidReason::ChurnNotPerformed { .. })),
        "the legacy run must not record the delayed rejoin: {:?}",
        legacy.summary.reasons
    );
    let legacy_progress: serde_json::Value = serde_json::from_slice(
        &std::fs::read(legacy_output.path().join("peer-progress.json"))
            .expect("legacy peer lifecycle artifact"),
    )
    .expect("legacy peer lifecycle JSON");
    assert!(
        legacy_progress
            .as_object()
            .expect("legacy planned peers")
            .values()
            .any(|row| row["stage"] == "offline" || row["stage"] == "reconnecting"),
        "the aborted peers must be waiting to rejoin: {legacy_progress}"
    );

    let full_output = tempfile::tempdir().unwrap();
    let mut full_config = legacy_config;
    full_config.legacy_reconnect_deadline = false;
    full_config.output_dir = full_output.path().to_path_buf();
    let full = runner::run(full_config)
        .await
        .expect("full-budget run completes");
    assert!(full.summary.valid, "{:?}", full.summary.reasons);
    assert_eq!(full.summary.totals.unsent, 0);
    assert_eq!(full.summary.totals.outstanding, 0);
    for recipient in &full.summary.per_recipient {
        assert!(recipient.connected_through, "{}", recipient.recipient);
        assert_eq!(recipient.missing, 0, "{}", recipient.recipient);
        assert_eq!(recipient.duplicates, 0, "{}", recipient.recipient);
        assert_eq!(recipient.misrouted, 0, "{}", recipient.recipient);
    }
    let replayed = artifacts::replay(full_output.path()).expect("replay full-budget artifacts");
    assert_eq!(
        serde_json::to_value(&replayed).expect("serialize replay"),
        serde_json::to_value(&full.summary).expect("serialize summary"),
        "replaying the artifacts must reproduce the full-budget summary"
    );
}

// ---------------------------------------------------------------------------
// Concurrent-rejoin identity controls (deterministic, no server): snapshot
// attribution must resolve through the recorded registry — exactly, per
// PlayerId — and an omitted member's away window must be derived from send
// times, never guessed.
// ---------------------------------------------------------------------------

fn snapshot_churn_plan(peers: &[(&str, u64, u64)]) -> ChurnPlan {
    ChurnPlan {
        cycles: peers
            .iter()
            .map(
                |&(peer, disconnect_us, reconnect_us)| schedule::ChurnCycle {
                    peers: vec![peer.to_string()],
                    disconnect_us,
                    reconnects_us: BTreeMap::from([(peer.to_string(), reconnect_us)]),
                },
            )
            .collect(),
    }
}

/// A three-peer room: `r0p1` sends ledger 0..=3 (epoch 1, one send per
/// 100 ms); the viewer `r0p0` rejoins at 250 ms. The snapshot race omits
/// `r0p1` entirely even though it is seated and sending.
fn omitted_member_context() -> (Vec<SenderPlan>, Vec<(String, u32)>) {
    let mut config = scenario_config(Encoding::V3Json);
    config.players_per_room = 3;
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    let (plans, _) = build_run_shape(&config).expect("shape");
    let roster = vec![
        ("r0p0".to_string(), 0),
        ("r0p1".to_string(), 0),
        ("r0p2".to_string(), 0),
    ];
    (plans, roster)
}

/// The viewer's rejoin snapshot omits the seated, sending member: the
/// member's sends that completed at or before the rejoin instant floor its
/// stream, and everything after is owed and delivered. The run is valid —
/// no false head hole, no false stale-epoch misroute.
#[test]
fn a_member_omitted_from_the_rejoin_snapshot_is_floored_by_send_times() {
    let (mut plans, roster) = omitted_member_context();
    plans.retain(|plan| plan.name == "r0p1");
    let plan = &plans[0];
    let log = EventLog::new();
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 249_999,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 250_000,
        epoch: Some(2),
        tails: BTreeMap::new().into(),
    });
    let sent_name = ReceiptName::from(plan.name.as_str());
    for send in &plan.sends {
        log.push_sent(SentEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 150,
            sender: sent_name.clone(),
            room: plan.room,
            seq: send.seq,
            epoch: 1,
            intended_us: send.intended_us,
            sent_us: send.intended_us + 5,
            phase: send.phase,
            payload_digest: 0,
        });
        // The viewer's seat admits only the post-rejoin sends.
        let received = if send.intended_us + 5 > 250_000 {
            Some(("r0p0", send.intended_us + 8))
        } else {
            None
        };
        for (recipient, received_us) in [
            received.map(|(_, at)| ("r0p0", at)),
            Some(("r0p2", send.intended_us + 8)),
        ]
        .into_iter()
        .flatten()
        {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: recipient.to_string().into(),
                sender: plan.name.clone().into(),
                seq: send.seq,
                epoch: 1,
                server_seq: send.seq + 1,
                received_us,
                payload_digest: 0,
            });
        }
        // A frame whose recorded send time fell behind the rejoin instant
        // can still be fanned out after the seat and delivered (the
        // generator recorded its send before the recipient's task recorded
        // the join): a derived floor is bookkeeping, not a server
        // watermark, so its in-order arrival must not be a misroute (that
        // strictness belongs to snapshot tails alone).
        if send.seq == 1 {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: "r0p0".into(),
                sender: plan.name.clone().into(),
                seq: 1,
                epoch: 1,
                server_seq: 2,
                received_us: 305_000,
                payload_digest: 0,
            });
        }
    }
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p2".to_string(), ("r0p2".to_string(), 1)),
    ]));
    let records = log.take_records();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &snapshot_churn_plan(&[("r0p0", 249_999, 250_000)]),
        None,
    );
    assert!(
        summary.valid,
        "the two pre-rejoin sends are the derived away window; the two \
         post-rejoin sends delivered: {:?}",
        summary.reasons
    );
    let reader = summary
        .per_recipient
        .iter()
        .find(|outcome| outcome.recipient == "r0p0")
        .expect("recipient on roster");
    assert_eq!(reader.received.get("r0p1"), Some(&3));
    assert_eq!(reader.missing, 0);
    assert_eq!(
        reader.misrouted, 0,
        "a derived floor must not misroute a delivered frame"
    );

    // Forbidden: dropping the first post-rejoin delivery is a real hole at
    // exactly the derived floor boundary (server seq 3), proving the floor
    // is the send count at the rejoin instant — not zero, not "everything".
    let log = EventLog::new();
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 249_999,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 250_000,
        epoch: Some(2),
        tails: BTreeMap::new().into(),
    });
    let sent_name = ReceiptName::from(plan.name.as_str());
    for send in &plan.sends {
        log.push_sent(SentEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 150,
            sender: sent_name.clone(),
            room: plan.room,
            seq: send.seq,
            epoch: 1,
            intended_us: send.intended_us,
            sent_us: send.intended_us + 5,
            phase: send.phase,
            payload_digest: 0,
        });
        let received = if send.seq >= 3 {
            Some(("r0p0", send.intended_us + 8))
        } else {
            None
        };
        for (recipient, received_us) in [
            received.map(|(_, at)| ("r0p0", at)),
            Some(("r0p2", send.intended_us + 8)),
        ]
        .into_iter()
        .flatten()
        {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: recipient.to_string().into(),
                sender: plan.name.clone().into(),
                seq: send.seq,
                epoch: 1,
                server_seq: send.seq + 1,
                received_us,
                payload_digest: 0,
            });
        }
        // A frame whose recorded send time fell behind the rejoin instant
        // can still be fanned out after the seat and delivered (the
        // generator recorded its send before the recipient's task recorded
        // the join): a derived floor is bookkeeping, not a server
        // watermark, so its in-order arrival must not be a misroute (that
        // strictness belongs to snapshot tails alone).
        if send.seq == 1 {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: "r0p0".into(),
                sender: plan.name.clone().into(),
                seq: 1,
                epoch: 1,
                server_seq: 2,
                received_us: 305_000,
                payload_digest: 0,
            });
        }
    }
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p2".to_string(), ("r0p2".to_string(), 1)),
    ]));
    let records = log.take_records();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &snapshot_churn_plan(&[("r0p0", 249_999, 250_000)]),
        None,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::MissingDeliveries {
                count: 1,
                first: oracle::DeliveryKey {
                    recipient: "r0p0".to_string(),
                    sender: "r0p1".to_string(),
                    epoch: 1,
                    seq: 3,
                },
            }),
        "the hole at the floor boundary must be named, got {:?}",
        summary.reasons
    );
}

/// The rejoin snapshot names the member's SECOND-incarnation `PlayerId`;
/// the floor must land on that exact incarnation via the registry. A
/// registry that (wrongly) resolves the same id to incarnation 1 must flip
/// the run invalid — resolution is per id, never per name.
#[test]
fn a_snapshot_tail_resolves_to_the_exact_incarnation_of_its_player_id() {
    let (mut plans, roster) = omitted_member_context();
    plans.retain(|plan| plan.name == "r0p1");
    let plan = &plans[0];
    let log = EventLog::new();
    // The first write completes just after 100 ms, before disconnect at 125 ms.
    let disconnect_us = 125_000;
    // Incarnation 2 sends ledger 1..=3 (server 1..=3) after rejoin at 150 ms.
    log.push_churn(records::ChurnEvent {
        recipient: "r0p1".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: disconnect_us,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    log.push_churn(records::ChurnEvent {
        recipient: "r0p1".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 150_000,
        epoch: Some(2),
        tails: BTreeMap::new().into(),
    });
    // The viewer rejoins at 250 ms; its snapshot names r0p1 by the
    // second-incarnation id with tail 1 (one frame already accounted).
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Disconnect,
        at_us: 249_999,
        epoch: None,
        tails: BTreeMap::new().into(),
    });
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 250_000,
        epoch: Some(2),
        tails: BTreeMap::from([("r0p1".to_string(), ("id-r0p1-bump".to_string(), 1))]).into(),
    });
    let mut epoch_positions: BTreeMap<u32, u64> = BTreeMap::new();
    let sent_name = ReceiptName::from(plan.name.as_str());
    for send in &plan.sends {
        let epoch = u32::from(send.intended_us >= 150_000) + 1;
        let server_seq = {
            let next = *epoch_positions.get(&epoch).unwrap_or(&0) + 1;
            epoch_positions.insert(epoch, next);
            next
        };
        log.push_sent(SentEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 150,
            sender: sent_name.clone(),
            room: plan.room,
            seq: send.seq,
            epoch,
            intended_us: send.intended_us,
            sent_us: send.intended_us + 5,
            phase: send.phase,
            payload_digest: 0,
        });
        // r0p2 stayed seated through the storm: it receives every send.
        log.push_receipt(ReceiptEvent {
            application_bytes: 96,
            encoded_frame_body_bytes: 250,
            recipient: "r0p2".into(),
            sender: plan.name.clone().into(),
            seq: send.seq,
            epoch,
            server_seq,
            received_us: send.intended_us + 8,
            payload_digest: 0,
        });
        // The viewer's seat admits the second-incarnation sends fanned out
        // after it (server 2 and 3); server 1 is behind the snapshot tail.
        if epoch == 2 && server_seq >= 2 {
            log.push_receipt(ReceiptEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 250,
                recipient: "r0p0".into(),
                sender: plan.name.clone().into(),
                seq: send.seq,
                epoch: 2,
                server_seq,
                received_us: send.intended_us + 8,
                payload_digest: 0,
            });
        }
    }
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p1-bump".to_string(), ("r0p1".to_string(), 2)),
        ("id-r0p2".to_string(), ("r0p2".to_string(), 1)),
    ]));
    let records = log.take_records();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &snapshot_churn_plan(&[("r0p0", 249_999, 250_000), ("r0p1", disconnect_us, 150_000)]),
        None,
    );
    assert!(
        summary.valid,
        "the tail on the second id floors the second incarnation exactly: {:?}",
        summary.reasons
    );

    // Forbidden: a registry that resolves the same id to incarnation 1
    // (the pre-migration bug's guess) must flip the verdict — resolution
    // is per PlayerId, never per name.
    let mut records = records;
    records
        .registry
        .insert("id-r0p1-bump".to_string(), ("r0p1".to_string(), 1));
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &snapshot_churn_plan(&[("r0p0", 249_999, 250_000), ("r0p1", disconnect_us, 150_000)]),
        None,
    );
    assert!(
        !summary.valid,
        "a floor resolved to the wrong incarnation must leave the second incarnation owed"
    );
}

/// A rejoin snapshot may not name an id the run's registry never recorded:
/// the identity table is what replay resolves against, and its absence is
/// a loud runner bug.
#[test]
fn an_unresolvable_snapshot_identity_is_a_loud_fault() {
    let (plans, roster) = omitted_member_context();
    let log = EventLog::new();
    log.push_churn(records::ChurnEvent {
        recipient: "r0p0".to_string(),
        phase: records::ChurnPhase::Rejoined,
        at_us: 250_000,
        epoch: Some(2),
        tails: BTreeMap::from([("r0p1".to_string(), ("id-phantom".to_string(), 0))]).into(),
    });
    log.set_registry(BTreeMap::from([
        ("id-r0p0".to_string(), ("r0p0".to_string(), 1)),
        ("id-r0p0b".to_string(), ("r0p0".to_string(), 2)),
        ("id-r0p1".to_string(), ("r0p1".to_string(), 1)),
        ("id-r0p2".to_string(), ("r0p2".to_string(), 1)),
    ]));
    let records = log.take_records();
    let summary = oracle::summarize(
        &plans,
        &roster,
        &records,
        1_000,
        96,
        DeliveryClass::Reliable,
        &ChurnPlan::default(),
        None,
    );
    assert!(!summary.valid);
    assert!(
        summary
            .reasons
            .contains(&oracle::InvalidReason::UnresolvedSenderIdentity {
                player_id: "id-phantom".to_string(),
            }),
        "the phantom id must be named, got {:?}",
        summary.reasons
    );
}

// ---------------------------------------------------------------------------
// Shared test scaffolding.
// ---------------------------------------------------------------------------

/// The small scenario config: one room, four clients, 96-byte payloads at 20
/// messages per sender-second, 200 ms warm-up, 1.2 s measurement.
fn scenario_config(encoding: Encoding) -> RunConfig {
    RunConfig {
        endpoint: None,
        external_host_evidence: None,
        seed: 1,
        rooms: 1,
        players_per_room: 4,
        encoding,
        payload_bytes: 96,
        payload_shape: config::PayloadShape::Padding,
        payload_model: None,
        payload_corpus: None,
        game_data_codec: None,
        game_data_batch: None,
        send_rate_per_sender: 20.0,
        send_alignment: config::SendAlignment::Jittered,
        delivery_class: DeliveryClass::Reliable,
        experiment: None,
        warmup: Duration::from_millis(200),
        duration: Duration::from_millis(1_200),
        churn: ChurnSchedule::None,
        output_dir: PathBuf::from("."),
        generator_lag_bound: Duration::from_millis(250),
        drain_grace: Duration::from_millis(1_500),
        sample_interval: Duration::from_millis(250),
        receipt_timings: false,
        planned_record_budget: config::default_planned_record_budget(),
        sender_payload_budget_bytes: config::default_sender_payload_budget_bytes(),
        raw_event_budget_bytes: config::default_raw_event_budget_bytes(),
        server_overlay: RunConfig::server_overlay_for(encoding, None),
        pause_sends: None,
        pause_reads: None,
        latest_keys_per_sender: 1,
        stall_senders: None,
        slow_reader: false,
        kill_server_after: None,
        room_code_prefix: None,
        reconnect_delay: None,
        legacy_reconnect_deadline: false,
        prepare_rooms: config::default_prepare_rooms(),
        source_addrs: Vec::new(),
        tls_ca_file: None,
    }
}

/// Live wire and artifact contract tests are functional checks on shared CI
/// hosts, not capacity acceptance cells. Keep their workload and all delivery
/// oracles, but give their generator the same two-second budget used by the
/// bounded-pause control. The manifest records this budget and replay enforces
/// it. The C2 acceptance cell and standalone runner keep their 250 ms bound.
fn wire_correctness_config(encoding: Encoding) -> RunConfig {
    RunConfig {
        generator_lag_bound: Duration::from_secs(2),
        ..scenario_config(encoding)
    }
}

/// Plans, roster, and complete event records for one small deterministic
/// workload — the baseline every oracle negative control mutates.
struct UnitContext {
    plans: Vec<SenderPlan>,
    roster: Vec<(String, u32)>,
    delivery_class: DeliveryClass,
    experiment: Option<Experiment>,
}

#[test]
fn unannounced_send_epochs_cannot_hide_delivery_obligations() {
    let context = unit_context();
    for epoch in [0, 2, u32::MAX] {
        for delivered in [false, true] {
            let mut records = complete_records(&context.plans);
            for sent in &mut records.sent {
                sent.epoch = epoch;
            }
            if delivered {
                for receipt in &mut records.receipts {
                    receipt.epoch = epoch;
                }
            } else {
                records.receipts.clear();
            }
            let summary = oracle::summarize(
                &context.plans,
                &context.roster,
                &records,
                1000,
                96,
                DeliveryClass::Reliable,
                &ChurnPlan::default(),
                None,
            );
            assert!(!summary.valid, "epoch={epoch}, delivered={delivered}");
            assert!(
                summary
                    .reasons
                    .contains(&oracle::InvalidReason::InvalidScheduledSends {
                        count: 16,
                        first: oracle::ScheduledSendViolation {
                            sender: "r0p0".into(),
                            seq: 0,
                            mismatch: oracle::SendPlanMismatch::UnannouncedEpoch { epoch },
                        },
                    }),
                "{:?}",
                summary.reasons
            );
            assert_eq!(summary.totals.unsent, 16);
            assert_eq!(summary.totals.sent, 16);
        }
    }
}

#[test]
/// Reject altered send plans while preserving exact violation counts and replay results.
fn send_plan_corruption_cannot_be_valid_capacity_evidence() {
    use oracle::SendPlanMismatch;
    for (mutation, mismatch, count, unsent) in [
        ("room", SendPlanMismatch::Room, 1, 1),
        ("phase", SendPlanMismatch::Phase, 1, 1),
        ("intended_time", SendPlanMismatch::IntendedTime, 1, 1),
        ("sequence", SendPlanMismatch::UnscheduledSequence, 4, 4),
        ("duplicate", SendPlanMismatch::Duplicate, 1, 1),
        ("unknown_sender", SendPlanMismatch::UnknownSender, 1, 1),
        ("cross_epoch_duplicate", SendPlanMismatch::Duplicate, 1, 1),
    ] {
        let context = unit_context();
        let mut records = complete_records(&context.plans);
        let sender = records.sent[0].sender.clone();
        match mutation {
            "room" => records.sent[0].room += 1,
            "phase" => records.sent[0].phase = schedule::Phase::Warmup,
            "intended_time" => records.sent[0].intended_us += 1,
            "unknown_sender" => records.sent[0].sender = "absent".into(),
            "sequence" => {
                for sent in &mut records.sent {
                    if sent.sender == sender {
                        sent.seq += 100;
                    }
                }
                for receipt in &mut records.receipts {
                    if receipt.sender == sender {
                        receipt.seq += 100;
                    }
                }
            }
            "duplicate" | "cross_epoch_duplicate" => {
                records.sent[1].seq = records.sent[0].seq;
                records.sent[1].intended_us = records.sent[0].intended_us;
                if mutation == "cross_epoch_duplicate" {
                    records.sent[1].epoch = 2;
                    records.churn.push(records::ChurnEvent {
                        recipient: sender.to_string(),
                        phase: records::ChurnPhase::Rejoined,
                        at_us: 0,
                        epoch: Some(2),
                        tails: BTreeMap::new().into(),
                    });
                }
                for receipt in &mut records.receipts {
                    if receipt.sender == sender && receipt.server_seq == 2 {
                        receipt.seq = 0;
                    }
                }
            }
            _ => unreachable!(),
        }
        let expected = oracle::InvalidReason::InvalidScheduledSends {
            count,
            first: oracle::ScheduledSendViolation {
                sender: if mutation == "unknown_sender" {
                    "absent".to_string()
                } else {
                    sender.to_string()
                },
                seq: if mutation == "sequence" { 100 } else { 0 },
                mismatch,
            },
        };
        let raw_sent_count = config::count_u64(records.sent.len());
        let mut baseline = None;
        for reverse in [false, true] {
            if reverse {
                records.sent.reverse();
            }
            let output = tempfile::tempdir().expect("send ledger artifacts");
            artifacts::write_deliveries(output.path(), &records).expect("write raw ledger");
            let replayed = artifacts::read_records(output.path()).expect("read raw ledger");
            for evidence in [&records, &replayed] {
                let summary = oracle::summarize(
                    &context.plans,
                    &context.roster,
                    evidence,
                    1_000_000,
                    96,
                    DeliveryClass::Reliable,
                    &ChurnPlan::default(),
                    None,
                );
                assert!(!summary.valid, "{mutation}");
                assert!(
                    summary.reasons.contains(&expected),
                    "{mutation}: {:?}",
                    summary.reasons
                );
                assert_eq!(summary.totals.sent, raw_sent_count, "{mutation}");
                assert_eq!(summary.totals.unsent, unsent, "{mutation}");
                assert!(summary
                    .reasons
                    .contains(&oracle::InvalidReason::UnsentWork { count: unsent }));
                let value = serde_json::to_value(summary).expect("summary JSON");
                if let Some(baseline) = &baseline {
                    assert_eq!(&value, baseline, "{mutation}");
                } else {
                    baseline = Some(value);
                }
            }
        }
    }
}

fn unit_context() -> UnitContext {
    unit_context_with_class(DeliveryClass::Reliable)
}

fn unit_context_with_class(delivery_class: DeliveryClass) -> UnitContext {
    let mut config = scenario_config(Encoding::V2Json);
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    config.delivery_class = delivery_class;
    let (plans, _churn) = build_run_shape(&config).expect("unit shape");
    let roster = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect();
    UnitContext {
        plans,
        roster,
        delivery_class,
        experiment: None,
    }
}

/// The unsupported-format experiment's unit baseline: one room of four v3
/// peers, peer 0 the opaque sender.
fn unit_context_with_experiment() -> UnitContext {
    let mut config = scenario_config(Encoding::V3Json);
    config.warmup = Duration::ZERO;
    config.duration = Duration::from_millis(400);
    config.send_rate_per_sender = 10.0;
    config.experiment = Some(Experiment::UnsupportedFormat);
    let (plans, _churn) = build_run_shape(&config).expect("unit shape");
    let roster = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect();
    UnitContext {
        plans,
        roster,
        delivery_class: config.delivery_class,
        experiment: config.experiment,
    }
}

/// The complete, valid event set for `plans`: every scheduled send emitted
/// 5 µs late, delivered to every co-room peer 3 µs later, in order.
fn complete_records(plans: &[SenderPlan]) -> RunRecords {
    complete_records_into(plans, EventLog::new())
}

fn complete_records_into(plans: &[SenderPlan], log: EventLog) -> RunRecords {
    for plan in plans {
        let sent_name = ReceiptName::from(plan.name.as_str());
        for send in &plan.sends {
            log.push_sent(SentEvent {
                application_bytes: 96,
                encoded_frame_body_bytes: 150,
                sender: sent_name.clone(),
                room: plan.room,
                seq: send.seq,
                epoch: 1,
                intended_us: send.intended_us,
                sent_us: send.intended_us + 5,
                phase: send.phase,
                payload_digest: 0,
            });
        }
    }
    let receipt_names: Vec<ReceiptName> =
        plans.iter().map(|plan| plan.name.as_str().into()).collect();
    for (plan, recipient_name) in plans.iter().zip(&receipt_names) {
        for (other, sender_name) in plans.iter().zip(&receipt_names) {
            if other.room != plan.room || other.name == plan.name {
                continue;
            }
            for send in &other.sends {
                log.push_receipt(ReceiptEvent {
                    application_bytes: 96,
                    encoded_frame_body_bytes: 250,
                    recipient: recipient_name.clone(),
                    sender: sender_name.clone(),
                    seq: send.seq,
                    epoch: 1,
                    server_seq: send.seq + 1,
                    received_us: send.intended_us + 8,
                    payload_digest: 0,
                });
            }
        }
    }
    log.take_records()
}

fn drop_receipt(records: &mut RunRecords, recipient: &str, sender: &str, seq: u64) {
    let index = records
        .receipts
        .iter()
        .position(|receipt| {
            receipt.recipient == recipient && receipt.sender == sender && receipt.seq == seq
        })
        .expect("receipt to drop exists");
    records.receipts.remove(index);
}

/// Isolated schedule-memory experiment; invoke in a fresh process per size.
#[test]
#[ignore = "generator schedule memory experiment; run explicitly"]
fn generator_schedule_memory_profile() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = std::env::var("CAPACITY_SCHEDULE_PROFILE_ROOMS")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .expect("profile rooms");
    config.players_per_room = 16;
    config.send_rate_per_sender = 60.0;
    config.warmup = Duration::from_secs(120);
    config.duration = Duration::from_secs(
        std::env::var("CAPACITY_SCHEDULE_PROFILE_SECONDS")
            .expect("profile seconds")
            .parse()
            .expect("seconds integer"),
    );
    let (plans, churn) = build_run_shape(&config).expect("profile schedule");
    let sample_only = std::env::var_os("CAPACITY_SCHEDULE_PROFILE_SAMPLE_ONLY").is_some();
    let mut checksum = 0_u64;
    let mut scheduled = 0_u64;
    let mut samples = Vec::new();
    for plan in &plans {
        scheduled += u64::try_from(plan.sends.len()).expect("count");
        if !sample_only {
            for send in plan.sends.iter() {
                checksum = checksum
                    .rotate_left(7)
                    .wrapping_add(send.seq)
                    .wrapping_add(send.intended_us)
                    .wrapping_add(u64::from(send.phase == schedule::Phase::Measured));
            }
        }
        for index in [
            0,
            usize::try_from(config.warmup_sends_per_sender()).expect("warmup count") - 1,
            usize::try_from(config.warmup_sends_per_sender()).expect("warmup count"),
            plan.sends.len() - 1,
        ] {
            let send = plan.sends.get(index).expect("sample slot");
            samples.push(serde_json::json!({"sender":plan.name,"send":send}));
        }
    }
    println!(
        "SCHEDULE_MEMORY {}",
        serde_json::json!({"rooms":config.rooms,
        "players":config.players_per_room,"seconds":config.duration.as_secs(),
        "warmup_seconds":config.warmup.as_secs(),"scheduled":scheduled,
        "checksum":checksum,"sample_only":sample_only,"samples":samples,
        "churn_cycles":churn.cycles.len()})
    );
    std::hint::black_box(&plans);
}

#[test]
fn partitioned_capacity_shape_fits_one_room_at_a_time() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 1;
    let one_room = config.validate_raw_event_budget().unwrap();
    config.rooms = 2;
    config.raw_event_budget_bytes = one_room;
    assert!(config.validate_raw_event_budget().is_err());
    assert_eq!(config.validate_partitioned_room_budget().unwrap(), one_room);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn room_spool_live_capture_preserves_reliable_replay() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = wire_correctness_config(Encoding::V3Json);
    config.raw_event_budget_bytes = config.validate_raw_event_budget().unwrap();
    config.rooms = 2;
    assert!(config.validate_raw_event_budget().is_err());
    config.output_dir = temp.path().to_path_buf();
    let outcome = runner::run_with_capture(config, Some(1024 * 1024))
        .await
        .unwrap();
    assert!(outcome.summary.valid, "{:?}", outcome.summary.reasons);
    assert!(outcome.output_dir.join("rooms/rooms.json").is_file());
    let replay = artifacts::replay(&outcome.output_dir).unwrap();
    let manifest = artifacts::read_manifest(&outcome.output_dir).unwrap();
    assert_eq!(manifest.build.runtime_workers, Some(4));
    let (plans, churn) = build_run_shape(&manifest.config).unwrap();
    let roster = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect::<Vec<_>>();
    let mut reference = artifacts::read_records(&outcome.output_dir).unwrap();
    assert!(reference.sent.is_empty() && reference.receipts.is_empty());
    room_spool::RoomReplay::open(&outcome.output_dir.join("rooms"), 2)
        .unwrap()
        .restore_hot_records(&mut reference, 32_000, u64::MAX)
        .unwrap();
    let mut expected = oracle::summarize(
        &plans,
        &roster,
        &reference,
        2_000_000,
        96,
        DeliveryClass::Reliable,
        &churn,
        None,
    );
    expected.server_resources =
        artifacts::server_resources(&artifacts::read_intervals(&outcome.output_dir).unwrap());
    assert!(expected.server_resources.is_some());
    assert_eq!(
        serde_json::to_value(&outcome.summary).unwrap(),
        serde_json::to_value(expected).unwrap(),
    );
    assert_eq!(
        serde_json::to_value(outcome.summary).unwrap(),
        serde_json::to_value(replay).unwrap(),
    );
    let buckets = |histogram: &hdrhistogram::Histogram<u64>| {
        histogram
            .iter_recorded()
            .map(|bucket| (bucket.value_iterated_to(), bucket.count_at_value()))
            .collect::<Vec<_>>()
    };
    let expected_histogram =
        oracle::latency_histogram(oracle::latency_pairs(&reference).map(|(_, latency)| latency));
    let mut artifact =
        std::fs::File::open(outcome.output_dir.join(artifacts::HISTOGRAM_FILE)).unwrap();
    let actual_histogram = hdrhistogram::serialization::Deserializer::new()
        .deserialize(&mut artifact)
        .unwrap();
    assert_eq!(buckets(&actual_histogram), buckets(&expected_histogram));
    let shards =
        ["rooms/000.msgpack", "rooms/001.msgpack"].map(|name| outcome.output_dir.join(name));
    let contents = shards.each_ref().map(|path| std::fs::read(path).unwrap());
    let first = contents
        .each_ref()
        .map(|bytes| u64::from_le_bytes(bytes[2..10].try_into().unwrap()));
    let later = usize::from(first[1] > first[0]);
    let mut damaged = contents[later].clone();
    damaged[2..10].copy_from_slice(&first[1 - later].to_le_bytes());
    std::fs::write(&shards[later], damaged).unwrap();
    assert!(artifacts::replay(&outcome.output_dir)
        .unwrap_err()
        .contains("repeats ordinal"));
    std::fs::write(&shards[later], &contents[later]).unwrap();
    std::fs::remove_file(outcome.output_dir.join("rooms/001.msgpack")).unwrap();
    assert!(artifacts::replay(&outcome.output_dir)
        .unwrap_err()
        .contains("read room 1 spool"));
}

#[tokio::test]
async fn room_spool_preflight_refuses_disk_budget_before_connecting() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("refused");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut config = scenario_config(Encoding::V3Json);
    config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
    config.output_dir.clone_from(&output);
    let error = runner::run_with_capture(config, Some(1)).await.unwrap_err();
    assert!(error.contains("full offered workload"), "{error}");
    assert!(!output.exists());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn room_spool_disk_floor_preserves_the_full_999_room_shape() {
    let mut config = scenario_config(Encoding::V3Json);
    config.rooms = 999;
    config.players_per_room = 16;
    config.send_rate_per_sender = 60.0;
    config.warmup = Duration::from_secs(120);
    config.duration = Duration::from_secs(600);
    config.planned_record_budget = u64::MAX;
    assert_eq!(
        config.validate_planned_record_budget().unwrap(),
        11_048_652_288
    );
    let floor = room_spool::planned_disk_floor(&config).unwrap();
    println!("999-room spool floor: {floor} bytes");
    assert!(floor > 160_000_000_000);
    let error = room_spool::preflight(&config, 160_000_000_000).unwrap_err();
    assert!(error.contains(&format!("at least {floor} spool bytes")));
}

/// Verify a saved run in a fresh process, including its exact summary.
#[test]
#[ignore = "standalone replay of a saved capacity run"]
fn a_standalone_capacity_replay_matches_the_saved_summary() {
    let output = std::env::var_os("CAPACITY_RUNNER_OUTPUT_DIR")
        .map(PathBuf::from)
        .expect("set CAPACITY_RUNNER_OUTPUT_DIR to a saved run");
    let expected: serde_json::Value =
        serde_json::from_reader(std::fs::File::open(output.join(artifacts::SUMMARY_FILE)).unwrap())
            .unwrap();
    let summary = artifacts::replay(&output).expect("replay completes");
    assert_eq!(serde_json::to_value(summary).unwrap(), expected);
}
