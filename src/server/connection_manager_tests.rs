use super::*;
use crate::protocol::Topology;

impl ClientLifecycle {
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn for_test(player_id: PlayerId) -> Self {
        Self::new(player_id)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn lock_attempt_count_for_test(&self) -> usize {
        self.lock_attempts.load(Ordering::Acquire)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) async fn wait_for_lock_attempt_after_for_test(&self, previous: usize) {
        while self.lock_attempt_count_for_test() <= previous {
            self.lock_attempt_notify.notified().await;
        }
    }
}

impl ConnectionManager {
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(super) async fn run_admission_pause_for_test(&self, client_addr: SocketAddr) {
        if let Some((_, (reached, release, fail))) = self.admission_pauses.remove(&client_addr) {
            reached.notify_one();
            release.notified().await;
            if fail {
                panic!("injected admission callback panic");
            }
        }
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn pause_admission_for_test(
        &self,
        client_addr: SocketAddr,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let reached = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        self.admission_pauses.insert(
            client_addr,
            (Arc::clone(&reached), Arc::clone(&release), false),
        );
        (reached, release)
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn fail_admission_for_test(
        &self,
        client_addr: SocketAddr,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let (reached, release) = self.pause_admission_for_test(client_addr);
        self.admission_pauses.get_mut(&client_addr).unwrap().2 = true;
        (reached, release)
    }

    /// Set the next compact sender index of `room_id`, for exhaustion tests.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn set_next_sender_index_for_test(&self, room_id: RoomId, next: u64) {
        self.sender_indexes.entry(room_id).or_default().next = next;
    }

    /// The number of owner entries `room_id` holds, for leak tests.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn sender_index_owner_count(&self, room_id: &RoomId) -> usize {
        self.sender_indexes
            .get(room_id)
            .map_or(0, |room| room.owners.len())
    }

    /// Advance the relay sequence and return the full relay stamp — the next
    /// `seq` (protocol v3; first stamp is 1) together with the current
    /// incarnation `epoch` — for `player_id`'s next relayed game-data message
    /// in `expected_room`. Room membership and the counter advance are checked
    /// under one entry lock, so concurrent leave/unregister cannot reset `seq`
    /// and then leak a duplicate stamp into the old room. `None` cancels that
    /// stale relay without consuming a sequence number.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub fn next_relay_stamp_in_room(
        &self,
        player_id: &PlayerId,
        expected_room: &RoomId,
    ) -> Option<RelayStamp> {
        self.advance_relay_stamp(player_id, expected_room, None, None)
    }

    /// Read a connection's current epoch in unit tests without advancing it.
    /// Production metadata reads must use [`Self::current_relay_stamp_in_room`]
    /// so an epoch cannot be projected across a concurrent room transition.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub fn game_data_epoch(&self, player_id: &PlayerId) -> Option<u32> {
        self.clients
            .get(player_id)
            .map(|client| client.game_data_epoch)
    }

    /// Force an incarnation bump in unit tests (simulates what a reconnect
    /// reassignment does). Production epochs only move through join/reassign.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub fn bump_game_data_epoch_for_test(&self, player_id: &PlayerId) {
        if let Some(mut client) = self.clients.get_mut(player_id) {
            client.game_data_epoch = client.game_data_epoch.saturating_add(1);
        }
    }

    /// Current and prior membership generation for the player, for tests that
    /// pin advance/rollback symmetry of the delivery state.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn delivery_generation_for_test(
        &self,
        player_id: &PlayerId,
    ) -> Option<(Uuid, Option<Uuid>)> {
        self.clients.get(player_id).map(|client| {
            (
                client.membership_generation,
                client.prior_membership_generation,
            )
        })
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub fn remove_client(&self, player_id: &PlayerId) -> Option<ClientConnection> {
        // Test fixtures use this convenience to simulate a complete departure;
        // honor the production ordering invariant by clearing membership (and
        // therefore capturing/resetting its tail) before physical removal.
        let _ = self.clear_room_assignment_guarded(player_id, None);
        self.remove_client_for_unregistration(player_id, || false)
            .map(|(connection, _)| connection)
    }
}
use crate::coordination::{
    CloseReason, MembershipUpdate, MessageCoordinator, RoomEventCompletion, RoomEventJob,
    RoomEventMutationGuard, RoomEventSequencer,
};
use crate::distributed::SequencedMessage;
use anyhow::Result;
use async_trait::async_trait;
use std::net::SocketAddr;
use tokio::sync::{mpsc, Mutex};

#[derive(Default)]
struct TestCoordinator {
    room_events: Arc<RoomEventSequencer>,
    registrations: Mutex<Vec<(PlayerId, Option<RoomId>)>>,
    unregisters: Mutex<Vec<PlayerId>>,
    /// When armed, `try_send_to_player` parks until released
    /// ([`FarewellGate::park`]), so a test can land a concurrent map
    /// mutation inside a farewell await.
    farewell_gate: Option<Arc<FarewellGate>>,
    admission_fault: Option<Arc<AdmissionFault>>,
    cleanup_fault: Mutex<Option<Arc<AdmissionFault>>>,
    cleanup_constructor_panics: std::sync::atomic::AtomicBool,
    active_registrations: Mutex<std::collections::HashSet<PlayerId>>,
}

#[derive(Clone, Copy)]
enum AdmissionBehavior {
    Panic,
    Park,
    Error,
}

struct AdmissionFault {
    behavior: AdmissionBehavior,
    after_effect: bool,
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    player_id: Mutex<Option<PlayerId>>,
}

impl AdmissionFault {
    async fn trigger(&self, player_id: PlayerId) -> Result<()> {
        *self.player_id.lock().await = Some(player_id);
        self.entered.notify_one();
        match self.behavior {
            AdmissionBehavior::Panic => panic!("injected admission callback panic"),
            AdmissionBehavior::Park => {
                self.release.notified().await;
                Ok(())
            }
            AdmissionBehavior::Error => anyhow::bail!("injected ordinary admission error"),
        }
    }
}

/// Parks [`TestCoordinator::try_send_to_player`] until released. The
/// `entered` channel fires once the park is reached; the one-shot release
/// completes the parked send.
struct FarewellGate {
    entered_tx: mpsc::UnboundedSender<()>,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl FarewellGate {
    fn channel() -> (
        Self,
        mpsc::UnboundedReceiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            Self {
                entered_tx,
                release: std::sync::Mutex::new(Some(release_rx)),
            },
            entered_rx,
            release_tx,
        )
    }

    async fn park(&self) {
        let _ = self.entered_tx.send(());
        let release = self
            .release
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(release) = release {
            let _ = release.await;
        }
    }
}

#[async_trait]
impl MessageCoordinator for TestCoordinator {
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
        if let Some(gate) = &self.farewell_gate {
            gate.park().await;
        }
        self.send_to_player(player_id, message).await.map(|()| true)
    }

    async fn broadcast_to_room(
        &self,
        _room_id: &RoomId,
        _message: Arc<ServerMessage>,
    ) -> Result<()> {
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
        _recipient_messages: Vec<crate::coordination::RoomRecipientMessages>,
        _spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>,
                > + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> Result<crate::coordination::RoomMessageTransactionOutcome> {
        if before_send().await? {
            let _ = after_first_phase(0);
            Ok(crate::coordination::RoomMessageTransactionOutcome::Committed)
        } else {
            Ok(crate::coordination::RoomMessageTransactionOutcome::HookRejected)
        }
    }

    async fn register_local_client(
        &self,
        player_id: PlayerId,
        room_id: Option<RoomId>,
        _delivery: crate::coordination::ClientDeliveryHandle,
    ) -> Result<()> {
        let fault = self
            .admission_fault
            .as_ref()
            .filter(|fault| fault.armed.swap(false, Ordering::AcqRel));
        if let Some(fault) = fault.filter(|fault| !fault.after_effect) {
            fault.trigger(player_id).await?;
        }
        self.registrations.lock().await.push((player_id, room_id));
        self.active_registrations.lock().await.insert(player_id);
        if let Some(fault) = fault.filter(|fault| fault.after_effect) {
            fault.trigger(player_id).await?;
        }
        Ok(())
    }

    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        player_id: PlayerId,
        _room_id: RoomId,
        clear_assignment: Box<
            dyn FnOnce() -> Option<(crate::coordination::ClientDeliveryHandle, u32, u64)>
                + Send
                + 'a,
        >,
    ) -> Result<Option<(u32, u64)>> {
        let Some((_delivery, epoch, final_seq)) = clear_assignment() else {
            return Ok(None);
        };
        self.registrations.lock().await.push((player_id, None));
        Ok(Some((epoch, final_seq)))
    }

    fn unregister_local_client<'life0, 'life1, 'async_trait>(
        &'life0 self,
        player_id: &'life1 PlayerId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        if self.cleanup_constructor_panics.load(Ordering::Acquire) {
            panic!("injected cleanup future constructor panic");
        }
        Box::pin(async move {
            self.unregisters.lock().await.push(*player_id);
            let fault = self.cleanup_fault.lock().await.clone();
            if let Some(fault) = fault.as_ref().filter(|fault| !fault.after_effect) {
                fault.trigger(*player_id).await?;
            }
            self.active_registrations.lock().await.remove(player_id);
            if let Some(fault) = fault.as_ref().filter(|fault| fault.after_effect) {
                fault.trigger(*player_id).await?;
            }
            Ok(())
        })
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

fn make_manager(max_connections_per_ip: usize) -> Arc<ConnectionManager> {
    make_limited_manager(usize::MAX, max_connections_per_ip)
}

fn make_limited_manager(
    max_connections: usize,
    max_connections_per_ip: usize,
) -> Arc<ConnectionManager> {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator::default());
    Arc::new(ConnectionManager::new(
        max_connections,
        max_connections_per_ip,
        metrics,
        coordinator,
        false,
        (u32::MAX, tokio::time::Duration::from_secs(60)),
    ))
}

fn channel() -> (
    mpsc::Sender<Arc<ServerMessage>>,
    mpsc::Receiver<Arc<ServerMessage>>,
) {
    mpsc::channel(4)
}

#[tokio::test]
async fn assigned_room_candidates_follow_current_membership() {
    let manager = make_manager(4);
    assert!(manager.assigned_room_candidates().is_empty());
    let players = [
        PlayerId::from_u128(1),
        PlayerId::from_u128(2),
        PlayerId::from_u128(3),
    ];
    let mut receivers = Vec::new();
    for player in players {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, "127.0.0.1:5000".parse().unwrap())
            .await;
    }
    assert!(manager.assigned_room_candidates().is_empty());

    let initial_room = RoomId::from_u128(10);
    let next_room = RoomId::from_u128(11);
    manager
        .assign_client_to_room(&players[1], RoomId::nil())
        .await;
    manager
        .assign_client_to_room(&players[2], initial_room)
        .await;
    let mut candidates = manager.assigned_room_candidates();
    candidates.sort_unstable();
    assert_eq!(
        candidates,
        vec![(RoomId::nil(), players[1]), (initial_room, players[2])]
    );

    manager.assign_client_to_room(&players[2], next_room).await;
    assert!(manager.clear_room_assignment(&players[1]).is_some());
    assert_eq!(
        manager.assigned_room_candidates(),
        vec![(next_room, players[2])]
    );
    assert!(manager.remove_client(&players[2]).is_some());
    assert!(manager.assigned_room_candidates().is_empty());
    assert!(manager.has_client(&players[0]));
    assert!(manager.has_client(&players[1]));
}

/// #2018: the relay's fused stamp checks the sender's epoch and advances the
/// sequence under one entry lock. A changed epoch cancels the relay without
/// consuming a sequence number.
#[tokio::test]
async fn relay_stamp_at_epoch_cancels_a_changed_epoch_without_consuming_a_seq() {
    let manager = make_manager(4);
    let player = PlayerId::from_u128(1);
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(player, sender, "127.0.0.1:5000".parse().unwrap())
        .await;
    let room = RoomId::from_u128(10);
    manager.assign_client_to_room(&player, room).await;
    let epoch = manager
        .current_relay_stamp_in_room(&player, &room)
        .expect("seated sender")
        .epoch;
    assert_eq!(
        manager.next_relay_stamp_at_epoch(&player, &room, Some(epoch), None),
        Some(RelayStamp {
            seq: 1,
            epoch,
            sender_index: 0
        })
    );
    assert_eq!(
        manager.next_relay_stamp_at_epoch(&player, &room, None, None),
        None,
        "a relay admitted without an epoch never stamps"
    );
    assert_eq!(
        manager.next_relay_stamp_at_epoch(&player, &room, Some(epoch.wrapping_add(1)), None),
        None,
        "a changed epoch cancels the relay"
    );
    assert_eq!(
        manager.next_relay_stamp_at_epoch(&player, &room, Some(epoch), None),
        Some(RelayStamp {
            seq: 2,
            epoch,
            sender_index: 0
        }),
        "a canceled relay consumes no sequence number"
    );
    manager
        .assign_client_to_room(&player, RoomId::from_u128(11))
        .await;
    assert_eq!(
        manager.next_relay_stamp_at_epoch(&player, &room, Some(epoch), None),
        None,
        "a relay for the previous room cancels"
    );
}

#[tokio::test]
async fn pending_unregistration_candidates_follow_attempt_lifecycle() {
    let manager = make_manager(4);
    assert!(manager.pending_unregistration_candidates().is_empty());
    let players = [
        PlayerId::from_u128(1),
        PlayerId::from_u128(2),
        PlayerId::from_u128(3),
    ];
    let mut receivers = Vec::new();
    for player in players {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, "127.0.0.1:5000".parse().unwrap())
            .await;
    }
    assert!(manager.pending_unregistration_candidates().is_empty());
    let active_lifecycle = manager.client_lifecycle(&players[0]).unwrap();
    let canceled_lifecycle = manager.client_lifecycle(&players[1]).unwrap();
    let completed_lifecycle = manager.client_lifecycle(&players[2]).unwrap();
    let active_attempt = active_lifecycle.start_unregister().unwrap();
    let canceled_attempt = canceled_lifecycle.start_unregister().unwrap();
    let mut completed_attempt = completed_lifecycle.start_unregister().unwrap();
    assert!(manager.pending_unregistration_candidates().is_empty());
    drop(canceled_attempt);
    completed_attempt.complete();
    drop(completed_attempt);
    assert_eq!(
        manager.pending_unregistration_candidates(),
        vec![(RoomId::nil(), players[1])]
    );

    let mut retried_attempt = canceled_lifecycle.start_unregister().unwrap();
    assert!(manager.pending_unregistration_candidates().is_empty());
    retried_attempt.complete();
    drop(retried_attempt);
    assert!(manager.pending_unregistration_candidates().is_empty());
    drop(active_attempt);
    assert_eq!(
        manager.pending_unregistration_candidates(),
        vec![(RoomId::nil(), players[0])]
    );
    assert!(manager.remove_client(&players[0]).is_some());
    assert!(active_lifecycle.unregister_needs_retry());
    assert!(manager.pending_unregistration_candidates().is_empty());
}

#[track_caller]
fn expect_reassigned(outcome: ReassignmentOutcome) -> ClientDeliveryHandle {
    match outcome {
        ReassignmentOutcome::Reassigned(delivery) => delivery,
        other => panic!("expected reassignment, got {other:?}"),
    }
}

fn admission_fault_manager(
    behavior: AdmissionBehavior,
    after_effect: bool,
) -> (
    Arc<ConnectionManager>,
    Arc<TestCoordinator>,
    Arc<AdmissionFault>,
) {
    let fault = Arc::new(AdmissionFault {
        behavior,
        after_effect,
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        player_id: Mutex::new(None),
    });
    let coordinator = Arc::new(TestCoordinator {
        admission_fault: Some(Arc::clone(&fault)),
        ..TestCoordinator::default()
    });
    let manager = Arc::new(ConnectionManager::new(
        1,
        1,
        Arc::new(ServerMetrics::new()),
        coordinator.clone(),
        true,
        (u32::MAX, tokio::time::Duration::from_secs(60)),
    ));
    (manager, coordinator, fault)
}

