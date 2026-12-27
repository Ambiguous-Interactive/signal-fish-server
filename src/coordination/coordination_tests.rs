use super::*;
use crate::coordination::outbound_queue::OutboundPayload;
use crate::metrics::{ConnectionDeliveryStats, ServerMetrics};
use crate::protocol::{DeliveryClass, GameDataEncoding, LobbyState, SpectatorJoinedPayload};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::Mutex;

/// Slow-consumer grace used by these tests. Under
/// `#[tokio::test(start_paused = true)]` the clock only advances when every
/// task is idle, so this window elapses instantly and deterministically the
/// moment a delivery is parked on a full queue with no reader — and can
/// never elapse while a test is actively draining.
const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const ROOM_EVENT_PROGRESS_TIMEOUT: Duration = Duration::from_secs(5);

/// A queued event holds its lane, and the lane holds the queue. A runtime
/// that ends must break this cycle, or the event keeps the server alive
/// (#2149). The runtime can end before the first poll of the drain task,
/// or while a job runs and another event waits.
#[test]
fn a_runtime_that_ends_frees_the_queued_room_events() {
    for started in [false, true] {
        let sequencer = Arc::new(RoomEventSequencer::default());
        let room_id = RoomId::new_v4();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let (lane, completions) = runtime.block_on(async {
            let guard = sequencer.lock(room_id).await;
            let lane = Arc::downgrade(&guard.lease._lane);
            let completions = [guard.clone(), guard].map(|guard| {
                sequencer.enqueue(guard, Box::new(|| Box::pin(std::future::pending())))
            });
            if started {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            }
            (lane, completions)
        });
        assert!(lane.upgrade().is_some(), "the events wait: {started}");
        drop(runtime);
        assert!(lane.upgrade().is_none(), "the lane leaks: {started}");
        for completion in completions {
            let error = futures_util::FutureExt::now_or_never(completion)
                .expect("the caller must not wait")
                .expect_err("the event did not run");
            assert!(!error.to_string().is_empty());
        }

        // The room works again on another runtime.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let delivered = runtime.block_on(async {
            let guard = sequencer.lock(room_id).await;
            let job: RoomEventJob = Box::new(|| Box::pin(async { Ok(true) }));
            sequencer.enqueue(guard, job).await
        });
        assert!(delivered.expect("the event runs"));
    }
}

/// A guard can hold the lane after the runtime ends. The lane must then
/// start a new drain task for the next event, or its caller waits for ever.
#[test]
fn a_lane_that_outlives_its_runtime_runs_later_events() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime")
    };
    let ended = runtime();
    let (guard, stopped) = ended.block_on(async {
        let guard = sequencer.lock(RoomId::new_v4()).await;
        let job: RoomEventJob = Box::new(|| Box::pin(std::future::pending()));
        let stopped = sequencer.enqueue(guard.clone(), job);
        (guard, stopped)
    });
    drop(ended);

    let (stopped, delivered) = runtime().block_on(async {
        let job: RoomEventJob = Box::new(|| Box::pin(async { Ok(true) }));
        let next = sequencer.enqueue(guard, job);
        tokio::time::timeout(TEST_TIMEOUT, async { (stopped.await, next.await) })
            .await
            .expect("the lane runs the next event")
    });
    assert!(stopped.is_err(), "the first event did not run");
    assert!(delivered.expect("the next event runs"));
}

fn assert_future_pending_once<F: Future>(future: Pin<&mut F>, label: &str) {
    let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
    assert!(
        matches!(future.poll(&mut context), Poll::Pending),
        "{label} must be polled pending"
    );
}

/// Generous spin bound for "the spawned delivery has demonstrably reached
/// the backpressure path" waits. Cooperative yields (not sleeps) keep the
/// paused clock frozen, so the slow-consumer window cannot fire while a
/// test is waiting to drain.
const MAX_YIELD_SPINS: u32 = 10_000;

fn test_message() -> Arc<ServerMessage> {
    Arc::new(ServerMessage::Pong)
}

fn test_player() -> PlayerId {
    PlayerId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E57ED)
}

fn game_data_message(
    seq: Option<u64>,
    epoch: Option<u32>,
    class: Option<DeliveryClass>,
    key: Option<u32>,
) -> Arc<ServerMessage> {
    Arc::new(ServerMessage::GameData {
        from_player: test_player(),
        data: serde_json::json!({"state": 1}),
        seq,
        epoch,
        class,
        key,
        sender_index: None,
    })
}

fn binary_game_data_message(seq: Option<u64>, epoch: Option<u32>) -> Arc<ServerMessage> {
    Arc::new(ServerMessage::GameDataBinary {
        from_player: test_player(),
        encoding: GameDataEncoding::MessagePack,
        payload: bytes::Bytes::from_static(b"payload"),
        seq,
        epoch,
        class: None,
        key: None,
        sender_index: None,
        codec: None,
    })
}

#[test]
fn room_recipient_messages_maps_offset_phases_exactly() {
    let messages = vec![test_message(), Arc::new(ServerMessage::RoomLeft)];
    let batch = RoomRecipientMessages::from_first_phase(test_player(), 2, messages.clone());

    assert_eq!(batch.phase_count(), 4);
    for (phase, expected_index) in [(0, None), (1, None), (2, Some(0)), (3, Some(1)), (4, None)] {
        let actual = batch.message_in_phase(phase);
        match expected_index {
            Some(index) => assert!(
                actual.is_some_and(|message| Arc::ptr_eq(message, &messages[index])),
                "phase {phase} must map to message {index}"
            ),
            None => assert!(actual.is_none(), "phase {phase} must be outside the batch"),
        }
    }
}

#[tokio::test]
async fn guard_coupled_enqueue_bounds_lane_and_serializes_handoff() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5701);
    let first_started = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let order = Arc::new(Mutex::new(Vec::new()));

    let first_guard = sequencer.lock(room_id).await;
    let first_completion = {
        let first_started = Arc::clone(&first_started);
        let release_first = Arc::clone(&release_first);
        let order = Arc::clone(&order);
        sequencer.enqueue(
            first_guard,
            Box::new(move || {
                Box::pin(async move {
                    order.lock().await.push(1);
                    first_started.notify_one();
                    release_first.notified().await;
                    Ok(true)
                })
            }),
        )
    };
    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_started.notified())
        .await
        .expect("the first room event must start");

    let mut second_lock = Box::pin(sequencer.lock(room_id));
    assert_future_pending_once(second_lock.as_mut(), "the second same-room mutation lock");

    release_first.notify_one();
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_completion)
            .await
            .expect("the first room event must finish")
            .expect("first job completes")
    );
    let second_guard = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_lock)
        .await
        .expect("the second mutation lock must acquire after the first job");
    let second_completion = {
        let order = Arc::clone(&order);
        sequencer.enqueue(
            second_guard,
            Box::new(move || {
                Box::pin(async move {
                    order.lock().await.push(2);
                    Ok(true)
                })
            }),
        )
    };
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_completion)
            .await
            .expect("the second room event must finish")
            .expect("second job completes")
    );
    assert_eq!(*order.lock().await, vec![1, 2]);
}

#[tokio::test]
async fn dropped_completion_cannot_cancel_owned_job_or_release_gate_early() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5703);
    let first_started = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let first_finished = Arc::new(AtomicBool::new(false));

    let first_guard = sequencer.lock(room_id).await;
    let first_completion = {
        let first_started = Arc::clone(&first_started);
        let release_first = Arc::clone(&release_first);
        let first_finished = Arc::clone(&first_finished);
        sequencer.enqueue(
            first_guard,
            Box::new(move || {
                Box::pin(async move {
                    first_started.notify_one();
                    release_first.notified().await;
                    first_finished.store(true, Ordering::Release);
                    Ok(true)
                })
            }),
        )
    };
    // This current-thread Tokio test has not yielded since `enqueue`, so
    // the spawned drain cannot have started the queued closure yet.
    drop(first_completion);
    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_started.notified())
        .await
        .expect("the detached queued room event must still start");

    let mut second_lock = Box::pin(sequencer.lock(room_id));
    assert_future_pending_once(
        second_lock.as_mut(),
        "the lock behind a detached room event",
    );

    release_first.notify_one();
    let second_guard = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_lock)
        .await
        .expect("the detached room event must release its guard after finishing");
    assert!(
        first_finished.load(Ordering::Acquire),
        "the detached first job must finish before its guard is released"
    );
    let second_completion =
        sequencer.enqueue(second_guard, Box::new(|| Box::pin(async { Ok(true) })));
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_completion)
            .await
            .expect("the job behind a detached room event must make progress")
            .expect("second job completes after detached first job")
    );
}

#[tokio::test]
async fn failed_room_event_releases_gate_for_the_next_job() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5704);
    let order = Arc::new(Mutex::new(Vec::new()));

    let first_guard = sequencer.lock(room_id).await;
    let first_completion = {
        let order = Arc::clone(&order);
        sequencer.enqueue(
            first_guard,
            Box::new(move || {
                Box::pin(async move {
                    order.lock().await.push("failed");
                    Err(anyhow::anyhow!("sentinel room event failure"))
                })
            }),
        )
    };
    let error = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_completion)
        .await
        .expect("the failing room event must finish")
        .expect_err("the first job must preserve its error result");
    assert!(error.to_string().contains("sentinel room event failure"));

    let second_guard = sequencer.lock(room_id).await;
    let second_completion = {
        let order = Arc::clone(&order);
        sequencer.enqueue(
            second_guard,
            Box::new(move || {
                Box::pin(async move {
                    order.lock().await.push("succeeded");
                    Ok(true)
                })
            }),
        )
    };
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_completion)
            .await
            .expect("the room event after an error must finish")
            .expect("second job succeeds")
    );
    assert_eq!(*order.lock().await, vec!["failed", "succeeded"]);
}

#[tokio::test]
async fn panicking_room_event_isolated_from_the_next_job() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5705);

    let first_guard = sequencer.lock(room_id).await;
    let first_completion = sequencer.enqueue(
        first_guard,
        Box::new(|| {
            Box::pin(async move {
                panic!("sentinel isolated room event panic");
            })
        }),
    );
    let error = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_completion)
        .await
        .expect("the panicking room event must be isolated")
        .expect_err("the lane must translate a child panic into an error");
    let join_error = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio::task::JoinError>())
        .expect("the room-event context must preserve the child JoinError");
    assert!(
        join_error.is_panic(),
        "the isolated child failure must retain panic semantics"
    );
    let displayed = error.to_string();
    assert!(
        displayed.starts_with("room event job failed: task ") && displayed.contains("panicked"),
        "the top-level error must retain the child-task panic diagnostic: {displayed}"
    );

    let second_guard = sequencer.lock(room_id).await;
    let second_completion =
        sequencer.enqueue(second_guard, Box::new(|| Box::pin(async move { Ok(true) })));
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_completion)
            .await
            .expect("the lane must not strand work after an isolated panic")
            .expect("the lane must continue after the isolated panic")
    );
}

#[tokio::test]
async fn cloned_lease_burst_preserves_fifo_after_failures_and_canceled_completions() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::new_v4();
    let lease = sequencer.lock(room_id).await;
    let order = Arc::new(Mutex::new(Vec::new()));
    let final_started = Arc::new(tokio::sync::Notify::new());
    let release_final = Arc::new(tokio::sync::Notify::new());
    let mut completions = Vec::new();
    for index in 0..6 {
        let order = Arc::clone(&order);
        let final_started = Arc::clone(&final_started);
        let release_final = Arc::clone(&release_final);
        let completion = sequencer.enqueue(
            lease.clone(),
            Box::new(move || {
                if index == 2 {
                    panic!("room event constructor panic");
                }
                Box::pin(async move {
                    order.lock().await.push(index);
                    match index {
                        1 => anyhow::bail!("room event refusal"),
                        3 => panic!("room event future panic"),
                        5 => {
                            final_started.notify_one();
                            release_final.notified().await;
                        }
                        _ => {}
                    }
                    Ok(true)
                })
            }),
        );
        if index == 4 {
            drop(completion);
        } else {
            completions.push((index, completion));
        }
    }
    drop(lease);
    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, final_started.notified())
        .await
        .expect("the overflow tail must run after both panic kinds");
    let mut next_lock = Box::pin(sequencer.lock(room_id));
    assert_future_pending_once(next_lock.as_mut(), "the mutation after the queued tail");
    assert_eq!(*order.lock().await, vec![0, 1, 3, 4, 5]);
    release_final.notify_one();
    for (index, completion) in completions {
        let result = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, completion)
            .await
            .expect("every observed completion must resolve");
        match index {
            1 => assert!(result
                .unwrap_err()
                .to_string()
                .contains("room event refusal")),
            2 | 3 => assert!(result
                .unwrap_err()
                .chain()
                .find_map(|cause| cause.downcast_ref::<tokio::task::JoinError>())
                .is_some_and(tokio::task::JoinError::is_panic)),
            _ => assert!(result.unwrap()),
        }
    }
    drop(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, next_lock)
            .await
            .expect("the final queued event must release its mutation guard"),
    );
}

