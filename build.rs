use std::path::Path;

const REPOSITORY_ONLY_TEST_MODULES: [&str; 100] = [
    "src/auth/middleware_tests.rs",
    "src/auth/rate_limiter_tests.rs",
    "src/cli_tests.rs",
    "src/config/ice_url_tests.rs",
    "src/config/loader_tests.rs",
    "src/config/logging_tests.rs",
    "src/config/mod_tests.rs",
    "src/config/protocol_tests.rs",
    "src/config/security_tests.rs",
    "src/config/session_tests.rs",
    "src/config/turn_tests.rs",
    "src/config/types_tests.rs",
    "src/config/validation_tests.rs",
    "src/config/websocket_tests.rs",
    "src/connect_token_reload_tests.rs",
    "src/coordination/coordination_tests.rs",
    "src/coordination/lite_watch_tests.rs",
    "src/coordination/outbound_queue_tests.rs",
    "src/coordination/room_authority_transfer_tests.rs",
    "src/coordination/room_coordinator_tests.rs",
    "src/coordination/room_ready_commit_tests.rs",
    "src/coordination/room_signal_tests.rs",
    "src/database/database_tests.rs",
    "src/database/member_mutation_tests.rs",
    "src/database/room_code_tests.rs",
    "src/deadline_tests.rs",
    "src/distributed_tests.rs",
    "src/logging_tests.rs",
    "src/metrics_tests.rs",
    "src/protocol/binary_tests.rs",
    "src/protocol/compact_tests.rs",
    "src/protocol/delivery_tests.rs",
    "src/protocol/error_codes_tests.rs",
    "src/protocol/protocol_tests.rs",
    "src/protocol/raw_relay_tests.rs",
    "src/protocol/relay_value_tests.rs",
    "src/protocol/room_state_tests.rs",
    "src/protocol/types_tests.rs",
    "src/protocol/validation_tests.rs",
    "src/protocol_core_tests.rs",
    "src/rate_limit_tests.rs",
    "src/reconnection_tests.rs",
    "src/retry_tests.rs",
    "src/security/connect_token_tests.rs",
    "src/security/constant_time_eq_tests.rs",
    "src/security/crypto_tests.rs",
    "src/security/lean_tls_tests.rs",
    "src/security/origin_gate_tests.rs",
    "src/security/origin_tests.rs",
    "src/security/response_headers_tests.rs",
    "src/security/tls_tests.rs",
    "src/security/turn_credentials_tests.rs",
    "src/serve_stack_parity_tests.rs",
    "src/server/app_admission_tests.rs",
    "src/server/authority_tests.rs",
    "src/server/connect_token_tests.rs",
    "src/server/connection_manager_tests.rs",
    "src/server/constructor_validation_tests.rs",
    "src/server/dashboard_cache_tests.rs",
    "src/server/duration_conversion_tests.rs",
    "src/server/game_data_tests.rs",
    "src/server/heartbeat_tests.rs",
    "src/server/maintenance_admission_tests.rs",
    "src/server/maintenance_workers_tests.rs",
    "src/server/message_coordinator_tests.rs",
    "src/server/message_router_tests.rs",
    "src/server/moderation_tests.rs",
    "src/server/ready_state_tests.rs",
    "src/server/reconnection_replay_tests.rs",
    "src/server/relay_policy_tests.rs",
    "src/server/relay_projection_cache_tests.rs",
    "src/server/room_service_tests.rs",
    "src/server/session_policy_tests.rs",
    "src/server/shutdown_tests.rs",
    "src/server/signaling_json_length_tests.rs",
    "src/server/signaling_tests.rs",
    "src/server/spectator_service_tests.rs",
    "src/session_admission_tests.rs",
    "src/session_capability_tests.rs",
    "src/session_member_tests.rs",
    "src/session_records_tests.rs",
    "src/shutdown_drain_tests.rs",
    "src/trace_validation_tests.rs",
    "src/wall_time_tests.rs",
    "src/websocket/batching_tests.rs",
    "src/websocket/connection_tests.rs",
    "src/websocket/core_home_tests.rs",
    "src/websocket/core_rooms_tests.rs",
    "src/websocket/core_threads_tests.rs",
    "src/websocket/handler_tests.rs",
    "src/websocket/metrics_tests.rs",
    "src/websocket/mod_tests.rs",
    "src/websocket/prometheus_tests.rs",
    "src/websocket/reconnect_partial_write_tests.rs",
    "src/websocket/reconnect_tls_write_tests.rs",
    "src/websocket/routes_tests.rs",
    "src/websocket/sending_tests.rs",
    "src/websocket/socket_io_tests.rs",
    "src/websocket/token_binding_tests.rs",
    "src/websocket/upgrade_rejection_log_tests.rs",
];

fn main() {
    println!("cargo::rustc-check-cfg=cfg(signal_fish_repository_tests)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=SIGNAL_FISH_CARGO_CHEF_SKELETON");

    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        eprintln!("Cargo did not provide CARGO_MANIFEST_DIR to the build script");
        std::process::exit(1);
    };
    let manifest_dir = Path::new(&manifest_dir);
    let package_markers = ["Cargo.toml.orig", ".cargo_vcs_info.json"];
    let present_package_markers = package_markers
        .iter()
        .filter(|path| {
            let exists = manifest_dir.join(path).is_file();
            if exists {
                println!("cargo::rerun-if-changed={path}");
            }
            exists
        })
        .count();
    let generated_package = present_package_markers == package_markers.len();
    let cargo_chef_skeleton = std::env::var_os("SIGNAL_FISH_CARGO_CHEF_SKELETON")
        .is_some_and(|value| value == "1")
        && std::env::var_os("CARGO_PKG_VERSION").is_some_and(|value| value == "0.0.1");
    let present = REPOSITORY_ONLY_TEST_MODULES
        .iter()
        .filter(|path| {
            let exists = manifest_dir.join(path).is_file();
            if exists {
                println!("cargo::rerun-if-changed={path}");
            }
            exists
        })
        .count();

    match (present, generated_package, cargo_chef_skeleton) {
        (0, true, _) | (0, false, true) => {}
        (present, false, false) if present == REPOSITORY_ONLY_TEST_MODULES.len() => {
            println!("cargo::rustc-cfg=signal_fish_repository_tests");
        }
        (0, false, false) => {
            eprintln!("repository-only test modules are missing outside a Cargo-generated package");
            std::process::exit(1);
        }
        (present, _, _) => {
            eprintln!(
                "repository-only test modules must be either all present or all omitted; \
                 found {present} of {}",
                REPOSITORY_ONLY_TEST_MODULES.len()
            );
            std::process::exit(1);
        }
    }
}
