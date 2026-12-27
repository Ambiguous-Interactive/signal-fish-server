use super::*;

#[cfg(signal_fish_repository_tests)]
mod authority_transfer_tests {
    include!("room_authority_transfer_tests.rs");
}

#[cfg(signal_fish_repository_tests)]
mod ready_commit_tests {
    include!("room_ready_commit_tests.rs");
}
use crate::coordination::{
    ClientDeliveryHandle, ConnectionCloseSignal, MembershipUpdate, MessageCoordinator,
    RoomEventCompletion, RoomEventJob, RoomEventMutationGuard, RoomEventSequencer,
};
use crate::database::{GameDatabase, InMemoryDatabase};
use crate::distributed::SequencedMessage;
use crate::protocol::{ConnectionInfo, LobbyState, PeerConnectionInfo, ServerMessage};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::time::timeout;

use crate::protocol::ErrorCode;

/// Keep stored membership authoritative when routes contain ghosts or duplicates.
#[test]
fn effective_membership_intersects_routes_without_adding_ghosts() {
    let first = PlayerId::from_u128(1);
    let second = PlayerId::from_u128(2);
    let ghost = PlayerId::from_u128(3);
    for (name, stored, routed, expected) in [
        ("empty fallback", vec![], None, vec![]),
        (
            "stored fallback",
            vec![first, second],
            None,
            vec![first, second],
        ),
        ("empty routes", vec![first], Some(vec![]), vec![]),
        ("empty storage", vec![], Some(vec![ghost]), vec![]),
        ("disjoint", vec![first], Some(vec![ghost]), vec![]),
        (
            "mixed ghosts",
            vec![first, second],
            Some(vec![second, ghost]),
            vec![second],
        ),
        (
            "duplicate routes",
            vec![first, second],
            Some(vec![second, first, second]),
            vec![first, second],
        ),
    ] {
        assert_eq!(effective_room_members(stored, routed), expected, "{name}");
    }
}

/// #1447: preserve set semantics while retaining the caller's roster allocation.
#[test]
fn effective_membership_reuses_storage_and_matches_set_intersection() {
    for count in [0, 1, 2, 16, 255, 1024] {
        for routed in [
            None,
            Some(Vec::new()),
            Some((0..count * 2).step_by(3).map(PlayerId::from_u128).collect()),
        ] {
            let stored: Vec<_> = (0..count)
                .rev()
                .flat_map(|index| [PlayerId::from_u128(index); 2])
                .collect();
            let pointer = stored.as_ptr();
            let capacity = stored.capacity();
            let expected: HashSet<_> = stored
                .iter()
                .copied()
                .filter(|id| routed.as_ref().is_none_or(|ids| ids.contains(id)))
                .collect();
            let effective = effective_room_members(stored, routed);
            assert_eq!(effective.as_ptr(), pointer);
            assert_eq!(effective.capacity(), capacity);
            assert!(effective.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(effective.into_iter().collect::<HashSet<_>>(), expected);
        }
    }
}

#[test]
fn player_ready_error_maps_each_variant_to_its_client_code() {
    // Only a Finalized room is a business rejection; the rest are infra
    // faults that must NOT surface as INVALID_ROOM_STATE.
    assert_eq!(
        PlayerReadyError::Finalized.error_code(),
        ErrorCode::InvalidRoomState
    );
    assert_eq!(
        PlayerReadyError::RoomNotFound.error_code(),
        ErrorCode::RoomNotFound
    );
    assert_eq!(
        PlayerReadyError::Internal(anyhow::anyhow!("lock busy")).error_code(),
        ErrorCode::InternalError
    );
}

#[tokio::test]
async fn clear_ready_players_removes_the_rooms_coordinator_entry() {
    // Leak guard: a `PlayerReady` toggle creates a per-room ready entry in
    // the coordinator's in-memory map; that entry is pure garbage once the
    // room is deleted and must be removable. Maintenance uses this method
    // for explicit cleanup, with `prune_ready_players` as the all-paths
    // backstop; this verifies the shared removal mechanism.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator, database.clone(), None);

    let player = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    let room = database
        .create_room(
            "clear-ready-game".to_string(),
            None,
            2,
            true,
            player,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    coord
        .handle_player_ready(&room.id, &player, None)
        .await
        .expect("ready toggle succeeds");
    assert!(
        coord.ready_players.read().await.contains_key(&room.id),
        "a ready toggle must create the room's coordinator entry"
    );

    coord
        .clear_ready_players(&room.id)
        .await
        .expect("clear succeeds");
    assert!(
        !coord.ready_players.read().await.contains_key(&room.id),
        "the coordinator entry must be gone after clear (no stale retention)"
    );

    // Idempotent: clearing an already-absent room is a harmless no-op.
    coord
        .clear_ready_players(&room.id)
        .await
        .expect("repeat clear is a no-op");
}

/// #1328: an empty or spectator-only room cannot publish a false lobby transition.
#[tokio::test]
async fn lobby_transition_without_members_preserves_waiting_state_and_emits_nothing() {
    for spectators in [0, 1] {
        let database = Arc::new(InMemoryDatabase::new());
        let messages = Arc::new(RecordingMessageCoordinator::default());
        let member = PlayerId::from_u128(1);
        let room = database
            .create_room(
                "empty-lobby".into(),
                Some("EMPTY1".into()),
                2,
                true,
                member,
                "relay".into(),
                "test".into(),
                None,
            )
            .await
            .unwrap();
        let removed = database
            .remove_player_from_room(&room.id, &member)
            .await
            .unwrap()
            .unwrap();
        if spectators != 0 {
            assert!(database
                .add_spectator_to_room(
                    &room.id,
                    crate::protocol::SpectatorInfo {
                        id: PlayerId::from_u128(2),
                        name: "Observer".into(),
                        connected_at: None,
                        sender_index: None,
                        game_data_codecs: None,
                        game_data_format: None,
                    }
                )
                .await
                .unwrap());
        }
        let before = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        let coordinator =
            InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
        assert!(
            !coordinator
                .transition_room_to_lobby(&room.id)
                .await
                .unwrap(),
            "spectators={spectators}"
        );
        let after = database.get_room_by_id(&room.id).await.unwrap().unwrap();
        assert_eq!(after.lobby_state, crate::protocol::LobbyState::Waiting);
        assert_eq!(after.last_activity, before.last_activity);
        assert!(after.lobby_started_at.is_none());
        assert!(after.players.is_empty());
        assert_eq!(after.spectators.len(), spectators);
        assert!(messages.broadcasts().await.is_empty());
        assert_eq!(
            serde_json::to_value(&after.spectators).unwrap(),
            serde_json::to_value(&before.spectators).unwrap()
        );
        assert!(database
            .add_player_to_room(&room.id, removed)
            .await
            .unwrap());
        assert!(coordinator
            .transition_room_to_lobby(&room.id)
            .await
            .unwrap());
        let broadcasts = messages.broadcasts().await;
        assert_eq!(broadcasts.len(), 1);
        assert!(
            matches!(&broadcasts[0].message, ServerMessage::LobbyStateChanged {
                lobby_state: crate::protocol::LobbyState::Lobby, ready_players, all_ready: false,
            } if ready_players.is_empty())
        );
    }
}

#[tokio::test]
async fn lobby_transition_preserves_ready_state_that_won_first() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let player = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9898);
    let room = database
        .create_room(
            "ready-before-lobby".to_string(),
            None,
            1,
            true,
            player,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    let coord = InMemoryRoomOperationCoordinator::new(messages.clone(), database, None);

    coord
        .handle_player_ready(&room.id, &player, None)
        .await
        .expect("ready toggle succeeds while room is Waiting");
    assert!(!coord
        .transition_room_to_lobby(&room.id)
        .await
        .expect("early ready toggle already promoted the room"));

    let broadcasts = messages.broadcasts().await;
    assert_eq!(broadcasts.len(), 1);
    for event in broadcasts {
        match event.message {
            ServerMessage::LobbyStateChanged {
                ready_players,
                all_ready,
                ..
            } => {
                assert_eq!(ready_players, vec![player]);
                assert!(all_ready);
            }
            other => panic!("expected lobby snapshot, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn delayed_ready_broadcast_preserves_mutation_order() {
    let database = Arc::new(InMemoryDatabase::new());
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let messages = Arc::new(
        crate::server::InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(30),
            Arc::clone(&metrics),
        ),
    );
    let player = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9901);
    let room = database
        .create_room(
            "ordered-ready-game".to_string(),
            None,
            1,
            true,
            player,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    let (sender, mut receiver) = mpsc::channel(1);
    sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("pre-fill recipient queue");
    messages
        .register_local_client(
            player,
            Some(room.id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("route ready recipient");
    let coord = Arc::new(InMemoryRoomOperationCoordinator::new(
        messages, database, None,
    ));

    let first = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move { coord.handle_player_ready(&room.id, &player, None).await })
    };
    for _ in 0..10_000 {
        if metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1,
        "first ready snapshot must be stalled before the second mutation"
    );
    let second = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move { coord.handle_player_ready(&room.id, &player, None).await })
    };

    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let first_snapshot = receiver.recv().await.expect("first ready snapshot");
    let second_snapshot = receiver.recv().await.expect("second ready snapshot");
    match first_snapshot.as_ref() {
        ServerMessage::LobbyStateChanged {
            ready_players,
            all_ready,
            ..
        } => {
            assert_eq!(ready_players, &[player]);
            assert!(*all_ready);
        }
        other => panic!("expected first ready snapshot, got {other:?}"),
    }
    match second_snapshot.as_ref() {
        ServerMessage::LobbyStateChanged {
            ready_players,
            all_ready,
            ..
        } => {
            assert!(ready_players.is_empty());
            assert!(!all_ready);
        }
        other => panic!("expected second ready snapshot, got {other:?}"),
    }
    first
        .await
        .expect("first ready task should not panic")
        .expect("first ready succeeds");
    second
        .await
        .expect("second ready task should not panic")
        .expect("second ready succeeds");
}

#[tokio::test]
async fn delayed_authority_release_precedes_later_claim() {
    let database = Arc::new(InMemoryDatabase::new());
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let messages = Arc::new(
        crate::server::InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(30),
            Arc::clone(&metrics),
        ),
    );
    let authority = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9911);
    let claimant = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9912);
    let room = database
        .create_room(
            "ordered-authority-game".to_string(),
            None,
            2,
            true,
            authority,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: claimant,
                name: "claimant".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("add claimant"));

    let (authority_sender, mut authority_receiver) = mpsc::channel(1);
    authority_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("pre-fill authority queue");
    let (claimant_sender, mut claimant_receiver) = mpsc::channel(8);
    messages
        .register_local_client(
            authority,
            Some(room.id),
            ClientDeliveryHandle::new(authority_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("route authority");
    messages
        .register_local_client(
            claimant,
            Some(room.id),
            ClientDeliveryHandle::new(claimant_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("route claimant");
    let coord = Arc::new(InMemoryRoomOperationCoordinator::new(
        messages, database, None,
    ));

    let release = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            coord
                .handle_authority_request(&room.id, &authority, false)
                .await
        })
    };
    for _ in 0..10_000 {
        if metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    let claim = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            coord
                .handle_authority_request(&room.id, &claimant, true)
                .await
        })
    };

    assert!(matches!(
        authority_receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    assert!(matches!(
        authority_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityResponse { granted: true, .. })
    ));
    assert!(matches!(
        authority_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: None,
            you_are_authority: false,
        })
    ));
    assert!(matches!(
        authority_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: Some(id),
            you_are_authority: false,
        }) if *id == claimant
    ));
    assert!(matches!(
        claimant_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: None,
            you_are_authority: false,
        })
    ));
    assert!(matches!(
        claimant_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityResponse { granted: true, .. })
    ));
    assert!(matches!(
        claimant_receiver.recv().await.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: Some(id),
            you_are_authority: true,
        }) if *id == claimant
    ));
    release
        .await
        .expect("release task should not panic")
        .expect("release succeeds");
    claim
        .await
        .expect("claim task should not panic")
        .expect("claim succeeds");
}