async fn assert_failed_admission_is_released(
    manager: &Arc<ConnectionManager>,
    coordinator: &TestCoordinator,
    fault: &AdmissionFault,
    close: &ConnectionCloseSignal,
) {
    let player_id = fault.player_id.lock().await.expect("callback player id");
    tokio::time::timeout(tokio::time::Duration::from_secs(5), async {
        while manager.live_connections.load(Ordering::Acquire) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed admission kept its reserved slot");
    assert!(manager.clients.is_empty());
    assert!(manager.connections_per_ip.is_empty());
    assert_eq!(
        manager.metrics.active_connections.load(Ordering::Relaxed),
        0
    );
    assert!(manager
        .metrics
        .connection_delivery_stats(&player_id)
        .is_none());
    manager.metrics.record_slow_consumer_eviction(&player_id);
    assert!(manager
        .metrics
        .slow_consumer_eviction_attributions_snapshot()
        .is_empty());
    assert!(coordinator.active_registrations.lock().await.is_empty());
    assert!(coordinator.unregisters.lock().await.contains(&player_id));
    assert_eq!(close.requested_reason(), Some(CloseReason::Unregistered));
    let (sender, _receiver) = channel();
    let retry = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5050".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("released admission must permit a retry");
    assert!(manager.clients.contains_key(&retry));
}

// Regression #839: callbacks can unwind before admission returns its identity.
#[tokio::test]
async fn admission_callback_panic_releases_before_and_after_routing_effect() {
    for after_effect in [false, true] {
        let (manager, coordinator, fault) =
            admission_fault_manager(AdmissionBehavior::Panic, after_effect);
        let (close, _listener) = ConnectionCloseSignal::channel();
        let (sender, _receiver) = channel();
        let manager_for_caller = Arc::clone(&manager);
        let close_for_caller = close.clone();
        let caller = tokio::spawn(async move {
            manager_for_caller
                .register_client(
                    sender,
                    close_for_caller,
                    "127.0.0.1:5050".parse().unwrap(),
                    Uuid::new_v4(),
                )
                .await
        });
        assert!(matches!(
            caller.await.expect("callback panic is contained"),
            Err(RegisterClientError::AdmissionFailed)
        ));
        assert_failed_admission_is_released(&manager, &coordinator, &fault, &close).await;
    }
}

// Regression #839: cancellation cannot strand either admission or routing.
#[tokio::test]
async fn canceled_admission_releases_before_and_after_routing_effect() {
    for after_effect in [false, true] {
        let (manager, coordinator, fault) =
            admission_fault_manager(AdmissionBehavior::Park, after_effect);
        let (close, _listener) = ConnectionCloseSignal::channel();
        let (sender, _receiver) = channel();
        let manager_for_caller = Arc::clone(&manager);
        let close_for_caller = close.clone();
        let caller = tokio::spawn(async move {
            manager_for_caller
                .register_client(
                    sender,
                    close_for_caller,
                    "127.0.0.1:5050".parse().unwrap(),
                    Uuid::new_v4(),
                )
                .await
        });
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            fault.entered.notified(),
        )
        .await
        .expect("callback parked");
        caller.abort();
        assert!(caller
            .await
            .expect_err("admission caller canceled")
            .is_cancelled());
        assert_failed_admission_is_released(&manager, &coordinator, &fault, &close).await;
    }
}

#[tokio::test]
async fn canceled_admission_reply_before_ack_releases_committed_route() {
    let (manager, coordinator, fault) = admission_fault_manager(AdmissionBehavior::Error, true);
    let (close, _listener) = ConnectionCloseSignal::channel();
    let (sender, _receiver) = channel();
    let mut caller = Box::pin(manager.register_client(
        sender,
        close.clone(),
        "127.0.0.1:5050".parse().unwrap(),
        Uuid::new_v4(),
    ));
    assert!(futures_util::poll!(caller.as_mut()).is_pending());
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        manager.admission_reply_sent.notified(),
    )
    .await
    .expect("admission reply sent before caller observed it");
    assert_eq!(manager.live_connections.load(Ordering::Acquire), 1);
    assert_eq!(coordinator.active_registrations.lock().await.len(), 1);
    drop(caller);
    assert_failed_admission_is_released(&manager, &coordinator, &fault, &close).await;
}

#[tokio::test]
async fn pending_admission_close_preserves_identity_and_serializes_external_removal() {
    for after_effect in [false, true] {
        let (manager, coordinator, fault) =
            admission_fault_manager(AdmissionBehavior::Park, after_effect);
        let (close, _listener) = ConnectionCloseSignal::channel();
        let (sender, _receiver) = channel();
        let mut caller = Box::pin(manager.register_client(
            sender,
            close.clone(),
            "127.0.0.1:5050".parse().unwrap(),
            Uuid::new_v4(),
        ));
        assert!(futures_util::poll!(caller.as_mut()).is_pending());
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            fault.entered.notified(),
        )
        .await
        .expect("registration callback parked");
        let player_id = fault.player_id.lock().await.unwrap();
        assert!(manager
            .remove_client_for_unregistration(&player_id, || false)
            .is_none());
        assert_eq!(manager.live_connections.load(Ordering::Acquire), 1);
        let lifecycle = manager.client_lifecycle(&player_id).unwrap();
        let mut removal = Box::pin(async {
            let _gate = Arc::clone(&lifecycle).lock_owned().await;
            coordinator
                .unregister_local_client(&player_id)
                .await
                .unwrap();
            let removed = manager.remove_client_for_unregistration(&player_id, || true);
            if removed.is_some() {
                manager.metrics.decrement_active_connections();
            }
            removed
        });
        assert!(futures_util::poll!(removal.as_mut()).is_pending());
        close.request_close(CloseReason::Shutdown);
        let admitted = tokio::time::timeout(tokio::time::Duration::from_secs(5), caller)
            .await
            .expect("physical close stops pending callback")
            .expect("closed identity handoff");
        assert_eq!(admitted, player_id);
        assert!(manager.clients.contains_key(&admitted));
        assert_eq!(close.requested_reason(), Some(CloseReason::Shutdown));
        assert!(
            tokio::time::timeout(tokio::time::Duration::from_secs(5), removal)
                .await
                .unwrap()
                .is_some()
        );
        assert!(manager.clients.is_empty());
        assert!(coordinator.active_registrations.lock().await.is_empty());
        assert_eq!(manager.live_connections.load(Ordering::Acquire), 0);
        assert_eq!(
            manager.metrics.active_connections.load(Ordering::Relaxed),
            0
        );
    }
}

#[tokio::test]
async fn failed_admission_cleanup_preserves_local_rollback_and_structured_failure() {
    for (behavior, constructor_panic) in [
        (AdmissionBehavior::Error, false),
        (AdmissionBehavior::Panic, false),
        (AdmissionBehavior::Panic, true),
    ] {
        for after_effect in [false, true] {
            let (manager, coordinator, _fault) =
                admission_fault_manager(AdmissionBehavior::Panic, true);
            coordinator
                .cleanup_constructor_panics
                .store(constructor_panic, Ordering::Release);
            *coordinator.cleanup_fault.lock().await = Some(Arc::new(AdmissionFault {
                behavior,
                after_effect,
                armed: std::sync::atomic::AtomicBool::new(true),
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                player_id: Mutex::new(None),
            }));
            let (sender, _receiver) = channel();
            let (close, _listener) = ConnectionCloseSignal::channel();
            let result = manager
                .register_client(
                    sender,
                    close.clone(),
                    "127.0.0.1:5050".parse().unwrap(),
                    Uuid::new_v4(),
                )
                .await;
            assert!(matches!(result, Err(RegisterClientError::AdmissionFailed)));
            tokio::time::timeout(
                tokio::time::Duration::from_secs(1),
                manager.admission_reply_sent.notified(),
            )
            .await
            .expect("caught cleanup failure sends an explicit admission reply");
            assert!(manager.clients.is_empty());
            assert!(manager.connections_per_ip.is_empty());
            assert_eq!(manager.live_connections.load(Ordering::Acquire), 0);
            assert_eq!(
                manager.metrics.active_connections.load(Ordering::Relaxed),
                0
            );
            assert_eq!(close.requested_reason(), Some(CloseReason::Unregistered));
            // An opaque adapter that fails before removing its route owns
            // that retained state; local rollback cannot repair it.
            assert_eq!(
                coordinator.active_registrations.lock().await.is_empty(),
                after_effect && !constructor_panic
            );
        }
    }
}

#[tokio::test]
async fn blocked_admission_cleanup_retains_budget_until_routing_settles() {
    let (manager, coordinator, fault) = admission_fault_manager(AdmissionBehavior::Park, true);
    let cleanup = Arc::new(AdmissionFault {
        behavior: AdmissionBehavior::Park,
        after_effect: true,
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        player_id: Mutex::new(None),
    });
    *coordinator.cleanup_fault.lock().await = Some(Arc::clone(&cleanup));
    let (sender, _receiver) = channel();
    let (close, _listener) = ConnectionCloseSignal::channel();
    let mut caller = Box::pin(manager.register_client(
        sender,
        close.clone(),
        "127.0.0.1:5050".parse().unwrap(),
        Uuid::new_v4(),
    ));
    assert!(futures_util::poll!(caller.as_mut()).is_pending());
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        fault.entered.notified(),
    )
    .await
    .unwrap();
    drop(caller);
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        cleanup.entered.notified(),
    )
    .await
    .unwrap();
    let id = fault.player_id.lock().await.unwrap();
    assert!(manager
        .remove_client_for_unregistration(&id, || false)
        .is_none());
    assert_eq!(manager.live_connections.load(Ordering::Acquire), 1);
    let (retry, _receiver) = channel();
    assert!(matches!(
        manager
            .register_client(
                retry,
                ConnectionCloseSignal::detached(),
                "127.0.0.2:5050".parse().unwrap(),
                Uuid::new_v4(),
            )
            .await,
        Err(RegisterClientError::CapacityExceeded { .. })
    ));
    cleanup.release.notify_one();
    *coordinator.cleanup_fault.lock().await = None;
    assert_failed_admission_is_released(&manager, &coordinator, &fault, &close).await;
}

#[tokio::test]
async fn ordinary_admission_callback_error_keeps_existing_acceptance_policy() {
    for after_effect in [false, true] {
        let (manager, _coordinator, _fault) =
            admission_fault_manager(AdmissionBehavior::Error, after_effect);
        let (sender, _receiver) = channel();
        let player_id = manager
            .register_client(
                sender,
                ConnectionCloseSignal::detached(),
                "127.0.0.1:5050".parse().unwrap(),
                Uuid::new_v4(),
            )
            .await
            .expect("ordinary coordinator errors remain admitted");
        assert!(manager.clients.contains_key(&player_id));
        assert_eq!(manager.live_connections.load(Ordering::Acquire), 1);
        assert_eq!(
            manager.metrics.active_connections.load(Ordering::Relaxed),
            1
        );
    }
}

#[derive(Debug)]
struct ConnectionSnapshot {
    room_id: Option<RoomId>,
    game_data_seq: u64,
    game_data_epoch: u32,
    membership_generation: Uuid,
    prior_membership_generation: Option<Uuid>,
    pending_room_assignment: Option<u32>,
    sender: DeliverySender,
}

fn connection_snapshot(manager: &ConnectionManager, player: &PlayerId) -> ConnectionSnapshot {
    let client = manager.clients.get(player).expect("registered client");
    ConnectionSnapshot {
        room_id: client.room_id,
        game_data_seq: client.game_data_seq,
        game_data_epoch: client.game_data_epoch,
        membership_generation: client.membership_generation,
        prior_membership_generation: client.prior_membership_generation,
        pending_room_assignment: client.pending_room_assignment,
        sender: client.sender.clone(),
    }
}

fn assert_connection_snapshot(
    manager: &ConnectionManager,
    player: &PlayerId,
    expected: &ConnectionSnapshot,
) {
    let actual = connection_snapshot(manager, player);
    assert_eq!(actual.room_id, expected.room_id, "room assignment");
    assert_eq!(
        actual.game_data_seq, expected.game_data_seq,
        "relay sequence"
    );
    assert_eq!(actual.game_data_epoch, expected.game_data_epoch, "epoch");
    assert_eq!(
        actual.membership_generation, expected.membership_generation,
        "membership generation"
    );
    assert_eq!(
        actual.prior_membership_generation, expected.prior_membership_generation,
        "prior membership generation"
    );
    assert_eq!(
        actual.pending_room_assignment, expected.pending_room_assignment,
        "pending room assignment"
    );
    assert!(
        actual.sender.same_channel(&expected.sender),
        "sender generation"
    );
}

async fn registration_count(coordinator: &TestCoordinator) -> usize {
    coordinator.registrations.lock().await.len()
}

async fn wait_for_compensating_registration(
    coordinator: &TestCoordinator,
    expected: (PlayerId, Option<RoomId>),
    minimum_count: usize,
) {
    tokio::time::timeout(tokio::time::Duration::from_secs(5), async {
        loop {
            let registrations = coordinator.registrations.lock().await;
            if registrations.len() >= minimum_count && registrations.last() == Some(&expected) {
                return;
            }
            drop(registrations);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("compensating route registration");
}

async fn classified_assignment_manager(
    behavior: AdmissionBehavior,
    after_effect: bool,
) -> (
    Arc<ConnectionManager>,
    Arc<TestCoordinator>,
    Arc<AdmissionFault>,
    PlayerId,
) {
    let (manager, coordinator, fault) = admission_fault_manager(behavior, after_effect);
    fault.armed.store(false, Ordering::Release);
    let (sender, _receiver) = crate::coordination::outbound_queue::channel(4, 4);
    let player = manager
        .register_classified_client(
            DeliverySender::classified(sender),
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5050".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("classified registration succeeds");
    (manager, coordinator, fault, player)
}

/// A failed coordinator registration must not leave local ghost membership.
/// The connection was prepared for a room the coordinator never routes.
#[tokio::test]
async fn failed_room_assignment_restores_the_previous_connection_state() {
    for after_effect in [false, true] {
        let (manager, coordinator, fault, player) =
            classified_assignment_manager(AdmissionBehavior::Error, after_effect).await;
        let previous = connection_snapshot(&manager, &player);
        let registrations_before = registration_count(&coordinator).await;
        fault.armed.store(true, Ordering::Release);

        manager
            .assign_client_to_room(&player, RoomId::new_v4())
            .await;

        assert_connection_snapshot(&manager, &player, &previous);
        assert_eq!(
            manager.get_client_room(&player),
            None,
            "a failed coordinator registration must not leave ghost room membership"
        );
        assert!(
            manager.assigned_room_candidates().is_empty(),
            "a failed assignment must not advertise a cleanup candidate"
        );
        wait_for_compensating_registration(&coordinator, (player, None), registrations_before + 1)
            .await;
    }
}

/// Cancellation after the local prepare must restore the same snapshot as an
/// ordinary coordinator error, including when the coordinator effect landed.
#[tokio::test]
async fn canceled_room_assignment_restores_the_previous_connection_state() {
    for after_effect in [false, true] {
        let (manager, coordinator, fault, player) =
            classified_assignment_manager(AdmissionBehavior::Park, after_effect).await;
        let previous = connection_snapshot(&manager, &player);
        let registrations_before = registration_count(&coordinator).await;
        fault.armed.store(true, Ordering::Release);
        let room_id = RoomId::new_v4();
        let manager_for_caller = Arc::clone(&manager);
        let caller = tokio::spawn(async move {
            manager_for_caller
                .assign_client_to_room(&player, room_id)
                .await;
        });
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            fault.entered.notified(),
        )
        .await
        .expect("coordinator registration parked");
        caller.abort();
        assert!(caller
            .await
            .expect_err("assignment caller canceled")
            .is_cancelled());

        assert_connection_snapshot(&manager, &player, &previous);
        assert!(
            manager.assigned_room_candidates().is_empty(),
            "a canceled assignment must not advertise a cleanup candidate"
        );
        wait_for_compensating_registration(&coordinator, (player, None), registrations_before + 1)
            .await;
    }
}

/// A prepared assignment must not issue relay stamps before its route is
/// published. A failed attempt must not make a later attempt reuse a stamp
/// that reached recipients.
#[tokio::test]
async fn pending_room_assignment_refuses_relay_stamps() {
    let (manager, coordinator, fault, player) =
        classified_assignment_manager(AdmissionBehavior::Park, false).await;
    let registrations_before = registration_count(&coordinator).await;
    let room_id = RoomId::new_v4();
    fault.armed.store(true, Ordering::Release);
    let manager_for_caller = Arc::clone(&manager);
    let caller = tokio::spawn(async move {
        manager_for_caller
            .assign_client_to_room(&player, room_id)
            .await;
    });
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        fault.entered.notified(),
    )
    .await
    .expect("coordinator registration parked");

    assert_eq!(
        manager
            .clients
            .get(&player)
            .unwrap()
            .pending_room_assignment,
        Some(1),
        "the prepared assignment owns the first epoch"
    );
    assert_eq!(
        manager.next_relay_stamp_in_room(&player, &room_id),
        None,
        "an unpublished assignment must not issue a relay stamp"
    );
    // #2049: a stamp carries the sender index, so no compact frame can name
    // the index before the join publication announces it. It is not an
    // addressed target yet either.
    assert_eq!(manager.sender_index_owner(&room_id, 0), None);
    // #2057: nor is it a member index for the codec barrier or a resync.
    assert_eq!(manager.current_member_index(&player), None);

    caller.abort();
    assert!(caller
        .await
        .expect_err("assignment caller canceled")
        .is_cancelled());
    wait_for_compensating_registration(&coordinator, (player, None), registrations_before + 1)
        .await;
    assert_eq!(
        manager
            .clients
            .get(&player)
            .unwrap()
            .pending_room_assignment,
        None,
        "rollback clears the pending marker"
    );

    manager.assign_client_to_room(&player, room_id).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player, &room_id),
        Some(RelayStamp {
            seq: 1,
            epoch: 1,
            sender_index: 1
        }),
        "a later assignment reuses epoch 1 only because no stamp was issued; the rolled-back \
         assignment's sender index is never reused"
    );
}

