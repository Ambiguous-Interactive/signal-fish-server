//! Deterministic allocation contract for text game-data through the message router.

mod allocation_harness;
mod test_helpers;

use signal_fish_server::protocol::{ClientMessage, ServerMessage};
use signal_fish_server::server::EnhancedGameServer;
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread allocation runtime");
    let (server, receiver) = runtime.block_on(prepare_server());
    Fixture {
        runtime,
        server,
        receiver,
        oversized: serde_json::json!({"d": "x".repeat(70_000)}),
    }
}

async fn prepare_server() -> (Arc<EnhancedGameServer>, mpsc::Receiver<Arc<ServerMessage>>) {
    allocation_harness::warm_current_thread_runtime().await;
    let server = test_helpers::create_test_server().await;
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
    ]);
}