#[tokio::test]
async fn separate_room_lanes_progress_independently() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let blocked_room = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5706);
    let independent_room = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5707);
    let blocked_started = Arc::new(tokio::sync::Notify::new());
    let release_blocked = Arc::new(tokio::sync::Notify::new());

    let blocked_guard = sequencer.lock(blocked_room).await;
    let blocked_completion = {
        let blocked_started = Arc::clone(&blocked_started);
        let release_blocked = Arc::clone(&release_blocked);
        sequencer.enqueue(
            blocked_guard,
            Box::new(move || {
                Box::pin(async move {
                    blocked_started.notify_one();
                    release_blocked.notified().await;
                    Ok(true)
                })
            }),
        )
    };
    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, blocked_started.notified())
        .await
        .expect("the blocked-room event must start");

    let independent_guard = tokio::time::timeout(
        ROOM_EVENT_PROGRESS_TIMEOUT,
        sequencer.lock(independent_room),
    )
    .await
    .expect("an independent room lock must not share the blocked gate");
    let independent_completion = sequencer.enqueue(
        independent_guard,
        Box::new(|| Box::pin(async move { Ok(true) })),
    );
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, independent_completion)
            .await
            .expect("an independent room event must not be stranded")
            .expect("an independent room job must complete")
    );

    release_blocked.notify_one();
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, blocked_completion)
            .await
            .expect("the released blocked-room event must finish")
            .expect("the released blocked-room job must complete")
    );
}

#[tokio::test]
async fn cloned_room_mutation_guard_retains_the_exact_gate_until_recovery_finishes() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5707);
    let original = sequencer.lock(room_id).await;
    let recovery_lease = original.clone();
    drop(original);

    let waiting_sequencer = Arc::clone(&sequencer);
    let mut waiting = tokio::spawn(async move { waiting_sequencer.lock(room_id).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut waiting)
            .await
            .is_err(),
        "a queued room mutation must not overtake an unwind recovery lease"
    );

    drop(recovery_lease);
    let acquired = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, waiting)
        .await
        .expect("the queued mutation acquires after recovery releases the lease")
        .expect("the queued mutation task remains healthy");
    drop(acquired);
}

#[tokio::test]
async fn drain_empty_handoff_reuses_or_restarts_the_room_worker() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5708);
    let after_first_job = Arc::new(tokio::sync::Notify::new());
    let resume_existing_worker = Arc::new(tokio::sync::Notify::new());

    let first_guard = sequencer.lock(room_id).await;
    let lane = Arc::clone(&first_guard.lease._lane);
    *lane
        .post_job_pause
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some((
        Arc::clone(&after_first_job),
        Arc::clone(&resume_existing_worker),
    ));
    let first_completion =
        sequencer.enqueue(first_guard, Box::new(|| Box::pin(async { Ok(true) })));
    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, after_first_job.notified())
        .await
        .expect("the first child must release its guard before the drain continues");

    let second_guard = tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, sequencer.lock(room_id))
        .await
        .expect("the next mutation must acquire while the old drain is paused");
    let second_completion =
        sequencer.enqueue(second_guard, Box::new(|| Box::pin(async { Ok(true) })));
    {
        let queue = lane.queue.lock().unwrap_or_else(|error| error.into_inner());
        assert!(
            queue.running,
            "enqueue must observe and reuse the existing drain"
        );
        assert_eq!(
            usize::from(queue.first.is_some()) + queue.overflow.len(),
            1,
            "the paused existing drain must own the newly queued job"
        );
    }

    resume_existing_worker.notify_one();
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, first_completion)
            .await
            .expect("the paused first completion must resume")
            .expect("the first room event succeeds")
    );
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, second_completion)
            .await
            .expect("the reused worker must execute the second room event")
            .expect("the second room event succeeds")
    );

    tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, async {
        loop {
            if !lane
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .running
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the reused worker must eventually observe its empty queue");

    let release_restarted_worker = Arc::new(tokio::sync::Notify::new());
    let third_guard = sequencer.lock(room_id).await;
    let third_completion = {
        let release_restarted_worker = Arc::clone(&release_restarted_worker);
        sequencer.enqueue(
            third_guard,
            Box::new(move || {
                Box::pin(async move {
                    release_restarted_worker.notified().await;
                    Ok(true)
                })
            }),
        )
    };
    assert!(
        lane.queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .running,
        "enqueue after an idle observation must synchronously start a replacement drain"
    );
    release_restarted_worker.notify_one();
    assert!(
        tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, third_completion)
            .await
            .expect("the replacement drain must execute its room event")
            .expect("the third room event succeeds")
    );
}

#[test]
fn room_event_enqueue_without_runtime_returns_error_instead_of_panicking() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5702);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime builds");
    let guard = runtime.block_on(sequencer.lock(room_id));
    drop(runtime);

    let completion = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sequencer.enqueue(guard, Box::new(|| Box::pin(async { Ok(true) })))
    }))
    .expect("enqueue must not panic without a runtime");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime builds");
    let error = runtime
        .block_on(completion)
        .expect_err("enqueue must report the missing runtime");
    assert!(error
        .to_string()
        .contains("requires an active Tokio runtime"));
}

#[tokio::test]
async fn dropping_last_room_guard_removes_idle_lane_registry_entry() {
    let sequencer = Arc::new(RoomEventSequencer::default());

    for suffix in 1..=3 {
        let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5800 + suffix);
        let guard = sequencer.lock(room_id).await;
        assert_eq!(
            sequencer
                .lanes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            1,
            "the active room must own exactly one registry entry"
        );

        drop(guard);
        assert!(
            sequencer
                .lanes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty(),
            "dropping the last room owner must remove its idle registry entry"
        );
    }
}

#[test]
fn stale_lane_drop_cannot_remove_replacement_registry_entry() {
    let sequencer = Arc::new(RoomEventSequencer::default());
    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5804);
    let stale = sequencer.lane(room_id);
    let stale_weak = Arc::downgrade(&stale);
    let mut lanes = sequencer
        .lanes
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (drop_finished, drop_observed) = std::sync::mpsc::sync_channel(1);
    let drop_thread = std::thread::spawn(move || {
        drop(stale);
        drop_finished
            .send(())
            .expect("the stale-drop observer remains connected");
    });

    let strong_count_deadline = std::time::Instant::now() + ROOM_EVENT_PROGRESS_TIMEOUT;
    while stale_weak.strong_count() != 0 {
        assert!(
            std::time::Instant::now() < strong_count_deadline,
            "the last stale lane owner must enter Drop"
        );
        std::thread::yield_now();
    }
    assert!(
        stale_weak.upgrade().is_none(),
        "a production replacement is possible only after the stale weak entry stops upgrading"
    );

    // This is the locked replacement half of `RoomEventSequencer::lane`.
    // The old destructor is blocked on the same registry mutex, so the
    // replacement deterministically wins before stale cleanup resumes.
    let replacement = sequencer.new_lane(room_id);
    lanes.insert(room_id, Arc::downgrade(&replacement));
    drop(lanes);
    drop_observed
        .recv_timeout(ROOM_EVENT_PROGRESS_TIMEOUT)
        .expect("the stale destructor must finish after the registry unlocks");
    drop_thread
        .join()
        .expect("the stale lane destructor thread must not panic");

    let registered = sequencer
        .lanes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&room_id)
        .and_then(Weak::upgrade)
        .expect("stale cleanup must retain the replacement lane");
    assert!(Arc::ptr_eq(&registered, &replacement));

    drop(registered);
    drop(replacement);
    assert!(
        sequencer
            .lanes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "the replacement lane must still clean up its own registry entry"
    );
}

/// Build one connection's delivery plumbing: a bounded queue plus the
/// close signal/listener pair, exactly as the WebSocket layer wires it.
fn delivery_handle(
    capacity: usize,
) -> (
    ClientDeliveryHandle,
    tokio::sync::mpsc::Receiver<Arc<ServerMessage>>,
    ConnectionCloseListener,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(capacity);
    let (close, listener) = ConnectionCloseSignal::channel();
    (
        ClientDeliveryHandle {
            sender: tx.into(),
            close,
        },
        rx,
        listener,
    )
}

#[cfg(feature = "trace-validation")]
fn traced_delivery_handle(
    capacity: usize,
    trace_id: &str,
) -> (
    ClientDeliveryHandle,
    tokio::sync::mpsc::Receiver<Arc<ServerMessage>>,
    ConnectionCloseListener,
    Arc<crate::trace_validation::DeliveryTraceRecorder>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(capacity);
    let trace = Arc::new(
        crate::trace_validation::DeliveryTraceRecorder::new(trace_id, capacity)
            .expect("valid delivery trace recorder"),
    );
    let (close, listener) = ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));
    (
        ClientDeliveryHandle {
            sender: tx.into(),
            close,
        },
        rx,
        listener,
        trace,
    )
}

#[cfg(feature = "trace-validation")]
fn trace_actions(trace: &crate::trace_validation::DeliveryTraceRecorder) -> Vec<String> {
    let mut bytes = Vec::new();
    trace
        .write_jsonl_to(&mut bytes)
        .expect("serialize captured trace");
    String::from_utf8(bytes)
        .expect("trace JSONL is UTF-8")
        .lines()
        .filter_map(|line| {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("valid trace JSON record");
            (record["kind"] == "event")
                .then(|| record["action"].as_str().expect("event action").to_string())
        })
        .collect()
}

#[cfg(feature = "trace-validation")]
#[test]
fn trace_projection_support_matches_queue_protocol() {
    let (legacy, _receiver) = tokio::sync::mpsc::channel(1);
    assert!(DeliverySender::from(legacy).trace_projection_supported());

    let (classified, _receiver) = outbound_queue::channel(1, 1);
    let delivery = DeliverySender::classified(classified.clone());
    assert!(
        delivery.trace_projection_supported(),
        "the pre-v3 classified queue retains the legacy reliable FIFO projection"
    );
    classified.set_protocol_version(3);
    assert!(
        !delivery.trace_projection_supported(),
        "negotiated delivery classes are outside the pilot projection"
    );
}

#[cfg(feature = "trace-validation")]
#[test]
fn trace_queue_outcome_support_requires_lossless_enqueue() {
    for (outcome, expected) in [
        (
            QueueEnqueueOutcome {
                enqueued: true,
                losses: 0,
            },
            true,
        ),
        (
            QueueEnqueueOutcome {
                enqueued: false,
                losses: 0,
            },
            false,
        ),
        (
            QueueEnqueueOutcome {
                enqueued: true,
                losses: 1,
            },
            false,
        ),
    ] {
        assert_eq!(trace_queue_outcome_supported(outcome), expected);
    }
}

#[cfg(feature = "trace-validation")]
#[test]
fn traced_delivery_timeout_reports_whether_it_won_first_reason() {
    let trace = Arc::new(
        crate::trace_validation::DeliveryTraceRecorder::new("timeout-winner", 1)
            .expect("valid delivery trace recorder"),
    );
    let (close, listener) = ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));

    assert!(close.request_delivery_timeout_close(None));
    assert_eq!(listener.requested_reason(), Some(CloseReason::SlowConsumer));
    assert!(!close.request_delivery_timeout_close(None));
    assert_eq!(trace_actions(&trace), vec!["GraceExpired", "GraceExpired"]);
}

#[tokio::test]
async fn routed_pair_default_preserves_unknown_and_known_membership() {
    let first = PlayerId::from_u128(1);
    let second = PlayerId::from_u128(2);
    let room = RoomId::new_v4();
    for members in [
        None,
        Some(vec![]),
        Some(vec![second]),
        Some(vec![first, second]),
    ] {
        let coordinator = FallbackCoordinator {
            routed_player_ids: members.clone(),
            ..Default::default()
        };
        for (left, right) in [(first, second), (second, first), (first, first)] {
            assert_eq!(
                coordinator
                    .routed_player_pair(&room, &left, &right)
                    .await
                    .unwrap(),
                members
                    .as_ref()
                    .map(|members| [members.contains(&left), members.contains(&right)])
            );
        }
    }
}

#[tokio::test]
async fn routed_pair_default_propagates_snapshot_failure() {
    let coordinator = FallbackCoordinator {
        fail_routed_player_ids: true,
        ..Default::default()
    };
    assert!(coordinator
        .routed_player_pair(&RoomId::new_v4(), &PlayerId::new_v4(), &PlayerId::new_v4())
        .await
        .is_err());
}