/// A new wrapper-style assignment holds the lifecycle gate before calling the
/// manager. Its lock order must not deadlock with a canceled assignment's
/// compensation, which also needs the lifecycle gate.
#[tokio::test]
async fn canceled_room_assignment_compensation_does_not_block_a_new_assignment() {
    let (manager, _coordinator, fault, player) =
        classified_assignment_manager(AdmissionBehavior::Park, true).await;
    let lifecycle = manager.client_lifecycle(&player).expect("client lifecycle");
    fault.armed.store(true, Ordering::Release);
    let manager_for_canceled = Arc::clone(&manager);
    let canceled = tokio::spawn(async move {
        manager_for_canceled
            .assign_client_to_room(&player, RoomId::new_v4())
            .await;
    });
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        fault.entered.notified(),
    )
    .await
    .expect("coordinator registration parked");
    // Match EnhancedGameServer::assign_client_to_room: the caller owns the
    // lifecycle gate across the manager call. Hold it before cancellation so
    // the compensation task cannot finish first.
    let lifecycle_guard = lifecycle.lock_owned().await;
    canceled.abort();
    assert!(canceled
        .await
        .expect_err("assignment caller canceled")
        .is_cancelled());

    let new_room = RoomId::new_v4();
    let new_assignment = manager.assign_client_to_room(&player, new_room);
    let outcome = tokio::time::timeout(tokio::time::Duration::from_secs(5), new_assignment).await;
    drop(lifecycle_guard);
    outcome.expect("a new assignment must not deadlock with route compensation");

    assert_eq!(manager.get_client_room(&player), Some(new_room));
    assert_eq!(manager.assigned_room_candidates(), vec![(new_room, player)]);
}

/// A failed reassignment must restore the prior room, advanced relay seq and
/// the exact membership and sender generations.
#[tokio::test]
async fn failed_room_reassignment_restores_the_previous_room_and_stamp() {
    let (manager, coordinator, fault, player) =
        classified_assignment_manager(AdmissionBehavior::Error, false).await;
    let previous_room = RoomId::new_v4();
    manager.assign_client_to_room(&player, previous_room).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player, &previous_room),
        Some(RelayStamp {
            seq: 1,
            epoch: 1,
            sender_index: 0
        })
    );
    let previous = connection_snapshot(&manager, &player);
    assert_eq!(previous.room_id, Some(previous_room));
    assert_eq!(previous.game_data_seq, 1);
    let registrations_before = registration_count(&coordinator).await;
    fault.armed.store(true, Ordering::Release);

    manager
        .assign_client_to_room(&player, RoomId::new_v4())
        .await;

    assert_connection_snapshot(&manager, &player, &previous);
    assert_eq!(
        manager.assigned_room_candidates(),
        vec![(previous_room, player)],
        "only the prior membership remains after a failed reassignment"
    );
    wait_for_compensating_registration(
        &coordinator,
        (player, Some(previous_room)),
        registrations_before + 1,
    )
    .await;
}

/// Cancellation of a reassignment restores the same prior room and stamp.
#[tokio::test]
async fn canceled_room_reassignment_restores_the_previous_room_and_stamp() {
    let (manager, coordinator, fault, player) =
        classified_assignment_manager(AdmissionBehavior::Park, false).await;
    let previous_room = RoomId::new_v4();
    manager.assign_client_to_room(&player, previous_room).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player, &previous_room),
        Some(RelayStamp {
            seq: 1,
            epoch: 1,
            sender_index: 0
        })
    );
    let previous = connection_snapshot(&manager, &player);
    let registrations_before = registration_count(&coordinator).await;
    fault.armed.store(true, Ordering::Release);
    let next_room = RoomId::new_v4();
    let manager_for_caller = Arc::clone(&manager);
    let caller = tokio::spawn(async move {
        manager_for_caller
            .assign_client_to_room(&player, next_room)
            .await;
    });
    tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        fault.entered.notified(),
    )
    .await
    .expect("coordinator registration parked");
    caller.abort();
    assert!(caller
        .await
        .expect_err("reassignment caller canceled")
        .is_cancelled());

    assert_connection_snapshot(&manager, &player, &previous);
    assert_eq!(
        manager.assigned_room_candidates(),
        vec![(previous_room, player)],
        "only the prior membership remains after a canceled reassignment"
    );
    wait_for_compensating_registration(
        &coordinator,
        (player, Some(previous_room)),
        registrations_before + 1,
    )
    .await;
}

/// A successful assignment commits the prepared state; the rollback guard
/// must not run on the success path.
#[tokio::test]
async fn successful_room_assignment_commits_the_prepared_state() {
    let (manager, coordinator, _fault, player) =
        classified_assignment_manager(AdmissionBehavior::Error, false).await;
    let previous = connection_snapshot(&manager, &player);
    let registrations_before = registration_count(&coordinator).await;
    let room_id = RoomId::new_v4();

    manager.assign_client_to_room(&player, room_id).await;

    let after = connection_snapshot(&manager, &player);
    assert_eq!(after.room_id, Some(room_id));
    assert_eq!(
        after.game_data_epoch,
        previous.game_data_epoch.saturating_add(1),
        "a successful assignment keeps the advanced epoch"
    );
    assert_eq!(after.game_data_seq, 0, "a new membership restarts seq");
    assert_ne!(
        after.membership_generation, previous.membership_generation,
        "a successful assignment keeps the fresh membership generation"
    );
    assert!(
        !after.sender.same_channel(&previous.sender),
        "a successful assignment keeps the advanced sender generation"
    );
    assert_eq!(
        after.pending_room_assignment, None,
        "a successful assignment clears the pending marker"
    );
    assert_eq!(manager.assigned_room_candidates(), vec![(room_id, player)]);
    assert_eq!(
        coordinator.registrations.lock().await.last(),
        Some(&(player, Some(room_id))),
        "a successful assignment keeps the new route"
    );
    assert_eq!(
        registration_count(&coordinator).await,
        registrations_before + 1,
        "a successful assignment must not run compensation"
    );
    assert_eq!(
        manager.next_relay_stamp_in_room(&player, &room_id),
        Some(RelayStamp {
            seq: 1,
            epoch: 1,
            sender_index: 0
        }),
        "a successful assignment allows relay stamps"
    );
}

#[tokio::test]
async fn test_coordinator_uses_unknown_routing_default() {
    let coordinator = TestCoordinator::default();

    assert_eq!(
        coordinator
            .routed_player_ids(&RoomId::new_v4())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn register_client_enforces_ip_limits_and_releases_on_remove() {
    let manager = make_manager(1);
    let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();

    let (tx1, _rx1) = channel();
    let first_id = manager
        .register_client(tx1, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("first registration succeeds");

    let (tx2, _rx2) = channel();
    let err = manager
        .register_client(tx2, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect_err("second client hits per-IP limit");
    match err {
        RegisterClientError::IpLimitExceeded { current, limit } => {
            assert_eq!(current, 1);
            assert_eq!(limit, 1);
        }
        RegisterClientError::CapacityExceeded { .. } => {
            panic!("per-IP refusal must win when both caps bind at one IP")
        }
        RegisterClientError::ServerDraining => {
            panic!("connection manager does not own shutdown drain admission")
        }
        RegisterClientError::AdmissionFailed => panic!("ordinary coordinator must admit"),
    }

    manager.remove_client(&first_id);

    let (tx3, _rx3) = channel();
    manager
        .register_client(tx3, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registrations resume after slot release");
}

/// Issue #502 item 2: the server-wide ceiling refuses admission no matter
/// how many distinct source IPs are involved (per-IP caps alone are
/// multiplied by IP count), and releases the slot at unregistration so
/// admission resumes. Also pins the slot conservation invariant: exactly
/// `limit` admissions are possible again after every live entry is removed.
#[tokio::test]
async fn global_connection_ceiling_refuses_across_ips_and_releases_on_remove() {
    let manager = make_limited_manager(2, 8);
    let addrs: Vec<SocketAddr> = ["127.0.0.1:6001", "198.51.100.1:6002", "198.51.100.2:6003"]
        .iter()
        .map(|raw| raw.parse().unwrap())
        .collect();

    let mut ids = Vec::new();
    for (i, addr) in addrs.iter().take(2).enumerate() {
        let (tx, _rx) = channel();
        ids.push(
            manager
                .register_client(tx, ConnectionCloseSignal::detached(), *addr, Uuid::new_v4())
                .await
                .unwrap_or_else(|err| {
                    panic!("registration {i} under the global ceiling must succeed: {err:?}")
                }),
        );
    }

    let (tx3, _rx3) = channel();
    match manager
        .register_client(
            tx3,
            ConnectionCloseSignal::detached(),
            addrs[2],
            Uuid::new_v4(),
        )
        .await
    {
        Err(RegisterClientError::CapacityExceeded { current, limit }) => {
            assert_eq!((current, limit), (2, 2));
        }
        other => panic!("expected CapacityExceeded, got {other:?}"),
    }

    manager.remove_client(&ids[0]);

    let (tx4, _rx4) = channel();
    let fourth_id = manager
        .register_client(
            tx4,
            ConnectionCloseSignal::detached(),
            addrs[2],
            Uuid::new_v4(),
        )
        .await
        .expect("registration resumes after a global slot is released");

    // Slot conservation: draining every entry frees the full ceiling.
    manager.remove_client(&ids[1]);
    manager.remove_client(&fourth_id);
    for i in 0..2 {
        let (tx, _rx) = channel();
        manager
            .register_client(
                tx,
                ConnectionCloseSignal::detached(),
                addrs[2],
                Uuid::new_v4(),
            )
            .await
            .unwrap_or_else(|err| {
                panic!("re-admission {i} after full drain must succeed: {err:?}")
            });
    }
}

/// When both caps bind at once, the per-IP refusal wins (the connection
/// manager checks the per-IP budget first), keeping the pre-existing
/// error precedence stable.
#[tokio::test]
async fn per_ip_refusal_wins_when_both_caps_bind() {
    let manager = make_limited_manager(1, 1);
    let addr: SocketAddr = "127.0.0.1:6004".parse().unwrap();
    let (tx1, _rx1) = channel();
    manager
        .register_client(tx1, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("first registration succeeds");

    let (tx2, _rx2) = channel();
    let err = manager
        .register_client(tx2, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect_err("second registration hits both caps");
    assert!(
        matches!(err, RegisterClientError::IpLimitExceeded { .. }),
        "per-IP refusal must take precedence, got {err:?}"
    );
}

/// The test-only registration path bypasses admission (like its per-IP
/// sibling) but still counts through the global counter so that
/// unregistration releases stay balanced: mixed live entries must not
/// wedge the counter above the ceiling or below zero.
#[tokio::test]
async fn test_only_registrations_count_but_bypass_the_global_ceiling() {
    let manager = make_limited_manager(1, 8);
    let addr: SocketAddr = "127.0.0.1:6005".parse().unwrap();

    let (tx1, _rx1) = channel();
    let production_id = manager
        .register_client(tx1, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("production registration consumes the one slot");

    let (tx2, _rx2) = channel();
    let test_id = Uuid::new_v4();
    manager.connect_test_client(test_id, tx2, addr).await;

    manager.remove_client(&production_id);
    manager.remove_client(&test_id);

    let (tx3, _rx3) = channel();
    manager
        .register_client(tx3, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("counter must be fully released after mixed entries drain");
}

/// A same-id test registration replaces the prior entry; the displaced
/// entry's slots (per-IP AND global) are released in place so the
/// counters stay paired with live entries. The replacement arrives from
/// a different address with a per-IP ceiling of 1, so the per-IP release
/// is observed directly: without it, the displaced address's count would
/// stay at 1 and refuse further registrations from that address.
#[tokio::test]
async fn same_id_test_replacement_releases_the_displaced_slots() {
    let manager = make_limited_manager(8, 1);
    let displaced_addr: SocketAddr = "127.0.0.1:6006".parse().unwrap();
    let replacement_addr: SocketAddr = "198.51.100.9:6007".parse().unwrap();
    let reused_id = Uuid::new_v4();

    let (tx1, _rx1) = channel();
    manager
        .connect_test_client(reused_id, tx1, displaced_addr)
        .await;
    let (tx2, _rx2) = channel();
    manager
        .connect_test_client(reused_id, tx2, replacement_addr)
        .await;

    manager.remove_client(&reused_id);

    for (label, addr) in [
        ("displaced", displaced_addr),
        ("replacement", replacement_addr),
    ] {
        let (tx, _rx) = channel();
        manager
            .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
            .await
            .unwrap_or_else(|err| {
                panic!("the {label} address must be fully released after the stomp: {err:?}")
            });
    }
}

#[tokio::test]
async fn remove_client_for_unregistration_uses_drain_predicate_at_close_request() {
    let manager = make_manager(1);
    let addr: SocketAddr = "127.0.0.1:5001".parse().unwrap();
    let (tx, _rx) = channel();
    let (close, listener) = ConnectionCloseSignal::channel();
    let player_id = manager
        .register_client(tx, close, addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    let (_connection, reason) = manager
        .remove_client_for_unregistration(&player_id, || true)
        .expect("client should be removed");

    assert_eq!(reason, crate::coordination::CloseReason::Shutdown);
    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::Shutdown),
        "removal must request shutdown when the final drain predicate is true"
    );
}

#[tokio::test]
async fn generic_removal_cannot_discard_a_room_members_terminal_tail() {
    let manager = make_manager(1);
    let addr: SocketAddr = "127.0.0.1:5002".parse().unwrap();
    let room_id = RoomId::from_u128(0x660B_70BA_DA11_4CE1_8168_DA1A_D311_00A0);
    let (tx, _rx) = channel();
    let player_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    manager.assign_client_to_room(&player_id, room_id).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_id),
        Some(RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        })
    );

    assert!(
        manager
            .remove_client_for_unregistration(&player_id, || false)
            .is_none(),
        "generic teardown must leave a room-bound connection intact"
    );
    assert!(manager.has_client(&player_id));
    let (_, terminal_tail) = manager
        .clear_room_assignment_with_tail(&player_id, &room_id)
        .expect("terminal unroute retains the connection and tail");
    assert_eq!(
        terminal_tail,
        RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        }
    );
    assert!(
        manager
            .remove_client_for_unregistration(&player_id, || false)
            .is_some(),
        "connection removal becomes valid after terminal capture"
    );
}

/// #2049: each incarnation in a room takes the next sender index. A leave, a
/// rejoin and a reconnect never reuse one. Only the current incarnation
/// resolves as an addressed target, and a stamp from an old incarnation keeps
/// its own index.
#[tokio::test]
async fn sender_indexes_are_never_reused_and_only_the_current_one_resolves() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(20);
    let other_room = RoomId::from_u128(21);
    let (a, b) = (PlayerId::from_u128(1), PlayerId::from_u128(2));
    let mut receivers = Vec::new();
    for (player, addr) in [(a, "127.0.0.1:5101"), (b, "127.0.0.1:5102")] {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, addr.parse().unwrap())
            .await;
    }
    manager.assign_client_to_room(&a, room).await;
    manager.assign_client_to_room(&b, room).await;
    let index = |player: &PlayerId, room: &RoomId| {
        manager
            .next_relay_stamp_in_room(player, room)
            .expect("seated sender stamps")
            .sender_index
    };
    assert_eq!((index(&a, &room), index(&b, &room)), (0, 1));
    assert_eq!(manager.sender_index_owner(&room, 0), Some(a));
    assert_eq!(manager.sender_index_owner(&room, 1), Some(b));
    assert_eq!(manager.sender_index_owner(&room, 2), None, "unknown index");

    // A leave retires the index; a rejoin takes the next one.
    assert!(manager.clear_room_assignment(&a).is_some());
    assert_eq!(manager.sender_index_owner(&room, 0), None);
    manager.assign_client_to_room(&a, room).await;
    let old_tail = manager
        .next_relay_stamp_in_room(&a, &room)
        .expect("rejoined sender stamps");
    assert_eq!(old_tail.sender_index, 2);
    assert_eq!(manager.sender_index_owner(&room, 0), None, "never again");
    assert_eq!(manager.sender_index_owner(&room, 2), Some(a));

    // Each room has its own counter. Moving away retires the old index.
    manager.assign_client_to_room(&b, other_room).await;
    assert_eq!(index(&b, &other_room), 0);
    assert_eq!(manager.sender_index_owner(&room, 1), None);

    // A reconnect is a new incarnation with a new index. The old tail keeps
    // its index, which no longer resolves.
    assert!(manager.remove_client(&a).is_some());
    let (sender, receiver) = channel();
    receivers.push(receiver);
    let transient = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5103".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("transient registration");
    manager.reassign_connection(&transient, &a, room, old_tail.epoch.wrapping_add(1));
    assert_eq!(index(&a, &room), 3);
    assert_eq!(old_tail.sender_index, 2);
    assert_eq!(manager.sender_index_owner(&room, 2), None);
    assert_eq!(manager.sender_index_owner(&room, 3), Some(a));

    // The maintenance sweep forgets a removed room's counter.
    let mut rooms = manager.sender_index_room_ids();
    rooms.sort();
    assert_eq!(rooms, vec![room, other_room]);
    assert!(manager.forget_room_sender_indexes(&room));
    assert!(!manager.forget_room_sender_indexes(&room));
    assert_eq!(manager.sender_index_owner(&room, 3), None);
}

/// A reconnect cycle retires the old incarnation's index before the new one
/// is taken: the target must be free, and only an unrouted connection can be
/// removed. Repeated reconnects keep one owner entry per member.
#[tokio::test]
async fn reconnect_cycles_keep_one_owner_entry_per_member() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(40);
    let (a, b) = (PlayerId::from_u128(1), PlayerId::from_u128(2));
    let mut receivers = Vec::new();
    for (player, addr) in [(a, "127.0.0.1:5301"), (b, "127.0.0.1:5302")] {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, addr.parse().unwrap())
            .await;
        manager.assign_client_to_room(&player, room).await;
    }
    for cycle in 0..3u16 {
        let tail = manager
            .clear_room_assignment_with_tail(&b, &room)
            .expect("member leaves")
            .1;
        assert!(manager
            .remove_client_for_unregistration(&b, || false)
            .is_some());
        let (sender, receiver) = channel();
        receivers.push(receiver);
        let transient = manager
            .register_client(
                sender,
                ConnectionCloseSignal::detached(),
                format!("127.0.0.1:{}", 5310 + cycle).parse().unwrap(),
                Uuid::new_v4(),
            )
            .await
            .expect("transient registration");
        manager.reassign_connection(&transient, &b, room, tail.epoch.wrapping_add(1));
        assert_eq!(
            manager.sender_index_owner_count(&room),
            2,
            "cycle {cycle}: one owner entry per member"
        );
    }
}