#[tokio::test]
async fn aborted_authority_request_after_commit_still_publishes_exactly_once() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(crate::server::InMemoryMessageCoordinator::new());
    let replay = Arc::new(crate::reconnection::ReconnectionManager::new(
        30,
        8,
        Arc::new(crate::metrics::ServerMetrics::new()),
    ));
    let authority = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9921);
    let room = database
        .create_room(
            "abort-authority-game".to_string(),
            None,
            2,
            true,
            authority,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    let (sender, mut receiver) = mpsc::channel(8);
    messages
        .register_local_client(
            authority,
            Some(room.id),
            ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("route authority");
    let pending_reconnector = PlayerId::from_u128(0x1111_2222_3333_4444_5555_6666_7777_9922);
    replay
        .register_disconnection(pending_reconnector, room.id, false, None, 0)
        .await;
    let coord = Arc::new(InMemoryRoomOperationCoordinator::new(
        messages,
        database.clone(),
        Some(replay.clone()),
    ));
    database.pause_authority_request_after_commit_for_test();

    let request = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            coord
                .handle_authority_request(&room.id, &authority, false)
                .await
        })
    };
    timeout(
        Duration::from_secs(1),
        database.wait_for_authority_request_commit_for_test(),
    )
    .await
    .expect("authority mutation reaches the post-commit pause");
    assert_eq!(
        database
            .get_room_by_id(&room.id)
            .await
            .expect("read committed authority state")
            .expect("room remains present")
            .authority_player,
        None,
        "storage commit occurs before the caller is canceled"
    );

    request.abort();
    request
        .await
        .expect_err("test aborts only the caller awaiting the owned transaction");
    database.release_authority_request_commit_for_test();

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("authority response arrives");
    assert!(matches!(
        response.as_deref(),
        Some(ServerMessage::AuthorityResponse { granted: true, .. })
    ));
    let event = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("authority event arrives");
    assert!(matches!(
        event.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: None,
            you_are_authority: false,
        })
    ));
    let unexpected = receiver.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
    let replayed = replay.get_missed_events(&room.id, 0).await;
    assert_eq!(
        replayed
            .events
            .iter()
            .filter(|event| matches!(
                event,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                }
            ))
            .count(),
        1,
        "the committed authority change is recorded exactly once"
    );
}

#[derive(Debug, Clone)]
struct BroadcastEvent {
    room_id: RoomId,
    message: ServerMessage,
}

#[derive(Default)]
struct RecordingMessageCoordinator {
    room_events: Arc<RoomEventSequencer>,
    broadcasts: Mutex<Vec<BroadcastEvent>>,
    failed_broadcast_calls: Mutex<HashSet<usize>>,
    broadcast_attempts: AtomicUsize,
    degraded_transaction_frames: AtomicUsize,
    failed_direct_messages: AtomicUsize,
    authority_delivery_attempts: Mutex<Vec<AuthorityDeliveryAttempt>>,
}

#[derive(Debug, PartialEq, Eq)]
enum AuthorityDeliveryAttempt {
    Response,
    Publication,
}

impl RecordingMessageCoordinator {
    async fn fail_broadcast_on(&self, call_number: usize) {
        self.failed_broadcast_calls.lock().await.insert(call_number);
    }

    async fn broadcasts(&self) -> Vec<BroadcastEvent> {
        self.broadcasts.lock().await.clone()
    }

    fn degrade_next_transaction(&self, failed_frames: usize) {
        self.degraded_transaction_frames
            .store(failed_frames, Ordering::Release);
    }
}

#[async_trait]
impl MessageCoordinator for RecordingMessageCoordinator {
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