/// Known routes require an override; unknown routes retain storage-only use.
#[tokio::test]
async fn default_route_lease_refuses_unfenced_known_routes() {
    let player = PlayerId::new_v4();
    for routed_player_ids in [None, Some(vec![]), Some(vec![player])] {
        let unknown = routed_player_ids.is_none();
        let coordinator = FallbackCoordinator {
            routed_player_ids,
            ..Default::default()
        };
        let roster = coordinator.lease_room_routes(&RoomId::new_v4()).await;
        if unknown {
            assert!(roster.unwrap().player_ids.is_none());
        } else {
            assert!(roster.is_err());
        }
        let result = coordinator
            .lease_room_member_route(&RoomId::new_v4(), &player)
            .await;
        if unknown {
            assert!(result.unwrap().is_routed.is_none());
        } else {
            assert!(result.is_err());
        }
    }
    let coordinator = FallbackCoordinator {
        fail_routed_player_ids: true,
        ..Default::default()
    };
    assert!(coordinator
        .lease_room_routes(&RoomId::new_v4())
        .await
        .is_err());
    assert!(coordinator
        .lease_room_member_route(&RoomId::new_v4(), &player)
        .await
        .is_err());
}

struct FallbackCoordinator {
    room_events: Arc<RoomEventSequencer>,
    routed_player_ids: Option<Vec<PlayerId>>,
    fail_routed_player_ids: bool,
    sends: Mutex<Vec<(PlayerId, ServerMessage)>>,
    broadcasts_except: Mutex<Vec<(RoomId, PlayerId, ServerMessage)>>,
    registrations: Mutex<Vec<(PlayerId, Option<RoomId>)>>,
    try_send_attempts: AtomicUsize,
    try_send_result: AtomicBool,
}

impl Default for FallbackCoordinator {
    fn default() -> Self {
        Self {
            room_events: Arc::new(RoomEventSequencer::default()),
            routed_player_ids: None,
            fail_routed_player_ids: false,
            sends: Mutex::default(),
            broadcasts_except: Mutex::default(),
            registrations: Mutex::default(),
            try_send_attempts: AtomicUsize::default(),
            try_send_result: AtomicBool::new(true),
        }
    }
}

#[async_trait::async_trait]
impl MessageCoordinator for FallbackCoordinator {
    async fn lock_room_event_mutation(&self, room_id: &RoomId) -> RoomEventMutationGuard {
        self.room_events.lock(*room_id).await
    }

    fn enqueue_room_event(
        &self,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion {
        self.room_events.enqueue(mutation_guard, job)
    }

    async fn send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        self.sends
            .lock()
            .await
            .push((*player_id, (*message).clone()));
        Ok(())
    }

    async fn routed_player_ids(&self, _room_id: &RoomId) -> anyhow::Result<Option<Vec<PlayerId>>> {
        if self.fail_routed_player_ids {
            anyhow::bail!("injected routing snapshot failure");
        }
        Ok(self.routed_player_ids.clone())
    }

    async fn try_send_to_player(
        &self,
        _player_id: &PlayerId,
        _message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        self.try_send_attempts.fetch_add(1, Ordering::Relaxed);
        Ok(self.try_send_result.load(Ordering::Relaxed))
    }