/// A prepared move keeps the old generation's member index for its queued
/// frames, and a rollback forgets the move's index (#2057). With one shared
/// slot, the move's index hid the old one, so the writer withheld a queued
/// stream frame from a recipient that kept its index after the rollback.
#[tokio::test]
async fn a_prepared_move_keeps_the_queued_generations_member_index() {
    let manager = make_manager(8);
    let (room, other_room) = (RoomId::from_u128(52), RoomId::from_u128(53));
    let (sender, receiver) = crate::coordination::outbound_queue::channel(4, 4);
    let a = manager
        .register_classified_client(
            DeliverySender::classified(sender),
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5403".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("classified registration succeeds");
    // Registration is generation 0; the join opens generation 1.
    manager.assign_client_to_room(&a, room).await;
    assert_eq!(manager.current_member_index(&a), Some((room, 0)));
    assert_eq!(receiver.member_index(1), Some(0));

    let (_, _, prepared) = manager
        .prepare_client_to_room_with_rollback(&a, other_room)
        .expect("prepared move");
    assert_eq!(receiver.member_index(2), Some(0), "the move's index");
    assert_eq!(
        receiver.member_index(1),
        Some(0),
        "generation 1's queued frames keep their index"
    );

    assert!(manager.restore_uncommitted_room_assignment(&a, prepared));
    assert_eq!(manager.current_member_index(&a), Some((room, 0)));
    assert_eq!(receiver.member_index(1), Some(0));
    assert_eq!(receiver.member_index(2), None, "the undone move");
}

/// Every rollback path retires the index it abandons and keeps the restored
/// incarnation's owner entry.
#[tokio::test]
async fn rollbacks_retire_the_abandoned_sender_index() {
    let manager = make_manager(8);
    let (room, other_room) = (RoomId::from_u128(50), RoomId::from_u128(51));
    let a = PlayerId::from_u128(1);
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(a, sender, "127.0.0.1:5401".parse().unwrap())
        .await;

    // A fresh join whose baseline never commits.
    let (_, stamp) = manager.prepare_client_to_room(&a, room).expect("prepared");
    assert!(manager
        .rollback_prepared_room_assignment(&a, room, stamp.epoch)
        .is_some());
    assert_eq!(
        manager.sender_index_owner_count(&room),
        0,
        "rolled-back join"
    );

    // A published assignment that is undone keeps the restored owner.
    manager.assign_client_to_room(&a, room).await;
    let restored_index = manager
        .current_relay_stamp_in_room(&a, &room)
        .expect("seated")
        .sender_index;
    let (_, _, prepared) = manager
        .prepare_client_to_room_with_rollback(&a, other_room)
        .expect("prepared move");
    assert!(manager.restore_uncommitted_room_assignment(&a, prepared));
    assert_eq!(
        manager.sender_index_owner_count(&other_room),
        0,
        "undone move"
    );
    assert_eq!(manager.sender_index_owner(&room, restored_index), Some(a));

    // An undone reconnect swap.
    let tail = manager
        .clear_room_assignment_with_tail(&a, &room)
        .expect("leaves")
        .1;
    assert!(manager
        .remove_client_for_unregistration(&a, || false)
        .is_some());
    let (sender, _transient_receiver) = channel();
    let transient = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5402".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("transient registration");
    manager.reassign_connection(&transient, &a, room, tail.epoch.wrapping_add(1));
    assert_eq!(manager.sender_index_owner_count(&room), 1);
    assert!(manager
        .restore_reassigned_connection(&transient, &a)
        .is_some());
    assert_eq!(
        manager.sender_index_owner_count(&room),
        0,
        "undone reconnect"
    );
}

/// A connection is on the core of its room after every change of its room, also
/// after an undone one, and counts for no room when it has none (#2128).
#[cfg(all(feature = "core-runtimes", unix))]
#[tokio::test]
async fn every_change_of_the_room_also_changes_the_core() {
    use crate::websocket::{ConnectionHome, CoreRuntimes};

    let manager = make_manager(16);
    let here = tokio::runtime::Handle::current();
    let runtimes = CoreRuntimes::new(here.clone(), [here.clone(), here], 3.try_into().unwrap());
    let (first, second) = (runtimes.core(0).unwrap(), runtimes.core(1).unwrap());
    let mut receivers = Vec::new();
    let mut connect = |player: PlayerId| {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        let address = format!("127.0.0.1:{}", 5500 + receivers.len());
        let (manager, runtimes) = (Arc::clone(&manager), Arc::clone(&runtimes));
        async move {
            manager
                .connect_test_client(player, sender, address.parse().unwrap())
                .await;
            let home = ConnectionHome::new(runtimes, first);
            let lifecycle = manager.client_lifecycle(&player).expect("connected");
            lifecycle.set_home(Arc::clone(&home));
            home
        }
    };
    // Three players hold each room, so each room has a core, and not the same.
    let (room, other_room) = (RoomId::from_u128(90), RoomId::from_u128(91));
    for (first_player, room, core) in [(10, room, first), (20, other_room, second)] {
        let mut homes = Vec::new();
        for player in (first_player..).take(3).map(PlayerId::from_u128) {
            homes.push(connect(player).await);
            manager.assign_client_to_room(&player, room).await;
        }
        for home in homes {
            assert_eq!((home.core(), home.room_core()), (core, Some(core)));
        }
    }
    let loads = || [first, second].map(|core| runtimes.relay_load(core).unwrap());
    assert_eq!(loads(), [45, 45]);

    let a = PlayerId::from_u128(1);
    let home = connect(a).await;
    let (_, stamp) = manager
        .prepare_client_to_room(&a, other_room)
        .expect("prepared");
    assert_eq!((home.core(), home.room_core()), (second, Some(second)));
    assert_eq!(loads(), [45, 64]);
    assert!(manager
        .rollback_prepared_room_assignment(&a, other_room, stamp.epoch)
        .is_some());
    assert_eq!(home.room_core(), None, "an undone join");
    assert_eq!(loads(), [45, 45]);

    manager.assign_client_to_room(&a, room).await;
    assert_eq!((home.core(), home.room_core()), (first, Some(first)));
    let (_, _, prepared) = manager
        .prepare_client_to_room_with_rollback(&a, other_room)
        .expect("prepared move");
    assert_eq!((home.core(), home.room_core()), (second, Some(second)));
    assert!(manager.restore_uncommitted_room_assignment(&a, prepared));
    assert_eq!((home.core(), home.room_core()), (first, Some(first)));
    assert_eq!(loads(), [64, 45]);

    let tail = manager
        .clear_room_assignment_with_tail(&a, &room)
        .expect("leaves")
        .1;
    assert_eq!(home.room_core(), None, "a left room");
    assert_eq!(loads(), [45, 45]);

    // The player returns on another socket, and then the server undoes that.
    assert!(manager
        .remove_client_for_unregistration(&a, || false)
        .is_some());
    let transient = PlayerId::from_u128(2);
    let home = connect(transient).await;
    let epoch = tail.epoch.wrapping_add(1);
    manager.reassign_connection(&transient, &a, other_room, epoch);
    assert_eq!((home.core(), home.room_core()), (second, Some(second)));
    assert!(manager
        .restore_reassigned_connection(&transient, &a)
        .is_some());
    assert_eq!(home.room_core(), None, "an undone reconnect");

    // A spectator has no seat. The end of its generation ends the role.
    let watcher = PlayerId::from_u128(3);
    let home = connect(watcher).await;
    manager.follow_spectated_room_core(&watcher, other_room);
    assert_eq!((home.core(), home.room_core()), (second, Some(second)));
    assert_eq!(loads(), [45, 60], "three seats, one spectator");
    manager.advance_delivery_generation(&watcher).await;
    assert_eq!(home.room_core(), None, "a spectator that left");
    manager.follow_spectated_room_core(&watcher, other_room);
    manager.rollback_delivery_generation(&watcher).await;
    assert_eq!(home.room_core(), None, "an undone spectator join");
    assert_eq!(loads(), [45, 45]);

    // A spectator can come to a room before its first seat here.
    let new_room = RoomId::from_u128(92);
    manager.follow_spectated_room_core(&watcher, new_room);
    assert_eq!(loads(), [45, 45], "too small for a core");
    let mut late_homes = Vec::new();
    for late in [4, 5].map(PlayerId::from_u128) {
        late_homes.push(connect(late).await);
        manager.assign_client_to_room(&late, new_room).await;
    }
    let core = home.core();
    assert!([first, second].contains(&core), "the new room has a core");
    for late_home in late_homes {
        assert_eq!(late_home.core(), core, "one core for the room");
    }
    drop(receivers);
}

/// A room assigns its last sender index, `u32::MAX`, once (#2049). After it,
/// the room refuses each new incarnation before any state changes: a join, a
/// published assignment and a reconnect. The refused reconnect keeps the
/// transient entry, so the caller can release the record for a retry.
#[tokio::test]
async fn the_last_sender_index_is_assigned_once() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(70);
    let (a, b) = (PlayerId::from_u128(1), PlayerId::from_u128(2));
    let mut receivers = Vec::new();
    for (player, addr) in [(a, "127.0.0.1:5601"), (b, "127.0.0.1:5602")] {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, addr.parse().unwrap())
            .await;
    }
    let state = |player: &PlayerId| {
        let client = manager.clients.get(player).expect("connected");
        (
            client.room_id,
            client.game_data_seq,
            client.game_data_epoch,
            client.game_data_sender_index,
            client.membership_generation,
            client.prior_membership_generation,
            client.pending_room_assignment,
        )
    };
    let exhausted = |manager: &ConnectionManager| {
        manager
            .sender_indexes
            .get(&room)
            .is_some_and(|indexes| indexes.next == u64::from(u32::MAX) + 1)
    };

    manager.set_next_sender_index_for_test(room, u64::from(u32::MAX));
    manager.assign_client_to_room(&a, room).await;
    assert_eq!(state(&a).3, u32::MAX, "the last index is assigned");
    assert_eq!(manager.sender_index_owner(&room, u32::MAX), Some(a));
    assert!(exhausted(&manager));

    let b_before = state(&b);
    assert_eq!(
        manager.prepare_client_to_room(&b, room).err(),
        Some(RoomPreparationRefusal::SenderIndexesExhausted)
    );
    assert!(manager
        .prepare_client_to_room_with_rollback(&b, room)
        .is_none());
    manager.assign_client_to_room(&b, room).await;
    assert_eq!(state(&b), b_before, "a refused join changes nothing");
    assert_eq!(manager.sender_index_owner(&room, u32::MAX), Some(a));
    assert_eq!(manager.sender_index_owner_count(&room), 1);
    assert!(exhausted(&manager), "the counter never moves back");

    let tail = manager
        .clear_room_assignment_with_tail(&a, &room)
        .expect("leaves")
        .1;
    assert!(manager
        .remove_client_for_unregistration(&a, || false)
        .is_some());
    let (sender, _transient_receiver) = channel();
    let transient = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5603".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("transient registration");
    let transient_before = state(&transient);
    assert!(matches!(
        manager.reassign_connection(&transient, &a, room, tail.epoch.wrapping_add(1)),
        ReassignmentOutcome::RefusedSenderIndexesExhausted
    ));
    assert_eq!(
        state(&transient),
        transient_before,
        "the transient entry stays for a retry"
    );
    assert!(!manager.has_client(&a));
    assert_eq!(manager.sender_index_owner_count(&room), 0);
    assert!(exhausted(&manager));
}