    /// Record authority response attempts before injecting delivery failure.
    async fn send_to_player(
        &self,
        _player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> Result<()> {
        if matches!(message.as_ref(), ServerMessage::AuthorityResponse { .. }) {
            self.authority_delivery_attempts
                .lock()
                .await
                .push(AuthorityDeliveryAttempt::Response);
        }
        if self.failed_direct_messages.load(Ordering::Acquire) > 0 {
            anyhow::bail!("injected direct delivery failure");
        }
        Ok(())
    }

    async fn try_send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> Result<bool> {
        // Test double: send_to_player is non-blocking here, so delegating
        // honors the non-waiting farewell contract while preserving
        // whatever recording/blocking behavior the double implements.
        self.send_to_player(player_id, message).await.map(|()| true)
    }

    /// Record publication attempts, including broadcasts that fail.
    async fn broadcast_to_room(&self, room_id: &RoomId, message: Arc<ServerMessage>) -> Result<()> {
        if matches!(message.as_ref(), ServerMessage::AuthorityChanged { .. }) {
            self.authority_delivery_attempts
                .lock()
                .await
                .push(AuthorityDeliveryAttempt::Publication);
        }
        let call_number = self.broadcast_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let should_fail = self
            .failed_broadcast_calls
            .lock()
            .await
            .contains(&call_number);

        if should_fail {
            anyhow::bail!("injected broadcast failure on call {call_number}");
        }

        self.broadcasts.lock().await.push(BroadcastEvent {
            room_id: *room_id,
            message: (*message).clone(),
        });
        Ok(())
    }

    async fn broadcast_to_room_except(
        &self,
        _room_id: &RoomId,
        _except_player: &PlayerId,
        _message: Arc<ServerMessage>,
    ) -> Result<()> {
        Ok(())
    }

    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
        before_send().await;
        self.broadcast_to_room(room_id, message).await?;
        Ok(true)
    }

    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        _expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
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
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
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
        room_id: &RoomId,
        _expected_members: &[PlayerId],
        recipient_messages: Vec<RoomRecipientMessages>,
        _spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>,
                > + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> Result<RoomMessageTransactionOutcome> {
        let call_number = self.broadcast_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if self
            .failed_broadcast_calls
            .lock()
            .await
            .contains(&call_number)
        {
            anyhow::bail!("injected broadcast failure on call {call_number}");
        }
        if !before_send().await? {
            return Ok(RoomMessageTransactionOutcome::HookRejected);
        }
        let message = recipient_messages
            .first()
            .and_then(|batch| batch.messages.first())
            .expect("start transaction has a uniform first frame");
        self.broadcasts.lock().await.push(BroadcastEvent {
            room_id: *room_id,
            message: message.as_ref().clone(),
        });
        let _ = after_first_phase(0);
        let failed_frames = self.degraded_transaction_frames.swap(0, Ordering::AcqRel);
        Ok(if failed_frames == 0 {
            RoomMessageTransactionOutcome::Committed
        } else {
            RoomMessageTransactionOutcome::CommittedDegraded { failed_frames }
        })
    }

    async fn register_local_client(
        &self,
        _player_id: PlayerId,
        _room_id: Option<RoomId>,
        _delivery: crate::coordination::ClientDeliveryHandle,
    ) -> Result<()> {
        Ok(())
    }

    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        _player_id: PlayerId,
        _room_id: RoomId,
        clear_assignment: Box<
            dyn FnOnce() -> Option<(crate::coordination::ClientDeliveryHandle, u32, u64)>
                + Send
                + 'a,
        >,
    ) -> Result<Option<(u32, u64)>> {
        Ok(clear_assignment().map(|(_, epoch, final_seq)| (epoch, final_seq)))
    }

    async fn unregister_local_client(&self, _player_id: &PlayerId) -> Result<()> {
        Ok(())
    }

    async fn should_process_message(&self, _message: &SequencedMessage) -> Result<bool> {
        Ok(true)
    }

    async fn mark_message_processed(&self, _message: &SequencedMessage) -> Result<()> {
        Ok(())
    }

    async fn handle_bus_message(&self, _message: SequencedMessage) -> Result<()> {
        Ok(())
    }

    async fn handle_membership_update(&self, _update: MembershipUpdate) -> Result<()> {
        Ok(())
    }
}

struct BlockingBroadcastMessageCoordinator {
    room_events: Arc<RoomEventSequencer>,
    broadcasts: Mutex<Vec<BroadcastEvent>>,
    broadcast_started: Notify,
    release_broadcast: Notify,
}

impl BlockingBroadcastMessageCoordinator {
    /// Create a coordinator that pauses and records each completed broadcast.
    fn new() -> Self {
        Self {
            room_events: Arc::new(RoomEventSequencer::default()),
            broadcasts: Mutex::new(Vec::new()),
            broadcast_started: Notify::new(),
            release_broadcast: Notify::new(),
        }
    }

    /// Return completed broadcasts in their publication order.
    #[cfg(signal_fish_repository_tests)]
    async fn broadcasts(&self) -> Vec<BroadcastEvent> {
        self.broadcasts.lock().await.clone()
    }

    async fn wait_for_broadcast_start(&self) {
        self.broadcast_started.notified().await;
    }

    fn release_broadcast(&self) {
        self.release_broadcast.notify_one();
    }
}

#[async_trait]
impl MessageCoordinator for BlockingBroadcastMessageCoordinator {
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
        _player_id: &PlayerId,
        _message: Arc<ServerMessage>,
    ) -> Result<()> {
        Ok(())
    }

    async fn try_send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> Result<bool> {
        // Test double: send_to_player is non-blocking here, so delegating
        // honors the non-waiting farewell contract while preserving
        // whatever recording/blocking behavior the double implements.
        self.send_to_player(player_id, message).await.map(|()| true)
    }

    /// Record the room event only after the test releases its delivery pause.
    async fn broadcast_to_room(&self, room_id: &RoomId, message: Arc<ServerMessage>) -> Result<()> {
        self.broadcast_started.notify_one();
        self.release_broadcast.notified().await;
        self.broadcasts.lock().await.push(BroadcastEvent {
            room_id: *room_id,
            message: message.as_ref().clone(),
        });
        Ok(())
    }

    async fn broadcast_to_room_except(
        &self,
        _room_id: &RoomId,
        _except_player: &PlayerId,
        _message: Arc<ServerMessage>,
    ) -> Result<()> {
        Ok(())
    }

    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
        before_send().await;
        self.broadcast_to_room(room_id, message).await?;
        Ok(true)
    }

    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        _expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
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
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> Result<bool> {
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
        _recipient_messages: Vec<RoomRecipientMessages>,
        _spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>,
                > + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> Result<RoomMessageTransactionOutcome> {
        self.broadcast_started.notify_one();
        self.release_broadcast.notified().await;
        if before_send().await? {
            let _ = after_first_phase(0);
            Ok(RoomMessageTransactionOutcome::Committed)
        } else {
            Ok(RoomMessageTransactionOutcome::HookRejected)
        }
    }

    async fn register_local_client(
        &self,
        _player_id: PlayerId,
        _room_id: Option<RoomId>,
        _delivery: crate::coordination::ClientDeliveryHandle,
    ) -> Result<()> {
        Ok(())
    }

    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        _player_id: PlayerId,
        _room_id: RoomId,
        clear_assignment: Box<
            dyn FnOnce() -> Option<(crate::coordination::ClientDeliveryHandle, u32, u64)>
                + Send
                + 'a,
        >,
    ) -> Result<Option<(u32, u64)>> {
        Ok(clear_assignment().map(|(_, epoch, final_seq)| (epoch, final_seq)))
    }

    async fn unregister_local_client(&self, _player_id: &PlayerId) -> Result<()> {
        Ok(())
    }

    async fn should_process_message(&self, _message: &SequencedMessage) -> Result<bool> {
        Ok(true)
    }

    async fn mark_message_processed(&self, _message: &SequencedMessage) -> Result<()> {
        Ok(())
    }

    async fn handle_bus_message(&self, _message: SequencedMessage) -> Result<()> {
        Ok(())
    }

    async fn handle_membership_update(&self, _update: MembershipUpdate) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct MemberSnapshot {
    name: String,
    is_authority: bool,
    connection_info: serde_json::Value,
}

fn player_fixture(
    id: PlayerId,
    name: &str,
    is_authority: bool,
    connection_info: Option<ConnectionInfo>,
) -> PlayerInfo {
    PlayerInfo {
        id,
        name: name.to_string(),
        is_authority,
        is_ready: false,
        connected_at: Some(jiff::Timestamp::now()),

        connection_info: connection_info.map(Box::new),
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "test-region".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    }
}