    async fn broadcast_to_room(
        &self,
        _room_id: &RoomId,
        _message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn broadcast_to_room_except(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        self.broadcasts_except
            .lock()
            .await
            .push((*room_id, *except_player, (*message).clone()));
        Ok(())
    }

    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a>,
    ) -> anyhow::Result<bool> {
        before_send().await;
        self.broadcast_to_room(room_id, message).await?;
        Ok(true)
    }

    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        _expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a>,
    ) -> anyhow::Result<bool> {
        self.broadcast_to_room_with_hook(room_id, message, before_send)
            .await
    }

    async fn broadcast_to_room_except_if_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: tokio::sync::watch::Receiver<bool>,
        before_send: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a>,
    ) -> anyhow::Result<bool> {
        if *drain.borrow() || !should_send() {
            return Ok(false);
        }
        before_send().await;
        self.broadcast_to_room_except(room_id, except_player, message)
            .await?;
        Ok(true)
    }

    async fn commit_room_messages_if_members_with_hook<'a>(
        &'a self,
        _room_id: &RoomId,
        _expected_members: &[PlayerId],
        recipient_messages: Vec<RoomRecipientMessages>,
        _spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>>
                + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> anyhow::Result<RoomMessageTransactionOutcome> {
        if !before_send().await? {
            return Ok(RoomMessageTransactionOutcome::HookRejected);
        }
        let mut sends = self.sends.lock().await;
        let max_phases = recipient_messages
            .iter()
            .map(RoomRecipientMessages::phase_count)
            .max()
            .unwrap_or(0);
        let mut after_first_phase = Some(after_first_phase);
        for phase in 0..max_phases {
            for batch in &recipient_messages {
                if let Some(message) = batch.message_in_phase(phase) {
                    sends.push((batch.player_id, message.as_ref().clone()));
                }
            }
            if phase == 0
                && !after_first_phase
                    .take()
                    .expect("transaction state callback runs once")(0)
            {
                break;
            }
        }
        Ok(RoomMessageTransactionOutcome::Committed)
    }

    async fn register_local_client(
        &self,
        player_id: PlayerId,
        room_id: Option<RoomId>,
        _delivery: ClientDeliveryHandle,
    ) -> anyhow::Result<()> {
        self.registrations.lock().await.push((player_id, room_id));
        Ok(())
    }

    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        player_id: PlayerId,
        _room_id: RoomId,
        clear_assignment: Box<dyn FnOnce() -> Option<(ClientDeliveryHandle, u32, u64)> + Send + 'a>,
    ) -> anyhow::Result<Option<(u32, u64)>> {
        let Some((delivery, epoch, final_seq)) = clear_assignment() else {
            return Ok(None);
        };
        self.register_local_client(player_id, None, delivery)
            .await?;
        Ok(Some((epoch, final_seq)))
    }

    async fn unregister_local_client(&self, _player_id: &PlayerId) -> anyhow::Result<()> {
        Ok(())
    }

    async fn should_process_message(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn mark_message_processed(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn handle_bus_message(
        &self,
        _message: crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Exact conservation law at unit scope, where `deliver_or_disconnect` is
/// the only writer of these counters: every attempt resolves as exactly
/// one of enqueued / channel-closed / slow-consumer drop. (The e2e helper
/// asserts the two-sided form instead, because the full server also counts
/// post-enqueue abandonment in `websocket_messages_dropped`.)
fn assert_conservation(metrics: &ServerMetrics) {
    let attempts = metrics.websocket_delivery_attempts.load(Ordering::Relaxed);
    let enqueued = metrics
        .websocket_deliveries_enqueued
        .load(Ordering::Relaxed);
    let channel_closed = metrics
        .websocket_deliveries_channel_closed
        .load(Ordering::Relaxed);
    let dropped = metrics.websocket_messages_dropped.load(Ordering::Relaxed);
    assert_eq!(
        attempts,
        enqueued + channel_closed + dropped,
        "delivery conservation violated: attempts={attempts} != \
             enqueued={enqueued} + channel_closed={channel_closed} + dropped={dropped}"
    );
}

/// Spawn a delivery against `handle` and return its join handle. The
/// delivery owns clones of everything so the test retains the originals.
fn spawn_delivery(
    metrics: &Arc<ServerMetrics>,
    handle: &ClientDeliveryHandle,
) -> tokio::task::JoinHandle<DeliveryOutcome> {
    let metrics = Arc::clone(metrics);
    let handle = handle.clone();
    tokio::spawn(async move {
        deliver_or_disconnect(
            &metrics,
            TEST_TIMEOUT,
            &test_player(),
            &handle,
            test_message(),
        )
        .await
    })
}

/// Yield until `condition` holds, bounded by `MAX_YIELD_SPINS`, failing
/// loudly (never hanging) if it does not. Yields keep the paused clock
/// frozen, so timers cannot fire as a side effect of waiting.
async fn yield_until(context: &str, mut condition: impl FnMut() -> bool) {
    let mut spins = 0u32;
    while !condition() {
        assert!(spins < MAX_YIELD_SPINS, "{context}: condition never held");
        spins += 1;
        tokio::task::yield_now().await;
    }
}

async fn closed_with_timeout(
    listener: &mut ConnectionCloseListener,
    context: &str,
) -> Option<CloseReason> {
    tokio::time::timeout(Duration::from_secs(1), listener.closed())
        .await
        .unwrap_or_else(|_| panic!("{context}: close listener never resolved"))
}

#[tokio::test]
async fn default_broadcast_builder_cancels_none_and_delegates_some_once() {
    let room_id = RoomId::from_u128(0x11111111111111111111111111111111);
    let sender = PlayerId::from_u128(0x22222222222222222222222222222222);
    for (context, built, expected_broadcasts) in [
        ("live sender", Some(test_message()), 1),
        ("unregistered sender", None, 0),
    ] {
        let coordinator = FallbackCoordinator::default();
        let build_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_builder = Arc::clone(&build_calls);
        coordinator
            .broadcast_to_room_except_with_message(
                &room_id,
                &sender,
                Box::new(move || {
                    calls_for_builder.fetch_add(1, Ordering::Relaxed);
                    built
                }),
            )
            .await
            .unwrap_or_else(|err| panic!("{context}: fallback broadcast failed: {err}"));

        assert_eq!(
            build_calls.load(Ordering::Relaxed),
            1,
            "{context}: fallback must build exactly once"
        );
        let broadcasts = coordinator.broadcasts_except.lock().await;
        assert_eq!(broadcasts.len(), expected_broadcasts, "{context}");
        if let Some((broadcast_room, except_player, message)) = broadcasts.first() {
            assert_eq!(*broadcast_room, room_id);
            assert_eq!(*except_player, sender);
            assert!(
                matches!(message, ServerMessage::Pong),
                "{context}: unexpected fallback message: {message:?}"
            );
        }
    }
}

#[tokio::test]
async fn default_borrowed_broadcast_builder_cancels_none_and_delegates_some_once() {
    let room_id = RoomId::from_u128(0x33333333333333333333333333333333);
    let sender = PlayerId::from_u128(0x44444444444444444444444444444444);
    for (context, built, expected_broadcasts) in [
        ("live sender", Some(test_message()), 1),
        ("unregistered sender", None, 0),
    ] {
        let coordinator = FallbackCoordinator::default();
        let build_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_builder = Arc::clone(&build_calls);
        let mut built = Some(built);
        let mut build_message = move || {
            calls_for_builder.fetch_add(1, Ordering::Relaxed);
            built.take().flatten()
        };
        coordinator
            .broadcast_to_room_except_with_borrowed_message(&room_id, &sender, &mut build_message)
            .await
            .unwrap_or_else(|err| panic!("{context}: fallback broadcast failed: {err}"));

        assert_eq!(
            build_calls.load(Ordering::Relaxed),
            1,
            "{context}: fallback must build exactly once"
        );
        let broadcasts = coordinator.broadcasts_except.lock().await;
        assert_eq!(broadcasts.len(), expected_broadcasts, "{context}");
        if let Some((broadcast_room, except_player, message)) = broadcasts.first() {
            assert_eq!(*broadcast_room, room_id);
            assert_eq!(*except_player, sender);
            assert!(matches!(message, ServerMessage::Pong));
        }
    }
}

#[tokio::test]
async fn default_borrowed_owned_builder_cancels_none_and_delegates_some_once() {
    let room_id = RoomId::from_u128(0x55555555555555555555555555555555);
    let sender = PlayerId::from_u128(0x66666666666666666666666666666666);
    for (context, built, expected_broadcasts) in [
        ("live sender", Some(ServerMessage::Pong), 1),
        ("unregistered sender", None, 0),
    ] {
        let coordinator = FallbackCoordinator::default();
        let build_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_builder = Arc::clone(&build_calls);
        let mut built = Some(built);
        let mut build_message = move || {
            calls_for_builder.fetch_add(1, Ordering::Relaxed);
            built.take().flatten()
        };
        assert!(matches!(
            coordinator.try_broadcast_to_room_except_with_borrowed_owned_message(
                &room_id,
                &sender,
                &mut build_message,
            ),
            ImmediateGameDataBroadcast::Unavailable
        ));
        assert_eq!(
            build_calls.load(Ordering::Relaxed),
            0,
            "{context}: the default try-start must preserve the builder for async fallback"
        );
        coordinator
            .broadcast_to_room_except_with_borrowed_owned_message(
                &room_id,
                &sender,
                &mut build_message,
            )
            .await
            .unwrap_or_else(|err| panic!("{context}: fallback broadcast failed: {err}"));

        assert_eq!(
            build_calls.load(Ordering::Relaxed),
            1,
            "{context}: fallback must build exactly once"
        );
        let broadcasts = coordinator.broadcasts_except.lock().await;
        assert_eq!(broadcasts.len(), expected_broadcasts, "{context}");
        if let Some((broadcast_room, except_player, message)) = broadcasts.first() {
            assert_eq!(*broadcast_room, room_id);
            assert_eq!(*except_player, sender);
            assert!(matches!(message, ServerMessage::Pong));
        }
    }
}

#[test]
fn sender_identity_includes_channel_kind_and_delivery_generation() {
    let (legacy_sender, _legacy_receiver) = tokio::sync::mpsc::channel(1);
    let legacy = DeliverySender::from(legacy_sender);
    let same_legacy = legacy.clone();
    let (other_legacy_sender, _other_legacy_receiver) = tokio::sync::mpsc::channel(1);
    let other_legacy = DeliverySender::from(other_legacy_sender);

    assert!(legacy.same_channel(&same_legacy));
    assert!(!legacy.same_channel(&other_legacy));

    let (sender, _receiver) = outbound_queue::channel(1, 1);
    let generation_zero = DeliverySender::classified(sender);
    let same_generation = generation_zero.clone();
    let generation_one = generation_zero.next_generation();
    let (other_sender, _other_receiver) = outbound_queue::channel(1, 1);
    let other_classified = DeliverySender::classified(other_sender);

    assert!(generation_zero.same_channel(&same_generation));
    assert!(!generation_zero.same_channel(&generation_one));
    assert!(generation_zero.same_channel(&generation_one.previous_generation()));
    assert!(!generation_zero.same_channel(&other_classified));
    assert!(!legacy.same_channel(&generation_zero));
}

#[test]
fn classified_sender_forwards_negotiated_game_data_format() {
    let (sender, receiver) = outbound_queue::channel(1, 1);
    let sender = DeliverySender::classified(sender);

    sender.set_game_data_format(GameDataEncoding::MessagePack);

    assert_eq!(receiver.game_data_format(), GameDataEncoding::MessagePack);
}

#[test]
fn classified_sender_forwards_compact_game_data() {
    let (sender, _receiver) = outbound_queue::channel(1, 1);
    let sender = DeliverySender::classified(sender);
    sender.set_protocol_version(3);

    sender.set_compact_game_data(true);
    assert!(sender
        .relay_projection()
        .is_some_and(|profile| profile.compact));
    sender.set_compact_game_data(false);
    assert!(sender
        .relay_projection()
        .is_some_and(|profile| !profile.compact));
}

/// #2057: a classified sender forwards the negotiated codecs to the wire
/// profile, and records the member index for its own queue generation
/// only. A legacy sender ignores both.
#[test]
fn classified_sender_forwards_codecs_and_member_index() {
    use crate::protocol::compact::{GameDataCodec, GameDataCodecSet};

    let (sender, receiver) = outbound_queue::channel(1, 1);
    let generation_zero = DeliverySender::classified(sender);
    generation_zero.set_protocol_version(3);
    generation_zero.set_compact_game_data(true);
    generation_zero.set_game_data_codecs(GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd));
    assert_eq!(
        generation_zero
            .relay_projection()
            .map(|profile| profile.codecs),
        Some(GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd))
    );

    assert_eq!(receiver.member_index(0), None);
    generation_zero.record_member_index(7);
    assert_eq!(receiver.member_index(0), Some(7));
    assert_eq!(receiver.member_index(1), None);

    // Generation 0's queued items still drain after generation 1
    // records its index: both keep their own index.
    let generation_one = generation_zero.next_generation();
    generation_one.record_member_index(9);
    assert_eq!(receiver.member_index(1), Some(9));
    assert_eq!(receiver.member_index(0), Some(7));

    // A rollback records generation 0 again and forgets generation 1.
    generation_zero.record_member_index(7);
    assert_eq!(receiver.member_index(0), Some(7));
    assert_eq!(receiver.member_index(1), None);

    // Only the latest four generations keep an index.
    let mut latest = generation_zero.clone();
    for index in 11..=14 {
        latest = latest.next_generation();
        latest.record_member_index(index);
    }
    assert_eq!(receiver.member_index(0), None);
    assert_eq!(
        (1..=4)
            .map(|generation| receiver.member_index(generation))
            .collect::<Vec<_>>(),
        vec![Some(11), Some(12), Some(13), Some(14)]
    );

    let (legacy_tx, _legacy_rx) = tokio::sync::mpsc::channel(1);
    let legacy = DeliverySender::from(legacy_tx);
    legacy.set_game_data_codecs(GameDataCodecSet::all());
    legacy.record_member_index(3);
    assert!(legacy.relay_projection().is_none());
}

#[test]
fn outbound_classification_effective_class_respects_sender_mode() {
    for (context, protocol_version, message, expected) in [
        (
            "legacy lossy request",
            None,
            game_data_message(None, None, Some(DeliveryClass::Latest), Some(7)),
            Some(DeliveryClass::Reliable),
        ),
        (
            "v2 lossy request",
            Some(2),
            game_data_message(None, None, Some(DeliveryClass::Volatile), None),
            Some(DeliveryClass::Reliable),
        ),
        (
            "v3 latest request",
            Some(3),
            game_data_message(None, None, Some(DeliveryClass::Latest), Some(7)),
            Some(DeliveryClass::Latest),
        ),
        (
            "v3 binary data",
            Some(3),
            binary_game_data_message(None, None),
            Some(DeliveryClass::Reliable),
        ),
        (
            "v3 addressed binary data",
            Some(3),
            Arc::new(ServerMessage::AddressedGameDataBinary {
                from_player: test_player(),
                recipient: PlayerId::from_u128(2),
                room_id: RoomId::from_u128(3),
                encoding: GameDataEncoding::MessagePack,
                payload: bytes::Bytes::from_static(b"payload"),
                receipt: 1,
                epoch: 1,
                sender_index: 0,
                codec: None,
            }),
            Some(DeliveryClass::Reliable),
        ),
        ("non-data control", Some(3), test_message(), None),
    ] {
        let sender = if let Some(version) = protocol_version {
            let (sender, _receiver) = outbound_queue::channel(1, 1);
            let sender = DeliverySender::classified(sender);
            sender.set_protocol_version(version);
            sender
        } else {
            let (sender, _receiver) = tokio::sync::mpsc::channel(1);
            DeliverySender::from(sender)
        };

        assert_eq!(
            sender.effective_data_class(message.as_ref()),
            expected,
            "{context}"
        );
    }
}

/// The WebSocket handshake offers addressed game data only when the
/// coordinator says that it can deliver it.
#[test]
fn a_coordinator_does_not_support_addressed_game_data_by_default() {
    assert!(!FallbackCoordinator::default().supports_addressed_game_data());
}

#[test]
fn outbound_classification_requires_complete_valid_metadata() {
    #[derive(Debug)]
    enum ExpectedClassification {
        Stamped(DataDeliveryMetadata),
        Unstamped,
        Rejected,
    }

    let room_id = RoomId::from_u128(0x5104A1F1_54D5_44E5_9E57_C0A5E17E5702);
    let stamped_json = DataDeliveryMetadata {
        class: DeliveryClass::Latest,
        key: Some(9),
        from_player: test_player(),
        room_id,
        epoch: 3,
        seq: 11,
    };
    let stamped_binary = DataDeliveryMetadata {
        class: DeliveryClass::Reliable,
        key: None,
        from_player: test_player(),
        room_id,
        epoch: 4,
        seq: 12,
    };
    let addressed_binary = || {
        Arc::new(ServerMessage::AddressedGameDataBinary {
            from_player: test_player(),
            recipient: PlayerId::from_u128(2),
            room_id,
            encoding: GameDataEncoding::MessagePack,
            payload: bytes::Bytes::from_static(b"payload"),
            receipt: 1,
            epoch: 1,
            sender_index: 0,
            codec: None,
        })
    };
    let cases = [
        (
            "addressed binary in its room",
            addressed_binary(),
            Some(room_id),
            ExpectedClassification::Unstamped,
        ),
        (
            "addressed binary in another room",
            addressed_binary(),
            Some(RoomId::from_u128(4)),
            ExpectedClassification::Rejected,
        ),
        (
            "addressed binary without a room",
            addressed_binary(),
            None,
            ExpectedClassification::Rejected,
        ),
        (
            "stamped JSON",
            game_data_message(Some(11), Some(3), Some(DeliveryClass::Latest), Some(9)),
            Some(room_id),
            ExpectedClassification::Stamped(stamped_json),
        ),
        (
            "stamped binary",
            binary_game_data_message(Some(12), Some(4)),
            Some(room_id),
            ExpectedClassification::Stamped(stamped_binary),
        ),
        (
            "unstamped reliable",
            game_data_message(None, None, None, None),
            None,
            ExpectedClassification::Unstamped,
        ),
        (
            "unstamped latest without key",
            game_data_message(None, None, Some(DeliveryClass::Latest), None),
            None,
            ExpectedClassification::Rejected,
        ),
        (
            "unstamped reliable with key",
            game_data_message(None, None, Some(DeliveryClass::Reliable), Some(9)),
            None,
            ExpectedClassification::Rejected,
        ),
        (
            "partial stamp",
            game_data_message(Some(11), None, None, None),
            Some(room_id),
            ExpectedClassification::Rejected,
        ),
        (
            "stamped without room",
            game_data_message(Some(11), Some(3), None, None),
            None,
            ExpectedClassification::Rejected,
        ),
    ];

    for (context, message, room_id, expected) in cases {
        let original = Arc::clone(&message);
        match (
            classify_outbound_data(DeliveryMessage::new(message), room_id),
            expected,
        ) {
            (Ok(data), ExpectedClassification::Stamped(metadata)) => {
                assert!(
                    data.delivery.shares_message_arc_with(&original),
                    "{context}"
                );
                assert_eq!(data.metadata, Some(metadata), "{context}");
            }
            (Ok(data), ExpectedClassification::Unstamped) => {
                assert!(
                    data.delivery.shares_message_arc_with(&original),
                    "{context}"
                );
                assert_eq!(data.metadata, None, "{context}");
            }
            (Err(returned), ExpectedClassification::Rejected) => {
                assert!(returned.shares_message_arc_with(&original), "{context}");
            }
            (actual, expected) => {
                panic!("{context}: got {actual:?}, expected {expected:?}")
            }
        }
    }
}

#[test]
fn outbound_classification_distinguishes_delivery_transitions() {
    let operation_id = uuid::Uuid::from_u128(1);
    for (context, message, _) in outbound_queue::correlated_transition_cases() {
        assert!(
            is_delivery_transition(message.as_ref()),
            "{context}: correlated success must be a transition"
        );
    }
    for (context, message, expected) in [
        ("ordinary room departure", ServerMessage::RoomLeft, true),
        (
            "correlated operation failure",
            ServerMessage::room_operation_failed(operation_id, "rejected", None),
            false,
        ),
        ("ordinary control", ServerMessage::Pong, false),
    ] {
        assert_eq!(is_delivery_transition(&message), expected, "{context}");
    }
}

#[test]
fn queue_outcome_accounting_distinguishes_enqueued_loss_and_cancellation() {
    for (context, outcome, expected, enqueued, canceled, losses, sent) in [
        (
            "delivered without loss",
            QueueEnqueueOutcome {
                enqueued: true,
                losses: 0,
            },
            DeliveryOutcome::Delivered,
            1,
            0,
            0,
            1,
        ),
        (
            "delivered after replacement",
            QueueEnqueueOutcome {
                enqueued: true,
                losses: 2,
            },
            DeliveryOutcome::Delivered,
            1,
            0,
            2,
            1,
        ),
        (
            "accounted drop",
            QueueEnqueueOutcome {
                enqueued: false,
                losses: 2,
            },
            DeliveryOutcome::AccountedDrop,
            0,
            0,
            2,
            0,
        ),
        (
            "canceled without loss",
            QueueEnqueueOutcome {
                enqueued: false,
                losses: 0,
            },
            DeliveryOutcome::Canceled,
            0,
            1,
            0,
            0,
        ),
    ] {
        let metrics = ServerMetrics::new();
        let connection_stats = Arc::new(ConnectionDeliveryStats::default());

        assert_eq!(
            record_queue_outcome(&metrics, Some(&connection_stats), outcome),
            expected,
            "{context}"
        );
        assert_eq!(
            metrics
                .websocket_deliveries_enqueued
                .load(Ordering::Relaxed),
            enqueued,
            "{context}: enqueued"
        );
        assert_eq!(
            metrics
                .websocket_deliveries_canceled
                .load(Ordering::Relaxed),
            canceled,
            "{context}: canceled"
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            losses,
            "{context}: server losses"
        );
        assert_eq!(
            connection_stats.sent_to_you.load(Ordering::Relaxed),
            sent,
            "{context}: connection sends"
        );
        assert_eq!(
            connection_stats.dropped_for_you.load(Ordering::Relaxed),
            losses,
            "{context}: connection losses"
        );
    }
}

#[tokio::test]
async fn default_conditional_player_send_respects_drain_and_predicate() {
    for (context, drain_started, predicate_allows, expected_sent, expected_sends) in [
        ("normal delivery", false, true, true, 1),
        ("drain already active", true, true, false, 0),
        ("caller predicate false", false, false, false, 0),
    ] {
        let coordinator = FallbackCoordinator::default();
        let player = PlayerId::from_u128(0x66666666666666666666666666666666);
        let (_drain_tx, drain_rx) = tokio::sync::watch::channel(drain_started);
        let should_send = || predicate_allows;

        let sent = coordinator
            .send_to_player_if(&player, test_message(), &should_send, drain_rx)
            .await
            .unwrap_or_else(|err| panic!("{context}: conditional send failed: {err}"));

        assert_eq!(sent, expected_sent, "{context}: unexpected return value");
        let sends = coordinator.sends.lock().await;
        assert_eq!(
            sends.len(),
            expected_sends,
            "{context}: unexpected direct-send side effects"
        );
        if expected_sent {
            assert_eq!(sends[0].0, player, "{context}: sent to wrong player");
            assert!(
                matches!(sends[0].1, ServerMessage::Pong),
                "{context}: sent unexpected message: {:?}",
                sends[0].1
            );
        }
    }
}

#[tokio::test]
async fn default_room_send_delegates_when_routing_snapshot_is_unknown() {
    let coordinator = FallbackCoordinator::default();
    let room_id = RoomId::from_u128(0x66666666666666666666666666666667);
    let player_id = PlayerId::from_u128(0x66666666666666666666666666666668);

    assert_eq!(
        coordinator.routed_player_ids(&room_id).await.unwrap(),
        None,
        "the default routing snapshot must remain unknown"
    );
    assert!(
        coordinator
            .send_to_player_in_room(&player_id, &room_id, test_message())
            .await
            .unwrap(),
        "the default room send must report delegated success"
    );

    let sends = coordinator.sends.lock().await;
    assert_eq!(sends.len(), 1, "the default room send must delegate once");
    assert_eq!(
        sends[0].0, player_id,
        "the delegate received the wrong player"
    );
    assert!(
        matches!(sends[0].1, ServerMessage::Pong),
        "the delegate received an unexpected message: {:?}",
        sends[0].1
    );
}

#[tokio::test]
async fn default_conditional_room_send_respects_predicate() {
    let room_id = RoomId::from_u128(0x66666666666666666666666666666671);
    let player_id = PlayerId::from_u128(0x66666666666666666666666666666672);
    for (context, allowed) in [("accepted", true), ("refused", false)] {
        let coordinator = FallbackCoordinator::default();
        let sent = coordinator
            .send_to_player_in_room_if(&player_id, &room_id, test_message(), &|| allowed)
            .await
            .unwrap_or_else(|error| panic!("{context}: conditional room send failed: {error}"));
        assert_eq!(sent, allowed, "{context}: wrong send result");
        let sends = coordinator.sends.lock().await;
        assert_eq!(
            sends.len(),
            usize::from(allowed),
            "{context}: wrong send count"
        );
        if let Some((recipient, message)) = sends.first() {
            assert_eq!(*recipient, player_id, "{context}: wrong recipient");
            assert!(
                matches!(message, ServerMessage::Pong),
                "{context}: wrong message"
            );
        }
    }
}

#[tokio::test]
async fn default_exact_membership_send_accepts_only_equal_sets() {
    let room_id = RoomId::from_u128(0x66666666666666666666666666666669);
    let player_id = PlayerId::from_u128(0x6666666666666666666666666666666a);
    let peer_id = PlayerId::from_u128(0x6666666666666666666666666666666b);
    let outsider_id = PlayerId::from_u128(0x6666666666666666666666666666666c);

    for (context, expected_members, expected_sent) in [
        (
            "same members in different order",
            vec![peer_id, player_id],
            true,
        ),
        ("different member set", vec![player_id, outsider_id], false),
    ] {
        let coordinator = FallbackCoordinator {
            routed_player_ids: Some(vec![player_id, peer_id]),
            ..FallbackCoordinator::default()
        };

        let sent = coordinator
            .send_to_player_in_room_if_members(
                &player_id,
                &room_id,
                &expected_members,
                test_message(),
            )
            .await
            .unwrap_or_else(|err| panic!("{context}: membership send failed: {err}"));

        assert_eq!(sent, expected_sent, "{context}: unexpected return value");
        let sends = coordinator.sends.lock().await;
        assert_eq!(
            sends.len(),
            usize::from(expected_sent),
            "{context}: unexpected direct-send side effects"
        );
        if expected_sent {
            assert_eq!(sends[0].0, player_id, "{context}: sent to wrong player");
            assert!(
                matches!(sends[0].1, ServerMessage::Pong),
                "{context}: sent unexpected message: {:?}",
                sends[0].1
            );
        }
    }
}

#[tokio::test]
async fn default_conditional_try_send_respects_predicate_and_delegates() {
    for (context, predicate_allows, delegate_result, expected_sent, expected_attempts) in [
        ("delegated success", true, true, true, 1),
        ("delegated failure", true, false, false, 1),
        ("caller predicate false", false, true, false, 0),
    ] {
        let coordinator = FallbackCoordinator::default();
        coordinator
            .try_send_result
            .store(delegate_result, Ordering::Relaxed);
        let player = PlayerId::from_u128(0x77777777777777777777777777777777);
        let should_send = || predicate_allows;

        let sent = coordinator
            .try_send_to_player_if(&player, test_message(), &should_send)
            .await
            .unwrap_or_else(|err| panic!("{context}: conditional try-send failed: {err}"));

        assert_eq!(sent, expected_sent, "{context}: unexpected return value");
        assert_eq!(
            coordinator.try_send_attempts.load(Ordering::Relaxed),
            expected_attempts,
            "{context}: unexpected try-send attempt count"
        );
    }
}

#[tokio::test]
async fn default_conditional_broadcast_checks_guards_before_hook() {
    for (context, drain_started, predicate_allows) in [
        ("drain already active", true, true),
        ("caller predicate false", false, false),
    ] {
        let coordinator = FallbackCoordinator::default();
        let room_id = RoomId::from_u128(0x88888888888888888888888888888888);
        let sender = PlayerId::from_u128(0x99999999999999999999999999999999);
        let (_drain_tx, drain_rx) = tokio::sync::watch::channel(drain_started);
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_for_hook = Arc::clone(&hook_calls);
        let should_send = || predicate_allows;

        let sent = coordinator
            .broadcast_to_room_except_if_with_hook(
                &room_id,
                &sender,
                test_message(),
                &should_send,
                drain_rx,
                Box::new(move || {
                    Box::pin(async move {
                        hook_calls_for_hook.fetch_add(1, Ordering::Relaxed);
                    })
                }),
            )
            .await
            .unwrap_or_else(|err| panic!("{context}: conditional broadcast failed: {err}"));

        assert!(!sent, "{context}: broadcast must be skipped");
        assert_eq!(
            hook_calls.load(Ordering::Relaxed),
            0,
            "{context}: skipped broadcast must not run its hook"
        );
        assert!(
            coordinator.broadcasts_except.lock().await.is_empty(),
            "{context}: skipped broadcast must not delegate"
        );
    }
}

#[derive(Clone, Copy)]
enum HookChange {
    None,
    StartDrain,
    RejectPredicate,
}

#[tokio::test]
async fn default_conditional_broadcast_commits_once_hook_runs() {
    for (context, hook_change) in [
        ("normal delivery", HookChange::None),
        ("hook starts drain", HookChange::StartDrain),
        ("hook rejects predicate", HookChange::RejectPredicate),
    ] {
        let coordinator = FallbackCoordinator::default();
        let room_id = RoomId::from_u128(0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa);
        let sender = PlayerId::from_u128(0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb);
        let (drain_tx, drain_rx) = tokio::sync::watch::channel(false);
        let predicate_allows = Arc::new(AtomicBool::new(true));
        let predicate_for_call = Arc::clone(&predicate_allows);
        let should_send = move || predicate_for_call.load(Ordering::Relaxed);
        let predicate_for_hook = Arc::clone(&predicate_allows);
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_calls_for_hook = Arc::clone(&hook_calls);

        let sent = coordinator
            .broadcast_to_room_except_if_with_hook(
                &room_id,
                &sender,
                test_message(),
                &should_send,
                drain_rx,
                Box::new(move || {
                    Box::pin(async move {
                        hook_calls_for_hook.fetch_add(1, Ordering::Relaxed);
                        match hook_change {
                            HookChange::None => {}
                            HookChange::StartDrain => {
                                let _ = drain_tx.send(true);
                            }
                            HookChange::RejectPredicate => {
                                predicate_for_hook.store(false, Ordering::Relaxed);
                            }
                        }
                    })
                }),
            )
            .await
            .unwrap_or_else(|err| panic!("{context}: conditional broadcast failed: {err}"));

        assert!(sent, "{context}: broadcast must commit once the hook runs");
        assert_eq!(
            hook_calls.load(Ordering::Relaxed),
            1,
            "{context}: hook should run exactly once"
        );
        let broadcasts = coordinator.broadcasts_except.lock().await;
        assert_eq!(
            broadcasts.len(),
            1,
            "{context}: committed broadcast must delegate exactly once"
        );
        let (broadcast_room, except_player, message) = &broadcasts[0];
        assert_eq!(*broadcast_room, room_id, "{context}: wrong broadcast room");
        assert_eq!(*except_player, sender, "{context}: wrong excluded sender");
        assert!(
            matches!(message, ServerMessage::Pong),
            "{context}: unexpected broadcast message: {message:?}"
        );
    }
}

#[tokio::test]
async fn default_initial_registration_registers_only_after_delivery() {
    let coordinator = FallbackCoordinator::default();
    let room_id = RoomId::from_u128(0x33333333333333333333333333333333);
    let player = PlayerId::from_u128(0x44444444444444444444444444444444);
    let (handle, mut rx, _listener) = delivery_handle(1);

    let outcome = coordinator
        .register_local_client_with_initial_message(player, room_id, handle, Box::new(test_message))
        .await
        .expect("default fallback registration succeeds");

    assert_eq!(outcome, DeliveryOutcome::Delivered);
    let initial_message = rx
        .try_recv()
        .expect("initial message must be queued before registration");
    assert!(
        matches!(initial_message.as_ref(), ServerMessage::Pong),
        "unexpected initial message"
    );
    assert_eq!(
        coordinator.registrations.lock().await.as_slice(),
        &[(player, Some(room_id))],
        "the fallback must register the client after queuing the initial message"
    );

    let blocked_player = PlayerId::from_u128(0x55555555555555555555555555555555);
    let (blocked_handle, blocked_rx, blocked_listener) = delivery_handle(1);
    blocked_handle
        .sender
        .try_send(test_message(), None)
        .expect("prefill the single-slot queue");

    let outcome = coordinator
        .register_local_client_with_initial_message(
            blocked_player,
            room_id,
            blocked_handle,
            Box::new(test_message),
        )
        .await
        .expect("full-queue fallback returns an outcome, not an error");

    assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
    assert_eq!(
        coordinator.registrations.lock().await.as_slice(),
        &[(player, Some(room_id))],
        "the fallback must not register a client whose initial message was not queued"
    );
    assert_eq!(
        blocked_listener.requested_reason(),
        Some(CloseReason::SlowConsumer),
        "the fallback must request a slow-consumer close for a full initial queue"
    );
    drop(blocked_rx);

    let (closing_handle, mut closing_rx, closing_listener) = delivery_handle(1);
    let close = closing_handle.close.clone();
    let outcome = coordinator
        .register_local_client_with_initial_message(
            blocked_player,
            room_id,
            closing_handle,
            Box::new(move || {
                assert!(close.request_close(CloseReason::Unregistered));
                test_message()
            }),
        )
        .await
        .expect("known-close fallback cancels registration");
    assert_eq!(outcome, DeliveryOutcome::Canceled);
    assert_eq!(
        closing_listener.requested_reason(),
        Some(CloseReason::Unregistered)
    );
    let unexpected = closing_rx.try_recv();
    assert!(matches!(
        unexpected,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
    assert_eq!(
        coordinator.registrations.lock().await.as_slice(),
        &[(player, Some(room_id))]
    );
}

#[tokio::test]
async fn default_async_initial_registration_respects_commit_predicate() {
    let room_id = RoomId::from_u128(0x33333333333333333333333333333335);
    let player_id = PlayerId::from_u128(0x44444444444444444444444444444445);
    for (context, allowed) in [("accepted", true), ("refused", false)] {
        let coordinator = FallbackCoordinator::default();
        let (handle, mut receiver, _listener) = delivery_handle(1);
        let builder_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&builder_calls);
        let outcome = coordinator
            .register_local_client_with_initial_message_async(
                player_id,
                room_id,
                handle,
                &|| allowed,
                None,
                None,
                Box::new(move |members| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Box::pin(async move {
                        assert_eq!(members, vec![player_id]);
                        Ok(test_message())
                    })
                }),
            )
            .await
            .unwrap_or_else(|error| panic!("{context}: async registration failed: {error}"));
        assert_eq!(
            outcome,
            if allowed {
                DeliveryOutcome::Delivered
            } else {
                DeliveryOutcome::Canceled
            },
            "{context}: wrong registration outcome"
        );
        assert_eq!(builder_calls.load(Ordering::Relaxed), 1);
        let expected_registrations = if allowed {
            vec![(player_id, Some(room_id))]
        } else {
            Vec::new()
        };
        assert_eq!(
            *coordinator.registrations.lock().await,
            expected_registrations,
            "{context}: wrong registration state"
        );
        let queued_message = receiver.try_recv();
        if allowed {
            assert!(
                matches!(queued_message, Ok(message) if matches!(message.as_ref(), ServerMessage::Pong)),
                "{context}: expected the initial frame"
            );
        } else {
            assert!(
                matches!(
                    queued_message,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
                ),
                "{context}: canceled delivery closes the unregistered channel"
            );
        }
    }
}

#[tokio::test]
async fn default_initial_registration_distinguishes_zero_and_positive_losses() {
    let room_id = RoomId::from_u128(0x33333333333333333333333333333334);
    let coordinator = FallbackCoordinator::default();

    let (sender, _receiver) = outbound_queue::channel(1, 4);
    let sender = DeliverySender::classified(sender);
    sender.set_protocol_version(3);
    let room_sender = sender.next_generation();
    let transition = Arc::new(ServerMessage::SpectatorJoined(Box::new(
        SpectatorJoinedPayload {
            room_id,
            room_code: "LOSS01".to_string(),
            spectator_id: test_player(),
            game_name: "loss-test".to_string(),
            current_players: Vec::new(),
            current_spectators: Vec::new(),
            lobby_state: LobbyState::Waiting,
            reason: None,
        },
    )));
    assert_eq!(
        room_sender
            .try_send(transition, Some(room_id))
            .expect("establish the classified room scope"),
        QueueEnqueueOutcome {
            enqueued: true,
            losses: 0,
        }
    );
    assert_eq!(
        room_sender
            .try_send(
                game_data_message(Some(1), Some(1), Some(DeliveryClass::Reliable), None,),
                Some(room_id),
            )
            .expect("fill the one-slot data lane"),
        QueueEnqueueOutcome {
            enqueued: true,
            losses: 0,
        }
    );
    let (close, _listener) = ConnectionCloseSignal::channel();
    let accounted = coordinator
        .register_local_client_with_initial_message(
            PlayerId::from_u128(0x44444444444444444444444444444445),
            room_id,
            ClientDeliveryHandle {
                sender: room_sender,
                close,
            },
            Box::new(|| game_data_message(Some(2), Some(1), Some(DeliveryClass::Volatile), None)),
        )
        .await
        .expect("a causally reported lossy omission is a valid outcome");
    assert_eq!(accounted, DeliveryOutcome::AccountedDrop);

    let (sender, _receiver) = outbound_queue::channel(1, 1);
    let stale_sender = DeliverySender::classified(sender);
    stale_sender.set_protocol_version(3);
    let (close, _listener) = ConnectionCloseSignal::channel();
    let canceled = coordinator
        .register_local_client_with_initial_message(
            PlayerId::from_u128(0x55555555555555555555555555555556),
            room_id,
            ClientDeliveryHandle {
                sender: stale_sender,
                close,
            },
            Box::new(test_message),
        )
        .await
        .expect("a stale zero-loss scope is a valid cancellation");
    assert_eq!(canceled, DeliveryOutcome::Canceled);
    assert!(
        coordinator.registrations.lock().await.is_empty(),
        "neither an accounted drop nor a cancellation publishes the route"
    );
}

#[tokio::test]
async fn classified_delivery_permits_commit_transition_and_cancel_old_scope() {
    let (sender, mut receiver) = outbound_queue::channel(1, 2);
    let current = DeliverySender::classified(sender);
    current.set_protocol_version(3);
    let stale = current
        .try_reserve_control(None)
        .expect("reserve an ordinary generation-zero control permit");
    let transition = current
        .next_generation()
        .try_reserve_control(None)
        .expect("reserve the next-generation transition permit");

    assert!(
        transition
            .send(Arc::new(ServerMessage::RoomLeft))
            .expect("the DeliveryPermit wrapper must commit the transition")
            .enqueued
    );
    assert_eq!(
        stale
            .send(test_message())
            .expect("the old DeliveryPermit resolves as cancellation"),
        QueueEnqueueOutcome {
            enqueued: false,
            losses: 0,
        }
    );
    assert!(matches!(
        receiver
            .recv()
            .await
            .expect("classified receiver remains healthy")
            .expect("the transition must be queued")
            .payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::RoomLeft)
    ));
    match receiver.try_recv() {
        Err(outbound_queue::TryReceiveError::Empty) => {}
        Ok(message) => panic!("unexpected post-transition control: {message:?}"),
        Err(other) => panic!("classified receiver ended unexpectedly: {other:?}"),
    }
}