/// A reconnect refusal after the index is taken retires the index, and the
/// index is never assigned again (#2049).
#[tokio::test]
async fn refused_reconnects_retire_the_index_they_took() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(80);
    let a = PlayerId::from_u128(1);
    let (sender, _transient_receiver) = channel();
    let transient = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5701".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("transient registration");

    assert!(matches!(
        manager.reassign_connection(&PlayerId::from_u128(9), &a, room, 1),
        ReassignmentOutcome::TransientConnectionMissing
    ));
    assert_eq!(manager.sender_index_owner_count(&room), 0, "missing socket");

    assert!(manager
        .close_signal_for(&transient)
        .expect("live transient")
        .request_close(crate::coordination::CloseReason::ActivityTimeout));
    assert!(matches!(
        manager.reassign_connection(&transient, &a, room, 1),
        ReassignmentOutcome::RefusedTransientClose(_)
    ));
    assert_eq!(manager.sender_index_owner_count(&room), 0, "closing socket");
    assert!(manager.has_client(&transient));

    let (sender, _receiver) = channel();
    let fresh = manager
        .register_client(
            sender,
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5702".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("fresh registration");
    assert!(matches!(
        manager.reassign_connection(&fresh, &a, room, 1),
        ReassignmentOutcome::Reassigned(_)
    ));
    assert_eq!(
        manager
            .current_relay_stamp_in_room(&a, &room)
            .expect("seated")
            .sender_index,
        2,
        "the refused attempts used indexes 0 and 1"
    );
}

/// The addressed seat check reads the connection twice. A target whose close
/// was requested passes the first read and must fail the second, whether the
/// sender names it by player id or by compact sender index (#2049).
#[tokio::test]
async fn a_closing_target_is_not_addressable() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(60);
    let target = PlayerId::from_u128(1);
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(target, sender, "127.0.0.1:5501".parse().unwrap())
        .await;
    manager.assign_client_to_room(&target, room).await;
    manager.set_protocol(
        &target,
        NegotiatedProtocol {
            version: 3,
            ..NegotiatedProtocol::default()
        },
    );
    manager.set_game_data_format(&target, GameDataEncoding::MessagePack);
    manager.set_addressed_binary(&target, true);
    let index = manager
        .current_relay_stamp_in_room(&target, &room)
        .expect("seated")
        .sender_index;
    let pack = GameDataEncoding::MessagePack;
    let generation = manager
        .addressed_target_generation(&target, &room, pack)
        .expect("an open seat is addressable");
    assert_eq!(
        manager.addressed_sender_index_target(&room, index, pack),
        Some((target, generation))
    );
    assert_eq!(
        manager.addressed_sender_index_target(&room, index.wrapping_add(1), pack),
        None,
        "an unknown index"
    );

    assert!(manager
        .close_signal_for(&target)
        .expect("live target")
        .request_close(crate::coordination::CloseReason::SlowConsumer));
    assert_eq!(
        manager.addressed_target_generation(&target, &room, pack),
        None
    );
    assert_eq!(
        manager.addressed_sender_index_target(&room, index, pack),
        None
    );
}

/// The resumed reconnect epoch is part of the reassignment itself: no
/// provisional value (the transient socket's epoch+1) may ever be visible
/// between reassignment and the caller's epoch resume.
#[tokio::test]
async fn reassign_connection_applies_the_resumed_epoch_immediately() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:5003".parse().unwrap();
    let (tx, _rx) = channel();
    let transient_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    let restored_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();

    manager.reassign_connection(&transient_id, &restored_id, room_id, 7);

    // The very first metadata read through the room-scoped projection API
    // already observes the final incarnation.
    assert_eq!(
        manager.current_relay_stamp_in_room(&restored_id, &room_id),
        Some(RelayStamp {
            epoch: 7,
            seq: 0,
            sender_index: 0
        }),
        "reassignment must publish the resumed epoch atomically"
    );
    // And the next allocated stamp continues that incarnation.
    assert_eq!(
        manager.next_relay_stamp_in_room(&restored_id, &room_id),
        Some(RelayStamp {
            epoch: 7,
            seq: 1,
            sender_index: 0
        }),
    );
}

/// A failed reconnect rollback restores the transient socket's prior epoch,
/// so its next join advances instead of reusing an earlier incarnation (#2172).
#[tokio::test]
async fn restore_reassigned_connection_restores_the_transient_epoch() {
    let manager = make_manager(4);
    let transient_id = PlayerId::from_u128(1);
    let restored_id = PlayerId::from_u128(2);
    let room_id = RoomId::from_u128(21);
    let (tx, _rx) = channel();
    manager
        .connect_test_client(transient_id, tx, "127.0.0.1:5005".parse().unwrap())
        .await;

    manager.assign_client_to_room(&transient_id, room_id).await;
    let prior_epoch = manager
        .game_data_epoch(&transient_id)
        .expect("connected transient");
    assert_eq!(prior_epoch, 1);
    assert!(manager.clear_room_assignment(&transient_id).is_some());
    assert_eq!(
        manager.game_data_epoch(&transient_id),
        Some(prior_epoch),
        "leaving keeps the epoch"
    );

    assert!(matches!(
        manager.reassign_connection(
            &transient_id,
            &restored_id,
            room_id,
            prior_epoch.saturating_add(1),
        ),
        ReassignmentOutcome::Reassigned(_)
    ));
    assert!(manager
        .restore_reassigned_connection(&transient_id, &restored_id)
        .is_some());

    assert_eq!(
        manager.game_data_epoch(&transient_id),
        Some(prior_epoch),
        "the rollback must restore the transient socket's prior epoch"
    );
    manager.assign_client_to_room(&transient_id, room_id).await;
    assert_eq!(
        manager.game_data_epoch(&transient_id),
        Some(prior_epoch + 1),
        "the next join must not reuse the prior epoch"
    );
}

/// The scrape walks live connections only: a legacy sender contributes
/// nothing, an empty classified queue reads as depth zero with no age,
/// and a resident item shows both its depth and an age measured against
/// the scrape instant. This is the runner's queue_depth/queue_age sample
/// source.
#[tokio::test]
async fn outbound_queue_sample_walks_live_classified_queues_only() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator::default());
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        metrics,
        coordinator,
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let addr: SocketAddr = "127.0.0.1:5045".parse().unwrap();
    let (legacy_tx, _legacy_rx) = tokio::sync::mpsc::channel::<Arc<ServerMessage>>(4);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    manager
        .register_client(legacy_tx, close_signal.clone(), addr, Uuid::new_v4())
        .await
        .expect("legacy registration succeeds");

    // A legacy-only population reads as an empty sample.
    let sample = manager.outbound_queue_sample();
    assert_eq!(
        sample.total_depth, 0,
        "legacy senders carry no inspectable queue"
    );
    assert_eq!(sample.oldest_enqueued_at, None);
    assert_eq!(sample.oldest_age_millis(tokio::time::Instant::now()), 0);

    let (classified_tx, _classified_rx) = crate::coordination::outbound_queue::channel(4, 4);
    manager
        .register_classified_client(
            DeliverySender::classified(classified_tx.clone()),
            close_signal,
            addr,
            Uuid::new_v4(),
        )
        .await
        .expect("classified registration succeeds");

    // An empty classified queue still reads as empty.
    let sample = manager.outbound_queue_sample();
    assert_eq!(sample.total_depth, 0);
    assert_eq!(sample.oldest_enqueued_at, None);

    // A resident item shows depth and an age that the scrape instant
    // measures (one queued item, then a second one: the OLDEST stamps
    // the age).
    let from_player = PlayerId::new_v4();
    let room_id = RoomId::new_v4();
    let data = |seq: u64| {
        crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player,
                data: serde_json::json!({ "seq": seq }),
                seq: Some(seq),
                epoch: Some(1),
                class: Some(crate::protocol::DeliveryClass::Reliable),
                key: None,
                sender_index: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                class: crate::protocol::DeliveryClass::Reliable,
                key: None,
                from_player,
                room_id,
                epoch: 1,
                seq,
            },
        )
    };
    let sender = classified_tx.clone();
    sender
        .try_enqueue_data(data(1))
        .expect("first enqueue fits");
    let (_, first_enqueued_at) = sender.depth_and_oldest();
    let first_enqueued_at = first_enqueued_at.expect("item is resident");
    sender
        .try_enqueue_data(data(2))
        .expect("second enqueue fits");

    let sample = manager.outbound_queue_sample();
    assert_eq!(sample.total_depth, 2, "both resident items are counted");
    assert_eq!(
        sample.oldest_enqueued_at,
        Some(first_enqueued_at),
        "the age stamps the oldest resident item, not the newest"
    );

    // Scrape 250ms later: the age measures exactly the enqueue-to-scrape
    // span, floored at whole milliseconds.
    let age = sample.oldest_age_millis(first_enqueued_at + std::time::Duration::from_millis(250));
    assert_eq!(
        age, 250,
        "age is measured against the passed scrape instant"
    );
}

/// The error-reply budget belongs to the physical socket (issue #518), so
/// a reconnect identity swap must carry its charged state instead of
/// re-arming a fresh budget that a same-socket refuser could multiply.
#[tokio::test]
async fn reassign_connection_carries_the_charged_error_reply_gate() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator::default());
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        metrics,
        coordinator,
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let addr: SocketAddr = "127.0.0.1:5044".parse().unwrap();
    let (tx, _rx) = channel();
    let (close_signal, close_listener) = ConnectionCloseSignal::channel();
    let transient_id = manager
        .register_client(tx, close_signal, addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    // Spend one slot on the transient identity (an exhausted budget would
    // pin a transient close and the swap would rightly refuse).
    assert!(manager.charge_error_reply(&transient_id).await);

    let restored_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();
    assert!(matches!(
        manager.reassign_connection(&transient_id, &restored_id, room_id, 1),
        ReassignmentOutcome::Reassigned(_)
    ));

    // The charged state followed the socket: only one further reply fits,
    // and the next one exhausts. A re-armed fresh gate would pass both.
    assert!(
        manager.charge_error_reply(&restored_id).await,
        "the restored identity resumes the carried budget"
    );
    assert!(
        !manager.charge_error_reply(&restored_id).await,
        "the identity swap must not re-arm the exhausted budget"
    );
    assert_eq!(
        close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited),
        "the exhaustion close must be pinned through the swap"
    );
}

/// Mirror of the swap-carry pin for the rollback arm: undoing a reconnect
/// identity swap must hand the charged gate back to the transient
/// identity instead of dropping or re-arming it, so the WebSocket task
/// that keeps using `current_player_id` still answers for the socket's
/// spent budget.
#[tokio::test]
async fn restore_reassigned_connection_carries_the_charged_error_reply_gate_back() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator::default());
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        metrics.clone(),
        coordinator,
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let addr: SocketAddr = "127.0.0.1:5045".parse().unwrap();
    let (tx, _rx) = channel();
    let (close_signal, close_listener) = ConnectionCloseSignal::channel();
    let transient_id = manager
        .register_client(tx, close_signal, addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    // Spend one slot on the transient identity.
    assert!(manager.charge_error_reply(&transient_id).await);

    let restored_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();
    assert!(matches!(
        manager.reassign_connection(&transient_id, &restored_id, room_id, 1),
        ReassignmentOutcome::Reassigned(_)
    ));
    assert!(
        manager
            .restore_reassigned_connection(&transient_id, &restored_id)
            .is_some(),
        "the rollback arm restores the transient identity"
    );

    // The charged state followed the socket back: one reply still fits,
    // and the next one exhausts. A dropped or re-armed gate passes both.
    assert!(
        manager.charge_error_reply(&transient_id).await,
        "the transient identity resumes the carried budget"
    );
    assert!(
        !manager.charge_error_reply(&transient_id).await,
        "the rollback must not re-arm the exhausted budget"
    );
    assert_eq!(
        close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited),
        "the exhaustion close must be pinned through the rollback"
    );
    assert_eq!(
        metrics
            .rate_limit_inbound_error_reply_rejections
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the exhaustion metric fires exactly once"
    );
}

/// Close-code attribution under a budget exhaustion that races a
/// competing close: the first pinned reason owns the close frame
/// (`Shutdown` aside), while the exhaustion side effects — rejection
/// metric, farewell, close request — fire exactly once regardless of
/// which order the two conditions land in. A kicked player and a flooder
/// share the same socket, so both orders are real interleavings.
#[tokio::test]
async fn error_reply_exhaustion_arbitrates_with_a_pinned_close_first_reason_wins() {
    for (exhaust_first, expected) in [
        (true, crate::coordination::CloseReason::InboundRateLimited),
        (false, crate::coordination::CloseReason::Kicked),
    ] {
        let metrics = Arc::new(ServerMetrics::new());
        let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator::default());
        let manager = Arc::new(ConnectionManager::new(
            usize::MAX,
            4,
            metrics.clone(),
            coordinator,
            false,
            (1, tokio::time::Duration::from_secs(60)),
        ));
        let addr: SocketAddr = "127.0.0.1:5046".parse().unwrap();
        let (tx, _rx) = channel();
        let (close_signal, close_listener) = ConnectionCloseSignal::channel();
        let player_id = manager
            .register_client(tx, close_signal.clone(), addr, Uuid::new_v4())
            .await
            .expect("registration succeeds");

        if exhaust_first {
            // The budget spends first: the close request inside
            // `charge_error_reply` pins 4006, and the competing kick
            // cannot overwrite it (its request reports not-set).
            assert!(manager.charge_error_reply(&player_id).await);
            assert!(!manager.charge_error_reply(&player_id).await);
            assert!(!close_signal.request_close(crate::coordination::CloseReason::Kicked));
        } else {
            // The kick pins 4007 first: the exhaustion that follows still
            // fires its metric + farewell + close request, but the close
            // frame keeps the kick's reason.
            assert!(close_signal.request_close(crate::coordination::CloseReason::Kicked));
            assert!(manager.charge_error_reply(&player_id).await);
            assert!(!manager.charge_error_reply(&player_id).await);
        }

        assert_eq!(
            close_listener.requested_reason(),
            Some(expected),
            "the first pinned close reason must win the frame"
        );
        // One-shot: further charges in the same spent window must not
        // re-fire the metric or flip the pinned reason.
        assert!(!manager.charge_error_reply(&player_id).await);
        assert_eq!(
            close_listener.requested_reason(),
            Some(expected),
            "repeat exhaustions must not overwrite the pinned close"
        );
        assert_eq!(
            metrics
                .rate_limit_inbound_error_reply_rejections
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the exhaustion metric fires exactly once per window in both orders"
        );
    }
}