fn member_snapshot(player: &PlayerInfo) -> MemberSnapshot {
    MemberSnapshot {
        name: player.name.clone(),
        is_authority: player.is_authority,
        connection_info: serde_json::to_value(&player.connection_info)
            .expect("legacy peer metadata serializes"),
    }
}

fn peer_snapshot(peer: &PeerConnectionInfo) -> MemberSnapshot {
    MemberSnapshot {
        name: peer.player_name.clone(),
        is_authority: peer.is_authority,
        connection_info: serde_json::to_value(&peer.connection_info)
            .expect("legacy peer metadata serializes"),
    }
}

fn finalized_member_map(members: &[PlayerInfo]) -> BTreeMap<PlayerId, MemberSnapshot> {
    members
        .iter()
        .map(|player| (player.id, member_snapshot(player)))
        .collect()
}

fn peer_connection_map(peers: &[PeerConnectionInfo]) -> BTreeMap<PlayerId, MemberSnapshot> {
    peers
        .iter()
        .map(|peer| (peer.player_id, peer_snapshot(peer)))
        .collect()
}

#[tokio::test]
async fn aborting_lobby_transition_after_commit_does_not_strand_its_event() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(BlockingBroadcastMessageCoordinator::new());
    let room_coordinator =
        InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let player_id = PlayerId::from_u128(0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbc);
    let room = database
        .create_room(
            "owned-lobby-transition".to_string(),
            Some("OWN001".to_string()),
            4,
            true,
            player_id,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    let transition = {
        let room_coordinator = room_coordinator.clone();
        tokio::spawn(async move { room_coordinator.transition_room_to_lobby(&room.id).await })
    };
    coordinator.wait_for_broadcast_start().await;
    assert_eq!(
        database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains present")
            .lobby_state,
        crate::protocol::LobbyState::Lobby,
        "the durable transition happens before the queued broadcast"
    );

    transition.abort();
    transition
        .await
        .expect_err("test aborts only the caller awaiting the owned transaction");
    coordinator.release_broadcast();

    let room_guard = timeout(
        Duration::from_secs(1),
        coordinator.lock_room_event_mutation(&room.id),
    )
    .await
    .expect("owned event finishes and releases its room mutation guard");
    drop(room_guard);
}

/// Room operations return delivery errors after reaching their publication step.
#[tokio::test]
async fn room_operations_propagate_broadcast_failures() {
    let player_id = PlayerId::from_u128(0xabcdef1234567890abcdef1234567890);

    // Lobby transition propagates its broadcast failure.
    let database = Arc::new(InMemoryDatabase::new());
    let room = database
        .create_room(
            "lobby-broadcast-failure-game".into(),
            None,
            2,
            true,
            player_id,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    coordinator.fail_broadcast_on(1).await;
    let room_coordinator = InMemoryRoomOperationCoordinator::new(coordinator, database, None);
    let result = room_coordinator.transition_room_to_lobby(&room.id).await;
    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.to_string().contains("injected broadcast failure")),
        "lobby transition should propagate broadcast failure: {result:?}"
    );

    // Authority transfer propagates its broadcast failure.
    let database = Arc::new(InMemoryDatabase::new());
    let room = database
        .create_room(
            "transfer-broadcast-failure".into(),
            None,
            2,
            true,
            player_id,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    coordinator.fail_broadcast_on(1).await;
    let room_coordinator = InMemoryRoomOperationCoordinator::new(coordinator, database, None);
    let result = room_coordinator
        .coordinate_authority_transfer(&room.id, &player_id)
        .await;
    assert!(
        result.is_err(),
        "authority transfer should propagate broadcast failure"
    );

    // Ready toggle propagates its lobby-broadcast failure.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    coordinator.fail_broadcast_on(1).await;
    let ready_coordinator =
        InMemoryRoomOperationCoordinator::new(coordinator, database.clone(), None);
    let authority = PlayerId::from_u128(0xaaaaaaaa11111111aaaaaaaa11111111);
    let peer = PlayerId::from_u128(0xbbbbbbbb22222222bbbbbbbb22222222);

    let room = database
        .create_room(
            "ready-broadcast-failure-game".to_string(),
            Some("FAIL01".to_string()),
            2,
            true,
            authority,
            "test-relay".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    assert!(database
        .add_player_to_room(&room.id, player_fixture(peer, "Peer", false, None),)
        .await
        .expect("adding peer succeeds"));
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("lobby transition succeeds");

    let result = ready_coordinator
        .handle_player_ready(&room.id, &authority, None)
        .await;
    assert!(
        result.is_err(),
        "ready toggle should propagate lobby broadcast failure"
    );
}

#[tokio::test]
async fn handle_player_ready_rejects_missing_room() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let ready_coordinator = InMemoryRoomOperationCoordinator::new(coordinator, database, None);
    let room_id = RoomId::from_u128(0xcccccccccccccccccccccccccccccccc);
    let player_id = PlayerId::from_u128(0xdddddddddddddddddddddddddddddddd);

    let result = ready_coordinator
        .handle_player_ready(&room_id, &player_id, None)
        .await;

    assert!(result.is_err(), "missing room should reject ready toggles");
}

#[tokio::test]
async fn aborted_player_ready_does_not_hold_the_room_mutation_gate_for_delivery() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(BlockingBroadcastMessageCoordinator::new());
    let ready_coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
        coordinator.clone(),
        database.clone(),
        None,
    ));
    let authority = PlayerId::from_u128(0x99999999999999999999999999999999);
    let peer = PlayerId::from_u128(0x88888888888888888888888888888888);

    let room = database
        .create_room(
            "ready-cancellation-game".to_string(),
            Some("CANCEL".to_string()),
            2,
            true,
            authority,
            "test-relay".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    assert!(database
        .add_player_to_room(&room.id, player_fixture(peer, "Peer", false, None),)
        .await
        .expect("adding peer succeeds"));
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("lobby transition succeeds");

    let room_id = room.id;
    let ready_task = {
        let ready_coordinator = Arc::clone(&ready_coordinator);
        tokio::spawn(async move {
            ready_coordinator
                .handle_player_ready(&room_id, &authority, None)
                .await
        })
    };

    timeout(
        Duration::from_secs(1),
        coordinator.wait_for_broadcast_start(),
    )
    .await
    .expect("ready operation should reach its committed publication");

    ready_task.abort();
    let abort_error = ready_task
        .await
        .expect_err("aborted ready task should not complete normally");
    assert!(abort_error.is_cancelled(), "ready task should be aborted");

    coordinator.release_broadcast();

    // Aborting only the caller must not strand the room mutation gate: the
    // detached FIFO job owns it through publication and releases it.
    let room_guard = timeout(
        Duration::from_secs(1),
        coordinator.lock_room_event_mutation(&room_id),
    )
    .await
    .expect("owned event finishes and releases its room mutation gate");
    drop(room_guard);
}