/// (a) Fast path: an attempt against a queue with room is enqueued
/// immediately — no backpressure, no drops, conservation exact.
#[tokio::test(start_paused = true)]
async fn fast_path_delivery_is_enqueued_without_backpressure() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, mut rx, _listener) = delivery_handle(4);

    let outcome = deliver_or_disconnect(
        &metrics,
        TEST_TIMEOUT,
        &test_player(),
        &handle,
        test_message(),
    )
    .await;

    assert_eq!(outcome, DeliveryOutcome::Delivered);
    let delivered = rx
        .try_recv()
        .expect("delivered message must be on the recipient queue");
    assert!(
        matches!(delivered.as_ref(), ServerMessage::Pong),
        "unexpected message on the recipient queue: {delivered:?}"
    );
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        0,
        "fast-path delivery must not register backpressure"
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0
    );
    assert_conservation(&metrics);
}

/// (b) Full queue drained by a reader: the delivery waits (exactly one
/// backpressure event) and still lands — nothing dropped, no disconnect.
#[tokio::test(start_paused = true)]
async fn backpressured_delivery_waits_for_drain_and_still_lands() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, mut rx, _listener) = delivery_handle(1);
    handle
        .sender
        .try_send(test_message(), None)
        .expect("prefill the single-slot queue");

    let delivery = spawn_delivery(&metrics, &handle);

    // Wait until the delivery has demonstrably parked on the full queue,
    // so this test cannot pass by draining ahead of the writer.
    let metrics_for_wait = Arc::clone(&metrics);
    yield_until("delivery must hit the backpressure path", move || {
        metrics_for_wait
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            > 0
    })
    .await;

    // Drain the prefilled message; the parked send now completes.
    rx.recv().await.expect("prefilled message must be readable");
    let outcome = delivery.await.expect("delivery task must not panic");
    assert_eq!(outcome, DeliveryOutcome::Delivered);
    rx.recv()
        .await
        .expect("backpressured message must be enqueued after the drain");

    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1,
        "exactly one backpressure event for one parked delivery"
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0,
        "a consumer that drains within the grace window must not be disconnected"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0
    );
    assert_conservation(&metrics);
}