/// A reconnect identity swap landing inside `charge_error_reply`'s
/// farewell await must not skip the `4006` close (#697): the close request
/// pins the captured per-socket signal, not a fresh map lookup under the
/// transient key. The one-shot `report_exhaustion` never retries a skipped
/// pin, so a key-lookup pin would leave the exhausted socket open until
/// the window rolls over and exhausts again.
#[tokio::test]
async fn error_reply_exhaustion_pins_the_close_through_a_rekey_inside_the_farewell_await() {
    let metrics = Arc::new(ServerMetrics::new());
    let (gate, mut farewell_entered, farewell_release) = FarewellGate::channel();
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(TestCoordinator {
        farewell_gate: Some(Arc::new(gate)),
        ..TestCoordinator::default()
    });
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        metrics.clone(),
        coordinator,
        false,
        (1, tokio::time::Duration::from_secs(60)),
    ));
    let addr: SocketAddr = "127.0.0.1:5048".parse().unwrap();
    let (tx, _rx) = channel();
    let (close_signal, close_listener) = ConnectionCloseSignal::channel();
    let transient_id = manager
        .register_client(tx, close_signal, addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    // Spend the window's single reply so the next charge is the
    // exhaustion whose side effects include the farewell await.
    assert!(manager.charge_error_reply(&transient_id).await);

    // Exhaust inside a spawned task so the test can interleave the rekey
    // while the farewell await is parked.
    let exhaustion = tokio::spawn({
        let manager = Arc::clone(&manager);
        async move { manager.charge_error_reply(&transient_id).await }
    });
    farewell_entered.recv().await.expect("farewell is reached");

    // Land the swap inside that await: the entry moves from the transient
    // key to the restored key, carrying the same physical-socket signal.
    let restored_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();
    assert!(matches!(
        manager.reassign_connection(&transient_id, &restored_id, room_id, 1),
        ReassignmentOutcome::Reassigned(_)
    ));

    let _ = farewell_release.send(());
    assert!(
        !exhaustion.await.expect("exhaustion task completes"),
        "the exhausting charge must still refuse the reply"
    );
    assert_eq!(
        close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited),
        "the 4006 close must pin the restored connection through the swap"
    );

    // One-shot accounting is unchanged: a later exhausted charge under the
    // restored identity neither re-fires the metric nor flips the pin.
    assert!(
        !manager.charge_error_reply(&restored_id).await,
        "the restored identity resumes the exhausted budget"
    );
    assert_eq!(
        close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::InboundRateLimited),
        "repeat exhaustions must not overwrite the pinned close"
    );
    assert_eq!(
        metrics
            .rate_limit_inbound_error_reply_rejections
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the exhaustion metric fires exactly once"
    );
}

/// A stale terminal unroute for a room the player no longer (or never did)
/// belongs to must be refused untouched — publishing the current
/// assignment's live stamp as a foreign room's terminal watermark would
/// fabricate a phantom `PlayerLeft` tail and sever live membership.
#[tokio::test]
async fn clear_room_assignment_with_tail_refuses_a_foreign_room() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:5004".parse().unwrap();
    let (tx, _rx) = channel();
    let player_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    let room_a = RoomId::new_v4();
    let room_b = RoomId::new_v4();
    manager.assign_client_to_room(&player_id, room_a).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_a),
        Some(RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        })
    );

    // Wrong-room capture: refused, nothing consumed or cleared.
    assert!(
        manager
            .clear_room_assignment_with_tail(&player_id, &room_b)
            .is_none(),
        "a foreign expected_room must not capture a tail"
    );
    assert_eq!(
        manager.current_relay_stamp_in_room(&player_id, &room_a),
        Some(RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        }),
        "membership and stamp stream stay intact after the refusal"
    );

    // Correct-room capture still works exactly as before.
    let (_, tail) = manager
        .clear_room_assignment_with_tail(&player_id, &room_a)
        .expect("matching expected_room captures the terminal tail");
    assert_eq!(
        tail,
        RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        }
    );
}

/// GAP-3 regression: a 16-player session behind a single NAT must be
/// admissible at the DEFAULT per-IP cap. Before A3 the default was 10, so
/// the 11th same-IP client was refused. Builds a manager at the real
/// `default_max_connections_per_ip()` and registers 16 clients from one IP.
#[tokio::test]
async fn default_ip_cap_admits_a_sixteen_player_nat() {
    let cap = crate::config::defaults::default_max_connections_per_ip();
    assert!(
        cap >= 16,
        "default per-IP cap ({cap}) must admit a 16-player NAT session"
    );

    let manager = make_manager(cap);
    let mut ids = Vec::new();
    for i in 0..16u16 {
        let (tx, _rx) = channel();
        let addr: SocketAddr = format!("203.0.113.7:{}", 6000 + i).parse().unwrap();
        let id = manager
            .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
            .await
            .unwrap_or_else(|e| panic!("client {i} from one IP must be admitted: {e:?}"));
        ids.push(id);
    }
    assert_eq!(
        ids.len(),
        16,
        "all 16 same-IP clients admitted at default cap"
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeat_reservation_failure_preserves_newer_success_and_connection_identity() {
    let manager = make_manager(4);
    let player = Uuid::new_v4();
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(player, sender, "127.0.0.1:7103".parse().unwrap())
        .await;
    for threshold in [
        std::time::Duration::ZERO,
        std::time::Duration::from_secs(30),
    ] {
        let failed = manager
            .reserve_last_seen_update(&player, std::time::Duration::ZERO)
            .unwrap();
        tokio::time::advance(threshold).await;
        let newer = manager
            .reserve_last_seen_update(&player, threshold)
            .unwrap();
        newer.complete();
        drop(failed);
        assert!(manager
            .reserve_last_seen_update(&player, std::time::Duration::from_secs(30))
            .is_none());
    }
    let failed = manager
        .reserve_last_seen_update(&player, std::time::Duration::ZERO)
        .unwrap();
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(player, sender, "127.0.0.1:7103".parse().unwrap())
        .await;
    manager
        .reserve_last_seen_update(&player, std::time::Duration::ZERO)
        .unwrap()
        .complete();
    drop(failed);
    assert!(manager
        .reserve_last_seen_update(&player, std::time::Duration::from_secs(30))
        .is_none());
    let failed = manager
        .reserve_last_seen_update(&player, std::time::Duration::ZERO)
        .unwrap();
    drop(failed);
    assert!(manager
        .reserve_last_seen_update(&player, std::time::Duration::from_secs(30))
        .is_some());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_reservation_does_not_reuse_revisions_after_reconnect_rollback() {
    let manager = make_manager(4);
    let player = Uuid::new_v4();
    let (sender, _receiver) = channel();
    manager
        .connect_test_client(player, sender, "127.0.0.1:7104".parse().unwrap())
        .await;
    let interrupted = manager
        .reserve_last_seen_update(&player, std::time::Duration::ZERO)
        .unwrap();
    let restored = Uuid::new_v4();
    assert!(matches!(
        manager.reassign_connection(&player, &restored, Uuid::new_v4(), 2),
        ReassignmentOutcome::Reassigned(_)
    ));
    assert!(manager
        .restore_reassigned_connection(&player, &restored)
        .is_some());
    manager
        .reserve_last_seen_update(&player, std::time::Duration::ZERO)
        .unwrap()
        .complete();
    drop(interrupted);
    assert!(manager.reserve_last_seen_update(&player, std::time::Duration::from_secs(30)).is_none(),
        "an old refresh must not clear a completed refresh after the same socket returns to its original identity");
}

fn complete_last_seen_update(
    manager: &ConnectionManager,
    player_id: &PlayerId,
    threshold: std::time::Duration,
) -> bool {
    let Some(reservation) = manager.reserve_last_seen_update(player_id, threshold) else {
        return false;
    };
    reservation.complete();
    true
}

/// The heartbeat-update throttle (`reserve_last_seen_update`) is deterministic
/// under the paused-clock runtime: the first observation always updates, then
/// updates are suppressed until the threshold has *elapsed* on the runtime
/// clock. Driven purely by `tokio::time::advance(..)` — no wall-clock sleep,
/// so nothing can flake under load (this is the B4 payoff: the reaper /
/// throttle windows read `tokio::time::Instant`).
#[tokio::test(start_paused = true)]
async fn should_update_last_seen_throttles_until_threshold_elapses() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:7100".parse().unwrap();
    let (tx, _rx) = channel();
    let player_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    let threshold = std::time::Duration::from_secs(30);

    // First observation always updates (no prior timestamp recorded).
    assert!(
        complete_last_seen_update(&manager, &player_id, threshold),
        "first observation must update"
    );
    // Immediately after, the throttle suppresses another update.
    assert!(
        !complete_last_seen_update(&manager, &player_id, threshold),
        "an update within the throttle window must be suppressed"
    );

    // Just below the threshold: still suppressed (the boundary is `>=`).
    tokio::time::advance(threshold - std::time::Duration::from_millis(1)).await;
    assert!(
        !complete_last_seen_update(&manager, &player_id, threshold),
        "an update just under the threshold must stay suppressed"
    );

    // Crossing the threshold releases exactly one update, then re-throttles
    // from the new baseline.
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    assert!(
        complete_last_seen_update(&manager, &player_id, threshold),
        "an update at/after the threshold must fire"
    );
    assert!(
        !complete_last_seen_update(&manager, &player_id, threshold),
        "the update after the release is throttled from the new baseline"
    );
}

/// A missing player must be throttled OFF, not waved through: an unregistered
/// id can never take a throttle stamp, so "allow" would fire the metric
/// increment and persistence attempt on every in-flight frame racing its
/// teardown — violating the once-per-player-per-window invariant. A player
/// registered afterwards starts with a clean throttle baseline.
/// Clock-independent (the not-found branch never reads the clock).
#[tokio::test]
async fn should_update_last_seen_suppresses_unknown_player() {
    let manager = make_manager(4);
    let unknown = Uuid::new_v4();
    assert!(
        !complete_last_seen_update(&manager, &unknown, std::time::Duration::from_secs(30)),
        "unknown player must be suppressed, not allowed"
    );

    // The suppression is not sticky state: a player registered after the
    // refused lookups still observes a normal first-update release.
    let addr: SocketAddr = "127.0.0.1:7101".parse().unwrap();
    let (tx, _rx) = channel();
    let late_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    assert!(
        complete_last_seen_update(&manager, &late_id, std::time::Duration::from_secs(30)),
        "freshly registered player keeps the first-update release"
    );
}

/// The activity reaper owns the client-facing silent-disconnect decision,
/// and its two seams must flip at the same boundary: a client silent for
/// exactly `ping_timeout` is still alive (the snapshot does not collect it
/// and the atomic revalidation refuses to pin the close), while the same
/// silent client is expired one tick later. Driven purely by
/// `tokio::time::advance(..)` so "exactly at" is deterministic; any drift
/// between the snapshot and the pin-before-teardown revalidation (the
/// pairing that lets a racing Pong rescue the connection) fails here.
#[tokio::test(start_paused = true)]
async fn activity_reaper_expiry_flips_once_at_the_ping_timeout_boundary() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:7102".parse().unwrap();
    let (tx, _rx) = channel();
    let (close, listener) = ConnectionCloseSignal::channel();
    let player_id = manager
        .register_client(tx, close, addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    let ping_timeout = std::time::Duration::from_millis(50);

    // Exactly at the timeout the client is still alive on both seams.
    tokio::time::advance(ping_timeout).await;
    assert!(
        manager.collect_expired_clients(ping_timeout).is_empty(),
        "a client silent for exactly ping_timeout must survive the snapshot"
    );
    assert!(
        !manager.request_activity_timeout_if_expired(&player_id, ping_timeout),
        "a client silent for exactly ping_timeout must not be pinned"
    );
    assert_eq!(
        listener.requested_reason(),
        None,
        "the boundary-spared client must keep a clean close state"
    );

    // One tick later the same silent client is expired on both seams, and
    // the revalidation pins the client-facing ActivityTimeout close.
    tokio::time::advance(std::time::Duration::from_nanos(1)).await;
    assert_eq!(
        manager.collect_expired_clients(ping_timeout),
        vec![player_id],
        "a client silent past ping_timeout must appear in the snapshot"
    );
    assert!(
        manager.request_activity_timeout_if_expired(&player_id, ping_timeout),
        "a client silent past ping_timeout must be pinned for teardown"
    );
    assert_eq!(
        listener.requested_reason(),
        Some(CloseReason::ActivityTimeout),
        "the pinned close must carry the activity-timeout reason"
    );
}

#[tokio::test]
async fn assign_client_to_room_updates_coordinator_membership() {
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(TestCoordinator::default());
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        metrics.clone(),
        coordinator.clone() as Arc<dyn MessageCoordinator>,
        false,
        (u32::MAX, tokio::time::Duration::from_secs(60)),
    ));

    let (tx, _rx) = channel();
    let addr: SocketAddr = "127.0.0.1:6000".parse().unwrap();
    let player_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");

    let room_id = RoomId::new_v4();
    manager.assign_client_to_room(&player_id, room_id).await;

    assert_eq!(manager.get_client_room(&player_id), Some(room_id));

    let registrations = coordinator.registrations.lock().await;
    assert_eq!(registrations.len(), 2);
    assert_eq!(registrations[0], (player_id, None));
    assert_eq!(registrations[1], (player_id, Some(room_id)));
}

#[tokio::test]
async fn relay_stamp_allocation_is_bound_to_the_expected_room() {
    let manager = make_manager(4);
    let (tx, _rx) = channel();
    let addr: SocketAddr = "127.0.0.1:6001".parse().unwrap();
    let player_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration succeeds");
    let room_a = RoomId::from_u128(0xAAAA);
    let room_b = RoomId::from_u128(0xBBBB);

    manager.assign_client_to_room(&player_id, room_a).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_a),
        Some(RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        })
    );
    assert_eq!(
        manager.current_relay_stamp_in_room(&player_id, &room_a),
        Some(RelayStamp {
            epoch: 1,
            seq: 1,
            sender_index: 0
        })
    );

    manager.clear_room_assignment(&player_id);
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_a),
        None,
        "roomless teardown window must cancel the old-room relay"
    );
    assert_eq!(
        manager.current_relay_stamp_in_room(&player_id, &room_a),
        None,
        "roomless players must be filtered from live snapshots"
    );

    manager.assign_client_to_room(&player_id, room_b).await;
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_a),
        None,
        "a room switch must not allocate against the stale room"
    );
    assert_eq!(
        manager.next_relay_stamp_in_room(&player_id, &room_b),
        Some(RelayStamp {
            epoch: 2,
            seq: 1,
            sender_index: 0
        })
    );
}

// -----------------------------------------------------------------------
// D. Thread safety tests for ConnectionManager
// -----------------------------------------------------------------------

/// D17: Many clients from the same IP; verify counter accuracy.
///
/// max_connections_per_ip = 5.
/// 20 tasks concurrently try to register from the same IP.
/// Exactly 5 should succeed.
/// After removing all 5, the counter should be back to 0.
#[tokio::test]
async fn test_concurrent_ip_slot_reservation() {
    let manager = make_manager(5);
    let addr: SocketAddr = "10.0.0.1:9000".parse().unwrap();

    let task_count = 20;
    let barrier = Arc::new(tokio::sync::Barrier::new(task_count));
    let manager = Arc::new(manager);
    let mut handles = Vec::with_capacity(task_count);

    for _ in 0..task_count {
        let manager = Arc::clone(&manager);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let (tx, _rx) = channel();
            manager
                .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
                .await
        }));
    }

    let mut successes = Vec::new();
    let mut failures = 0usize;
    for handle in handles {
        match handle.await.expect("task should not panic") {
            Ok(player_id) => successes.push(player_id),
            Err(_) => failures += 1,
        }
    }

    assert_eq!(
        successes.len(),
        5,
        "Exactly 5 should succeed, got {}",
        successes.len()
    );
    assert_eq!(failures, 15, "15 should be rejected, got {failures}");

    // Remove all 5 successful clients
    for pid in &successes {
        manager.remove_client(pid);
    }

    // After removal, new registrations should work (counter is back to 0)
    let (tx, _rx) = channel();
    let result = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await;
    assert!(
        result.is_ok(),
        "Registration should succeed after all clients removed"
    );
}