#[tokio::test]
async fn aborted_start_request_still_finishes_publication_and_ready_cleanup() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(BlockingBroadcastMessageCoordinator::new());
    let ready_coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
        coordinator.clone(),
        database.clone(),
        None,
    ));
    let player = PlayerId::from_u128(0x0a0b0c0d0e0f10111213141516171819);
    let room = database
        .create_room(
            "aborted-start".to_string(),
            Some("ABRT01".to_string()),
            1,
            false,
            player,
            "test-relay".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("room enters lobby");
    ready_coordinator
        .ready_players
        .write()
        .await
        .entry(room.id)
        .or_default()
        .insert(player);

    let start_task = {
        let ready_coordinator = Arc::clone(&ready_coordinator);
        tokio::spawn(async move { ready_coordinator.handle_start_game(&room.id, &player).await })
    };
    coordinator.wait_for_broadcast_start().await;
    start_task.abort();
    coordinator.release_broadcast();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let finalized = database
                .get_room_by_id(&room.id)
                .await
                .expect("room lookup succeeds")
                .is_some_and(|room| room.lobby_state == crate::protocol::LobbyState::Finalized);
            let entry_dropped = !ready_coordinator
                .ready_player_room_ids()
                .await
                .contains(&room.id);
            if finalized && entry_dropped {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached start transaction must outlive its canceled caller");
}

#[tokio::test]
async fn ready_membership_read_failure_does_not_mutate_or_publish_empty_state() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator =
        InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    let player = PlayerId::from_u128(0x9101);
    let room = database
        .create_room(
            "ready-storage-failure".to_string(),
            Some("RFAIL1".to_string()),
            2,
            false,
            player,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    database.fail_get_room_players_for_test(true);

    assert!(matches!(
        coordinator
            .handle_player_ready(&room.id, &player, None)
            .await,
        Err(PlayerReadyError::Internal(_))
    ));
    assert!(coordinator.current_ready_players(&room.id).await.is_empty());
    assert!(messages.broadcasts().await.is_empty());
}

/// A ready toggle from a non-member must be refused without mutating the
/// ready map or broadcasting: a toggle whose membership row just vanished
/// (teardown racing the toggle between the caller's room lookup and the
/// coordinator's membership read) previously minted an empty ready entry
/// for a live room and published a stale `LobbyStateChanged` snapshot.
#[tokio::test]
async fn ready_toggle_from_non_member_is_refused_without_minting_an_entry() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator =
        InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    let member = PlayerId::from_u128(0x9105);
    let outsider = PlayerId::from_u128(0x9106);
    let room = database
        .create_room(
            "ready-non-member".to_string(),
            Some("RNMBR1".to_string()),
            2,
            false,
            member,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    assert!(
        matches!(
            coordinator
                .handle_player_ready(&room.id, &outsider, None)
                .await,
            Err(PlayerReadyError::RoomNotFound)
        ),
        "a non-member toggle must be refused as RoomNotFound"
    );
    assert!(
        !coordinator.ready_player_room_ids().await.contains(&room.id),
        "a refused toggle must not mint a ready entry for the room"
    );
    assert!(
        messages.broadcasts().await.is_empty(),
        "a refused toggle must not publish a lobby snapshot"
    );
}

/// A readiness snapshot for a room that finalized between the caller's
/// room load and the coordinator read must report the durable finalized
/// ready set: finalization drops the live coordinator entry, so an
/// entry-only read reported an all-unready game to a `RoomJoined` /
/// `Reconnected` / `SpectatorJoined` straddler.
#[tokio::test]
async fn ready_snapshot_reports_durable_set_after_finalization_drops_the_entry() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
        messages.clone(),
        database.clone(),
        None,
    ));
    let authority = PlayerId::from_u128(0x9107);
    let peer = PlayerId::from_u128(0x9108);
    let room = database
        .create_room(
            "ready-finalized-straddle".to_string(),
            Some("RSTRDL".to_string()),
            2,
            false,
            authority,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(peer, "Peer", false, None),)
        .await
        .expect("adding peer succeeds"));
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("lobby transition succeeds");

    for player in [authority, peer] {
        let (sender, _receiver) = mpsc::channel(4);
        messages
            .register_local_client(
                player,
                Some(room.id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("every member must route for the start publication");
    }
    coordinator
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([authority, peer]));

    match coordinator
        .handle_start_game(&room.id, &authority)
        .await
        .expect("all-ready start must succeed")
    {
        StartGameOutcome::Started(_) => {}
        other => panic!("expected Started, got {other:?}"),
    }
    // The start transaction dropped the live entry; the durable record is
    // now the only readiness source.
    assert!(
        !coordinator.ready_player_room_ids().await.contains(&room.id),
        "finalization must drop the live ready entry"
    );

    let mut durable = coordinator.current_ready_players(&room.id).await;
    durable.sort_unstable();
    let mut expected = vec![authority, peer];
    expected.sort_unstable();
    assert_eq!(
        durable, expected,
        "a finalized room must report its durable ready set"
    );
}

/// Reject identity drift or storage failure between the ready check and full snapshot.
#[cfg(signal_fish_repository_tests)]
#[tokio::test]
async fn start_revalidates_members_after_lean_readiness_check() {
    for change in ["remove", "replace", "add", "read_error", "metadata"] {
        let database = Arc::new(InMemoryDatabase::new());
        let messages = Arc::new(RecordingMessageCoordinator::default());
        let coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
            messages.clone(),
            database.clone(),
            None,
        ));
        let actor = PlayerId::from_u128(1);
        let other = PlayerId::from_u128(2);
        let room = database
            .create_room(
                "start-drift".into(),
                None,
                4,
                false,
                actor,
                "relay".into(),
                "test".into(),
                None,
            )
            .await
            .unwrap();
        coordinator
            .ready_players
            .write()
            .await
            .insert(room.id, HashSet::from([actor]));
        database.pause_next_get_room_players_for_test();
        let start = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move { coordinator.handle_start_game(&room.id, &actor).await })
        };
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_players_for_test(),
        )
        .await
        .unwrap();
        database.pause_next_get_room_players_for_test();
        database.release_paused_get_room_players_for_test();
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_players_for_test(),
        )
        .await
        .unwrap();
        match change {
            "remove" | "replace" => {
                database
                    .remove_player_from_room(&room.id, &actor)
                    .await
                    .unwrap();
            }
            "read_error" => database.fail_get_room_players_for_test(true),
            "metadata" => {
                database
                    .update_player_connection_info(
                        &room.id,
                        &actor,
                        crate::protocol::ConnectionInfo::Custom {
                            data: serde_json::json!({"exact": "fresh"}),
                        },
                    )
                    .await
                    .unwrap();
            }
            _ => {}
        }
        if matches!(change, "replace" | "add") {
            database
                .add_player_to_room(&room.id, player_fixture(other, "Other", false, None))
                .await
                .unwrap();
        }
        database.release_paused_get_room_players_for_test();
        let outcome = timeout(Duration::from_secs(1), start)
            .await
            .unwrap()
            .unwrap();
        if change == "metadata" {
            let StartGameOutcome::Started(finalized) = outcome.unwrap() else {
                panic!("metadata-only change must start");
            };
            assert_eq!(finalized.members.len(), 1);
            assert_eq!(finalized.members[0].id, actor);
            assert!(
                matches!(finalized.members[0].connection_info.as_deref(), Some(crate::protocol::ConnectionInfo::Custom { data }) if *data == serde_json::json!({"exact": "fresh"}))
            );
        } else {
            assert!(outcome.is_err(), "{change}: {outcome:?}");
            assert!(messages.broadcasts().await.is_empty(), "{change}");
            assert_ne!(
                database.get_room_lobby_state(&room.id).await.unwrap(),
                Some(crate::protocol::LobbyState::Finalized)
            );
            assert_eq!(
                coordinator.ready_players.read().await[&room.id],
                HashSet::from([actor])
            );
        }
    }
}

/// A membership read must not retain the ready-map lock or reread live readiness.
#[cfg(signal_fish_repository_tests)]
#[tokio::test]
async fn ready_snapshot_releases_its_lock_before_loading_membership() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
        Arc::new(RecordingMessageCoordinator::default()),
        database.clone(),
        None,
    ));
    let present = PlayerId::from_u128(0x9201);
    let departed = PlayerId::from_u128(0x9202);
    let room = database
        .create_room(
            "ready-snapshot-lock".into(),
            None,
            2,
            false,
            present,
            "relay".into(),
            "region".into(),
            None,
        )
        .await
        .unwrap();
    coordinator
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([present, departed]));
    database.pause_next_get_room_players_for_test();
    let snapshot = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move { coordinator.current_ready_players(&room.id).await })
    };
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_get_room_players_for_test(),
    )
    .await
    .expect("snapshot must reach the membership read");
    timeout(
        Duration::from_secs(1),
        coordinator.clear_ready_players(&room.id),
    )
    .await
    .expect("membership reads must not block ready-state mutations")
    .unwrap();
    database.release_paused_get_room_players_for_test();
    assert_eq!(
        timeout(Duration::from_secs(1), snapshot)
            .await
            .expect("snapshot must finish after the membership read resumes")
            .unwrap(),
        vec![present]
    );
    assert!(coordinator.current_ready_players(&room.id).await.is_empty());
}