/// Regression for #290: capacity returned before the grace deadline must
/// not be reclassified as a timeout merely because the producer task was
/// not polled again until after that deadline.
#[tokio::test(start_paused = true)]
async fn capacity_returned_before_deadline_survives_delayed_producer_poll() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    let (sender, mut receiver) = outbound_queue::channel(1, 1);
    sender.set_protocol_version(3);
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified data lane");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(game_data_message(None, None, None, None)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };
    let mut wait = Box::pin(finish_backpressured_delivery_in_room(&metrics, pending));
    assert!(
        futures_util::poll!(wait.as_mut()).is_pending(),
        "delivery must register its full-queue wait"
    );

    tokio::time::advance(Duration::from_millis(500)).await;
    let prefill = receiver
        .try_recv()
        .expect("the writer returns capacity before the deadline");
    drop(prefill);

    // Model a hosted worker that is not scheduled while another worker
    // continues draining the socket. Both the capacity notification and
    // timer are ready when the producer is finally polled again.
    tokio::time::advance(Duration::from_millis(501)).await;
    assert_eq!(
        wait.await.2,
        DeliveryOutcome::Delivered,
        "pre-deadline queue progress must win over delayed timer polling"
    );
    let delivered = receiver
        .try_recv()
        .expect("the pending delivery must consume the returned capacity");
    drop(delivered);
    assert_eq!(listener.requested_reason(), None);
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        1
    );
    assert_conservation(&metrics);
}

/// A parked delivery dropped without resolution (its owning broadcast or
/// scalar future was cancelled mid-await) must still resolve the attempt:
/// the drop is counted globally, the queue ledger records the abandonment,
/// and no close is requested of the healthy recipient.
#[tokio::test]
async fn dropping_a_parked_delivery_resolves_attempt_accounting() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    let (sender, mut receiver) = outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
    sender.set_protocol_version(3);
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified data lane");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(game_data_message(None, None, None, None)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    // Emulate cancellation of the awaiting broadcast/scalar future.
    drop(pending);

    assert_eq!(
        listener.requested_reason(),
        None,
        "a cancelled parked delivery is not a slow-consumer fault of the recipient"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        1,
        "the abandoned attempt must resolve as an accounted drop"
    );
    assert_conservation(&metrics);

    // The recipient-facing queue ledger must record the abandonment so a
    // later cumulative delivery report carries it.
    handle.sender.try_enqueue_report_snapshot_for_test();
    let report_item = receiver
        .try_recv_control()
        .expect("control item")
        .expect("snapshot report enqueued");
    let outbound_queue::OutboundPayload::DeliveryReport(report) = &report_item.payload else {
        panic!("expected a delivery report, got {:?}", report_item.payload);
    };
    assert_eq!(
        report.per_class.reliable.abandoned, 1,
        "the queue ledger must count the abandoned parked delivery"
    );
}

/// The witness records the first full-to-non-full transition, not the most
/// recent pop. A later drain must not move timely progress past expiry.
#[tokio::test(start_paused = true)]
async fn continuously_available_capacity_keeps_first_release_timestamp() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    let (sender, mut receiver) = outbound_queue::channel(2, 1);
    sender.set_protocol_version(3);
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    for _ in 0..2 {
        handle
            .sender
            .try_send(game_data_message(None, None, None, None), None)
            .expect("prefill the two-slot classified data lane");
    }
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(game_data_message(None, None, None, None)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };
    let mut wait = Box::pin(finish_backpressured_delivery_in_room(&metrics, pending));
    assert!(futures_util::poll!(wait.as_mut()).is_pending());

    tokio::time::advance(Duration::from_millis(500)).await;
    let first = receiver
        .try_recv()
        .expect("first drain returns capacity before the deadline");
    assert!(matches!(
        &first.payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::GameData { .. })
    ));
    tokio::time::advance(Duration::from_millis(501)).await;
    let second = receiver
        .try_recv()
        .expect("second drain must not overwrite the first release time");
    assert!(matches!(
        &second.payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::GameData { .. })
    ));

    assert_eq!(wait.await.2, DeliveryOutcome::Delivered);
    assert_eq!(listener.requested_reason(), None);
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_conservation(&metrics);
}

/// Issue #417 (window 2): cancelling the *wait* future itself — not just
/// dropping an unresolved parked start — must still resolve the attempt.
/// The wait used to defuse the drop guard before its select, so a wait
/// dropped mid-await lost the resolution entirely even though the park's
/// Drop accounting existed.
#[tokio::test(start_paused = true)]
async fn cancelling_the_parked_delivery_wait_resolves_attempt_accounting() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    let (sender, mut receiver) = outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
    sender.set_protocol_version(3);
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified data lane");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(game_data_message(None, None, None, None)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    // Drive the wait into its select, then emulate cancellation of the
    // awaiting broadcast/scalar future mid-await.
    let mut wait = Box::pin(finish_backpressured_delivery_in_room(&metrics, pending));
    assert!(futures_util::poll!(wait.as_mut()).is_pending());
    drop(wait);

    assert_eq!(
        listener.requested_reason(),
        None,
        "a cancelled parked delivery is not a slow-consumer fault of the recipient"
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        1,
        "the abandoned attempt must resolve as an accounted drop"
    );
    assert_conservation(&metrics);

    // The recipient-facing queue ledger must record the abandonment so a
    // later cumulative delivery report carries it.
    handle.sender.try_enqueue_report_snapshot_for_test();
    let report_item = receiver
        .try_recv_control()
        .expect("control item")
        .expect("snapshot report enqueued");
    let outbound_queue::OutboundPayload::DeliveryReport(report) = &report_item.payload else {
        panic!("expected a delivery report, got {:?}", report_item.payload);
    };
    assert_eq!(
        report.per_class.reliable.abandoned, 1,
        "the queue ledger must count the abandoned parked delivery"
    );
}

