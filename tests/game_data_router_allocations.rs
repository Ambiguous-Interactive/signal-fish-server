//! Deterministic allocation contract for text routing through the message router.

mod allocation_harness;
mod test_helpers;

use signal_fish_server::config::ProtocolConfig;
use signal_fish_server::protocol::{ClientMessage, ServerMessage};
use signal_fish_server::server::{EnhancedGameServer, ServerConfig};
use stats_alloc::{Region, Stats, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::alloc::System;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::{runtime::Runtime, time::timeout};
use uuid::Uuid;

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const PLAYER: Uuid = Uuid::from_u128(1);

struct Fixture {
    runtime: Runtime,
    server: Arc<EnhancedGameServer>,
    receiver: mpsc::Receiver<Arc<ServerMessage>>,
    oversized: serde_json::Value,
}

fn prepare_fixture() -> Fixture {
    prepare_fixture_with_config(test_helpers::test_server_config())
}

fn prepare_fixture_with_config(config: ServerConfig) -> Fixture {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread allocation runtime");
    let (server, receiver) = runtime.block_on(async {
        allocation_harness::warm_current_thread_runtime().await;
        let server =
            test_helpers::create_test_server_with_config(config, ProtocolConfig::default()).await;
        prepare_server_with(server).await
    });
    Fixture {
        runtime,
        server,
        receiver,
        oversized: serde_json::json!({"d": "x".repeat(70_000)}),
    }
}

async fn prepare_server_with(
    server: Arc<EnhancedGameServer>,
) -> (Arc<EnhancedGameServer>, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, mut receiver) = mpsc::channel(16);
    server.connect_client(PLAYER, sender).await;
    server
        .handle_join_room(
            &PLAYER,
            "router-profile".into(),
            Some("RPROF1".into()),
            "Host".into(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    loop {
        match receiver.try_recv() {
            Ok(message) => assert!(
                matches!(
                    message.as_ref(),
                    ServerMessage::RoomJoined(_)
                        | ServerMessage::PlayerJoined { .. }
                        | ServerMessage::LobbyStateChanged { .. }
                ),
                "unexpected join setup message: {message:?}"
            ),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("join setup channel closed unexpectedly")
            }
        }
    }
    // Warm the first accepted frame: lazy runtime, lifecycle, room, and
    // database locks initialize before the measured steady-state frame.
    server
        .handle_client_message(
            &PLAYER,
            ClientMessage::GameData {
                data: serde_json::json!({"d": 1}),
                class: None,
                key: None,
            },
        )
        .await;
    // Warm one refused frame too. On macOS, Rust 1.94 initializes a std mutex
    // with a lazy 64-byte native allocation on first lock (#1350, #2185). The
    // reply charge initializes the connection's reply gate, and the ordered
    // refusal awaits the close waiter list. Both are per-connection first-use
    // costs, not per-frame allocations, so initialize them before measuring.
    server
        .handle_client_message(
            &PLAYER,
            ClientMessage::Reconnect {
                player_id: PLAYER,
                room_id: Uuid::from_u128(0xfeed),
                auth_token: "warm".to_string(),
            },
        )
        .await;
    match receiver.try_recv() {
        Ok(message) => assert!(
            matches!(
                message.as_ref(),
                ServerMessage::Error {
                    error_code: Some(signal_fish_server::protocol::ErrorCode::ReconnectionFailed),
                    ..
                }
            ),
            "unexpected refusal warm-up message: {message:?}"
        ),
        other => panic!("refusal warm-up did not deliver an error: {other:?}"),
    }
    (server, receiver)
}

fn measure_accepted(fixture: &mut Fixture) -> Stats {
    let payload = serde_json::json!({"d": 2});
    let region = Region::new(ALLOCATOR);
    fixture.runtime.block_on(async {
        fixture
            .server
            .handle_client_message(
                &PLAYER,
                ClientMessage::GameData {
                    data: payload,
                    class: None,
                    key: None,
                },
            )
            .await;
    });
    region.change()
}

fn measure_refused(fixture: &mut Fixture) -> Stats {
    let oversized = fixture.oversized.clone();
    let region = Region::new(ALLOCATOR);
    fixture.runtime.block_on(async {
        fixture
            .server
            .handle_client_message(
                &PLAYER,
                ClientMessage::GameData {
                    data: oversized,
                    class: None,
                    key: None,
                },
            )
            .await;
    });
    let stats = region.change();
    let response = fixture
        .runtime
        .block_on(async {
            timeout(std::time::Duration::from_secs(1), fixture.receiver.recv()).await
        })
        .expect("refusal arrives")
        .expect("channel remains open");
    assert!(matches!(
        response.as_ref(),
        ServerMessage::Error {
            error_code: Some(signal_fish_server::protocol::ErrorCode::MessageTooLarge),
            ..
        }
    ));
    stats
}

/// Baseline on 927bd1b9: 3 allocation operations and 320 bytes. The
/// trace-validation feature records one extra trace allocation.
#[cfg(not(feature = "trace-validation"))]
const ACCEPTED_ALLOCATION_OPERATIONS: usize = 3;
#[cfg(not(feature = "trace-validation"))]
const ACCEPTED_ALLOCATED_BYTES: usize = 320;
#[cfg(feature = "trace-validation")]
const ACCEPTED_ALLOCATION_OPERATIONS: usize = 4;
#[cfg(feature = "trace-validation")]
const ACCEPTED_ALLOCATED_BYTES: usize = 2_384;
/// Baseline after #2176: 4 allocation operations and 1,414 bytes. The
/// pre-fix liveness refresh added two operations and 168 bytes.
#[cfg(not(feature = "trace-validation"))]
const REFUSED_ALLOCATION_OPERATIONS: usize = 4;
#[cfg(not(feature = "trace-validation"))]
const REFUSED_ALLOCATED_BYTES: usize = 1_414;
#[cfg(feature = "trace-validation")]
const REFUSED_ALLOCATION_OPERATIONS: usize = 5;
#[cfg(feature = "trace-validation")]
const REFUSED_ALLOCATED_BYTES: usize = 3_478;

fn accepted_router_frame_parity() {
    let mut fixture = prepare_fixture();
    let first = measure_accepted(&mut fixture);
    println!("ACCEPTED_ROUTER_FRAME {first:?}");
    assert_eq!(
        first.reallocations, 0,
        "accepted frame reallocated: {first:?}"
    );
    assert!(
        first.allocations <= ACCEPTED_ALLOCATION_OPERATIONS,
        "accepted frame grew allocation operations: {first:?}"
    );
    assert!(
        first.bytes_allocated <= ACCEPTED_ALLOCATED_BYTES,
        "accepted frame grew allocated bytes: {first:?}"
    );
    for repeat in 1..5 {
        let observed = measure_accepted(&mut fixture);
        assert_eq!(observed, first, "accepted frame allocation drift {repeat}");
    }
}

fn refused_router_frame_parity() {
    let mut fixture = prepare_fixture();
    let first = measure_refused(&mut fixture);
    println!("REFUSED_ROUTER_FRAME {first:?}");
    assert_eq!(
        first.reallocations, 0,
        "refused frame reallocated: {first:?}"
    );
    assert!(
        first.allocations <= REFUSED_ALLOCATION_OPERATIONS,
        "refused frame grew allocation operations: {first:?}"
    );
    assert!(
        first.bytes_allocated <= REFUSED_ALLOCATED_BYTES,
        "refused frame grew allocated bytes: {first:?}"
    );
    for repeat in 1..5 {
        let observed = measure_refused(&mut fixture);
        assert_eq!(observed, first, "refused frame allocation drift {repeat}");
    }
}

fn prepare_liveness_fixture() -> Fixture {
    prepare_fixture_with_config(ServerConfig {
        heartbeat_throttle: std::time::Duration::ZERO,
        ..test_helpers::test_server_config()
    })
}

fn measure_accepted_ping(fixture: &mut Fixture) -> Stats {
    let region = Region::new(ALLOCATOR);
    fixture.runtime.block_on(async {
        fixture
            .server
            .handle_client_message(&PLAYER, ClientMessage::Ping)
            .await;
    });
    let stats = region.change();
    let response = fixture
        .runtime
        .block_on(async {
            timeout(std::time::Duration::from_secs(1), fixture.receiver.recv()).await
        })
        .expect("Pong arrives")
        .expect("channel remains open");
    assert!(matches!(response.as_ref(), ServerMessage::Pong));
    stats
}

fn measure_refused_reconnect(fixture: &mut Fixture) -> Stats {
    let region = Region::new(ALLOCATOR);
    fixture.runtime.block_on(async {
        fixture
            .server
            .handle_client_message(
                &PLAYER,
                ClientMessage::Reconnect {
                    player_id: PLAYER,
                    room_id: Uuid::from_u128(0xfeed),
                    auth_token: "token".to_string(),
                },
            )
            .await;
    });
    let stats = region.change();
    let response = fixture
        .runtime
        .block_on(async {
            timeout(std::time::Duration::from_secs(1), fixture.receiver.recv()).await
        })
        .expect("refusal arrives")
        .expect("channel remains open");
    assert!(matches!(
        response.as_ref(),
        ServerMessage::Error {
            error_code: Some(signal_fish_server::protocol::ErrorCode::ReconnectionFailed),
            ..
        }
    ));
    stats
}

/// Baseline on bc02a859: 5 allocation operations and 1,088 bytes. The routed
/// handler reuses its existing lifecycle gate, so the accepted hot path adds no
/// allocation (#2177).
const ACCEPTED_PING_ALLOCATION_OPERATIONS: usize = 5;
const ACCEPTED_PING_ALLOCATED_BYTES: usize = 1_088;
/// Baseline before #2177: 7 allocation operations and 1,557 bytes. Removing
/// the router's pre-dispatch liveness refresh saves two operations and 168 bytes.
const REFUSED_RECONNECT_ALLOCATION_OPERATIONS: usize = 5;
const REFUSED_RECONNECT_ALLOCATED_BYTES: usize = 1_389;

fn accepted_ping_parity() {
    let mut fixture = prepare_liveness_fixture();
    let first = measure_accepted_ping(&mut fixture);
    println!("ACCEPTED_PING {first:?}");
    assert_eq!(
        first.reallocations, 0,
        "accepted Ping reallocated: {first:?}"
    );
    assert!(
        first.allocations <= ACCEPTED_PING_ALLOCATION_OPERATIONS,
        "accepted Ping grew allocation operations: {first:?}"
    );
    assert!(
        first.bytes_allocated <= ACCEPTED_PING_ALLOCATED_BYTES,
        "accepted Ping grew allocated bytes: {first:?}"
    );
    for repeat in 1..5 {
        let observed = measure_accepted_ping(&mut fixture);
        assert_eq!(observed, first, "accepted Ping allocation drift {repeat}");
    }
}

fn refused_reconnect_parity() {
    let mut fixture = prepare_liveness_fixture();
    let first = measure_refused_reconnect(&mut fixture);
    println!("REFUSED_RECONNECT {first:?}");
    assert_eq!(
        first.reallocations, 0,
        "refused Reconnect reallocated: {first:?}"
    );
    assert!(
        first.allocations <= REFUSED_RECONNECT_ALLOCATION_OPERATIONS,
        "refused Reconnect grew allocation operations: {first:?}"
    );
    assert!(
        first.bytes_allocated <= REFUSED_RECONNECT_ALLOCATED_BYTES,
        "refused Reconnect grew allocated bytes: {first:?}"
    );
    for repeat in 1..5 {
        let observed = measure_refused_reconnect(&mut fixture);
        assert_eq!(
            observed, first,
            "refused Reconnect allocation drift {repeat}"
        );
    }
}

fn main() {
    allocation_harness::run_trials(vec![
        allocation_harness::trial(
            "accepted_router_frame_has_stable_allocations",
            accepted_router_frame_parity,
        ),
        allocation_harness::trial(
            "refused_router_frame_has_stable_allocations",
            refused_router_frame_parity,
        ),
        allocation_harness::trial("accepted_ping_has_stable_allocations", accepted_ping_parity),
        allocation_harness::trial(
            "refused_reconnect_has_stable_allocations",
            refused_reconnect_parity,
        ),
    ]);
}