/// When membership cannot be loaded, the readiness snapshot must fail
/// closed to an EMPTY set. Falling back to the unfiltered coordinator set
/// would report departed members as still ready in room snapshots
/// (`RoomJoined` / `Reconnected` / `SpectatorJoined`) exactly when the
/// server knows its data is stale.
#[tokio::test]
async fn ready_snapshot_membership_read_failure_fails_closed_to_empty() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator =
        InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    let present = PlayerId::from_u128(0x9103);
    let departed = PlayerId::from_u128(0x9104);
    let room = database
        .create_room(
            "ready-snapshot-failure".to_string(),
            Some("RSNAP1".to_string()),
            2,
            false,
            present,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    // A departed member was never filtered out of the recorded set.
    coordinator
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([present, departed]));
    database.fail_get_room_players_for_test(true);

    assert!(
        coordinator.current_ready_players(&room.id).await.is_empty(),
        "a failed membership read must not fabricate a ready list"
    );
    database.fail_get_room_players_for_test(false);
    assert_eq!(
        coordinator.current_ready_players(&room.id).await,
        vec![present],
        "once membership reads recover, filtering resumes normally"
    );
}

#[tokio::test]
async fn start_membership_read_failure_is_infrastructure_error_not_not_ready() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator =
        InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    let player = PlayerId::from_u128(0x9102);
    let room = database
        .create_room(
            "start-storage-failure".to_string(),
            Some("SFAIL1".to_string()),
            2,
            false,
            player,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    coordinator
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([player]));
    database.fail_get_room_players_for_test(true);

    assert!(coordinator
        .handle_start_game(&room.id, &player)
        .await
        .is_err());
    assert_eq!(
        database
            .get_room_by_id(&room.id)
            .await
            .expect("room read succeeds")
            .expect("room remains present")
            .lobby_state,
        LobbyState::Waiting
    );
    // Reads fail closed to an empty snapshot while the member load is
    // erroring; the recorded coordinator state stays intact for recovery.
    assert!(
        coordinator.current_ready_players(&room.id).await.is_empty(),
        "a failed membership read must not fabricate a ready list"
    );
    database.fail_get_room_players_for_test(false);
    assert_eq!(
        coordinator.current_ready_players(&room.id).await,
        vec![player],
        "the failed start must leave the recorded readiness recoverable"
    );
    assert!(messages.broadcasts().await.is_empty());
}

#[tokio::test]
async fn start_game_rejects_until_database_and_published_membership_match() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(crate::server::InMemoryMessageCoordinator::new());
    let authority = PlayerId::from_u128(0xeeee_eeee_eeee_eeee_eeee_eeee_eeee_ee01);
    let pending = PlayerId::from_u128(0xeeee_eeee_eeee_eeee_eeee_eeee_eeee_ee02);
    let room = database
        .create_room(
            "published-start-game".to_string(),
            None,
            2,
            true,
            authority,
            "test-relay".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(pending, "Pending", false, None),)
        .await
        .expect("pending DB membership succeeds"));

    let (authority_sender, mut authority_receiver) = mpsc::channel(4);
    messages
        .register_local_client(
            authority,
            Some(room.id),
            ClientDeliveryHandle::new(authority_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("publish authority route");
    let coord = InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    coord
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([authority, pending]));

    let first_start = coord.handle_start_game(&room.id, &authority).await;
    assert!(
        first_start.is_err(),
        "DB-only membership must reject rather than finalize a partial snapshot"
    );
    let unexpected = authority_receiver.try_recv();
    assert!(matches!(unexpected, Err(mpsc::error::TryRecvError::Empty)));
    let before_publication = database
        .get_room_by_id(&room.id)
        .await
        .expect("read room after rejected start")
        .expect("room remains present");
    assert_ne!(before_publication.lobby_state, LobbyState::Finalized);

    let (pending_sender, mut pending_receiver) = mpsc::channel(4);
    messages
        .register_local_client(
            pending,
            Some(room.id),
            ClientDeliveryHandle::new(pending_sender, ConnectionCloseSignal::detached()),
        )
        .await
        .expect("publish pending route");

    let finalized = match coord
        .handle_start_game(&room.id, &authority)
        .await
        .expect("start succeeds once both snapshots match")
    {
        StartGameOutcome::Started(finalized) => finalized,
        other => panic!("matching membership should start, got {other:?}"),
    };
    let mut finalized_ids: Vec<PlayerId> =
        finalized.members.iter().map(|member| member.id).collect();
    finalized_ids.sort_unstable();
    let mut expected_ids = vec![authority, pending];
    expected_ids.sort_unstable();
    assert_eq!(finalized_ids, expected_ids);
    for receiver in [&mut authority_receiver, &mut pending_receiver] {
        match receiver
            .recv()
            .await
            .expect("every published member receives GameStarting")
            .as_ref()
        {
            ServerMessage::GameStarting { peer_connections } => {
                let mut peers: Vec<PlayerId> =
                    peer_connections.iter().map(|peer| peer.player_id).collect();
                peers.sort_unstable();
                assert_eq!(peers, expected_ids);
            }
            other => panic!("expected GameStarting, got {other:?}"),
        }
    }
    let persisted = database
        .get_room_by_id(&room.id)
        .await
        .expect("read finalized room")
        .expect("room remains present");
    assert_eq!(persisted.lobby_state, LobbyState::Finalized);
}

#[tokio::test]
async fn degraded_start_commit_still_publishes_state_and_clears_ready_snapshot() {
    let database = Arc::new(InMemoryDatabase::new());
    let messages = Arc::new(RecordingMessageCoordinator::default());
    let coordinator =
        InMemoryRoomOperationCoordinator::new(messages.clone(), database.clone(), None);
    let player = PlayerId::from_u128(0xd301);
    let room = database
        .create_room(
            "degraded-start".to_string(),
            Some("DGRD01".to_string()),
            1,
            false,
            player,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    coordinator
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([player]));
    messages.degrade_next_transaction(2);
    let state_callbacks = Arc::new(AtomicUsize::new(0));
    let callback_marker = Arc::clone(&state_callbacks);

    let outcome = coordinator
        .handle_start_game_with_publication(
            &room.id,
            &player,
            Box::new(move |finalized, game_starting| StartGamePublication {
                recipient_messages: finalized
                    .members
                    .iter()
                    .map(|member| RoomRecipientMessages {
                        player_id: member.id,
                        first_phase: 0,
                        messages: vec![Arc::clone(&game_starting), Arc::new(ServerMessage::Pong)],
                    })
                    .collect(),
                after_game_starting: Box::new(move || {
                    callback_marker.fetch_add(1, Ordering::AcqRel);
                }),
            }),
        )
        .await
        .expect("durable start remains successful under degraded delivery");

    assert!(matches!(outcome, StartGameOutcome::Started(_)));
    assert_eq!(state_callbacks.load(Ordering::Acquire), 1);
    assert!(
        !coordinator.ready_player_room_ids().await.contains(&room.id),
        "the degraded start must still drop the live ready entry"
    );
    // The durable record is now the readiness source: every member is
    // recorded as ready by the finalizing transition.
    let mut durable = coordinator.current_ready_players(&room.id).await;
    durable.sort_unstable();
    assert_eq!(durable, vec![player]);
    assert_eq!(
        database
            .get_room_by_id(&room.id)
            .await
            .expect("room read succeeds")
            .expect("room remains present")
            .lobby_state,
        LobbyState::Finalized
    );
}