/// A pre-deadline release is no longer usable when another producer fills
/// the lane again. Historical progress alone must not revive the wait.
#[tokio::test(start_paused = true)]
async fn postdeadline_capacity_after_refill_does_not_revive_expired_delivery() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    let (sender, mut receiver) = outbound_queue::channel(1, 1);
    sender.set_protocol_version(3);
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified data lane");
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(game_data_message(None, None, None, None)),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };
    let mut wait = Box::pin(finish_backpressured_delivery_in_room(&metrics, pending));
    assert!(futures_util::poll!(wait.as_mut()).is_pending());

    tokio::time::advance(Duration::from_millis(500)).await;
    let first = receiver
        .try_recv()
        .expect("writer briefly returns capacity before the deadline");
    assert!(matches!(
        &first.payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::GameData { .. })
    ));
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("another producer refills the lane");
    tokio::time::advance(Duration::from_millis(501)).await;
    let refilled = receiver
        .try_recv()
        .expect("the refilled item drains only after the deadline");
    assert!(matches!(
        &refilled.payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::GameData { .. })
    ));

    assert_eq!(wait.await.2, DeliveryOutcome::SlowConsumer);
    assert_eq!(listener.requested_reason(), Some(CloseReason::SlowConsumer));
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1
    );
    assert_conservation(&metrics);
}

/// Issue #530: the sender of the reliable-class frame whose enqueue timed
/// out owns the eviction attribution when — and only when — this call
/// initiated the recipient's close. Latest-class frames (which supersede
/// rather than accumulate) never attract attribution, and a concurrent
/// timeout against an already-closing recipient (the loser of the
/// first-requested-close race) stays unattributed.
#[tokio::test(start_paused = true)]
async fn reliable_slow_consumer_eviction_is_attributed_to_the_triggering_sender() {
    let metrics = Arc::new(ServerMetrics::new());
    let recipient = test_player();
    let sender_a = PlayerId::from_u128(501);
    let sender_b = PlayerId::from_u128(502);
    let room_id = RoomId::new_v4();
    let game_data_from = |sender: PlayerId, class: Option<DeliveryClass>, key: Option<u32>| {
        Arc::new(ServerMessage::GameData {
            from_player: sender,
            data: serde_json::json!({"state": 1}),
            seq: None,
            epoch: None,
            class,
            key,
            sender_index: None,
        })
    };

    let (sender, mut _receiver) = outbound_queue::channel(1, 1);
    sender.set_protocol_version(3);
    let (close, _listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified data lane");
    // Ledger lifetime = connection registration (issue #530): the
    // attributed senders must be registered for a record to land.
    metrics.register_slow_consumer_eviction_attributions(sender_a);
    metrics.register_slow_consumer_eviction_attributions(sender_b);

    // Sender A's reliable frame times out against the full lane and
    // initiates the close: attributed to sender A.
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &recipient,
        &handle,
        DeliveryMessage::new(game_data_from(
            sender_a,
            Some(DeliveryClass::Reliable),
            None,
        )),
        Some(room_id),
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };
    tokio::time::advance(Duration::from_millis(1001)).await;
    let (_, _, outcome) = finish_backpressured_delivery_in_room(&metrics, pending).await;
    assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
    assert_eq!(
        metrics.slow_consumer_eviction_attributions_snapshot(),
        std::iter::once((sender_a, 1)).collect(),
        "the reliable-class trigger is attributed to its sender exactly once"
    );

    // Sender B's reliable frame times out against the same stuck
    // recipient, but the close was already requested: no attribution for
    // the loser of the first-requested-close race.
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &recipient,
        &handle,
        DeliveryMessage::new(game_data_from(
            sender_b,
            Some(DeliveryClass::Reliable),
            None,
        )),
        Some(room_id),
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };
    tokio::time::advance(Duration::from_millis(1001)).await;
    let (_, _, outcome) = finish_backpressured_delivery_in_room(&metrics, pending).await;
    assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
    assert_eq!(
        metrics.slow_consumer_eviction_attributions_snapshot(),
        std::iter::once((sender_a, 1)).collect(),
        "a non-initiating timeout stays unattributed"
    );
    assert_conservation(&metrics);
    // Latest/Volatile classes never attract eviction attribution: they
    // supersede or bypass sender backpressure rather than accumulate
    // queue pressure (the classifier test below pins the class gate).
}

/// The attribution classifier: reliable-class data frames carry their
/// sender; latest/volatile do not apply sender backpressure; binary
/// frames are always reliable-class; non-data frames are never
/// attributed.
#[test]
fn reliable_class_sender_classifies_the_attribution_surface() {
    let sender = test_player();
    let game_data = |class: Option<DeliveryClass>, key: Option<u32>| ServerMessage::GameData {
        from_player: sender,
        data: serde_json::json!({"state": 1}),
        seq: Some(1),
        epoch: Some(1),
        class,
        key,
        sender_index: None,
    };

    assert_eq!(
        reliable_class_sender(&game_data(Some(DeliveryClass::Reliable), None)),
        Some(sender)
    );
    assert_eq!(
        reliable_class_sender(&game_data(None, None)),
        Some(sender),
        "an omitted class defaults to reliable"
    );
    assert_eq!(
        reliable_class_sender(&game_data(Some(DeliveryClass::Latest), Some(1))),
        None
    );
    assert_eq!(
        reliable_class_sender(&game_data(Some(DeliveryClass::Volatile), None)),
        None
    );
    assert_eq!(
        reliable_class_sender(&ServerMessage::GameDataBinary {
            from_player: sender,
            encoding: GameDataEncoding::MessagePack,
            payload: bytes::Bytes::from_static(b"payload"),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        }),
        Some(sender),
        "binary frames are always reliable-class"
    );
    assert_eq!(reliable_class_sender(&ServerMessage::Pong), None);
}

/// Issue #416: the capacity witness freezes the lane that was full when
/// the producer parked. A protocol upgrade while parked (v2 → v3) makes
/// every retry recompute a *different* target lane, and the witness used to
/// reject itself on that lane mismatch even though its lane genuinely
/// drained before the deadline — evicting a fully drained, on-rate
/// recipient purely for upgrading mid-backpressure. The release evidence
/// must be evaluated on the witness's own frozen lane.
#[tokio::test(start_paused = true)]
async fn protocol_upgrade_mid_backpressure_does_not_evict_a_drained_recipient() {
    let metrics = Arc::new(ServerMetrics::new());
    let player_id = test_player();
    // Legacy/data capacity 1, control capacity 4: one prefilled frame fills
    // the pre-v3 legacy lane completely.
    let (sender, mut receiver) = outbound_queue::channel(1, 4);
    // Deliberately left at v2: the producer below observes Full on
    // `Lane::Legacy` and its witness must freeze that lane.
    sender
        .try_enqueue_control(test_message())
        .expect("prefill the single-slot legacy lane");
    let (close, listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    let pending = match start_message_delivery_in_room(
        &metrics,
        Duration::from_secs(1),
        &player_id,
        &handle,
        DeliveryMessage::new(test_message()),
        None,
    ) {
        DeliveryStart::Backpressured(pending) => pending,
        DeliveryStart::Complete(outcome) => {
            panic!("full queue unexpectedly completed with {outcome:?}")
        }
    };

    // The connection upgrades while the delivery stays parked; every retry
    // from here on recomputes its target lane as `Lane::Control`.
    handle.sender.set_protocol_version(3);

    // The writer fully drains the legacy lane strictly before the deadline:
    // real capacity returned for this on-rate recipient.
    tokio::time::advance(Duration::from_millis(500)).await;
    assert!(
        matches!(
            receiver.try_recv().expect("legacy drain").payload,
            OutboundPayload::Message(message)
                if matches!(message.as_ref(), ServerMessage::Pong)
        ),
        "the drained item must be the prefilled legacy control frame"
    );

    tokio::time::advance(Duration::from_millis(501)).await;
    let (_, _, outcome) = finish_backpressured_delivery_in_room(&metrics, pending).await;

    assert_eq!(
        outcome,
        DeliveryOutcome::Delivered,
        "a drained on-rate recipient must receive its delivery after upgrading"
    );
    assert_eq!(
        listener.requested_reason(),
        None,
        "a protocol upgrade during backpressure is not a slow-consumer fault"
    );
    assert_conservation(&metrics);

    // The delivery must actually have been enqueued on the upgraded
    // connection's control lane.
    assert!(matches!(
        receiver
            .try_recv()
            .expect("upgraded-lane delivery")
            .payload,
        OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::Pong)
    ));
}

#[tokio::test(start_paused = true)]
async fn classified_full_retry_preserves_the_logical_relay_cache() {
    let metrics = Arc::new(ServerMetrics::new());
    let (sender, mut receiver) = outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
    sender.set_protocol_version(3);
    let (close, _listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    handle
        .sender
        .try_send(game_data_message(None, None, None, None), None)
        .expect("prefill the classified reliable lane");

    let delivery = DeliveryMessage::shared_relay(game_data_message(None, None, None, None));
    let expected_cache = delivery
        .relay_frame_cache()
        .expect("shared relay must carry a cache")
        as *const crate::websocket::RelayFrameCache as usize;
    let task = {
        let metrics = Arc::clone(&metrics);
        let handle = handle.clone();
        tokio::spawn(async move {
            deliver_message_or_disconnect_in_room(
                &metrics,
                TEST_TIMEOUT,
                &test_player(),
                &handle,
                delivery,
                None,
            )
            .await
        })
    };

    let metrics_for_wait = Arc::clone(&metrics);
    yield_until(
        "classified delivery must hit the full/retry path",
        move || {
            metrics_for_wait
                .websocket_backpressure_events
                .load(Ordering::Relaxed)
                > 0
        },
    )
    .await;
    receiver
        .recv()
        .await
        .expect("classified receiver must remain healthy")
        .expect("prefilled classified message must be readable");

    assert_eq!(
        task.await.expect("delivery task must not panic"),
        DeliveryOutcome::Delivered
    );
    let queued = receiver
        .recv()
        .await
        .expect("classified receiver must remain healthy")
        .expect("retried relay must be enqueued");
    let outbound_queue::OutboundPayload::Data(delivery) = queued.payload else {
        panic!("retried classified relay must remain a data carrier");
    };
    let observed_cache = delivery
        .relay_frame_cache()
        .expect("retried relay must retain its cache")
        as *const crate::websocket::RelayFrameCache as usize;
    assert_eq!(
        observed_cache, expected_cache,
        "the reliable Full -> awaited retry path must preserve cache identity"
    );
    assert_conservation(&metrics);
}

#[cfg(feature = "trace-validation")]
#[tokio::test(start_paused = true)]
async fn trace_records_parked_enqueue_after_capacity_returns() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, mut rx, _listener, trace) = traced_delivery_handle(1, "parked-enqueue");
    assert_eq!(
        deliver_or_disconnect(
            &metrics,
            Duration::from_millis(10),
            &test_player(),
            &handle,
            test_message(),
        )
        .await,
        DeliveryOutcome::Delivered
    );
    let delivery = spawn_delivery(&metrics, &handle);
    let metrics_for_wait = Arc::clone(&metrics);
    yield_until("traced delivery must park", move || {
        metrics_for_wait
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;

    let prefilled = rx.recv().await.expect("drain prefilled item");
    let write_id = handle
        .close
        .start_trace_write(&prefilled, false)
        .expect("prefilled delivery is correlated");
    handle.close.finish_trace_write(write_id, false);
    assert_eq!(
        delivery.await.expect("delivery task must not panic"),
        DeliveryOutcome::Delivered
    );
    assert_eq!(
        trace_actions(&trace),
        vec![
            "SendFast",
            "SendFull",
            "WriterStart",
            "WriterDrain",
            "ParkedEnqueue"
        ]
    );
}

#[cfg(feature = "trace-validation")]
#[tokio::test(start_paused = true)]
async fn trace_records_parked_channel_close_when_receiver_disappears() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, rx, _listener, trace) = traced_delivery_handle(1, "parked-close");
    assert_eq!(
        deliver_or_disconnect(
            &metrics,
            Duration::from_millis(10),
            &test_player(),
            &handle,
            test_message(),
        )
        .await,
        DeliveryOutcome::Delivered
    );
    let delivery = spawn_delivery(&metrics, &handle);
    let metrics_for_wait = Arc::clone(&metrics);
    yield_until("traced delivery must park", move || {
        metrics_for_wait
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;

    assert!(handle.close.request_close(CloseReason::Unregistered));
    handle.close.record_trace_queue_closed();
    drop(rx);
    assert_eq!(
        delivery.await.expect("delivery task must not panic"),
        DeliveryOutcome::ChannelClosed
    );
    assert_eq!(
        trace_actions(&trace),
        vec![
            "SendFast",
            "SendFull",
            "LifecycleClose",
            "QueueClose",
            "ParkedChannelClosed"
        ]
    );
}

#[cfg(feature = "trace-validation")]
#[test]
fn trace_rejects_generic_slow_consumer_close_as_out_of_model() {
    let trace = Arc::new(
        crate::trace_validation::DeliveryTraceRecorder::new("generic-slow-close", 1)
            .expect("valid delivery trace recorder"),
    );
    let (close, _listener) = ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));

    assert!(close.request_close(CloseReason::SlowConsumer));
    assert_eq!(trace_actions(&trace), vec!["Unsupported"]);
}