/// D18: Reassignment does not leak IP slots.
///
/// The swap refuses when a live entry already occupies the target id
/// instead of silently stomping it, and both entries stay untouched — the
/// same defense the rollback sibling (`restore_reassigned_connection`)
/// applies with its `contains_key` check.
#[tokio::test]
async fn reassign_connection_refuses_an_occupied_target_instead_of_stomping_it() {
    let manager = make_manager(8);
    let occupant_id = Uuid::new_v4();
    let (tx, _rx) = channel();
    manager
        .connect_test_client(occupant_id, tx, "10.0.0.64:9000".parse().unwrap())
        .await;

    let (transient_tx, _transient_rx) = channel();
    let transient_id = manager
        .register_client(
            transient_tx,
            ConnectionCloseSignal::detached(),
            "10.0.0.65:9000".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .expect("transient registration succeeds");

    let outcome = manager.reassign_connection(&transient_id, &occupant_id, RoomId::new_v4(), 1);
    assert!(
        matches!(outcome, ReassignmentOutcome::RefusedTargetOccupied),
        "an occupied target must be refused, got {outcome:?}"
    );
    assert!(
        manager.has_client(&occupant_id),
        "the occupant entry must survive the refused swap"
    );
    assert!(
        manager.has_client(&transient_id),
        "the transient entry must survive the refused swap"
    );
}

/// Register a client, reassign to a new player_id.
/// IP count should still be 1 (not 0 or 2).
/// Verify by filling up to the per-IP limit, then remove the reassigned
/// client and confirm the freed slot allows a new registration.
#[tokio::test]
async fn test_reassign_connection_preserves_ip_count() {
    let manager = make_manager(5);
    let addr: SocketAddr = "10.0.0.2:9000".parse().unwrap();

    let (tx, _rx) = channel();
    let original_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration should succeed");

    let room_id = RoomId::new_v4();
    let new_player_id = Uuid::new_v4();

    let reassigned = manager.reassign_connection(&original_id, &new_player_id, room_id, 1);
    assert!(
        matches!(reassigned, ReassignmentOutcome::Reassigned(_)),
        "Reassignment should succeed"
    );

    // Original player should be gone
    assert!(
        !manager.has_client(&original_id),
        "Original player should no longer exist"
    );
    assert!(
        manager.has_client(&new_player_id),
        "New player should exist"
    );

    // IP slot should still be 1 (not 0 or 2)
    // Verify by trying to register 4 more (max is 5, 1 already used)
    for i in 0..4 {
        let (tx, _rx) = channel();
        let port = 9001 + i;
        let new_addr: SocketAddr = format!("10.0.0.2:{port}").parse().unwrap();
        manager
            .register_client(
                tx,
                ConnectionCloseSignal::detached(),
                new_addr,
                Uuid::new_v4(),
            )
            .await
            .expect("should succeed within limit");
    }

    // 5th attempt from same IP should fail (already at limit)
    let (tx, _rx) = channel();
    let new_addr: SocketAddr = "10.0.0.2:10000".parse().unwrap();
    let result = manager
        .register_client(
            tx,
            ConnectionCloseSignal::detached(),
            new_addr,
            Uuid::new_v4(),
        )
        .await;
    assert!(
        result.is_err(),
        "6th connection from same IP should be rejected"
    );

    // Remove the reassigned client and verify IP slot is freed
    manager.remove_client(&new_player_id);
    assert!(
        !manager.has_client(&new_player_id),
        "Client should be removed"
    );

    // After removing the reassigned client, the slot should be freed.
    // Verify by registering one more from the same IP (was at limit before removal).
    let (tx_verify, _rx_verify) = channel();
    let verify_addr: SocketAddr = "10.0.0.2:10001".parse().unwrap();
    let result = manager
        .register_client(
            tx_verify,
            ConnectionCloseSignal::detached(),
            verify_addr,
            Uuid::new_v4(),
        )
        .await;
    assert!(
        result.is_ok(),
        "Registration should succeed after removing the reassigned client"
    );
}

#[tokio::test]
async fn reassign_and_restore_preserve_physical_lifecycle_identity() {
    let manager = make_manager(5);
    let addr: SocketAddr = "10.0.0.20:9000".parse().unwrap();
    let (tx, _rx) = channel();
    let transient_id = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("registration should succeed");
    let restored_id = PlayerId::new_v4();
    let lifecycle = manager
        .client_lifecycle(&transient_id)
        .expect("registered connection has lifecycle identity");

    expect_reassigned(manager.reassign_connection(
        &transient_id,
        &restored_id,
        RoomId::new_v4(),
        1,
    ));
    let reassigned_lifecycle = manager
        .client_lifecycle(&restored_id)
        .expect("restored id owns lifecycle identity");
    assert!(Arc::ptr_eq(&lifecycle, &reassigned_lifecycle));
    assert_eq!(lifecycle.player_id(), restored_id);
    assert!(manager.lifecycle_matches(&restored_id, &lifecycle));
    assert!(!manager.lifecycle_matches(&transient_id, &lifecycle));

    manager
        .restore_reassigned_connection(&transient_id, &restored_id)
        .expect("rollback succeeds");
    let rolled_back_lifecycle = manager
        .client_lifecycle(&transient_id)
        .expect("transient id regains lifecycle identity");
    assert!(Arc::ptr_eq(&lifecycle, &rolled_back_lifecycle));
    assert_eq!(lifecycle.player_id(), transient_id);
    assert!(manager.lifecycle_matches(&transient_id, &lifecycle));
    assert!(!manager.lifecycle_matches(&restored_id, &lifecycle));
}

/// A per-socket close pinned on the transient entry must refuse the
/// identity swap and restore the entry untouched: the pending close may
/// tear down only the transient socket, never the restored connection.
#[tokio::test]
async fn reassign_refused_while_transient_socket_carries_per_socket_close() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:5104".parse().unwrap();
    let restored_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();

    for reason in [
        crate::coordination::CloseReason::ActivityTimeout,
        crate::coordination::CloseReason::IdleTimeout,
        crate::coordination::CloseReason::SlowConsumer,
        crate::coordination::CloseReason::AuthTimeout,
        crate::coordination::CloseReason::OutboundMessageTooLarge,
        crate::coordination::CloseReason::Unregistered,
    ] {
        let (tx, _rx) = channel();
        let transient_id = manager
            .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
            .await
            .expect("registration succeeds");
        let pinned = manager.request_close_for(&transient_id, reason);
        assert!(
            pinned,
            "{reason:?}: pin must be the first close on the entry"
        );
        match manager.reassign_connection(&transient_id, &restored_id, room_id, 1) {
            ReassignmentOutcome::RefusedTransientClose(pinned) => {
                assert_eq!(pinned, reason);
            }
            other => panic!("{reason:?}: expected refusal, got {other:?}"),
        }
        // The transient entry must be back, keyed by its own id, still the
        // only registration — the eviction proceeds against it.
        assert!(
            manager.has_client(&transient_id),
            "{reason:?}: refusal must restore the transient entry"
        );
        assert!(
            !manager.has_client(&restored_id),
            "{reason:?}: refusal must not publish the restored identity"
        );
        manager.remove_client(&transient_id);
    }
}

/// Identity/room-scoped closes still cross the swap: a drain must close
/// restored connections, and a room-inactive pin reflects the room the
/// claim just verified.
#[tokio::test]
async fn reassign_still_adopts_entry_pinned_for_shutdown() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:5105".parse().unwrap();
    for reason in [
        crate::coordination::CloseReason::Shutdown,
        crate::coordination::CloseReason::RoomInactive,
    ] {
        let (tx, _rx) = channel();
        let transient_id = manager
            .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
            .await
            .expect("registration succeeds");
        assert!(manager.request_close_for(&transient_id, reason));
        expect_reassigned(manager.reassign_connection(
            &transient_id,
            &PlayerId::new_v4(),
            RoomId::new_v4(),
            1,
        ));
    }
}

// -----------------------------------------------------------------------
// Protocol capability negotiation (P1).
// -----------------------------------------------------------------------

#[tokio::test]
async fn protocol_defaults_to_v2_relay_only() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:7100".parse().unwrap();
    let (tx, _rx) = channel();
    let pid = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("register");

    let proto = manager.protocol(&pid);
    assert_eq!(proto.version, 2);
    assert_eq!(proto.transports, vec![Transport::Relay]);
    assert_eq!(proto.topologies, vec![Topology::Relay]);

    assert!(!manager.supports_v3(&pid));
    assert!(manager.supports_transport(&pid, Transport::Relay));
    assert!(!manager.supports_transport(&pid, Transport::WebRtc));
}

#[tokio::test]
async fn set_protocol_updates_capabilities_and_v3_gate() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:7101".parse().unwrap();
    let (tx, _rx) = channel();
    let pid = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("register");

    manager.set_protocol(
        &pid,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );

    assert!(manager.supports_v3(&pid));
    assert!(manager.supports_transport(&pid, Transport::WebRtc));
    assert!(manager.supports_transport(&pid, Transport::Relay));
    assert!(!manager.supports_transport(&pid, Transport::Direct));

    let proto = manager.protocol(&pid);
    assert_eq!(proto.version, 3);
    assert_eq!(proto.topologies, vec![Topology::Relay, Topology::Mesh]);
}

#[tokio::test]
async fn protocol_helpers_default_for_unknown_player() {
    let manager = make_manager(4);
    let unknown = Uuid::new_v4();
    // Unknown player => default (v2 relay-only), not v3.
    let proto = manager.protocol(&unknown);
    assert_eq!(proto.version, 2);
    assert!(!manager.supports_v3(&unknown));
    assert!(!manager.supports_transport(&unknown, Transport::Relay));
}

#[tokio::test]
async fn protocol_is_preserved_across_reconnect() {
    let manager = make_manager(4);
    let addr: SocketAddr = "127.0.0.1:7102".parse().unwrap();
    let (tx, _rx) = channel();
    let original = manager
        .register_client(tx, ConnectionCloseSignal::detached(), addr, Uuid::new_v4())
        .await
        .expect("register");

    manager.set_protocol(
        &original,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay, Transport::WebRtc],
            topologies: vec![Topology::Relay, Topology::Mesh],
        },
    );

    let new_pid = Uuid::new_v4();
    let room = RoomId::new_v4();
    assert!(matches!(
        manager.reassign_connection(&original, &new_pid, room, 1),
        ReassignmentOutcome::Reassigned(_)
    ));

    // The migrated connection keeps its negotiated v3 capabilities.
    let proto = manager.protocol(&new_pid);
    assert_eq!(proto.version, 3);
    assert!(manager.supports_v3(&new_pid));
    assert!(manager.supports_transport(&new_pid, Transport::WebRtc));
}

#[test]
fn idle_lifecycle_keeps_transport_report_lock_lazy() {
    let lifecycle = ClientLifecycle::for_test(PlayerId::from_u128(1));
    assert!(lifecycle.transport_reports.get().is_none());
}

#[test]
fn connection_state_uses_compact_codec_storage() {
    assert!(
        std::mem::size_of::<super::ConnectionCodecs>() <= 32,
        "connection codec state grew past 32 bytes"
    );
    // Linux measures 384 bytes by default and 392 with all features; Windows
    // stays under the same 392-byte ceiling. The embedded
    // `std::sync::Mutex<ErrorReplyGate>` is 8 bytes larger on macOS, so its
    // all-feature record measures 400 bytes.
    let size = std::mem::size_of::<super::ClientConnection>();
    println!("CLIENT_CONNECTION_BYTES={size}");
    let mutex_overhead = std::mem::size_of::<std::sync::Mutex<()>>().saturating_sub(8);
    let ceiling = 392 + mutex_overhead;
    assert!(
        size <= ceiling,
        "connection record grew past {ceiling} bytes"
    );
}

/// D19: Multiple concurrent releases do not underflow the IP counter.
///
/// Register 3 clients from the same IP.
/// Concurrently remove all 3.
/// After removal, new registrations should work (no underflow).
#[tokio::test]
async fn test_concurrent_release_ip_slot_no_underflow() {
    let manager = make_manager(10);

    // Register 3 clients from same IP (different ports for each)
    let mut player_ids = Vec::new();
    for i in 0..3u16 {
        let (tx, _rx) = channel();
        let port_addr: SocketAddr = format!("10.0.0.3:{}", 9000 + i).parse().unwrap();
        let pid = manager
            .register_client(
                tx,
                ConnectionCloseSignal::detached(),
                port_addr,
                Uuid::new_v4(),
            )
            .await
            .expect("registration should succeed");
        player_ids.push(pid);
    }

    // Concurrently remove all 3
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for pid in player_ids {
        let manager = Arc::clone(&manager);
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            manager.remove_client(&pid);
        }));
    }

    for handle in handles {
        handle.await.expect("task should not panic");
    }

    // After all removals, IP should be completely cleared.
    // Verify by registering up to max_connections_per_ip (10).
    for i in 0..10u16 {
        let (tx, _rx) = channel();
        let port_addr: SocketAddr = format!("10.0.0.3:{}", 8000 + i).parse().unwrap();
        let result = manager
            .register_client(
                tx,
                ConnectionCloseSignal::detached(),
                port_addr,
                Uuid::new_v4(),
            )
            .await;
        assert!(
            result.is_ok(),
            "Registration #{} should succeed after complete removal (no underflow)",
            i + 1
        );
    }
}

#[tokio::test]
async fn addressed_plan_seat_requires_the_current_published_room_queue() {
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        Arc::new(ServerMetrics::new()),
        Arc::new(TestCoordinator::default()),
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let (sender, _receiver) = crate::coordination::outbound_queue::channel(4, 4);
    let player_id = manager
        .register_classified_client(
            DeliverySender::classified(sender.clone()),
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5046".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    manager.set_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            ..NegotiatedProtocol::default()
        },
    );
    manager.set_game_data_format(&player_id, GameDataEncoding::MessagePack);
    manager.set_addressed_binary(&player_id, true);

    let room_id = RoomId::new_v4();
    let joined = Arc::new(ServerMessage::RoomJoined(Box::new(
        crate::protocol::RoomJoinedPayload {
            room_id,
            room_code: "ABCD".to_string(),
            player_id,
            game_name: "addressed".to_string(),
            max_players: 2,
            supports_authority: false,
            current_players: Vec::new(),
            is_authority: false,
            lobby_state: crate::protocol::LobbyState::Waiting,
            ready_players: Vec::new(),
            relay_type: "websocket".to_string(),
            current_spectators: Vec::new(),
            ice_servers: Vec::new(),
            reconnection_token: None,
        },
    )));

    for epoch in [1, 2] {
        let (_, stamp) = manager.prepare_client_to_room(&player_id, room_id).unwrap();
        assert_eq!(stamp.epoch, epoch);
        assert_eq!(
            manager.addressed_plan_seat(&player_id, &room_id),
            None,
            "prepared generation {epoch} is another incarnation even with the same room and UUID"
        );
        let enqueued = sender
            .try_enqueue_transition(Arc::clone(&joined), u64::from(epoch))
            .unwrap();
        assert!(enqueued.enqueued);
        assert_eq!(
            manager.addressed_plan_seat(&player_id, &room_id),
            Some((GameDataEncoding::MessagePack, epoch))
        );
    }
}