#[tokio::test]
async fn handle_player_ready_finalizes_with_member_snapshot_matching_game_starting_peers() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let ready_coordinator =
        InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let authority = PlayerId::from_u128(0x11111111111111111111111111111111);
    let peer_a = PlayerId::from_u128(0x22222222222222222222222222222222);
    let peer_b = PlayerId::from_u128(0x33333333333333333333333333333333);
    const PLAYER_COUNT: u8 = 3;
    let players = [authority, peer_a, peer_b];

    let room = database
        .create_room(
            "finalize-game".to_string(),
            Some("FINAL1".to_string()),
            PLAYER_COUNT,
            true,
            authority,
            "custom-relay".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    assert!(database
        .update_player_name(&room.id, &authority, "Authority")
        .await
        .expect("authority name update succeeds"));
    assert!(database
        .update_player_connection_info(
            &room.id,
            &authority,
            ConnectionInfo::Direct {
                host: "10.0.0.1".to_string(),
                port: 7777,
            },
        )
        .await
        .expect("authority connection update succeeds"));

    for player in [
        player_fixture(
            peer_a,
            "Peer A",
            false,
            Some(ConnectionInfo::WebRTC {
                sdp: Some("offer-sdp".to_string()),
                ice_candidates: vec!["candidate-a".to_string()],
            }),
        ),
        player_fixture(peer_b, "Peer B", false, None),
    ] {
        assert!(database
            .add_player_to_room(&room.id, player)
            .await
            .expect("adding player succeeds"));
    }

    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("lobby transition succeeds");

    // Ready toggles never finalize — they only broadcast lobby state. The
    // third toggle makes every current player ready (`all_ready: true`), but
    // the game does not start until an explicit `StartGame`.
    for player_id in [authority, peer_a, peer_b] {
        ready_coordinator
            .handle_player_ready(&room.id, &player_id, None)
            .await
            .expect("ready toggle succeeds");
    }

    // The authority starts the game; this finalizes and broadcasts GameStarting.
    let finalized = match ready_coordinator
        .handle_start_game(&room.id, &authority)
        .await
        .expect("start game succeeds")
    {
        StartGameOutcome::Started(finalized) => finalized,
        other => panic!("StartGame by the authority must finalize, got {other:?}"),
    };

    let broadcasts = coordinator.broadcasts().await;
    assert_eq!(
            broadcasts.len(),
            4,
            "three ready toggles should broadcast lobby state, and finalization should broadcast GameStarting"
        );
    assert!(
        broadcasts.iter().all(|event| event.room_id == room.id),
        "every broadcast should target the finalized room"
    );

    for event in &broadcasts[..2] {
        assert!(
            matches!(
                &event.message,
                ServerMessage::LobbyStateChanged {
                    lobby_state: LobbyState::Lobby,
                    all_ready: false,
                    ..
                }
            ),
            "non-final ready toggles must broadcast non-final lobby state: {:?}",
            event.message
        );
    }

    match &broadcasts[2].message {
        ServerMessage::LobbyStateChanged {
            lobby_state,
            ready_players,
            all_ready,
        } => {
            assert_eq!(*lobby_state, LobbyState::Lobby);
            assert_eq!(ready_players.len(), players.len());
            assert!(*all_ready);
        }
        other => panic!("expected final LobbyStateChanged before GameStarting, got {other:?}"),
    }

    let peer_connections = match &broadcasts[3].message {
        ServerMessage::GameStarting { peer_connections } => peer_connections,
        other => panic!("expected GameStarting after final LobbyStateChanged, got {other:?}"),
    };

    assert_eq!(finalized.game_name, "finalize-game");
    assert_eq!(finalized.authority_player, Some(authority));
    assert_eq!(finalized.members.len(), players.len());
    assert_eq!(
            finalized_member_map(&finalized.members),
            peer_connection_map(peer_connections),
            "FinalizedRoom members must match the same room-player snapshot used for GameStarting metadata"
        );
    assert!(
        peer_connections
            .iter()
            .all(|peer| peer.relay_type == "custom-relay"),
        "GameStarting metadata must carry the finalized room relay type"
    );
}

#[tokio::test]
async fn start_game_enforces_readiness_and_authorization() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let authority = PlayerId::from_u128(0xa1);
    let peer = PlayerId::from_u128(0xb2);

    let room = database
        .create_room(
            "start-rules".to_string(),
            Some("START1".to_string()),
            4, // ceiling of 4, but the room starts with only 2 present
            true,
            authority,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(peer, "Peer", false, None))
        .await
        .expect("adding peer succeeds"));

    // Not everyone is ready yet -> NotReady.
    assert!(matches!(
        coord.handle_start_game(&room.id, &authority).await.unwrap(),
        StartGameOutcome::NotReady
    ));

    coord
        .handle_player_ready(&room.id, &authority, None)
        .await
        .unwrap();
    coord
        .handle_player_ready(&room.id, &peer, None)
        .await
        .unwrap();

    // All ready, but a non-authority may not start an authority room.
    assert!(matches!(
        coord.handle_start_game(&room.id, &peer).await.unwrap(),
        StartGameOutcome::Forbidden
    ));

    // The authority starts the partially-full room (2 of a 4-ceiling).
    let started = coord.handle_start_game(&room.id, &authority).await.unwrap();
    let finalized = match started {
        StartGameOutcome::Started(f) => f,
        other => panic!("authority StartGame must finalize, got {other:?}"),
    };
    assert_eq!(
        finalized.members.len(),
        2,
        "started with the 2 present members"
    );
    assert_eq!(finalized.authority_player, Some(authority));

    // Starting again is rejected: the room is already finalized.
    assert!(matches!(
        coord.handle_start_game(&room.id, &authority).await.unwrap(),
        StartGameOutcome::AlreadyStarted
    ));
}

#[tokio::test]
async fn start_game_allows_solo_and_any_member_without_authority() {
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let solo = PlayerId::from_u128(0xc3);

    // No authority (supports_authority=false): any member may start, and a
    // single ready player is enough (solo is allowed).
    let room = database
        .create_room(
            "solo-start".to_string(),
            Some("SOLO01".to_string()),
            4,
            false,
            solo,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    // Cannot start before readying.
    assert!(matches!(
        coord.handle_start_game(&room.id, &solo).await.unwrap(),
        StartGameOutcome::NotReady
    ));

    coord
        .handle_player_ready(&room.id, &solo, None)
        .await
        .unwrap();

    let started = coord.handle_start_game(&room.id, &solo).await.unwrap();
    assert!(
        matches!(started, StartGameOutcome::Started(ref f) if f.members.len() == 1),
        "a lone ready player may start a no-authority room, got {started:?}"
    );
}

#[tokio::test]
async fn start_game_excludes_a_member_that_left_before_finalize() {
    // Adversarial guard (StartGame vs LeaveRoom): peer_connections and
    // FinalizedRoom.members are built from the POST-finalize membership, so a
    // player that departs before StartGame is never named as a phantom peer.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let authority = PlayerId::from_u128(0xa1);
    let leaver = PlayerId::from_u128(0xb2);
    let room = database
        .create_room(
            "leave-before-start".to_string(),
            Some("LEAVE1".to_string()),
            4,
            true,
            authority,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(leaver, "Leaver", false, None))
        .await
        .expect("adding leaver succeeds"));

    coord
        .handle_player_ready(&room.id, &authority, None)
        .await
        .unwrap();
    coord
        .handle_player_ready(&room.id, &leaver, None)
        .await
        .unwrap();

    // The leaver departs before the explicit StartGame.
    database
        .remove_player_from_room(&room.id, &leaver)
        .await
        .expect("removing leaver succeeds");

    let finalized = match coord.handle_start_game(&room.id, &authority).await.unwrap() {
        StartGameOutcome::Started(f) => f,
        other => panic!("authority StartGame must finalize, got {other:?}"),
    };
    assert_eq!(
        finalized.members.len(),
        1,
        "only the remaining member is in the finalized session"
    );
    assert!(
        !finalized.members.iter().any(|m| m.id == leaver),
        "the departed player must not be a finalized session member"
    );

    let peers = coordinator
        .broadcasts()
        .await
        .into_iter()
        .find_map(|e| match e.message {
            ServerMessage::GameStarting { peer_connections } => Some(peer_connections),
            _ => None,
        })
        .expect("a GameStarting was broadcast");
    assert!(
        !peers.iter().any(|p| p.player_id == leaver),
        "GameStarting peer_connections must not name the departed player"
    );
}