#[cfg(feature = "trace-validation")]
#[tokio::test(start_paused = true)]
async fn trace_retains_lifecycle_close_flush_when_parked_timeout_loses_race() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, mut rx, _listener, trace) = traced_delivery_handle(1, "lifecycle-timeout");
    assert_eq!(
        deliver_or_disconnect(
            &metrics,
            Duration::from_millis(10),
            &test_player(),
            &handle,
            test_message(),
        )
        .await,
        DeliveryOutcome::Delivered
    );

    let delivery = spawn_delivery(&metrics, &handle);
    let metrics_for_wait = Arc::clone(&metrics);
    yield_until("traced delivery must park", move || {
        metrics_for_wait
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
    })
    .await;

    assert!(handle.close.request_close(CloseReason::Unregistered));
    assert_eq!(
        delivery.await.expect("delivery task must not panic"),
        DeliveryOutcome::SlowConsumer,
        "the parked delivery still expires even though lifecycle close won"
    );
    handle.close.record_trace_queue_closed();

    let prefilled = rx.recv().await.expect("drain prefilled item");
    let write_id = handle
        .close
        .start_trace_write(&prefilled, true)
        .expect("lifecycle close must retain its bounded final flush");
    handle.close.finish_trace_write(write_id, true);

    assert_eq!(
        trace_actions(&trace),
        vec![
            "SendFast",
            "SendFull",
            "LifecycleClose",
            "GraceExpired",
            "QueueClose",
            "CloseFlushStart",
            "CloseFlushDrain",
        ]
    );
}

/// (c) Full queue never drained: every racing delivery times out as a
/// slow consumer and counts its abandoned message as dropped, but the
/// disconnect metric counts the CONNECTION exactly once — only the racer
/// that actually initiated the close (the `request_close` dedup) — and the
/// close listener resolves with `CloseReason::SlowConsumer`.
#[tokio::test(start_paused = true)]
async fn stuck_recipient_counts_one_disconnect_across_racing_deliveries() {
    const RACING_DELIVERIES: u64 = 4;

    let metrics = Arc::new(ServerMetrics::new());
    let (handle, rx, mut listener) = delivery_handle(1);
    handle
        .sender
        .try_send(test_message(), None)
        .expect("prefill the single-slot queue");

    // Four concurrent deliveries against the same stuck handle. With the
    // clock paused, the slow-consumer window elapses the instant all four
    // are parked — no wall-clock waiting, no scheduling luck.
    let deliveries: Vec<_> = (0..RACING_DELIVERIES)
        .map(|_| spawn_delivery(&metrics, &handle))
        .collect();
    for delivery in deliveries {
        let outcome = delivery.await.expect("delivery task must not panic");
        assert_eq!(outcome, DeliveryOutcome::SlowConsumer);
    }

    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        RACING_DELIVERIES
    );
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        RACING_DELIVERIES
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        RACING_DELIVERIES,
        "every abandoned message must be counted as dropped"
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1,
        "racing timeouts against one stuck connection must count ONE disconnect"
    );
    assert_eq!(
        metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        closed_with_timeout(&mut listener, "stuck recipient close").await,
        Some(CloseReason::SlowConsumer),
        "the stuck connection must be asked to close as a slow consumer"
    );
    assert_conservation(&metrics);
    drop(rx); // kept alive throughout so the queue stayed full, not closed
}

/// (d) Receiver dropped before the send: a normal disconnect race —
/// reported as `ChannelClosed`, never counted as a drop.
#[tokio::test(start_paused = true)]
async fn receiver_dropped_before_send_is_channel_closed_not_a_drop() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, rx, _listener) = delivery_handle(1);
    drop(rx);

    let outcome = deliver_or_disconnect(
        &metrics,
        TEST_TIMEOUT,
        &test_player(),
        &handle,
        test_message(),
    )
    .await;

    assert_eq!(outcome, DeliveryOutcome::ChannelClosed);
    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0,
        "a disconnect race is not a delivery fault and must not count as a drop"
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_conservation(&metrics);
}

#[tokio::test(start_paused = true)]
async fn classified_data_closed_race_is_abandoned_exactly_once() {
    let metrics = Arc::new(ServerMetrics::new());
    let (sender, receiver) = outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
    let (close, _listener) = ConnectionCloseSignal::channel();
    let handle = ClientDeliveryHandle::classified(sender, close);
    drop(receiver);

    let outcome = deliver_or_disconnect(
        &metrics,
        TEST_TIMEOUT,
        &test_player(),
        &handle,
        Arc::new(ServerMessage::GameData {
            from_player: PlayerId::from_u128(7),
            data: serde_json::json!({"state": 1}),
            seq: None,
            epoch: None,
            class: None,
            key: None,
            sender_index: None,
        }),
    )
    .await;

    assert_eq!(outcome, DeliveryOutcome::ChannelClosed);
    let reliable = metrics.delivery_metrics_by_class().reliable;
    assert_eq!(reliable.attempted, 1);
    assert_eq!(reliable.abandoned, 1);
    assert_eq!(
        reliable.delivered
            + reliable.superseded
            + reliable.dropped_full
            + reliable.dropped
            + reliable.abandoned
            + reliable.unsupported_format,
        reliable.attempted
    );
}

/// (e) Receiver dropped while the delivery is already backpressured: the
/// parked send fails over to `ChannelClosed`, still not a drop.
#[tokio::test(start_paused = true)]
async fn receiver_dropped_while_backpressured_is_channel_closed() {
    let metrics = Arc::new(ServerMetrics::new());
    let (handle, rx, _listener) = delivery_handle(1);
    handle
        .sender
        .try_send(test_message(), None)
        .expect("prefill the single-slot queue");

    let delivery = spawn_delivery(&metrics, &handle);

    let metrics_for_wait = Arc::clone(&metrics);
    yield_until("delivery must hit the backpressure path", move || {
        metrics_for_wait
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            > 0
    })
    .await;

    drop(rx);
    let outcome = delivery.await.expect("delivery task must not panic");
    assert_eq!(outcome, DeliveryOutcome::ChannelClosed);

    assert_eq!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_conservation(&metrics);
}

/// (f) First non-shutdown close reason wins: a second ordinary request is
/// a no-op (returns false) and the listener observes the original reason.
#[tokio::test]
async fn close_signal_first_non_shutdown_reason_wins_and_listener_observes_it() {
    let (signal, mut listener) = ConnectionCloseSignal::channel();

    assert!(
        signal.request_close(CloseReason::SlowConsumer),
        "the first close request must set the reason"
    );
    assert!(
        !signal.request_close(CloseReason::Unregistered),
        "a second close request must be a no-op"
    );

    assert_eq!(
        closed_with_timeout(&mut listener, "first non-shutdown close").await,
        Some(CloseReason::SlowConsumer)
    );
    // The listener is level-triggered: once closed, it stays closed with
    // the same (first) reason.
    assert_eq!(
        closed_with_timeout(&mut listener, "repeated first non-shutdown close").await,
        Some(CloseReason::SlowConsumer)
    );
}

/// Shutdown drain is the priority lifecycle close: it must be able to
/// restore the semantic 4000 close when activity cleanup raced first.
#[tokio::test]
async fn close_signal_shutdown_supersedes_previous_lifecycle_reason() {
    let (signal, mut listener) = ConnectionCloseSignal::channel();

    assert!(signal.request_close(CloseReason::ActivityTimeout));
    assert!(signal.request_close(CloseReason::Shutdown));
    assert!(
        !signal.request_close(CloseReason::SlowConsumer),
        "shutdown remains the final reason once requested"
    );

    assert_eq!(
        closed_with_timeout(&mut listener, "shutdown close").await,
        Some(CloseReason::Shutdown)
    );
    assert_eq!(
        closed_with_timeout(&mut listener, "repeated shutdown close").await,
        Some(CloseReason::Shutdown)
    );
}

/// (f) Dropping every signal clone without a reason completes the
/// listener with `None` (the `changed().await.is_err()` arm) — both for a
/// listener that is already waiting and for one that starts waiting after
/// the drop.
#[tokio::test]
async fn close_listener_resolves_when_all_signal_clones_drop() {
    let (signal, listener) = ConnectionCloseSignal::channel();
    let signal_clone = signal.clone();

    // A listener parked BEFORE the drop must be woken by it.
    let mut waiting_listener = listener.clone();
    let waiter = tokio::spawn(async move {
        closed_with_timeout(&mut waiting_listener, "waiting dropped-signal listener").await
    });
    // Let the waiter park on `changed()` before dropping the signals.
    tokio::task::yield_now().await;

    drop(signal);
    drop(signal_clone);
    assert_eq!(
        waiter.await.expect("waiter task must not panic"),
        None,
        "unregistration alone (all signal clones dropped) must end the wait"
    );

    // A listener that starts waiting AFTER the drop resolves immediately.
    let mut late_listener = listener;
    assert_eq!(
        closed_with_timeout(&mut late_listener, "late dropped-signal listener").await,
        None
    );
}

/// The non-blocking peek used by terminal paths to recover a reason an
/// unbiased select may have raced past: `None` until a close is
/// requested, then exactly the first requested reason.
#[tokio::test]
async fn requested_reason_peeks_without_blocking() {
    let (signal, listener) = ConnectionCloseSignal::channel();
    assert_eq!(listener.requested_reason(), None);

    assert!(signal.request_close(CloseReason::IdleTimeout));
    assert_eq!(listener.requested_reason(), Some(CloseReason::IdleTimeout));

    // First non-shutdown reason wins in the peek too.
    assert!(!signal.request_close(CloseReason::Unregistered));
    assert_eq!(listener.requested_reason(), Some(CloseReason::IdleTimeout));

    assert!(signal.request_close(CloseReason::Shutdown));
    assert_eq!(listener.requested_reason(), Some(CloseReason::Shutdown));
}

#[tokio::test(start_paused = true)]
async fn close_request_time_survives_duplicate_requests_and_shutdown_upgrade() {
    for delivery_timeout in [false, true] {
        let (signal, mut listener) = ConnectionCloseSignal::channel();
        assert_eq!(signal.requested_at(), None);
        let started = tokio::time::Instant::now();
        assert!(if delivery_timeout {
            signal.request_delivery_timeout_close(None)
        } else {
            signal.request_close(CloseReason::IdleTimeout)
        });
        assert_eq!(signal.requested_at(), Some(started));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!signal.request_close(CloseReason::Unregistered));
        assert_eq!(signal.requested_at(), Some(started));
        assert!(signal.request_close(CloseReason::Shutdown));
        assert_eq!(signal.requested_at(), Some(started));
        assert_eq!(listener.closed().await, Some(CloseReason::Shutdown));
        assert!(!signal.request_delivery_timeout_close(None));
        assert_eq!(signal.requested_at(), Some(started));
    }
}

/// The RFC 6455 close-code assignments are documented protocol surface
/// (docs/protocol.md "Close codes"): pin every mapping
/// exactly so a renumbering cannot slip through, and pin the reason
/// strings' close-frame constraints (non-empty, stable, ≤123 bytes).
#[test]
fn close_reasons_map_to_pinned_codes_and_reason_strings() {
    let expectations = [
        (CloseReason::Shutdown, 4000, "server_shutdown"),
        (CloseReason::AuthTimeout, 4001, "auth_timeout"),
        (CloseReason::SlowConsumer, 4002, "slow_consumer"),
        (CloseReason::ActivityTimeout, 4003, "activity_timeout"),
        (CloseReason::IdleTimeout, 4004, "idle_timeout"),
        (CloseReason::RoomInactive, 4005, "room_inactive"),
        (
            CloseReason::InboundRateLimited,
            4006,
            "inbound_rate_limited",
        ),
        (CloseReason::Kicked, 4007, "kicked"),
        (
            CloseReason::OutboundMessageTooLarge,
            1009,
            "outbound_message_too_large",
        ),
        (CloseReason::Unregistered, 1000, "unregistered"),
    ];
    for (reason, code, text) in expectations {
        assert_eq!(
            reason.websocket_close_code(),
            code,
            "{reason:?} must close with pinned code {code}"
        );
        assert_eq!(reason.close_frame_reason(), text);
        assert!(
            !text.is_empty() && text.len() <= 123,
            "close-frame reason for {reason:?} must fit the 123-byte cap"
        );
    }
}