#[tokio::test]
async fn addressed_target_generation_requires_the_current_published_room_queue() {
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        Arc::new(ServerMetrics::new()),
        Arc::new(TestCoordinator::default()),
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let (sender, _receiver) = crate::coordination::outbound_queue::channel(4, 4);
    let player_id = manager
        .register_classified_client(
            DeliverySender::classified(sender.clone()),
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5047".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    manager.set_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            ..NegotiatedProtocol::default()
        },
    );
    manager.set_game_data_format(&player_id, GameDataEncoding::MessagePack);
    manager.set_addressed_binary(&player_id, true);

    let room_id = RoomId::new_v4();
    let joined = Arc::new(ServerMessage::RoomJoined(Box::new(
        crate::protocol::RoomJoinedPayload {
            room_id,
            room_code: "ABCE".to_string(),
            player_id,
            game_name: "addressed".to_string(),
            max_players: 2,
            supports_authority: false,
            current_players: Vec::new(),
            is_authority: false,
            lobby_state: crate::protocol::LobbyState::Waiting,
            ready_players: Vec::new(),
            relay_type: "websocket".to_string(),
            current_spectators: Vec::new(),
            ice_servers: Vec::new(),
            reconnection_token: None,
        },
    )));

    for epoch in [1, 2] {
        let (_, stamp) = manager.prepare_client_to_room(&player_id, room_id).unwrap();
        assert_eq!(stamp.epoch, epoch);
        assert_eq!(
            manager.addressed_target_generation(
                &player_id,
                &room_id,
                GameDataEncoding::MessagePack,
            ),
            None,
            "a prepared generation is not a routable target"
        );
        let enqueued = sender
            .try_enqueue_transition(Arc::clone(&joined), u64::from(epoch))
            .unwrap();
        assert!(enqueued.enqueued);
        let generation = manager
            .clients
            .get(&player_id)
            .unwrap()
            .membership_generation;
        assert_eq!(
            manager.addressed_target_generation(
                &player_id,
                &room_id,
                GameDataEncoding::MessagePack,
            ),
            Some(generation)
        );
        assert_eq!(
            manager.addressed_target_generation(&player_id, &room_id, GameDataEncoding::Rkyv),
            None,
            "a different binary format is not an addressed target"
        );
    }
}

/// Keep connection liveness updates independent of a blocked metrics queue read.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn blocked_queue_scrape_does_not_hold_the_live_connection_registry() {
    let manager = Arc::new(ConnectionManager::new(
        usize::MAX,
        4,
        Arc::new(ServerMetrics::new()),
        Arc::new(TestCoordinator::default()),
        false,
        (2, tokio::time::Duration::from_secs(60)),
    ));
    let (sender, _receiver) = crate::coordination::outbound_queue::channel(4, 4);
    let player = manager
        .register_classified_client(
            DeliverySender::classified(sender.clone()),
            ConnectionCloseSignal::detached(),
            "127.0.0.1:5046".parse().unwrap(),
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    sender
        .try_enqueue_control(Arc::new(ServerMessage::Pong))
        .unwrap();
    let (held, acquired) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let (sample_started, sampling) = std::sync::mpsc::channel();
    sender.sample_started_for_test(sample_started);
    let holder = std::thread::spawn(move || {
        sender.with_state_locked_for_test(|| {
            held.send(()).unwrap();
            released
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
    });
    acquired
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    let scrape_manager = Arc::clone(&manager);
    let scrape = std::thread::spawn(move || scrape_manager.outbound_queue_sample());
    sampling
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    let registry_available = matches!(
        manager.clients.try_get_mut(&player),
        dashmap::try_result::TryResult::Present(_)
    );
    if registry_available {
        manager.record_ping(&player);
    }
    release.send(()).unwrap();
    holder.join().unwrap();
    let sample = scrape.join().unwrap();
    assert_eq!(sample.total_depth, 1);
    assert!(sample.oldest_enqueued_at.is_some());
    assert!(
        registry_available,
        "a queue scrape must release registry guards before waiting on a queue"
    );
    assert!(manager.has_client(&player));
}

/// #2057: the codec checks refuse an unnegotiated codec first, then a reset
/// basis above the room's highest index, then a stateful follow-on frame
/// without a stream of its codec.
#[test]
fn codec_section_check_applies_each_rule() {
    use crate::protocol::compact::CompactCodecSection;

    let all = GameDataCodecSet::all();
    let zstd_only = GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd);
    let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
    let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
    let stream = Some(CodecStream {
        codec: GameDataCodec::ZstdStream,
        basis: 4,
    });

    assert_eq!(
        check_codec_section(GameDataCodecSet::EMPTY, None, zstd, || Some(9)),
        Err(CodecRefusal::NotNegotiated(GameDataCodec::Zstd))
    );
    assert_eq!(
        check_codec_section(zstd_only, stream, follow, || Some(9)),
        Err(CodecRefusal::NotNegotiated(GameDataCodec::ZstdStream))
    );
    assert_eq!(check_codec_section(zstd_only, None, zstd, || None), Ok(()));

    for (basis, highest, expected) in [
        (0, Some(0), Ok(())),
        (5, Some(5), Ok(())),
        (5, Some(9), Ok(())),
        (
            6,
            Some(5),
            Err(CodecRefusal::BasisAboveHighestIndex {
                basis: 6,
                highest: Some(5),
            }),
        ),
        (
            0,
            None,
            Err(CodecRefusal::BasisAboveHighestIndex {
                basis: 0,
                highest: None,
            }),
        ),
    ] {
        let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, basis);
        assert_eq!(
            check_codec_section(all, None, reset, || highest),
            expected,
            "basis {basis}, highest {highest:?}"
        );
    }

    assert_eq!(
        check_codec_section(all, None, follow, || Some(9)),
        Err(CodecRefusal::StreamNotStarted(GameDataCodec::ZstdStream))
    );
    assert_eq!(check_codec_section(all, stream, follow, || None), Ok(()));
}

#[test]
fn codec_refusal_texts_name_the_fix() {
    assert_eq!(
        CodecRefusal::NotNegotiated(GameDataCodec::ZstdStream).to_string(),
        "Codec frames need the game_data_codecs capability with codec 1 (zstd_stream)"
    );
    assert_eq!(
        CodecRefusal::StreamNotStarted(GameDataCodec::ZstdStream).to_string(),
        "A zstd_stream frame must follow a reset frame of the same stream; send a reset frame"
    );
    assert_eq!(
        CodecRefusal::BasisAboveHighestIndex {
            basis: 7,
            highest: Some(3)
        }
        .to_string(),
        "Codec reset basis 7 is above the room's highest issued index 3"
    );
    assert_eq!(
        CodecRefusal::BasisAboveHighestIndex {
            basis: 7,
            highest: None
        }
        .to_string(),
        "Codec reset basis 7 is above the room's highest issued index (none)"
    );
}

#[test]
fn codec_relay_carries_the_stream_basis() {
    use crate::protocol::compact::{CompactCodecRelay, CompactCodecSection};

    let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
    let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
    let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, 8);
    let stream = Some(CodecStream {
        codec: GameDataCodec::ZstdStream,
        basis: 4,
    });

    assert_eq!(
        codec_relay_for(stream, zstd),
        Some(CompactCodecRelay {
            section: zstd,
            stream_basis: None
        })
    );
    assert_eq!(
        codec_relay_for(stream, reset),
        Some(CompactCodecRelay {
            section: reset,
            stream_basis: Some(8)
        })
    );
    assert_eq!(
        codec_relay_for(stream, follow),
        Some(CompactCodecRelay {
            section: follow,
            stream_basis: Some(4)
        })
    );
    assert_eq!(codec_relay_for(None, follow), None);
}

#[test]
fn codec_resync_admits_one_request_per_target_each_interval() {
    let start = Instant::now();
    let mut relayed = Vec::new();
    let (room, other_room) = (RoomId::from_u128(1), RoomId::from_u128(2));

    assert!(admit_codec_resync_at(&mut relayed, (room, 3), start));
    assert!(!admit_codec_resync_at(&mut relayed, (room, 3), start));
    assert!(admit_codec_resync_at(&mut relayed, (room, 4), start));
    // The same index in another room names another sender.
    assert!(admit_codec_resync_at(&mut relayed, (other_room, 3), start));

    let almost = start + CODEC_RESYNC_INTERVAL - std::time::Duration::from_millis(1);
    assert!(!admit_codec_resync_at(&mut relayed, (room, 3), almost));
    assert!(!admit_codec_resync_at(
        &mut relayed,
        (other_room, 3),
        almost
    ));
    assert_eq!(relayed.len(), 3);

    let later = start + CODEC_RESYNC_INTERVAL;
    assert!(admit_codec_resync_at(&mut relayed, (room, 3), later));
    // The expired entries are pruned; only the new entry is left.
    assert_eq!(relayed, vec![((room, 3), later)]);
    assert!(!admit_codec_resync_at(&mut relayed, (room, 3), later));
}

#[test]
fn a_new_incarnation_keeps_only_the_negotiated_codecs() {
    let fresh = ConnectionCodecs::for_new_incarnation(GameDataCodecSet::all());
    assert_eq!(fresh.negotiated, GameDataCodecSet::all());
    assert_eq!(fresh.stream, None);
    assert_eq!(fresh.spectator_index, None);
    assert!(fresh
        .resync_relayed
        .as_deref()
        .is_none_or(|relayed| relayed.0.is_empty()));
}

/// #2057: a reset stamp stores the sender's stream; a follow-on frame then
/// carries the stored basis. A refused frame and a new room incarnation end
/// the stream. The resync limit is kept per requester.
#[tokio::test]
async fn codec_stream_lives_for_one_incarnation() {
    use crate::protocol::compact::CompactCodecSection;

    let manager = make_manager(8);
    let room = RoomId::from_u128(30);
    let (a, b) = (PlayerId::from_u128(1), PlayerId::from_u128(2));
    let mut receivers = Vec::new();
    for (player, addr) in [(a, "127.0.0.1:5201"), (b, "127.0.0.1:5202")] {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, addr.parse().unwrap())
            .await;
    }
    manager.set_game_data_codecs(&a, GameDataCodecSet::all());
    assert_eq!(manager.game_data_codecs(&a), GameDataCodecSet::all());
    assert_eq!(manager.game_data_codecs(&b), GameDataCodecSet::EMPTY);
    assert_eq!(manager.highest_room_index(&room), None);

    manager.assign_client_to_room(&a, room).await;
    manager.assign_client_to_room(&b, room).await;
    assert_eq!(manager.current_member_index(&a), Some((room, 0)));
    assert_eq!(manager.current_member_index(&b), Some((room, 1)));
    assert_eq!(manager.highest_room_index(&room), Some(1));

    let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
    let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, 1);
    assert_eq!(
        manager.check_codec_frame(&a, &room, follow),
        Err(CodecRefusal::StreamNotStarted(GameDataCodec::ZstdStream))
    );
    assert_eq!(
        manager.check_codec_frame(&b, &room, reset),
        Err(CodecRefusal::NotNegotiated(GameDataCodec::ZstdStream))
    );
    assert_eq!(
        manager.check_codec_frame(
            &a,
            &room,
            CompactCodecSection::reset(GameDataCodec::ZstdStream, 2)
        ),
        Err(CodecRefusal::BasisAboveHighestIndex {
            basis: 2,
            highest: Some(1)
        })
    );
    assert_eq!(manager.check_codec_frame(&a, &room, reset), Ok(()));

    let epoch = manager
        .current_relay_stamp_in_room(&a, &room)
        .expect("seated sender")
        .epoch;
    let (stamp, relay) = manager
        .next_codec_relay_stamp_at_epoch(&a, &room, Some(epoch), None, reset)
        .expect("a reset stamps");
    assert_eq!((stamp.seq, stamp.sender_index), (1, 0));
    assert_eq!(relay.stream_basis, Some(1));
    assert_eq!(manager.check_codec_frame(&a, &room, follow), Ok(()));
    let (_, relay) = manager
        .next_codec_relay_stamp_at_epoch(&a, &room, Some(epoch), None, follow)
        .expect("a follow-on frame stamps");
    assert_eq!(relay.stream_basis, Some(1));

    let stale_lifecycle = Arc::new(ClientLifecycle::new(a));
    manager.end_codec_stream(&a, Some(&stale_lifecycle));
    assert_eq!(
        manager.check_codec_frame(&a, &room, follow),
        Ok(()),
        "a stale source lifecycle must not end the current stream"
    );
    let current_lifecycle = manager
        .client_lifecycle(&a)
        .expect("current lifecycle exists");
    manager.end_codec_stream(&a, Some(&current_lifecycle));
    assert_eq!(
        manager.check_codec_frame(&a, &room, follow),
        Err(CodecRefusal::StreamNotStarted(GameDataCodec::ZstdStream))
    );
    assert_eq!(
        manager.next_codec_relay_stamp_at_epoch(&a, &room, Some(epoch), None, follow),
        None,
        "a follow-on frame without a stream never stamps"
    );

    // A new incarnation in the room starts without a stream.
    let (_, _) = manager
        .next_codec_relay_stamp_at_epoch(&a, &room, Some(epoch), None, reset)
        .expect("a reset stamps");
    assert!(manager.clear_room_assignment(&a).is_some());
    manager.assign_client_to_room(&a, room).await;
    assert_eq!(manager.current_member_index(&a), Some((room, 2)));
    assert_eq!(
        manager.check_codec_frame(&a, &room, follow),
        Err(CodecRefusal::StreamNotStarted(GameDataCodec::ZstdStream))
    );

    let now = Instant::now();
    assert!(manager.admit_codec_resync(&b, room, 2, now));
    assert!(!manager.admit_codec_resync(&b, room, 2, now));
    assert!(
        manager.admit_codec_resync(&b, RoomId::from_u128(99), 2, now),
        "own limit per room: a requester that changed rooms asks another sender"
    );
    assert!(
        manager.admit_codec_resync(&a, room, 2, now),
        "own limit per requester"
    );
    assert!(!manager.admit_codec_resync(&PlayerId::from_u128(9), room, 2, now));
    drop(receivers);
}

/// #2057: a spectator index takes the next room counter value, names no
/// sender, and counts only in its own room.
#[tokio::test]
async fn spectator_index_takes_the_next_room_index() {
    let manager = make_manager(8);
    let room = RoomId::from_u128(40);
    let (a, watcher) = (PlayerId::from_u128(1), PlayerId::from_u128(3));
    let mut receivers = Vec::new();
    for (player, addr) in [(a, "127.0.0.1:5301"), (watcher, "127.0.0.1:5302")] {
        let (sender, receiver) = channel();
        receivers.push(receiver);
        manager
            .connect_test_client(player, sender, addr.parse().unwrap())
            .await;
    }
    manager.assign_client_to_room(&a, room).await;
    assert_eq!(manager.current_member_index(&watcher), None);
    assert_eq!(manager.assign_spectator_index(&watcher, room), Some(1));
    assert_eq!(manager.current_member_index(&watcher), Some((room, 1)));
    assert_eq!(manager.spectator_index_in_room(&watcher, &room), Some(1));
    assert_eq!(
        manager.spectator_index_in_room(&watcher, &RoomId::from_u128(41)),
        None
    );
    assert_eq!(manager.highest_room_index(&room), Some(1));
    assert_eq!(manager.sender_index_owner(&room, 1), None, "not a sender");
    assert_eq!(
        manager.assign_spectator_index(&PlayerId::from_u128(9), room),
        None
    );
    assert_eq!(
        manager.member_codec_profile(&watcher),
        Some((GameDataCodecSet::EMPTY, GameDataEncoding::Json))
    );
    drop(receivers);
}