#[tokio::test]
async fn concurrent_start_game_finalizes_exactly_once() {
    // Two concurrent StartGame calls: capacity is reserved before the
    // durable CAS, so exactly one publishes and the CAS loser observes the
    // normal AlreadyStarted outcome without a second GameStarting.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = Arc::new(InMemoryRoomOperationCoordinator::new(
        coordinator.clone(),
        database.clone(),
        None,
    ));
    let a = PlayerId::from_u128(0xaa);
    let b = PlayerId::from_u128(0xbb);
    // No authority: either member may start.
    let room = database
        .create_room(
            "concurrent-start".to_string(),
            Some("CONC01".to_string()),
            4,
            false,
            a,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(b, "B", false, None))
        .await
        .expect("adding b succeeds"));
    coord.handle_player_ready(&room.id, &a, None).await.unwrap();
    coord.handle_player_ready(&room.id, &b, None).await.unwrap();

    let (c1, c2) = (Arc::clone(&coord), Arc::clone(&coord));
    let rid = room.id;
    let (r1, r2) = tokio::join!(
        async move { c1.handle_start_game(&rid, &a).await },
        async move { c2.handle_start_game(&rid, &b).await },
    );
    let started = [&r1, &r2]
        .iter()
        .filter(|r| matches!(r, Ok(StartGameOutcome::Started(_))))
        .count();
    assert_eq!(
        started, 1,
        "exactly one concurrent StartGame finalizes; got {r1:?} and {r2:?}"
    );
    let already_started = [&r1, &r2]
        .iter()
        .filter(|result| matches!(result, Ok(StartGameOutcome::AlreadyStarted)))
        .count();
    assert_eq!(
        already_started, 1,
        "the CAS loser must report AlreadyStarted"
    );
    let game_starts = coordinator
        .broadcasts()
        .await
        .into_iter()
        .filter(|e| matches!(e.message, ServerMessage::GameStarting { .. }))
        .count();
    assert_eq!(
        game_starts, 1,
        "GameStarting must be broadcast exactly once"
    );
}

#[tokio::test(start_paused = true)]
async fn independent_membership_change_while_capacity_waits_rejects_start_cas() {
    let database = Arc::new(InMemoryDatabase::new());
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let message_coordinator = Arc::new(
        crate::server::InMemoryMessageCoordinator::with_delivery_policy(
            Duration::from_secs(1),
            Arc::clone(&metrics),
        ),
    );
    let coord = Arc::new(InMemoryRoomOperationCoordinator::new(
        message_coordinator.clone(),
        database.clone(),
        None,
    ));
    let alice = PlayerId::from_u128(0xd101);
    let bob = PlayerId::from_u128(0xd102);
    let room = database
        .create_room(
            "membership-cas".to_string(),
            Some("CAS001".to_string()),
            2,
            false,
            alice,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(bob, "Bob", false, None))
        .await
        .expect("adding bob succeeds"));
    database
        .transition_room_to_lobby(&room.id)
        .await
        .expect("room enters lobby");
    coord
        .ready_players
        .write()
        .await
        .insert(room.id, HashSet::from([alice, bob]));

    let (alice_tx, mut alice_rx) = mpsc::channel(2);
    let (bob_tx, mut bob_rx) = mpsc::channel(2);
    bob_tx.try_send(Arc::new(ServerMessage::Pong)).unwrap();
    bob_tx.try_send(Arc::new(ServerMessage::Pong)).unwrap();
    for (player, sender) in [(alice, alice_tx), (bob, bob_tx)] {
        message_coordinator
            .register_local_client(
                player,
                Some(room.id),
                ClientDeliveryHandle::new(sender, ConnectionCloseSignal::detached()),
            )
            .await
            .expect("publish routed member");
    }

    let start = {
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            coord
                .handle_start_game_with_publication(
                    &room.id,
                    &alice,
                    Box::new(|finalized, game_starting| StartGamePublication {
                        recipient_messages: finalized
                            .members
                            .iter()
                            .map(|member| RoomRecipientMessages {
                                player_id: member.id,
                                first_phase: 0,
                                messages: vec![
                                    Arc::clone(&game_starting),
                                    Arc::new(ServerMessage::Pong),
                                ],
                            })
                            .collect(),
                        after_game_starting: Box::new(|| {}),
                    }),
                )
                .await
        })
    };
    for _ in 0..10_000 {
        if metrics.websocket_delivery_attempts.load(Ordering::Relaxed) >= 3 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        metrics.websocket_delivery_attempts.load(Ordering::Relaxed) >= 3,
        "the transaction must be waiting on Bob's reserved frame capacity"
    );

    // Models an independent lifecycle coordinator that shares storage but
    // not this node's local event gate or routing map.
    database
        .remove_player_from_room(&room.id, &bob)
        .await
        .expect("independent membership mutation succeeds")
        .expect("bob was present");
    assert!(matches!(
        bob_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    assert!(matches!(
        bob_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));

    let result = start.await.expect("start task must not panic");
    assert!(
        result.is_err(),
        "snapshot drift must reject the finalize CAS"
    );
    let persisted = database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup succeeds")
        .expect("room remains present");
    assert_ne!(persisted.lobby_state, LobbyState::Finalized);
    assert_eq!(
        metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0,
        "the deterministic capacity wait must not race its delivery deadline"
    );
    let unexpected_alice = alice_rx.try_recv();
    assert!(
        matches!(unexpected_alice, Err(mpsc::error::TryRecvError::Empty)),
        "Alice received unexpected post-CAS output: {unexpected_alice:?}"
    );
    let unexpected_bob = bob_rx.try_recv();
    assert!(
        matches!(unexpected_bob, Err(mpsc::error::TryRecvError::Empty)),
        "Bob received unexpected post-CAS output: {unexpected_bob:?}"
    );
}

#[tokio::test]
async fn start_game_after_authority_departs_allows_remaining_member() {
    // Liveness guard: after the authority leaves (authority_player is cleared
    // by remove_player_from_room), a remaining ready member CAN start — the
    // room is not locked into Forbidden forever.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let authority = PlayerId::from_u128(0xc1);
    let member = PlayerId::from_u128(0xc2);
    let room = database
        .create_room(
            "authority-departs".to_string(),
            Some("AUTH01".to_string()),
            4,
            true,
            authority,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(member, "Member", false, None))
        .await
        .expect("adding member succeeds"));
    coord
        .handle_player_ready(&room.id, &authority, None)
        .await
        .unwrap();
    coord
        .handle_player_ready(&room.id, &member, None)
        .await
        .unwrap();

    // Before the authority leaves, a non-authority member is Forbidden.
    assert!(matches!(
        coord.handle_start_game(&room.id, &member).await.unwrap(),
        StartGameOutcome::Forbidden
    ));

    // The authority departs (clears authority_player).
    database
        .remove_player_from_room(&room.id, &authority)
        .await
        .expect("removing authority succeeds");

    // Now any remaining member may start.
    let outcome = coord.handle_start_game(&room.id, &member).await.unwrap();
    assert!(
        matches!(outcome, StartGameOutcome::Started(_)),
        "a remaining member may start after the authority leaves, got {outcome:?}"
    );
}

#[tokio::test]
async fn start_game_after_unready_is_not_ready() {
    // An un-ready toggle before StartGame must block finalization (NotReady),
    // never finalize a not-all-ready room.
    let database = Arc::new(InMemoryDatabase::new());
    let coordinator = Arc::new(RecordingMessageCoordinator::default());
    let coord = InMemoryRoomOperationCoordinator::new(coordinator.clone(), database.clone(), None);
    let a = PlayerId::from_u128(0xd1);
    let b = PlayerId::from_u128(0xd2);
    let room = database
        .create_room(
            "unready-start".to_string(),
            Some("UNRDY1".to_string()),
            4,
            false,
            a,
            "matchbox".to_string(),
            "test-region".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    assert!(database
        .add_player_to_room(&room.id, player_fixture(b, "B", false, None))
        .await
        .expect("adding b succeeds"));
    coord.handle_player_ready(&room.id, &a, None).await.unwrap();
    coord.handle_player_ready(&room.id, &b, None).await.unwrap();
    // b un-readies.
    coord.handle_player_ready(&room.id, &b, None).await.unwrap();

    let outcome = coord.handle_start_game(&room.id, &a).await.unwrap();
    assert!(
        matches!(outcome, StartGameOutcome::NotReady),
        "StartGame with a not-ready member must be NotReady, got {outcome:?}"
    );
}
