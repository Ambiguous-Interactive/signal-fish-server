//! Message coordination and room operation management
//!
//! This module provides facilities for coordinating messages and room operations:
//! - Room operation coordination with process-local locking
//!
//! For signal-fish-server, this is an in-memory-only implementation.

// Public modules
pub(crate) mod lite_watch;
pub(crate) mod outbound_queue;
pub mod room_coordinator;

/// Narrow, dev-only exports used by the relay allocation benchmark.
///
/// The production queue module remains crate-private; enabling
/// `allocation-tracking` re-exports the queue types needed to drive and observe
/// its steady-state heap traffic from a separate benchmark crate.
#[cfg(feature = "allocation-tracking")]
#[doc(hidden)]
pub mod allocation_benchmark {
    pub use super::outbound_queue::{
        channel_with_metrics, DataDeliveryMetadata, DeliveryMessage, OutboundData, OutboundPayload,
        OutboundReceiver, OutboundSender,
    };
}

// Re-export public types
pub(crate) use room_coordinator::RosterChanged;
pub use room_coordinator::{
    FinalizedRoom, InMemoryRoomOperationCoordinator, PlayerReadyError,
    RoomOperationCoordinatorTrait, StartGameOutcome, StartGamePublication,
    StartGamePublicationBuilder,
};

// MessageCoordinator trait (defined in server.rs as InMemoryMessageCoordinator)
use crate::protocol::{PlayerId, RoomId, ServerMessage};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use outbound_queue::{
    is_data_message, CapacityReleaseWitness, DataDeliveryMetadata, DeliveryMessage,
    EnqueueOutcome as QueueEnqueueOutcome, OutboundData, OutboundPermit, OutboundSender,
    TryEnqueueError,
};

/// An owned room-event job. The closure is enqueued synchronously, and its
/// returned future is run by the room's FIFO lane independently of the caller's
/// lifetime. [`MessageCoordinator::enqueue_room_event`] separately
/// requires and owns the matching [`RoomEventMutationGuard`], so queued work
/// cannot be admitted without the mutation gate that bounds this queue.
pub type RoomEventJob = Box<
    dyn FnOnce() -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'static>>
        + Send
        + 'static,
>;

/// Completion of one FIFO room event.
pub type RoomEventCompletion = Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'static>>;

/// Result of starting the contention-fallback relay enqueue without awaiting
/// its backpressured completion.
///
/// The caller owns per-sender serialization gates (the source lifecycle gate,
/// issue #686) across the enqueue call and releases them before awaiting an
/// [`RelayEnqueueOutcome::AwaitFinish`] completion, so every implementation
/// must finish its stamp-and-enqueue waits inside the enqueue call itself.
/// An `OrderingBlocked` result allocates no stamp and leaves the builder intact.
/// Release the lifecycle gate before that wait, then revalidate and retry.
#[doc(hidden)]
#[must_use = "await the AwaitFinish completion after releasing caller-held gates"]
pub enum RelayEnqueueOutcome<'a> {
    /// The enqueue and its backpressured completion already finished inside
    /// the call (compatibility implementations), or nothing needed to start.
    Finished(anyhow::Result<()>),
    /// No stamp was allocated. Release the lifecycle gate, wait, then retry.
    OrderingBlocked(Pin<Box<dyn Future<Output = ()> + Send + 'static>>),
    /// Deliveries started; the completion finishes backpressured queue drains
    /// and slow-consumer cleanup. Await it only after releasing caller-held
    /// serialization gates.
    AwaitFinish(Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>),
}

/// Result of attempting the allocation-free game-data broadcast handoff.
///
/// The process-local coordinator can acquire its routing snapshot without
/// awaiting in the uncontended case. Other implementations, or a contended
/// local coordinator, return [`Self::Unavailable`] and retain the ordinary
/// async trait path. Queue backpressure is exceptional and owns a boxed future
/// only after the synchronous delivery attempt has already started.
#[doc(hidden)]
#[must_use = "await Pending, retry Unavailable, or release lifecycle gates before OrderingBlocked"]
pub enum ImmediateGameDataBroadcast<'a> {
    Complete,
    Pending(Pin<Box<dyn Future<Output = ()> + Send + 'a>>),
    Unavailable,
    /// No builder was called. Release the lifecycle gate before waiting and retrying.
    OrderingBlocked(Pin<Box<dyn Future<Output = ()> + Send + 'static>>),
}

/// Ordered control frames destined for one member of a room transaction.
///
/// All batches in a transaction are fully reserved before its commit hook is
/// allowed to mutate durable state. Frames are committed by phase: every
/// recipient's phase-zero frame, then every phase-one frame. `first_phase`
/// permits a recipient to participate only in the later phase; an empty batch
/// still participates in exact-membership validation without reserving a slot.
/// Production validates a control-queue capacity of at least two, matching the
/// hard two-frame limit enforced by the coordinator before reservations begin.
#[derive(Debug, Clone)]
pub struct RoomRecipientMessages {
    pub player_id: PlayerId,
    pub first_phase: usize,
    pub messages: Vec<Arc<ServerMessage>>,
}

impl RoomRecipientMessages {
    pub fn from_first_phase(
        player_id: PlayerId,
        first_phase: usize,
        messages: Vec<Arc<ServerMessage>>,
    ) -> Self {
        Self {
            player_id,
            first_phase,
            messages,
        }
    }

    pub fn in_order(player_id: PlayerId, messages: Vec<Arc<ServerMessage>>) -> Self {
        Self::from_first_phase(player_id, 0, messages)
    }

    pub(crate) fn with_followup(
        player_id: PlayerId,
        first: Arc<ServerMessage>,
        followup: Option<Arc<ServerMessage>>,
    ) -> Self {
        let mut messages = Vec::with_capacity(if followup.is_some() { 2 } else { 1 });
        messages.push(first);
        messages.extend(followup);
        Self::in_order(player_id, messages)
    }

    pub(crate) fn phase_count(&self) -> usize {
        self.first_phase.saturating_add(self.messages.len())
    }

    pub(crate) fn message_in_phase(&self, phase: usize) -> Option<&Arc<ServerMessage>> {
        phase
            .checked_sub(self.first_phase)
            .and_then(|index| self.messages.get(index))
    }
}

/// Result of an exact-membership room-message transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomMessageTransactionOutcome {
    /// The fallible hook succeeded and every reserved seated frame was committed.
    Committed,
    /// Durable state committed, but one or more already-reserved seated frames could
    /// not be enqueued because their recipient closed or changed generation
    /// during the async commit hook, or the phase callback canceled dependent
    /// later frames after phase zero degraded. Independent healthy phases are
    /// still attempted, and transaction state callbacks run exactly once.
    CommittedDegraded { failed_frames: usize },
    /// Published membership or connection identity changed before commit.
    RoutingChanged,
    /// The hook declined the commit, for example because another StartGame won
    /// the durable compare-and-set.
    HookRejected,
}

/// Guard for the short mutation/enqueue portion of a room state transition.
///
/// Every coordinator implementation must share one lane across room,
/// authority, ready-state, session, and spectator services.
#[derive(Clone)]
pub struct RoomEventMutationGuard {
    lease: Arc<RoomEventMutationLease>,
}

#[cfg(test)]
impl RoomEventMutationGuard {
    pub(crate) fn mutation_attempt_count_for_test(&self) -> usize {
        self.lease
            ._lane
            .mutation_attempts
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) async fn wait_for_mutation_attempt_after_for_test(&self, attempts: usize) {
        loop {
            let notification = self.lease._lane.mutation_attempt_notify.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            if self.mutation_attempt_count_for_test() > attempts {
                return;
            }
            notification.await;
        }
    }
}

struct RoomEventMutationLease {
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    _lane: Arc<RoomEventLane>,
}

/// Signals and read-only room snapshots share a fence while room changes stay exclusive.
/// Signals retain it through delivery; snapshots release it before delivery.
/// This guard cannot enqueue a room mutation.
pub struct RoomSignalGuard {
    _lease: RoomSignalLease,
}

enum RoomSignalLease {
    Exclusive {
        _guard: RoomEventMutationGuard,
    },
    Shared {
        _guard: tokio::sync::OwnedRwLockReadGuard<()>,
        _lane: Arc<RoomEventLane>,
    },
}

struct QueuedRoomEvent {
    mutation_guard: RoomEventMutationGuard,
    job: RoomEventJob,
    completion: tokio::sync::oneshot::Sender<anyhow::Result<bool>>,
}

#[derive(Default)]
struct RoomEventQueue {
    running: bool,
    first: Option<QueuedRoomEvent>,
    overflow: VecDeque<QueuedRoomEvent>,
}

impl RoomEventQueue {
    fn push_back(&mut self, event: QueuedRoomEvent) {
        if self.first.is_none() {
            self.first = Some(event);
        } else {
            self.overflow.push_back(event);
        }
    }

    fn pop_front(&mut self) -> Option<QueuedRoomEvent> {
        let first = self.first.take()?;
        self.first = self.overflow.pop_front();
        Some(first)
    }
}

struct RoomEventLane {
    room_id: RoomId,
    owner: Weak<RoomEventSequencer>,
    mutation_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    mutation_attempts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    mutation_attempt_notify: tokio::sync::Notify,
    queue: Mutex<RoomEventQueue>,
    #[cfg(test)]
    post_job_pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl RoomEventLane {
    fn enqueue(
        self: &Arc<Self>,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion {
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(error) => {
                return Box::pin(async move {
                    Err(anyhow::anyhow!(
                        "room event enqueue requires an active Tokio runtime: {error}"
                    ))
                });
            }
        };
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let should_start = {
            let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
            queue.push_back(QueuedRoomEvent {
                mutation_guard,
                job,
                completion,
            });
            if queue.running {
                false
            } else {
                queue.running = true;
                true
            }
        };

        if should_start {
            let drain = RoomEventDrain {
                lane: Arc::clone(self),
                finished: false,
            };
            runtime.spawn(drain.run());
        }

        Box::pin(async move {
            receiver
                .await
                .map_err(|_| anyhow::anyhow!("room event lane stopped before completion"))?
        })
    }
}

/// The task that runs the queued events of a lane.
///
/// A queued event holds its lane through the mutation guard, and the lane
/// holds the queue. If the runtime ends before the task does, also before its
/// first poll, the drop empties the queue. The events then do not keep the
/// server alive, and their callers get an error (#2149).
struct RoomEventDrain {
    lane: Arc<RoomEventLane>,
    finished: bool,
}

impl Drop for RoomEventDrain {
    fn drop(&mut self) {
        // After a normal end, another task can already own the queue.
        if self.finished {
            return;
        }
        let queue = std::mem::take(
            &mut *self
                .lane
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        // Drop the events without the lock: a job can own anything.
        drop(queue);
    }
}

impl RoomEventDrain {
    async fn run(mut self) {
        loop {
            let next = {
                let mut queue = self
                    .lane
                    .queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                match queue.pop_front() {
                    Some(next) => next,
                    None => {
                        queue.running = false;
                        self.finished = true;
                        return;
                    }
                }
            };

            // Isolate each job so a panic cannot strand the lane or later
            // events. Dropping the caller's completion future also cannot
            // cancel the already-enqueued job.
            let result = tokio::spawn(async move {
                let _mutation_guard = next.mutation_guard;
                (next.job)().await
            })
            .await
            .map_err(|error| {
                let context = format!("room event job failed: {error}");
                anyhow::Error::new(error).context(context)
            })
            .and_then(std::convert::identity);
            #[cfg(test)]
            let post_job_pause = self
                .lane
                .post_job_pause
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            #[cfg(test)]
            if let Some((reached, release)) = post_job_pause {
                reached.notify_one();
                release.notified().await;
            }
            let _ = next.completion.send(result);
        }
    }
}

impl Drop for RoomEventLane {
    fn drop(&mut self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let mut lanes = owner
            .lanes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if lanes
            .get(&self.room_id)
            .is_some_and(|lane| std::ptr::eq(lane.as_ptr(), self))
        {
            lanes.remove(&self.room_id);
        }
    }
}

/// Shared, mutation-ordered room-event domain used by the production message
/// coordinator. Published routes retain idle lanes without workers. Other lanes
/// live only through guards/jobs; their last owner removes the matching entry.
#[derive(Default)]
pub(crate) struct RoomEventSequencer {
    lanes: Mutex<HashMap<RoomId, Weak<RoomEventLane>>>,
    active: Mutex<HashMap<RoomId, Arc<RoomEventLane>>>,
}

impl RoomEventSequencer {
    /// Keep an idle lane while this room has published recipients, without a worker.
    pub(crate) fn mark_active(self: &Arc<Self>, room_id: RoomId) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        active.entry(room_id).or_insert_with(|| self.lane(room_id));
    }

    /// Existing guards and queued jobs keep their lane through final route removal.
    pub(crate) fn mark_inactive(&self, room_id: RoomId) {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&room_id);
    }

    /// Count live registry entries while checking route and guard cleanup.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn lane_count_for_test(&self) -> usize {
        self.lanes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    fn new_lane(self: &Arc<Self>, room_id: RoomId) -> Arc<RoomEventLane> {
        Arc::new(RoomEventLane {
            room_id,
            owner: Arc::downgrade(self),
            mutation_gate: Arc::new(tokio::sync::RwLock::new(())),
            #[cfg(test)]
            mutation_attempts: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            mutation_attempt_notify: tokio::sync::Notify::new(),
            queue: Mutex::new(RoomEventQueue::default()),
            #[cfg(test)]
            post_job_pause: Mutex::new(None),
        })
    }

    fn lane(self: &Arc<Self>, room_id: RoomId) -> Arc<RoomEventLane> {
        let mut lanes = self.lanes.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(lane) = lanes.get(&room_id).and_then(Weak::upgrade) {
            return lane;
        }

        let lane = self.new_lane(room_id);
        lanes.insert(room_id, Arc::downgrade(&lane));
        lane
    }

    pub(crate) async fn lock(self: &Arc<Self>, room_id: RoomId) -> RoomEventMutationGuard {
        let lane = self.lane(room_id);
        #[cfg(not(test))]
        let guard = Arc::clone(&lane.mutation_gate).write_owned().await;
        #[cfg(test)]
        let guard = {
            let acquisition = Arc::clone(&lane.mutation_gate).write_owned();
            tokio::pin!(acquisition);
            let first_poll = futures_util::poll!(acquisition.as_mut());
            lane.mutation_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            lane.mutation_attempt_notify.notify_waiters();
            match first_poll {
                std::task::Poll::Ready(guard) => guard,
                std::task::Poll::Pending => acquisition.await,
            }
        };
        RoomEventMutationGuard {
            lease: Arc::new(RoomEventMutationLease {
                _guard: guard,
                _lane: lane,
            }),
        }
    }

    pub(crate) async fn lock_signal(self: &Arc<Self>, room_id: RoomId) -> RoomSignalGuard {
        let lane = self.lane(room_id);
        let guard = Arc::clone(&lane.mutation_gate).read_owned().await;
        RoomSignalGuard {
            _lease: RoomSignalLease::Shared {
                _guard: guard,
                _lane: lane,
            },
        }
    }

    pub(crate) fn enqueue(
        self: &Arc<Self>,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion {
        let lane = Arc::clone(&mutation_guard.lease._lane);
        lane.enqueue(mutation_guard, job)
    }
}

/// Why the server requested a connection be closed.
///
/// Every reason maps to a distinct RFC 6455 WebSocket close code
/// ([`Self::websocket_close_code`]) carried on the close frame, so a
/// client that observes only the stream termination — the farewell `Error`
/// frame may be undeliverable on a congested socket — can still attribute
/// the disconnect (issue #136, F1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The server is shutting down. The binary's graceful shutdown drain uses
    /// this reason rather than overloading `Unregistered`.
    Shutdown,
    /// The connection never completed authentication within
    /// `websocket.auth_timeout_secs`.
    AuthTimeout,
    /// The connection's outbound queue stayed full past the configured
    /// slow-consumer timeout. Keeping it would force either unbounded
    /// buffering or silent message drops; disconnecting loudly is the only
    /// behavior that preserves the delivery contract.
    SlowConsumer,
    /// The activity reaper evicted the connection: it stopped answering the
    /// liveness expectations (`server.ping_timeout`) while still nominally
    /// open.
    ActivityTimeout,
    /// No inbound frame arrived within `websocket.idle_timeout_secs`.
    IdleTimeout,
    /// The client's room exceeded `server.inactive_room_timeout` and was
    /// deleted by maintenance. This is terminal: the deleted room cannot be
    /// resumed through a stale local assignment or reconnection token.
    RoomInactive,
    /// The connection exhausted its per-window inbound error-reply budget
    /// (`rate_limit.max_inbound_error_replies`, issue #518). Every polite
    /// per-frame reply — an `Error`, `RoomJoinFailed`, `SpectatorJoinFailed`,
    /// or `ReconnectionFailed` refusal, a room-operation or moderation
    /// failure envelope, or the `Pong` answering an application `Ping` —
    /// charges the budget, so one-write-per-reply amplification stays
    /// bounded; admitted and answered traffic carries its own budgets and
    /// never touches this gate. Close-code attribution stays best-effort
    /// when close reasons race: the first pinned reason wins (`Shutdown`
    /// aside), so a slow-consumer or authority-kick close pinned first still
    /// owns the frame, while the exhaustion side effects — rejection metric,
    /// farewell, spent window — apply regardless.
    InboundRateLimited,
    /// A fully encoded server message exceeded the configured outbound
    /// aggregate payload limit. No prefix of that application message was
    /// handed to the WebSocket sink.
    OutboundMessageTooLarge,
    /// The room's authority player removed this seated member via the
    /// `KickPlayer` room operation (issue #525). Terminal like `RoomInactive`:
    /// the seat is gone and its reconnection eligibility was discarded, so a
    /// kicked client must rejoin with a valid room code.
    Kicked,
    /// The connection was unregistered server-side (explicit disconnect,
    /// normal teardown). Socket tasks should flush whatever is already
    /// queued and exit instead of lingering until a socket timeout.
    Unregistered,
}

impl CloseReason {
    /// The WebSocket close code carried on this connection's close frame.
    ///
    /// RFC 6455 reserves 4000-4999 for private application use and defines
    /// 1009 for an oversized message; the exact assignments below are part of
    /// the documented protocol surface
    /// (docs/protocol.md, "Close codes") and must never be renumbered:
    /// clients switch on them to attribute a disconnect without needing the
    /// (best-effort) farewell `Error` frame to have survived the congested
    /// socket it escapes.
    pub fn websocket_close_code(&self) -> u16 {
        match self {
            Self::Shutdown => 4000,
            Self::AuthTimeout => 4001,
            Self::SlowConsumer => 4002,
            Self::ActivityTimeout => 4003,
            Self::IdleTimeout => 4004,
            Self::RoomInactive => 4005,
            Self::InboundRateLimited => 4006,
            Self::Kicked => 4007,
            // RFC 6455's standard "message too big" code. Unlike the private
            // operational reasons above, this condition has an exact standard
            // close-code meaning clients already understand.
            Self::OutboundMessageTooLarge => 1009,
            // A plain unregistration (leave, replaced connection, normal
            // teardown) is a normal closure, not an application fault.
            Self::Unregistered => 1000,
        }
    }

    /// Short machine-readable close-frame reason string (close frames cap
    /// the reason at 123 bytes; keep these terse and stable).
    pub fn close_frame_reason(&self) -> &'static str {
        match self {
            Self::Shutdown => "server_shutdown",
            Self::AuthTimeout => "auth_timeout",
            Self::SlowConsumer => "slow_consumer",
            Self::ActivityTimeout => "activity_timeout",
            Self::IdleTimeout => "idle_timeout",
            Self::RoomInactive => "room_inactive",
            Self::InboundRateLimited => "inbound_rate_limited",
            Self::Kicked => "kicked",
            Self::OutboundMessageTooLarge => "outbound_message_too_large",
            Self::Unregistered => "unregistered",
        }
    }
}

/// Server-side kill switch for one connection.
///
/// Held by the delivery layer (message coordinator / connection manager);
/// requesting a close wakes the connection's I/O tasks, which write a
/// best-effort error frame and tear the socket down. Every clone addresses
/// the same connection; the first requested reason wins.
///
/// Dropping *all* signal clones (the natural consequence of unregistering a
/// connection everywhere) also completes the paired
/// [`ConnectionCloseListener`], so unregistration alone is enough to end the
/// connection's I/O tasks — no message can be quietly routed into a
/// half-alive socket. `Shutdown` is the one priority reason: once process
/// drain starts, a semantic 4000 close supersedes earlier lifecycle eviction
/// reasons that raced the drain.
#[derive(Debug, Clone)]
pub struct ConnectionCloseSignal {
    tx: lite_watch::Sender<Option<ConnectionCloseRequest>>,
    #[cfg(feature = "trace-validation")]
    trace: Option<Arc<crate::trace_validation::DeliveryTraceRecorder>>,
}

#[derive(Debug, Clone, Copy)]
struct ConnectionCloseRequest {
    reason: CloseReason,
    requested_at: tokio::time::Instant,
}

impl ConnectionCloseSignal {
    /// Take the close channel's write lock once without changing the close
    /// reason.
    #[cfg(feature = "allocation-tracking")]
    pub(crate) fn warm_waiters_for_measurement(&self) {
        self.tx.send_modify(|_| {});
    }

    /// Observe close requests for this connection.
    pub(crate) fn subscribe(&self) -> ConnectionCloseListener {
        ConnectionCloseListener {
            rx: self.tx.subscribe(),
        }
    }

    /// Run cancel-safe work until the connection starts closing.
    pub(crate) async fn while_open<T>(
        &self,
        work: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        if self.requested_reason().is_some() {
            return None;
        }
        tokio::pin!(work);
        if let std::task::Poll::Ready(result) = futures_util::poll!(&mut work) {
            return Some(result);
        }

        // Only pending work needs a listener. Keep its future out of
        // the allocation for every transport report task.
        let mut close = self.subscribe();
        tokio::select! {
            biased;
            _ = Box::pin(close.closed()) => None,
            result = &mut work => Some(result),
        }
    }

    /// Whether two signals address the same physical connection.
    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }

    /// Create a connected signal/listener pair for one connection.
    pub fn channel() -> (Self, ConnectionCloseListener) {
        let (tx, rx) = lite_watch::channel(None);
        (
            Self {
                tx,
                #[cfg(feature = "trace-validation")]
                trace: None,
            },
            ConnectionCloseListener { rx },
        )
    }

    /// Create a close channel instrumented for one formal-replay trace.
    #[cfg(feature = "trace-validation")]
    #[doc(hidden)]
    pub fn channel_with_trace(
        trace: Arc<crate::trace_validation::DeliveryTraceRecorder>,
    ) -> (Self, ConnectionCloseListener) {
        let (tx, rx) = lite_watch::channel(None);
        (
            Self {
                tx,
                trace: Some(trace),
            },
            ConnectionCloseListener { rx },
        )
    }

    /// Create a signal whose listener side is discarded.
    ///
    /// Used by test paths that register clients without real socket tasks;
    /// close requests become no-ops instead of errors.
    pub fn detached() -> Self {
        Self::channel().0
    }

    /// Request the connection be closed. The first reason wins, except that
    /// `Shutdown` may supersede any previous non-shutdown reason. Returns
    /// whether this call set or upgraded the reason.
    pub fn request_close(&self, reason: CloseReason) -> bool {
        self.request_close_inner(reason, true)
    }

    fn request_close_inner(&self, reason: CloseReason, trace_lifecycle: bool) -> bool {
        #[cfg(not(feature = "trace-validation"))]
        let _ = trace_lifecycle;
        self.tx.send_if_modified(
            |current| match (current.map(|request| request.reason), reason) {
                (None, _) => {
                    // Record the lifecycle transition while the watch value is
                    // still exclusively borrowed. This preserves the same
                    // total order in the trace as competing close requests;
                    // recording after send_if_modified can invert a lifecycle
                    // winner with a delivery timeout that observed it.
                    #[cfg(feature = "trace-validation")]
                    if trace_lifecycle {
                        if reason == CloseReason::SlowConsumer {
                            // Modeled delivery-grace expiration uses the
                            // dedicated request_delivery_timeout_close path.
                            // Every other slow-consumer source (accountability,
                            // sojourn, reservation, etc.) is outside the pilot.
                            self.record_trace(
                                crate::trace_validation::DeliveryTraceAction::Unsupported,
                                None,
                                Some("unmodeled-slow-consumer-close"),
                            );
                        } else {
                            self.record_trace(
                                crate::trace_validation::DeliveryTraceAction::LifecycleClose,
                                None,
                                None,
                            );
                        }
                    }
                    *current = Some(ConnectionCloseRequest {
                        reason,
                        requested_at: tokio::time::Instant::now(),
                    });
                    true
                }
                (Some(CloseReason::Shutdown), _) => false,
                (Some(_), CloseReason::Shutdown) => {
                    #[cfg(feature = "trace-validation")]
                    if trace_lifecycle {
                        self.record_trace(
                            crate::trace_validation::DeliveryTraceAction::Unsupported,
                            None,
                            Some("shutdown-close-reason-upgrade"),
                        );
                    }
                    if let Some(request) = current {
                        request.reason = CloseReason::Shutdown;
                    }
                    true
                }
                (Some(_), _) => false,
            },
        )
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn begin_trace_delivery(&self, message: &ServerMessage) -> Option<u64> {
        self.trace
            .as_ref()
            .map(|trace| trace.begin_delivery(message))
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn record_trace(
        &self,
        action: crate::trace_validation::DeliveryTraceAction,
        delivery_id: Option<u64>,
        detail: Option<&'static str>,
    ) {
        if let Some(trace) = &self.trace {
            trace.record(action, delivery_id, detail);
        }
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn start_trace_write(
        &self,
        message: &ServerMessage,
        close_flush: bool,
    ) -> Option<u64> {
        self.trace
            .as_ref()
            .and_then(|trace| trace.start_write(message, close_flush))
    }

    /// Record one more item joining the live write in progress (a coalesced
    /// write, #1928).
    #[cfg(feature = "trace-validation")]
    pub(crate) fn feed_trace_write(&self, message: &ServerMessage) -> Option<u64> {
        self.trace
            .as_ref()
            .and_then(|trace| trace.feed_write(message))
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn finish_trace_write(&self, delivery_id: u64, close_flush: bool) {
        if let Some(trace) = &self.trace {
            trace.finish_write(delivery_id, close_flush);
        }
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn record_trace_queue_closed(&self) {
        if let Some(trace) = &self.trace {
            trace.queue_closed();
        }
    }

    #[cfg(feature = "trace-validation")]
    pub(crate) fn record_trace_grace_expired(
        &self,
        delivery_id: Option<u64>,
        initiated_close: bool,
    ) {
        self.record_trace(
            crate::trace_validation::DeliveryTraceAction::GraceExpired,
            delivery_id,
            Some(if initiated_close {
                "initiated-slow-consumer-close"
            } else {
                "close-already-requested"
            }),
        );
    }

    /// Peek the currently requested close reason, if any.
    ///
    /// The reconnection identity swap consults this after atomically removing
    /// the transient entry: a per-socket close (inactivity/idle timeout, slow
    /// consumer, teardown) requested for the transient socket must not cross
    /// the swap and kill the restored connection with a stale reason.
    pub fn requested_reason(&self) -> Option<CloseReason> {
        self.tx.borrow().map(|request| request.reason)
    }

    pub(crate) fn requested_at(&self) -> Option<tokio::time::Instant> {
        self.tx.borrow().map(|request| request.requested_at)
    }

    /// Order a synchronous queue commit before any later socket close request.
    /// The callback must not request a close or wait for asynchronous work.
    pub(crate) fn commit_if_open<T>(&self, commit: impl FnOnce() -> T) -> Option<T> {
        let reason = self.tx.borrow();
        if reason.is_some() {
            return None;
        }
        let result = commit();
        drop(reason);
        Some(result)
    }

    fn request_delivery_timeout_close(&self, delivery_id: Option<u64>) -> bool {
        #[cfg(not(feature = "trace-validation"))]
        let _ = delivery_id;
        self.tx.send_if_modified(|current| {
            let initiated_close = current.is_none();
            // Serialize the timeout action under the same watch-state borrow
            // as the first-reason decision. Otherwise two racing timeouts (or
            // a lifecycle request) can observe one order in production and
            // acquire the trace recorder in the opposite order.
            #[cfg(feature = "trace-validation")]
            self.record_trace_grace_expired(delivery_id, initiated_close);
            if initiated_close {
                *current = Some(ConnectionCloseRequest {
                    reason: CloseReason::SlowConsumer,
                    requested_at: tokio::time::Instant::now(),
                });
            }
            initiated_close
        })
    }
}

/// Listener half of [`ConnectionCloseSignal`], owned by a connection's I/O
/// tasks.
#[derive(Debug, Clone)]
pub struct ConnectionCloseListener {
    rx: lite_watch::Receiver<Option<ConnectionCloseRequest>>,
}

impl ConnectionCloseListener {
    /// Wait until the connection should close.
    ///
    /// Resolves with `Some(reason)` for an explicit close request, or `None`
    /// when every [`ConnectionCloseSignal`] clone has been dropped (i.e. the
    /// connection was unregistered from all delivery maps). Cancel-safe.
    ///
    /// Not an `async fn`: one would keep a second copy of `self` in the
    /// future, which each of a connection's tasks holds while it waits
    /// (#2019).
    #[allow(
        clippy::manual_async_fn,
        reason = "an async fn keeps a second copy of self in its future (#2019)"
    )]
    pub fn closed(&mut self) -> impl Future<Output = Option<CloseReason>> + '_ {
        async move {
            loop {
                if let Some(reason) = self.mark_requested_reason_seen() {
                    return Some(reason);
                }
                if self.rx.changed().await.is_err() {
                    // All signal holders are gone; report any reason set right
                    // before the final drop, otherwise a plain unregistration.
                    return self.requested_reason();
                }
            }
        }
    }

    /// The requested close reason, if any. Marks the current value seen, so
    /// that [`Self::closed`] then waits for a change. A function of its own
    /// so that mutation testing covers it: cargo-mutants does not change a
    /// function that returns `impl Future`.
    fn mark_requested_reason_seen(&mut self) -> Option<CloseReason> {
        self.rx.borrow_and_update().map(|request| request.reason)
    }

    /// Non-blocking peek at the requested close reason, if any.
    ///
    /// Racing futures can make a connection's write loop end on its own
    /// (queue senders dropped by unregistration) in the same instant a close
    /// reason was requested; an unbiased `select!` may then take the
    /// loop-ended arm and lose the reason — and with it the semantic close
    /// code. Terminal paths consult this before concluding "no reason".
    pub fn requested_reason(&self) -> Option<CloseReason> {
        self.rx.borrow().map(|request| request.reason)
    }
}

/// Build a room snapshot under the routing fence from the seated member ids.
///
/// The ids include a member whose connection already failed: its `PlayerLeft`
/// comes later, and the snapshot must name each player that can still leave.
pub type RoomSnapshotBuilder<'a> = Box<
    dyn FnOnce(
            Vec<PlayerId>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<Arc<ServerMessage>>> + Send + 'a>,
        > + Send
        + 'a,
>;

/// Everything the delivery layer needs to reach one connection: the bounded
/// outbound message queue plus the kill switch used when that queue cannot
/// absorb traffic.
#[derive(Debug, Clone)]
pub struct DeliverySender(DeliverySenderKind);

#[derive(Debug, Clone)]
enum DeliverySenderKind {
    Legacy(tokio::sync::mpsc::Sender<Arc<ServerMessage>>),
    Classified {
        sender: OutboundSender,
        generation: u64,
    },
}

impl From<tokio::sync::mpsc::Sender<Arc<ServerMessage>>> for DeliverySender {
    fn from(sender: tokio::sync::mpsc::Sender<Arc<ServerMessage>>) -> Self {
        Self(DeliverySenderKind::Legacy(sender))
    }
}

impl DeliverySender {
    /// The live classified outbound queue behind this sender, if any.
    /// Legacy senders have no queue to inspect; the metrics scrape uses
    /// this to sample queue depth and age without touching the write path.
    pub fn classified_queue(&self) -> Option<&OutboundSender> {
        match &self.0 {
            DeliverySenderKind::Classified { sender, .. } => Some(sender),
            DeliverySenderKind::Legacy(_) => None,
        }
    }

    #[cfg(feature = "trace-validation")]
    fn trace_projection_supported(&self) -> bool {
        match &self.0 {
            DeliverySenderKind::Legacy(_) => true,
            DeliverySenderKind::Classified { sender, .. } => !sender.delivery_classes_enabled(),
        }
    }

    pub(crate) fn classified(sender: OutboundSender) -> Self {
        Self(DeliverySenderKind::Classified {
            sender,
            generation: 0,
        })
    }

    pub(crate) fn next_generation(&self) -> Self {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => Self(DeliverySenderKind::Legacy(sender.clone())),
            DeliverySenderKind::Classified { sender, generation } => {
                Self(DeliverySenderKind::Classified {
                    sender: sender.clone(),
                    generation: generation.saturating_add(1),
                })
            }
        }
    }

    pub(crate) fn previous_generation(&self) -> Self {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => Self(DeliverySenderKind::Legacy(sender.clone())),
            DeliverySenderKind::Classified { sender, generation } => {
                Self(DeliverySenderKind::Classified {
                    sender: sender.clone(),
                    generation: generation.saturating_sub(1),
                })
            }
        }
    }

    pub(crate) fn set_protocol_version(&self, version: u16) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.set_protocol_version(version);
        }
    }

    pub(crate) fn set_game_data_format(&self, format: crate::protocol::GameDataEncoding) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.set_game_data_format(format);
        }
    }

    pub(crate) fn set_compact_game_data(&self, enabled: bool) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.set_compact_game_data(enabled);
        }
    }

    /// Record the codecs that the connection negotiated (#2057).
    pub(crate) fn set_game_data_codecs(&self, codecs: crate::protocol::compact::GameDataCodecSet) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.set_game_data_codecs(codecs);
        }
    }

    /// Record the member index that this queue generation serves (#2057),
    /// for the writer's codec stream barrier.
    pub(crate) fn record_member_index(&self, index: u32) {
        if let DeliverySenderKind::Classified { sender, generation } = &self.0 {
            sender.record_member_index(*generation, index);
        }
    }

    pub(crate) fn relay_projection(&self) -> Option<outbound_queue::RecipientWireProfile> {
        let DeliverySenderKind::Classified { sender, .. } = &self.0 else {
            return None;
        };
        Some(sender.wire_profile())
    }

    /// Whether the room transition for this physical queue generation committed.
    pub(crate) fn has_active_room_scope(&self, room_id: RoomId) -> bool {
        match &self.0 {
            DeliverySenderKind::Classified { sender, generation } => {
                sender.has_active_room_scope(*generation, room_id)
            }
            DeliverySenderKind::Legacy(_) => false,
        }
    }

    /// Whether two handles address the same physical queue generation.
    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (DeliverySenderKind::Legacy(left), DeliverySenderKind::Legacy(right)) => {
                left.same_channel(right)
            }
            (
                DeliverySenderKind::Classified {
                    sender: left,
                    generation: left_generation,
                },
                DeliverySenderKind::Classified {
                    sender: right,
                    generation: right_generation,
                },
            ) => left.same_channel(right) && left_generation == right_generation,
            _ => false,
        }
    }

    pub(crate) fn effective_data_class(
        &self,
        message: &ServerMessage,
    ) -> Option<crate::protocol::DeliveryClass> {
        let requested = if let Some(text) = message.text_game_data() {
            text.class.unwrap_or_default()
        } else {
            match message {
                // Classes on binary payloads come only from compact frames
                // (#2049); a legacy binary frame has none and is reliable.
                ServerMessage::GameDataBinary { class, .. } => class.unwrap_or_default(),
                ServerMessage::AddressedGameDataBinary { .. } => {
                    crate::protocol::DeliveryClass::Reliable
                }
                _ => return None,
            }
        };
        match &self.0 {
            DeliverySenderKind::Legacy(_) => Some(crate::protocol::DeliveryClass::Reliable),
            DeliverySenderKind::Classified { sender, .. }
                if !sender.delivery_classes_enabled()
                    || sender.reads_binary_class_as_reliable(message) =>
            {
                Some(crate::protocol::DeliveryClass::Reliable)
            }
            DeliverySenderKind::Classified { .. } => Some(requested),
        }
    }

    fn record_rejected_with_close(&self, class: crate::protocol::DeliveryClass) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.record_rejected_with_close(class);
        }
    }

    /// Count one classified item as attempted-then-abandoned queue-side
    /// without requesting a close. Used by drop-path accounting for parked
    /// deliveries that were cancelled before they could be enqueued, keeping
    /// the exported per-class conservation identity intact.
    pub(crate) fn record_cancelled_before_enqueue(&self, class: crate::protocol::DeliveryClass) {
        if let DeliverySenderKind::Classified { sender, .. } = &self.0 {
            sender.record_cancelled_before_enqueue(class);
        }
    }

    /// Test-only seam: enqueue a counter-only cumulative delivery report so
    /// tests can observe the shared queue ledger (including drop-path
    /// abandonment counts) through the receiver side.
    #[cfg(test)]
    pub(crate) fn try_enqueue_report_snapshot_for_test(&self) {
        let DeliverySenderKind::Classified { sender, .. } = &self.0 else {
            panic!("report snapshots are only defined for classified queues");
        };
        sender
            .try_enqueue_report_snapshot()
            .expect("the control lane has room for the counter-only report");
    }

    pub(crate) fn try_send(
        &self,
        message: Arc<ServerMessage>,
        room_id: Option<RoomId>,
    ) -> Result<QueueEnqueueOutcome, DeliveryTrySendError> {
        self.try_send_delivery(DeliveryMessage::new(message), room_id)
    }

    pub(crate) fn try_send_delivery(
        &self,
        delivery: DeliveryMessage,
        room_id: Option<RoomId>,
    ) -> Result<QueueEnqueueOutcome, DeliveryTrySendError> {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => {
                let (message, relay_frame_cache) = delivery.into_parts();
                sender
                    .try_send(message)
                    .map(|()| QueueEnqueueOutcome {
                        enqueued: true,
                        losses: 0,
                    })
                    .map_err(|error| match error {
                        tokio::sync::mpsc::error::TrySendError::Full(message) => {
                            DeliveryTrySendError::Full(
                                DeliveryMessage::from_parts(message, relay_frame_cache),
                                None,
                            )
                        }
                        tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                            DeliveryTrySendError::Closed
                        }
                    })
            }
            DeliverySenderKind::Classified { sender, generation } => {
                if is_delivery_transition(delivery.message()) {
                    let (message, _) = delivery.into_parts();
                    sender
                        .try_enqueue_transition(message, *generation)
                        .map_err(map_control_queue_error)
                } else if is_data_message(delivery.message()) {
                    let data = classify_outbound_data(delivery, room_id)
                        .map_err(|_| DeliveryTrySendError::InvalidMetadata)?;
                    sender
                        .try_enqueue_data_scoped(data, *generation)
                        .map_err(map_data_queue_error)
                } else {
                    let (message, _) = delivery.into_parts();
                    sender
                        .try_enqueue_control_scoped(message, room_id, *generation)
                        .map_err(map_control_queue_error)
                }
            }
        }
    }

    pub(crate) async fn send_delivery(
        &self,
        delivery: DeliveryMessage,
        room_id: Option<RoomId>,
    ) -> Result<QueueEnqueueOutcome, DeliveryTrySendError> {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => {
                let (message, _) = delivery.into_parts();
                sender
                    .send(message)
                    .await
                    .map(|()| QueueEnqueueOutcome {
                        enqueued: true,
                        losses: 0,
                    })
                    .map_err(|_| DeliveryTrySendError::Closed)
            }
            DeliverySenderKind::Classified { sender, generation } => {
                if is_delivery_transition(delivery.message()) {
                    let (message, _) = delivery.into_parts();
                    sender
                        .enqueue_transition(message, *generation)
                        .await
                        .map_err(map_control_queue_error)
                } else if is_data_message(delivery.message()) {
                    let data = classify_outbound_data(delivery, room_id)
                        .map_err(|_| DeliveryTrySendError::InvalidMetadata)?;
                    sender
                        .enqueue_data_scoped(data, *generation)
                        .await
                        .map_err(map_data_queue_error)
                } else {
                    let (message, _) = delivery.into_parts();
                    sender
                        .enqueue_control_scoped(message, room_id, *generation)
                        .await
                        .map_err(map_control_queue_error)
                }
            }
        }
    }

    /// Retry a classified delivery only when deadline evidence and admission
    /// can be checked under the same queue-state lock.
    pub(crate) fn try_send_delivery_released_before(
        &self,
        delivery: DeliveryMessage,
        room_id: Option<RoomId>,
        capacity_witness: Option<&CapacityReleaseWitness>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<QueueEnqueueOutcome>, DeliveryTrySendError> {
        match (&self.0, capacity_witness) {
            (DeliverySenderKind::Legacy(sender), _) => {
                if sender.is_closed() {
                    Err(DeliveryTrySendError::Closed)
                } else {
                    Ok(None)
                }
            }
            (DeliverySenderKind::Classified { sender, generation }, Some(witness)) => {
                let result = if is_delivery_transition(delivery.message()) {
                    let (message, _) = delivery.into_parts();
                    sender
                        .try_enqueue_transition_released_before(
                            message,
                            *generation,
                            witness,
                            deadline,
                        )
                        .map_err(map_control_queue_error)
                } else if is_data_message(delivery.message()) {
                    let data = classify_outbound_data(delivery, room_id)
                        .map_err(|_| DeliveryTrySendError::InvalidMetadata)?;
                    sender
                        .try_enqueue_data_scoped_released_before(
                            data,
                            *generation,
                            witness,
                            deadline,
                        )
                        .map_err(map_data_queue_error)
                } else {
                    let (message, _) = delivery.into_parts();
                    sender
                        .try_enqueue_control_scoped_released_before(
                            message,
                            room_id,
                            *generation,
                            witness,
                            deadline,
                        )
                        .map_err(map_control_queue_error)
                };
                result.map(Some)
            }
            (DeliverySenderKind::Classified { .. }, None) => Ok(None),
        }
    }

    pub(crate) fn try_reserve_control(
        &self,
        room_id: Option<RoomId>,
    ) -> Result<DeliveryPermit, DeliveryReserveError> {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => sender
                .clone()
                .try_reserve_owned()
                .map(|permit| DeliveryPermit::Legacy {
                    permit,
                    sender: sender.clone(),
                })
                .map_err(|error| match error {
                    tokio::sync::mpsc::error::TrySendError::Full(_) => {
                        DeliveryReserveError::Full(None)
                    }
                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                        DeliveryReserveError::Closed
                    }
                }),
            DeliverySenderKind::Classified { sender, generation } => sender
                .try_reserve_control_scoped(*generation, room_id)
                .map(|permit| DeliveryPermit::Classified {
                    permit,
                    generation: *generation,
                    room_id,
                })
                .map_err(|error| match error {
                    outbound_queue::ReserveError::Full(witness) => {
                        DeliveryReserveError::Full(Some(witness))
                    }
                    outbound_queue::ReserveError::Closed => DeliveryReserveError::Closed,
                    outbound_queue::ReserveError::Canceled => DeliveryReserveError::Canceled,
                }),
        }
    }

    pub(crate) async fn reserve_control(
        &self,
        room_id: Option<RoomId>,
    ) -> Result<DeliveryPermit, DeliveryReserveError> {
        match &self.0 {
            DeliverySenderKind::Legacy(sender) => sender
                .clone()
                .reserve_owned()
                .await
                .map(|permit| DeliveryPermit::Legacy {
                    permit,
                    sender: sender.clone(),
                })
                .map_err(|_| DeliveryReserveError::Closed),
            DeliverySenderKind::Classified { sender, generation } => sender
                .reserve_control_scoped(*generation, room_id)
                .await
                .map(|permit| DeliveryPermit::Classified {
                    permit,
                    generation: *generation,
                    room_id,
                })
                .map_err(|error| match error {
                    outbound_queue::ReserveError::Full(witness) => {
                        DeliveryReserveError::Full(Some(witness))
                    }
                    outbound_queue::ReserveError::Closed => DeliveryReserveError::Closed,
                    outbound_queue::ReserveError::Canceled => DeliveryReserveError::Canceled,
                }),
        }
    }

    /// Claim control capacity only when the matching lane's deadline witness
    /// remains valid at the instant the reservation is made.
    pub(crate) fn try_reserve_control_released_before(
        &self,
        room_id: Option<RoomId>,
        capacity_witness: Option<&CapacityReleaseWitness>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<DeliveryPermit>, DeliveryReserveError> {
        match (&self.0, capacity_witness) {
            (DeliverySenderKind::Legacy(sender), _) => {
                if sender.is_closed() {
                    Err(DeliveryReserveError::Closed)
                } else {
                    Ok(None)
                }
            }
            (DeliverySenderKind::Classified { sender, generation }, Some(witness)) => sender
                .try_reserve_control_scoped_released_before(*generation, room_id, witness, deadline)
                .map(|permit| {
                    permit.map(|permit| DeliveryPermit::Classified {
                        permit,
                        generation: *generation,
                        room_id,
                    })
                })
                .map_err(|error| match error {
                    outbound_queue::ReserveError::Full(_) => DeliveryReserveError::Full(None),
                    outbound_queue::ReserveError::Closed => DeliveryReserveError::Closed,
                    outbound_queue::ReserveError::Canceled => DeliveryReserveError::Canceled,
                }),
            (DeliverySenderKind::Classified { .. }, None) => Ok(None),
        }
    }
}

#[derive(Debug)]
pub(crate) enum DeliveryPermit {
    Legacy {
        permit: tokio::sync::mpsc::OwnedPermit<Arc<ServerMessage>>,
        sender: tokio::sync::mpsc::Sender<Arc<ServerMessage>>,
    },
    Classified {
        permit: OutboundPermit,
        generation: u64,
        room_id: Option<RoomId>,
    },
}

impl DeliveryPermit {
    pub(crate) fn send(
        self,
        message: Arc<ServerMessage>,
    ) -> Result<QueueEnqueueOutcome, Arc<ServerMessage>> {
        match self {
            Self::Legacy { permit, sender } => {
                /* Tokio permits can send after receiver close; room commits must refuse known closure. */
                if sender.is_closed() {
                    return Err(message);
                }
                permit.send(message);
                Ok(QueueEnqueueOutcome {
                    enqueued: true,
                    losses: 0,
                })
            }
            Self::Classified {
                permit,
                generation,
                room_id,
            } => permit.send_control_scoped(message, generation, room_id),
        }
    }
}

#[derive(Debug)]
pub(crate) enum DeliveryTrySendError {
    Full(DeliveryMessage, Option<CapacityReleaseWitness>),
    Closed,
    AccountabilityUnavailable,
    InvalidMetadata,
}

#[derive(Debug, Clone)]
pub(crate) enum DeliveryReserveError {
    Full(Option<CapacityReleaseWitness>),
    Closed,
    Canceled,
}

#[derive(Debug, Clone)]
pub struct ClientDeliveryHandle {
    pub sender: DeliverySender,
    pub close: ConnectionCloseSignal,
}

impl ClientDeliveryHandle {
    pub fn new(
        sender: tokio::sync::mpsc::Sender<Arc<ServerMessage>>,
        close: ConnectionCloseSignal,
    ) -> Self {
        Self {
            sender: sender.into(),
            close,
        }
    }

    pub(crate) fn classified(sender: OutboundSender, close: ConnectionCloseSignal) -> Self {
        Self {
            sender: DeliverySender::classified(sender),
            close,
        }
    }

    /// Build a generation-scoped classified handle for the allocation benchmark.
    ///
    /// Production advances generations through the connection manager. The
    /// external benchmark is a separate crate, so this feature-gated seam lets
    /// it reproduce that exact post-transition delivery path without exposing
    /// the general generation-mutating API.
    #[cfg(feature = "allocation-tracking")]
    #[doc(hidden)]
    pub fn classified_for_allocation_benchmark(
        sender: OutboundSender,
        generation: u64,
        close: ConnectionCloseSignal,
    ) -> Self {
        Self {
            sender: DeliverySender(DeliverySenderKind::Classified { sender, generation }),
            close,
        }
    }
}

fn classify_outbound_data(
    delivery: DeliveryMessage,
    room_id: Option<RoomId>,
) -> Result<OutboundData, DeliveryMessage> {
    let fields = if let Some(text) = delivery.message().text_game_data() {
        (text.from_player, text.seq, text.epoch, text.class, text.key)
    } else {
        match delivery.message() {
            ServerMessage::GameDataBinary {
                from_player,
                seq,
                epoch,
                class,
                key,
                ..
            } => (*from_player, *seq, *epoch, *class, *key),
            ServerMessage::AddressedGameDataBinary {
                room_id: addressed_room,
                ..
            } if room_id == Some(*addressed_room) => {
                return Ok(OutboundData::from_delivery(delivery, None));
            }
            _ => return Err(delivery),
        }
    };
    let (from_player, seq, epoch, class, key) = fields;
    match (room_id, seq, epoch) {
        (Some(room_id), Some(seq), Some(epoch)) => Ok(OutboundData::from_delivery(
            delivery,
            Some(DataDeliveryMetadata {
                class: class.unwrap_or_default(),
                key,
                from_player,
                room_id,
                epoch,
                seq,
            }),
        )),
        (_, None, None)
            if class.unwrap_or_default() == crate::protocol::DeliveryClass::Reliable
                && key.is_none() =>
        {
            Ok(OutboundData::from_delivery(delivery, None))
        }
        _ => Err(delivery),
    }
}

fn is_delivery_transition(message: &ServerMessage) -> bool {
    match message {
        ServerMessage::RoomJoined(_)
        | ServerMessage::RoomLeft
        | ServerMessage::Reconnected(_)
        | ServerMessage::SpectatorJoined(_)
        | ServerMessage::SpectatorLeft { .. } => true,
        ServerMessage::RoomOperationResult { result, .. } => matches!(
            result.as_ref(),
            crate::protocol::RoomOperationResult::RoomJoined(_)
                | crate::protocol::RoomOperationResult::RoomLeft
                | crate::protocol::RoomOperationResult::Reconnected(_)
                | crate::protocol::RoomOperationResult::SpectatorJoined(_)
                | crate::protocol::RoomOperationResult::SpectatorLeft { .. }
        ),
        _ => false,
    }
}

fn map_data_queue_error(error: TryEnqueueError<OutboundData>) -> DeliveryTrySendError {
    match error {
        TryEnqueueError::Full(data, witness) => {
            DeliveryTrySendError::Full(data.delivery, Some(witness))
        }
        TryEnqueueError::Closed(_) => DeliveryTrySendError::Closed,
        TryEnqueueError::AccountabilityUnavailable(_) => {
            DeliveryTrySendError::AccountabilityUnavailable
        }
        TryEnqueueError::InvalidMetadata(_) => DeliveryTrySendError::InvalidMetadata,
    }
}

fn map_control_queue_error(error: TryEnqueueError<Arc<ServerMessage>>) -> DeliveryTrySendError {
    match error {
        TryEnqueueError::Full(message, witness) => {
            DeliveryTrySendError::Full(DeliveryMessage::new(message), Some(witness))
        }
        TryEnqueueError::Closed(_) => DeliveryTrySendError::Closed,
        TryEnqueueError::AccountabilityUnavailable(_) => {
            DeliveryTrySendError::AccountabilityUnavailable
        }
        TryEnqueueError::InvalidMetadata(_) => DeliveryTrySendError::InvalidMetadata,
    }
}

/// Result of attempting to deliver one message to one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The message was enqueued on the recipient's outbound queue.
    Delivered,
    /// A v3 lossy delivery policy omitted the submitted message and queued an
    /// exact causal `DeliveryReport`; the connection remains healthy.
    AccountedDrop,
    /// A stale room-routing snapshot attempted to commit after a room-context
    /// transition fence. It is intentionally outside the new room's ledger.
    Canceled,
    /// The recipient's connection is already tearing down (its queue receiver
    /// is gone). This is a normal disconnect race, not a delivery fault.
    ChannelClosed,
    /// Outbound delivery could not make accountable progress; the message was
    /// abandoned and the recipient's connection was asked to close loudly.
    SlowConsumer,
}

/// Deliver one message to one connection without ever silently dropping it.
///
/// This is the single implementation of the server's delivery contract, used
/// by the message coordinator (relay/broadcast paths) and by the WebSocket
/// layer's direct control-message sends alike:
///
/// - fast path: apply the negotiated queue policy immediately;
/// - full reliable queue: wait (true backpressure) up to
///   `slow_consumer_timeout`, counting a backpressure event;
/// - lossy policy: atomically queue an exact prior report for every omission;
/// - timeout or lost accountability: signal a loud
///   [`CloseReason::SlowConsumer`] and report
///   [`DeliveryOutcome::SlowConsumer`]. The message is abandoned only with
///   the connection itself, never silently.
pub async fn deliver_or_disconnect(
    metrics: &std::sync::Arc<crate::metrics::ServerMetrics>,
    slow_consumer_timeout: std::time::Duration,
    player_id: &PlayerId,
    handle: &ClientDeliveryHandle,
    message: Arc<ServerMessage>,
) -> DeliveryOutcome {
    deliver_or_disconnect_in_room(
        metrics,
        slow_consumer_timeout,
        player_id,
        handle,
        message,
        None,
    )
    .await
}

pub(crate) async fn deliver_or_disconnect_in_room(
    metrics: &std::sync::Arc<crate::metrics::ServerMetrics>,
    slow_consumer_timeout: std::time::Duration,
    player_id: &PlayerId,
    handle: &ClientDeliveryHandle,
    message: Arc<ServerMessage>,
    room_id: Option<RoomId>,
) -> DeliveryOutcome {
    deliver_message_or_disconnect_in_room(
        metrics,
        slow_consumer_timeout,
        player_id,
        handle,
        DeliveryMessage::new(message),
        room_id,
    )
    .await
}

pub(crate) async fn deliver_message_or_disconnect_in_room(
    metrics: &std::sync::Arc<crate::metrics::ServerMetrics>,
    slow_consumer_timeout: std::time::Duration,
    player_id: &PlayerId,
    handle: &ClientDeliveryHandle,
    delivery: DeliveryMessage,
    room_id: Option<RoomId>,
) -> DeliveryOutcome {
    match start_message_delivery_in_room(
        metrics,
        slow_consumer_timeout,
        player_id,
        handle,
        delivery,
        room_id,
    ) {
        DeliveryStart::Complete(outcome) => outcome,
        DeliveryStart::Backpressured(pending) => {
            finish_backpressured_delivery_in_room(metrics, pending)
                .await
                .2
        }
    }
}

pub(crate) enum DeliveryStart {
    Complete(DeliveryOutcome),
    Backpressured(BackpressuredDelivery),
}

/// State retained only when the non-blocking queue attempt reports `Full`.
///
/// Splitting the attempt from the wait lets room fan-out resolve healthy
/// recipients without allocating one async future per recipient, while the
/// scalar wrapper above still uses the exact same delivery state machine.
pub(crate) struct BackpressuredDelivery {
    /// Accounting token for this attempt. `Some` means the delivery is still
    /// unresolved and dropping the struct must account for it; taken only at
    /// actual resolution, after every await point has been passed.
    attempt: Option<ParkedDeliveryAttempt>,
    /// Wait state owned by whichever future drives the park to completion.
    /// Kept separate so the future can move/borrow it freely while the
    /// cancellation guard above stays armed across every await point.
    wait: BackpressuredDeliveryWait,
}

/// Cancellation guard for one parked delivery attempt.
struct ParkedDeliveryAttempt {
    player_id: PlayerId,
    handle: ClientDeliveryHandle,
    /// Server metrics shared by every outcome of this attempt, so drop-path
    /// accounting resolves the same counter set as normal resolution even for
    /// queues that carry no embedded metrics handle.
    metrics: std::sync::Arc<crate::metrics::ServerMetrics>,
    connection_stats: Option<Arc<crate::metrics::ConnectionDeliveryStats>>,
    pending_class: Option<crate::protocol::DeliveryClass>,
    #[cfg(feature = "trace-validation")]
    trace_delivery_id: Option<u64>,
}

impl ParkedDeliveryAttempt {
    /// Resolve a cancelled park as an accounted drop.
    ///
    /// The parked delivery was cancelled before it could be enqueued (its
    /// owning broadcast/scalar/wait future was dropped mid-await). Resolve the
    /// attempt as a drop so conservation holds, and record the abandonment in
    /// the recipient's queue ledger. The recipient is NOT closed here: unlike
    /// a slow-consumer timeout this is not the recipient's fault, and
    /// latest/volatile losses are already part of the delivery model.
    fn resolve_as_cancelled_drop(self) {
        if let Some(class) = self.pending_class {
            // Pair the per-class ledger counters (attempted + abandoned): the
            // parked item was never enqueued, so nothing recorded its attempt
            // queue-side yet, and the exported conservation identity requires
            // both halves.
            self.handle.sender.record_cancelled_before_enqueue(class);
        }
        self.metrics.increment_websocket_messages_dropped();
        if let Some(stats) = &self.connection_stats {
            stats
                .dropped_for_you
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(feature = "trace-validation")]
        self.handle.close.record_trace(
            crate::trace_validation::DeliveryTraceAction::Unsupported,
            self.trace_delivery_id,
            Some("parked-delivery-cancelled"),
        );
        tracing::debug!(
            player_id = %self.player_id,
            "Parked outbound delivery abandoned before resolution; counted as dropped"
        );
    }
}

/// Delivery state owned by the future that waits out the backpressure.
struct BackpressuredDeliveryWait {
    delivery: DeliveryMessage,
    room_id: Option<RoomId>,
    deadline: Option<tokio::time::Instant>,
    capacity_witness: Option<CapacityReleaseWitness>,
    timeout: std::time::Duration,
}

impl Drop for BackpressuredDelivery {
    fn drop(&mut self) {
        if let Some(pending) = self.attempt.take() {
            pending.resolve_as_cancelled_drop();
        }
    }
}

impl BackpressuredDelivery {
    /// Take ownership of the accounting state for normal resolution, defusing
    /// the drop-path accounting.
    ///
    /// Returns `None` on double resolution, which cannot occur through the
    /// shipped API (the only caller resolves once); the caller fails closed
    /// instead of panicking, per the server's panic policy.
    fn resolve_attempt(&mut self) -> Option<ParkedDeliveryAttempt> {
        self.attempt.take()
    }
}

pub(crate) fn start_message_delivery_in_room(
    metrics: &std::sync::Arc<crate::metrics::ServerMetrics>,
    slow_consumer_timeout: std::time::Duration,
    player_id: &PlayerId,
    handle: &ClientDeliveryHandle,
    delivery: DeliveryMessage,
    room_id: Option<RoomId>,
) -> DeliveryStart {
    #[cfg(feature = "trace-validation")]
    let trace_delivery_id = handle.close.begin_trace_delivery(delivery.message());
    #[cfg(feature = "trace-validation")]
    if !handle.sender.trace_projection_supported() {
        handle.close.record_trace(
            crate::trace_validation::DeliveryTraceAction::Unsupported,
            trace_delivery_id,
            Some("v3-classified-queue"),
        );
    }
    // Conservation accounting: one attempt per call, resolved below as exactly
    // one of enqueued / channel-closed / slow-consumer drop, so the exported
    // counters can prove no delivery outcome went unrecorded.
    metrics.increment_websocket_delivery_attempts();
    // Per-connection ledger for the v3 RelayStats frame. `None` (registry
    // empty) unless `websocket.delivery_stats_interval_secs` enabled tracking,
    // so the default deployment pays one cheap map miss here. Relaxed: these
    // are monotonic diagnostics, never synchronization.
    let connection_stats = metrics.connection_delivery_stats(player_id);
    let offered_class = handle.sender.effective_data_class(delivery.message());
    let (delivery, capacity_witness) = match handle.sender.try_send_delivery(delivery, room_id) {
        Ok(outcome) => {
            #[cfg(feature = "trace-validation")]
            if trace_queue_outcome_supported(outcome) {
                handle.close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::SendFast,
                    trace_delivery_id,
                    None,
                );
            } else {
                handle.close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::Unsupported,
                    trace_delivery_id,
                    Some("classified-fast-path-outcome"),
                );
            }
            return DeliveryStart::Complete(record_queue_outcome(
                metrics,
                connection_stats.as_ref(),
                outcome,
            ));
        }
        Err(DeliveryTrySendError::Closed) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::SendChannelClosed,
                trace_delivery_id,
                None,
            );
            if let Some(class) = offered_class {
                handle.sender.record_rejected_with_close(class);
            }
            metrics.increment_websocket_deliveries_channel_closed();
            tracing::debug!(
                %player_id,
                "Recipient connection already closing; message unroutable"
            );
            return DeliveryStart::Complete(DeliveryOutcome::ChannelClosed);
        }
        Err(DeliveryTrySendError::Full(delivery, capacity_witness)) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::SendFull,
                trace_delivery_id,
                None,
            );
            (delivery, capacity_witness)
        }
        Err(DeliveryTrySendError::AccountabilityUnavailable) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_delivery_id,
                Some("accountability-unavailable"),
            );
            return DeliveryStart::Complete(fail_delivery_closed(
                metrics,
                connection_stats.as_ref(),
                player_id,
                handle,
                "Delivery accountability queue exhausted; closing recipient",
            ));
        }
        Err(DeliveryTrySendError::InvalidMetadata) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_delivery_id,
                Some("invalid-metadata"),
            );
            if let Some(class) = offered_class {
                handle.sender.record_rejected_with_close(class);
            }
            tracing::error!(%player_id, "Invalid internal outbound delivery metadata");
            return DeliveryStart::Complete(fail_delivery_closed(
                metrics,
                connection_stats.as_ref(),
                player_id,
                handle,
                "Invalid internal delivery metadata; closing recipient fail-closed",
            ));
        }
    };

    metrics.increment_websocket_backpressure_events();
    if let Some(stats) = &connection_stats {
        stats
            .backpressure_events
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let full_observed_at = capacity_witness
        .as_ref()
        .map(CapacityReleaseWitness::full_observed_at)
        .unwrap_or_else(tokio::time::Instant::now);
    DeliveryStart::Backpressured(BackpressuredDelivery {
        attempt: Some(ParkedDeliveryAttempt {
            player_id: *player_id,
            handle: handle.clone(),
            metrics: Arc::clone(metrics),
            connection_stats,
            pending_class: offered_class,
            #[cfg(feature = "trace-validation")]
            trace_delivery_id,
        }),
        wait: BackpressuredDeliveryWait {
            delivery,
            room_id,
            deadline: crate::deadline::after(full_observed_at, slow_consumer_timeout),
            capacity_witness,
            timeout: slow_consumer_timeout,
        },
    })
}

pub(crate) async fn finish_backpressured_delivery_in_room(
    metrics: &crate::metrics::ServerMetrics,
    pending: BackpressuredDelivery,
) -> (PlayerId, DeliverySender, DeliveryOutcome) {
    enum WaitResult {
        Complete(Result<QueueEnqueueOutcome, DeliveryTrySendError>),
        TimedOut,
    }

    let mut pending = pending;
    // The accounting token stays ARMED across the whole wait below. If this
    // future is cancelled mid-select, dropping `pending` resolves the attempt
    // as an accounted drop; the token is only taken after every await point
    // has been passed, so no cancellation window exists past that point.
    // (Defusing up front used to lose the resolution entirely when the wait
    // itself was dropped mid-await.)
    let Some(attempt) = pending.attempt.as_ref() else {
        // Double resolution is a programming error and unreachable through
        // the shipped API; fail closed without panicking. The delivery was
        // already accounted by whichever path resolved it first.
        tracing::error!("BackpressuredDelivery resolved more than once");
        return (
            PlayerId::nil(),
            DeliverySender::from(tokio::sync::mpsc::channel(1).0),
            DeliveryOutcome::Canceled,
        );
    };
    let sender = attempt.handle.sender.clone();
    let timeout = pending.wait.timeout;
    // The send and deadline-retry paths each need their own delivery handle:
    // the blocking send consumes one copy while parked, and the deadline
    // branch must still be able to retry with exact release evidence.
    let wait_result = {
        let deadline_retry = pending.wait.delivery.clone();
        let send = attempt
            .handle
            .sender
            .send_delivery(pending.wait.delivery.clone(), pending.wait.room_id);
        tokio::pin!(send);
        // Tokio's Timeout polls its inner future before its timer. A biased select
        // deliberately polls the deadline first so capacity that returns at or
        // after expiry cannot revive the expired logical delivery.
        tokio::select! {
            biased;
            deadline = crate::deadline::wait_until(pending.wait.deadline) => {
                match attempt.handle.sender.try_send_delivery_released_before(
                    deadline_retry,
                    pending.wait.room_id,
                    pending.wait.capacity_witness.as_ref(),
                    deadline,
                ) {
                    Ok(Some(outcome)) => WaitResult::Complete(Ok(outcome)),
                    Ok(None) | Err(DeliveryTrySendError::Full(_, _)) => WaitResult::TimedOut,
                    Err(error) => WaitResult::Complete(Err(error)),
                }
            },
            result = &mut send => WaitResult::Complete(result),
        }
    };
    // Past every await point. Defuse the drop guard before resolving so the
    // normal outcome below owns the attempt exactly once.
    let Some(attempt) = pending.resolve_attempt() else {
        tracing::error!("BackpressuredDelivery resolved more than once");
        return (
            PlayerId::nil(),
            DeliverySender::from(tokio::sync::mpsc::channel(1).0),
            DeliveryOutcome::Canceled,
        );
    };
    let ParkedDeliveryAttempt {
        player_id,
        handle,
        // The stored Arc equals the caller-supplied `metrics`; the drop path
        // uses the stored copy.
        metrics: _,
        connection_stats,
        pending_class,
        #[cfg(feature = "trace-validation")]
        trace_delivery_id,
    } = attempt;
    let outcome = match wait_result {
        WaitResult::Complete(Ok(outcome)) => {
            #[cfg(feature = "trace-validation")]
            if trace_queue_outcome_supported(outcome) {
                handle.close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::ParkedEnqueue,
                    trace_delivery_id,
                    None,
                );
            } else {
                handle.close.record_trace(
                    crate::trace_validation::DeliveryTraceAction::Unsupported,
                    trace_delivery_id,
                    Some("classified-parked-outcome"),
                );
            }
            record_queue_outcome(metrics, connection_stats.as_ref(), outcome)
        }
        WaitResult::Complete(Err(DeliveryTrySendError::Closed)) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::ParkedChannelClosed,
                trace_delivery_id,
                None,
            );
            if let Some(class) = pending_class {
                handle.sender.record_rejected_with_close(class);
            }
            metrics.increment_websocket_deliveries_channel_closed();
            tracing::debug!(%player_id, "Recipient connection closed while backpressured");
            DeliveryOutcome::ChannelClosed
        }
        WaitResult::Complete(Err(DeliveryTrySendError::AccountabilityUnavailable)) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_delivery_id,
                Some("parked-accountability-unavailable"),
            );
            fail_delivery_closed(
                metrics,
                connection_stats.as_ref(),
                &player_id,
                &handle,
                "Delivery accountability queue exhausted while waiting; closing recipient",
            )
        }
        WaitResult::Complete(Err(DeliveryTrySendError::InvalidMetadata)) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_delivery_id,
                Some("parked-invalid-metadata"),
            );
            if let Some(class) = pending_class {
                handle.sender.record_rejected_with_close(class);
            }
            tracing::error!(%player_id, "Invalid internal outbound delivery metadata after wait");
            fail_delivery_closed(
                metrics,
                connection_stats.as_ref(),
                &player_id,
                &handle,
                "Invalid internal delivery metadata; closing recipient fail-closed",
            )
        }
        WaitResult::Complete(Err(DeliveryTrySendError::Full(_, _))) => {
            #[cfg(feature = "trace-validation")]
            handle.close.record_trace(
                crate::trace_validation::DeliveryTraceAction::Unsupported,
                trace_delivery_id,
                Some("blocking-send-returned-full"),
            );
            if let Some(class) = pending_class {
                handle.sender.record_rejected_with_close(class);
            }
            tracing::error!(%player_id, "Blocking outbound send returned Full unexpectedly");
            fail_delivery_closed(
                metrics,
                connection_stats.as_ref(),
                &player_id,
                &handle,
                "Outbound queue invariant failed; closing recipient fail-closed",
            )
        }
        WaitResult::TimedOut => {
            if let Some(class) = pending_class {
                handle.sender.record_rejected_with_close(class);
            }
            // Several deliveries (e.g. concurrent broadcasts from different
            // senders) can time out against the same stuck recipient; only the
            // one that actually initiates the close counts a disconnect, so
            // the metric tallies connections rather than delivery attempts.
            // Every abandoned message counts as dropped regardless.
            #[cfg(feature = "trace-validation")]
            let initiated_close = handle
                .close
                .request_delivery_timeout_close(trace_delivery_id);
            #[cfg(not(feature = "trace-validation"))]
            let initiated_close = handle.close.request_delivery_timeout_close(None);
            // Last-straw attribution (issue #530): record the sender of the
            // reliable-class frame that initiated the recipient's close. The
            // recipient's queue may hold frames from several senders; this
            // counter is the O(1) "who pushed the frame that ended it"
            // signal, beside the per-recipient ledger.
            let reliable_trigger = initiated_close
                .then(|| reliable_class_sender(pending.wait.delivery.message()))
                .flatten();
            if initiated_close {
                metrics.increment_websocket_slow_consumer_disconnects();
                if let Some(trigger_sender) = reliable_trigger {
                    metrics.record_slow_consumer_eviction(&trigger_sender);
                }
            }
            metrics.increment_websocket_messages_dropped();
            if let Some(stats) = &connection_stats {
                stats
                    .dropped_for_you
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            tracing::warn!(
                %player_id,
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                initiated_close,
                reliable_trigger_sender = ?reliable_trigger,
                "Outbound queue full past the slow-consumer timeout; disconnecting recipient \
                 instead of silently dropping messages"
            );
            DeliveryOutcome::SlowConsumer
        }
    };
    (player_id, sender, outcome)
}

#[cfg(feature = "trace-validation")]
fn trace_queue_outcome_supported(outcome: QueueEnqueueOutcome) -> bool {
    outcome.enqueued && outcome.losses == 0
}

/// The sender of a reliable-class game-data frame, for slow-consumer
/// eviction attribution (issue #530).
///
/// Reliable frames apply sender backpressure and can systematically fill a
/// slow recipient's queue until the recipient is force-closed, while the
/// flooding sender is never penalized; attributing the close to the sender
/// of the triggering frame gives operators (and the room's authority) the
/// cause. The classification reads the frame's wire `class`, which matches
/// the recipient's effective pressure whenever the recipient negotiates the
/// classified lanes (v3): Latest supersedes and Volatile bypasses
/// backpressure there, so neither is attributed. A legacy (pre-v3)
/// recipient accumulates every data frame in its legacy lane regardless of
/// wire class, so such evictions are conservatively under-attributed — no
/// false accusations, and the eviction warning's `reliable_trigger_sender`
/// field shows `None` in exactly those cases. Binary frames are always
/// reliable-class (the binary lane has no class field).
fn reliable_class_sender(message: &crate::protocol::ServerMessage) -> Option<PlayerId> {
    if let Some(text) = message.text_game_data() {
        let reliable = text.class.unwrap_or_default() == crate::protocol::DeliveryClass::Reliable;
        return reliable.then_some(text.from_player);
    }
    match message {
        ServerMessage::GameDataBinary { from_player, .. }
        | ServerMessage::AddressedGameDataBinary { from_player, .. } => Some(*from_player),
        _ => None,
    }
}

pub(crate) fn record_queue_outcome(
    metrics: &crate::metrics::ServerMetrics,
    connection_stats: Option<&Arc<crate::metrics::ConnectionDeliveryStats>>,
    outcome: QueueEnqueueOutcome,
) -> DeliveryOutcome {
    if let Some(losses) = std::num::NonZeroU64::new(outcome.losses) {
        let losses = losses.get();
        metrics.add_websocket_messages_dropped(losses);
        if let Some(stats) = connection_stats {
            stats
                .dropped_for_you
                .fetch_add(losses, std::sync::atomic::Ordering::Relaxed);
        }
    }
    if outcome.enqueued {
        metrics.increment_websocket_deliveries_enqueued();
        if let Some(stats) = connection_stats {
            stats
                .sent_to_you
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        DeliveryOutcome::Delivered
    } else if outcome.losses > 0 {
        DeliveryOutcome::AccountedDrop
    } else {
        metrics.increment_websocket_deliveries_canceled();
        DeliveryOutcome::Canceled
    }
}

pub(crate) fn fail_delivery_closed(
    metrics: &crate::metrics::ServerMetrics,
    connection_stats: Option<&Arc<crate::metrics::ConnectionDeliveryStats>>,
    player_id: &PlayerId,
    handle: &ClientDeliveryHandle,
    log_message: &'static str,
) -> DeliveryOutcome {
    let initiated_close = handle.close.request_close(CloseReason::SlowConsumer);
    if initiated_close {
        metrics.increment_websocket_slow_consumer_disconnects();
    }
    metrics.increment_websocket_messages_dropped();
    if let Some(stats) = connection_stats {
        stats
            .dropped_for_you
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    tracing::error!(%player_id, initiated_close, "{log_message}");
    DeliveryOutcome::SlowConsumer
}

/// A routing decision whose owned fence stays held through a storage operation.
/// Unknown routing preserves the storage-only coordinator contract.
pub struct RoomMemberRouteLease {
    pub is_routed: Option<bool>,
    _fence: Box<dyn Send>,
}

impl RoomMemberRouteLease {
    /// Retain an implementation-owned routing fence with its membership result.
    pub fn new(is_routed: Option<bool>, fence: impl Send + 'static) -> Self {
        Self {
            is_routed,
            _fence: Box::new(fence),
        }
    }
}

/// A seated roster whose owned routing fence excludes membership changes.
pub struct RoomRoutesLease {
    /// `None` preserves storage-only behavior for coordinators without routing.
    pub player_ids: Option<Vec<PlayerId>>,
    _fence: Box<dyn Send>,
}

impl RoomRoutesLease {
    /// Retain the routing snapshot and its implementation-owned fence.
    pub fn new(player_ids: Option<Vec<PlayerId>>, fence: impl Send + 'static) -> Self {
        Self {
            player_ids,
            _fence: Box::new(fence),
        }
    }
}

#[async_trait::async_trait]
pub trait MessageCoordinator: Send + Sync {
    /// Whether the owned game-data handoff supports the private addressed variant.
    /// Implementations must preserve the same room, membership and FIFO fences.
    fn supports_addressed_game_data(&self) -> bool {
        false
    }

    /// Serialize the short mutation/enqueue portion of all room-derived state
    /// transitions. Implementations must use the same per-room domain as
    /// [`Self::enqueue_room_event`].
    async fn lock_room_event_mutation(&self, room_id: &RoomId) -> RoomEventMutationGuard;

    /// Fence signals and read-only snapshots against room mutations.
    /// Independent sources may share this fence. Signals serialize each source and retain
    /// the fence through delivery; informational snapshots release it before delivery.
    /// The default preserves exclusive ordering for existing coordinator implementations.
    async fn lock_room_signal(&self, room_id: &RoomId) -> RoomSignalGuard {
        RoomSignalGuard {
            _lease: RoomSignalLease::Exclusive {
                _guard: self.lock_room_event_mutation(room_id).await,
            },
        }
    }

    /// Enqueue a committed room event into the shared per-room FIFO.
    ///
    /// Callers synchronously transfer the matching mutation guard with the
    /// job, then await the returned completion only after bounded/distributed
    /// locks have been released. Implementations must retain that guard for the
    /// complete queued job and keep work independent of caller cancellation.
    fn enqueue_room_event(
        &self,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion;

    async fn send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()>;

    /// Send a reply while the caller holds the source lifecycle.
    ///
    /// The default checks close before delegating to the existing send.
    /// A coordinator with a blocking route lookup should override this method
    /// to cancel the lookup on close and check the route's socket identity.
    /// Keep delivery and cleanup owned after the send starts, because the
    /// existing send contract permits side effects before completion.
    #[doc(hidden)]
    async fn send_to_player_on_socket(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        if close.requested_reason().is_some() {
            return Ok(());
        }
        self.send_to_player(player_id, message).await
    }

    /// Deliver only while `player_id` is currently routed in `room_id`.
    /// Production also generation-scopes the enqueue, so a leave/reconnect
    /// after recipient lookup cancels the stale delivery at queue commit.
    async fn send_to_player_in_room(
        &self,
        player_id: &PlayerId,
        _room_id: &RoomId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        self.send_to_player(player_id, message).await?;
        Ok(true)
    }

    /// Check the sender's current membership at the room-scoped enqueue.
    /// Implementations that wait for recipient capacity must evaluate
    /// `should_send` again under their routing gate at queue commit. The
    /// fallback is for simple coordinators with immediate room sends.
    async fn send_to_player_in_room_if(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        if !should_send() {
            return Ok(false);
        }
        self.send_to_player_in_room(player_id, room_id, message)
            .await
    }

    /// Conditional room delivery with a known seated sender. The in-memory
    /// coordinator cancels capacity waits on sender close and orders queue
    /// admission against that close request.
    /// Coordinators without local connection state rely on the supplied
    /// predicate to check sender liveness.
    fn send_to_player_in_room_from_if<'a>(
        &'a self,
        player_id: &'a PlayerId,
        room_id: &'a RoomId,
        _from: &'a PlayerId,
        message: Arc<ServerMessage>,
        should_send: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>> {
        self.send_to_player_in_room_if(player_id, room_id, message, should_send)
    }

    /// Conditional delivery with the source socket already known to the caller.
    /// A local coordinator can observe its close even before resolving routes.
    #[doc(hidden)]
    fn send_to_player_in_room_from_socket_if<'a>(
        &'a self,
        player_id: &'a PlayerId,
        room_id: &'a RoomId,
        from: &'a PlayerId,
        _source_close: &'a ConnectionCloseSignal,
        message: Arc<ServerMessage>,
        should_send: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>> {
        self.send_to_player_in_room_from_if(player_id, room_id, from, message, should_send)
    }

    /// Snapshot player ids currently published in room routing. `None` means a
    /// lightweight test/distributed implementation does not model local
    /// routing; production returns `Some` under its routing locks.
    async fn routed_player_ids(&self, _room_id: &RoomId) -> anyhow::Result<Option<Vec<PlayerId>>> {
        Ok(None)
    }

    /// Read two seated routes from one routing snapshot, in argument order.
    /// `None` retains the unknown-routing contract of [`Self::routed_player_ids`].
    /// Backends may check the pair directly without collecting the room roster.
    async fn routed_player_pair(
        &self,
        room_id: &RoomId,
        first: &PlayerId,
        second: &PlayerId,
    ) -> anyhow::Result<Option<[bool; 2]>> {
        Ok(self
            .routed_player_ids(room_id)
            .await?
            .map(|members| [members.contains(first), members.contains(second)]))
    }

    /// Hold the seated routing snapshot through a room state mutation.
    /// Known-routing implementations must retain a fence that excludes route changes.
    async fn lease_room_routes(&self, room_id: &RoomId) -> anyhow::Result<RoomRoutesLease> {
        if self.routed_player_ids(room_id).await?.is_some() {
            anyhow::bail!("Known routing requires a fenced room roster lease");
        }
        Ok(RoomRoutesLease::new(None, ()))
    }

    /// Hold a member's routing decision through an authority storage operation.
    /// The default accepts only unknown routing. Coordinators that report routes
    /// must override this method and retain the fence that excludes route removal.
    async fn lease_room_member_route(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<RoomMemberRouteLease> {
        if self
            .routed_player_pair(room_id, player_id, player_id)
            .await?
            .is_some()
        {
            anyhow::bail!("Known routing requires a fenced room member lease");
        }
        Ok(RoomMemberRouteLease::new(None, ()))
    }

    /// Deliver a room-scoped control frame only if routing still contains the
    /// exact member set used to build it.
    async fn send_to_player_in_room_if_members(
        &self,
        player_id: &PlayerId,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        if let Some(mut routed) = self.routed_player_ids(room_id).await? {
            let mut expected = expected_members.to_vec();
            routed.sort_unstable();
            expected.sort_unstable();
            if routed != expected {
                return Ok(false);
            }
        }
        self.send_to_player_in_room(player_id, room_id, message)
            .await
    }

    async fn send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<bool> {
        if *drain.borrow() || !should_send() {
            return Ok(false);
        }
        self.send_to_player(player_id, message).await?;
        Ok(true)
    }

    /// Best-effort, non-waiting delivery for pre-close farewells.
    ///
    /// Use ONLY for advisory frames sent to a connection that is about to be
    /// terminated (reaper eviction, timeout notices): a full queue must
    /// neither delay the teardown nor reclassify the close as a
    /// slow-consumer disconnect — the close itself, with its lifecycle
    /// reason, is the authoritative signal. Returns whether the message was
    /// enqueued. The in-memory coordinator also skips the send if it cannot
    /// read the route immediately.
    ///
    /// CONTRACT: implementations must not wait on recipient queue capacity.
    /// There is deliberately no default implementation — falling back to the
    /// reliable (backpressured) path would silently violate this contract.
    async fn try_send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool>;

    /// Best-effort delivery guarded by caller-owned state that may change while
    /// the coordinator awaits its routing lookup.
    ///
    /// Implementations should evaluate `should_send` immediately before the
    /// non-blocking enqueue, after any awaited lookup/lock acquisition. The
    /// default keeps test doubles simple; production coordinators override it
    /// to close the awaited-lookup race.
    async fn try_send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        if !should_send() {
            return Ok(false);
        }
        self.try_send_to_player(player_id, message).await
    }

    async fn broadcast_to_room(
        &self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()>;

    async fn broadcast_to_room_except(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()>;

    /// Broadcast a room-uniform event after committing its replay hook.
    ///
    /// Production implementations should run `before_send` while holding the
    /// same routing snapshot guard used to decide live recipients. This orders
    /// reconnect registration against the pair as one operation: a reconnecting
    /// socket observes the event through replay or live delivery, never both.
    /// Hook implementations must not call back into `MessageCoordinator` or
    /// await work that can depend on its routing locks.
    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool>;

    /// Commit a room broadcast only if routing still contains the exact member
    /// set used to build the payload.
    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool>;

    /// Atomically publish an ordered set of per-recipient room control frames.
    ///
    /// Implementations must reserve capacity for every frame, revalidate the
    /// exact routed member and connection-generation snapshot, and only then
    /// run `before_send` under the final routing guard. An error or `false`
    /// result from the hook must release every reservation without delivering a
    /// frame. Once the hook succeeds, frames are committed phase-by-phase so no
    /// tailored second frame can precede another member's uniform first frame.
    /// `spectator_messages` contains only public lifecycle frames, committed in
    /// those same phases to observer routes. Observers never enter the exact
    /// seated membership set or receive per-member session plans.
    /// A valid production configuration provides at least two control slots per
    /// recipient; implementations must reject batches beyond these two phases.
    /// `after_first_phase` runs exactly once between those phases under the same
    /// routing guard and receives the number of seated phase-zero frames that failed.
    /// Observer failures use per-connection delivery metrics and close handling;
    /// they never change game confirmation or the transaction outcome.
    /// Returning `false` cancels all reserved later-phase frames; returning
    /// `true` commits them even when phase zero degraded. Neither callback may
    /// call back into `MessageCoordinator` or wait on routing.
    async fn commit_room_messages_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        recipient_messages: Vec<RoomRecipientMessages>,
        spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>>
                + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> anyhow::Result<RoomMessageTransactionOutcome>;

    /// Fail the next route-pair lookup in a signaling regression.
    #[cfg(test)]
    fn fail_next_routed_player_pair_for_test(&self) {}

    /// Inject persistent room-transaction failures in unit tests that verify
    /// fail-closed publication recovery. Production implementations never
    /// expose or consult this hook.
    #[cfg(test)]
    fn fail_room_transactions_for_test(&self, _fail: bool) {}

    /// Inject a bounded number of `RoutingChanged` transaction outcomes in
    /// unit tests that verify publication retry-loop behavior (the next that
    /// many commits report a routing change, then commits proceed normally).
    /// Production implementations never expose or consult this hook.
    #[cfg(test)]
    fn fail_room_transactions_with_routing_changed_for_test(&self, _times: u32) {}

    /// Conditionally broadcast a committed room event after running a replay hook.
    ///
    /// Production implementations may run `before_send` while holding routing
    /// locks or equivalent recipient-snapshot guards so replay recording and
    /// live delivery stay in one critical section. Hook implementations must
    /// not call back into `MessageCoordinator` or await work that can depend on
    /// those locks.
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
    ) -> anyhow::Result<bool>;

    /// Build and broadcast a room message while the implementation still holds
    /// the room-routing snapshot lock.
    ///
    /// The in-memory coordinator overrides this for v3 game-data stamping: the
    /// sender's next `(epoch, seq)` must be allocated in the same critical
    /// section that snapshots recipients, so a reconnect baseline can never
    /// observe a stamp whose broadcast has not yet chosen whether the restored
    /// socket is a recipient. The builder returns `None` when the sender was
    /// concurrently unregistered before stamp allocation; that relay is then
    /// canceled instead of exposing unstamped data. This owned, boxed builder
    /// remains the compatibility seam for downstream coordinator callers and
    /// implementations. Test coordinators that do not model concurrent routing
    /// can use this fallback.
    async fn broadcast_to_room_except_with_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: Box<dyn FnOnce() -> Option<Arc<ServerMessage>> + Send + 'a>,
    ) -> anyhow::Result<()> {
        if let Some(message) = build_message() {
            self.broadcast_to_room_except(room_id, except_player, message)
                .await?;
        }
        Ok(())
    }

    /// Borrow a one-shot room-message builder while the implementation still
    /// holds the room-routing snapshot lock.
    ///
    /// This additive hot-path seam has the same ordering and cancellation
    /// contract as [`Self::broadcast_to_room_except_with_message`] without
    /// requiring the caller to allocate a builder box. Because `FnOnce` is not
    /// callable through a borrowed trait object, callers adapt it to `FnMut`
    /// and must return `None` after its first invocation. Implementations must
    /// invoke the builder at most once.
    async fn broadcast_to_room_except_with_borrowed_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<Arc<ServerMessage>> + Send),
    ) -> anyhow::Result<()> {
        if let Some(message) = build_message() {
            self.broadcast_to_room_except(room_id, except_player, message)
                .await?;
        }
        Ok(())
    }

    /// Build an owned room message while the implementation holds its routing
    /// snapshot, without first allocating an `Arc<ServerMessage>`.
    ///
    /// The in-memory implementation uses this additive production hot-path
    /// seam to co-own a repeated-projection relay and its wire cache in one
    /// allocation. Other implementations retain the exact compatibility
    /// behavior by wrapping the built message before ordinary broadcast.
    async fn broadcast_to_room_except_with_borrowed_owned_message<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> anyhow::Result<()> {
        if let Some(message) = build_message() {
            if matches!(message, ServerMessage::AddressedGameDataBinary { .. }) {
                anyhow::bail!("Coordinator does not support addressed game data");
            }
            self.broadcast_to_room_except(room_id, except_player, Arc::new(message))
                .await?;
        }
        Ok(())
    }

    /// Try the healthy game-data handoff without allocating an async-trait
    /// future.
    ///
    /// Implementations must not invoke `build_message` when returning
    /// [`ImmediateGameDataBroadcast::Unavailable`] or
    /// [`ImmediateGameDataBroadcast::OrderingBlocked`], because the caller will
    /// retry through [`Self::broadcast_to_room_except_with_borrowed_owned_message`].
    /// The default preserves compatibility for coordinators without a
    /// synchronous routing snapshot.
    #[doc(hidden)]
    fn try_broadcast_to_room_except_with_borrowed_owned_message<'a>(
        &'a self,
        _room_id: &RoomId,
        _except_player: &PlayerId,
        _build_message: &mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> ImmediateGameDataBroadcast<'a> {
        ImmediateGameDataBroadcast::Unavailable
    }

    /// Start the game-data contention-fallback enqueue and return its
    /// backpressured completion without awaiting it.
    ///
    /// Production callers hold the sender's source lifecycle gate across this
    /// call and release it before awaiting an
    /// [`RelayEnqueueOutcome::AwaitFinish`] completion (issue #686), so the
    /// stamp allocation and enqueue must complete inside this call — the
    /// stamp must not be allocated after the sender's identity may have
    /// changed. The default runs the whole compatibility
    /// enqueue-plus-finish path and reports it as already finished. The
    /// in-memory production coordinator splits its contention fallback so
    /// only the backpressured drain remains for the caller to await.
    #[doc(hidden)]
    fn enqueue_relay_broadcast_after_contention<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> Pin<Box<dyn Future<Output = RelayEnqueueOutcome<'a>> + Send + 'a>> {
        // Copy the small route keys so the compatibility future never
        // borrows the caller's frame beyond the builder it owns.
        let room_id = *room_id;
        let except_player = *except_player;
        Box::pin(async move {
            let result = self.broadcast_to_room_except_with_borrowed_owned_message(
                &room_id,
                &except_player,
                build_message,
            );
            RelayEnqueueOutcome::Finished(result.await)
        })
    }

    /// Let an observed socket close release pre-stamp routing waits.
    ///
    /// Coordinators that own an uninterrupted enqueue and finish can keep
    /// their existing behavior. The in-memory coordinator ends only the
    /// wait for routing and keeps any delivery that already has a stamp.
    #[doc(hidden)]
    fn enqueue_relay_broadcast_after_contention_with_close<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        _source_close: Option<&'a ConnectionCloseSignal>,
        build_message: &'a mut (dyn FnMut() -> Option<ServerMessage> + Send),
    ) -> Pin<Box<dyn Future<Output = RelayEnqueueOutcome<'a>> + Send + 'a>> {
        self.enqueue_relay_broadcast_after_contention(room_id, except_player, build_message)
    }

    async fn register_local_client(
        &self,
        player_id: PlayerId,
        room_id: Option<RoomId>,
        delivery: ClientDeliveryHandle,
    ) -> anyhow::Result<()>;

    /// Capture a room member's terminal relay watermark and remove its route
    /// as one operation relative to room-recipient snapshots and relay-stamp
    /// allocation. `clear_assignment` must synchronously clear the matching
    /// connection-manager membership and return `(delivery, epoch, seq)`.
    /// If it returns `None`, only the named room route may be removed: the
    /// player may already have a live route in another room or the lobby.
    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        clear_assignment: Box<dyn FnOnce() -> Option<(ClientDeliveryHandle, u32, u64)> + Send + 'a>,
    ) -> anyhow::Result<Option<(u32, u64)>>;

    /// Queue an initial message on a room-bound connection before it becomes
    /// visible to room broadcasts.
    ///
    /// The in-memory coordinator overrides this to hold the same room-routing
    /// write lock used by registration while `build_message` runs, so a
    /// reconnect baseline can be captured, queued, and registered without a
    /// broadcast observing the connection halfway through the transition. Test
    /// coordinators that do not model concurrent routing may use this fallback.
    async fn register_local_client_with_initial_message<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        build_message: Box<dyn FnOnce() -> Arc<ServerMessage> + Send + 'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        let message = build_message();
        let Some(result) = delivery
            .close
            .commit_if_open(|| delivery.sender.try_send(message, Some(room_id)))
        else {
            return Ok(DeliveryOutcome::Canceled);
        };
        let outcome = match result {
            Ok(outcome) if outcome.enqueued => DeliveryOutcome::Delivered,
            Ok(outcome) if outcome.losses > 0 => DeliveryOutcome::AccountedDrop,
            Ok(_) => DeliveryOutcome::Canceled,
            Err(DeliveryTrySendError::Closed) => DeliveryOutcome::ChannelClosed,
            Err(
                DeliveryTrySendError::Full(_, _)
                | DeliveryTrySendError::AccountabilityUnavailable
                | DeliveryTrySendError::InvalidMetadata,
            ) => {
                delivery.close.request_close(CloseReason::SlowConsumer);
                DeliveryOutcome::SlowConsumer
            }
        };

        if outcome == DeliveryOutcome::Delivered {
            self.register_local_client(player_id, Some(room_id), delivery)
                .await?;
        }

        Ok(outcome)
    }

    /// Async-builder variant of
    /// [`Self::register_local_client_with_initial_message`].
    ///
    /// Production uses this for reconnection: the replay baseline is fetched
    /// while the room-routing registration lock is held, so replay capture,
    /// initial-frame enqueue, and room routing registration are one ordered
    /// transition relative to live room broadcasts.
    async fn register_local_client_with_initial_message_async<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        commit_gate: Option<&'a std::sync::Mutex<()>>,
        _drain: Option<tokio::sync::watch::Receiver<bool>>,
        build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        // Only a coordinator that implements the atomic commit path can
        // accept a drain-gated reconnect. Refuse a fallback implementation
        // before it can enqueue a baseline outside that gate.
        if commit_gate.is_some() {
            anyhow::bail!("coordinator does not support drain-gated reconnect commit");
        }
        let message = build_message(vec![player_id]).await?;
        if !should_commit() {
            return Ok(DeliveryOutcome::Canceled);
        }
        self.register_local_client_with_initial_message(
            player_id,
            room_id,
            delivery,
            Box::new(move || message),
        )
        .await
    }

    /// Publish a read-only room recipient after its fenced snapshot. Production
    /// excludes this role from seated membership checks and personalized plans.
    /// Custom coordinators must implement the snapshot fence and observer role;
    /// the default refuses admission before delivering a misleading baseline.
    async fn register_local_spectator_with_initial_message_async<'a>(
        &'a self,
        _player_id: PlayerId,
        _room_id: RoomId,
        _delivery: ClientDeliveryHandle,
        _should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        _commit_gate: Option<&'a std::sync::Mutex<()>>,
        _drain: Option<tokio::sync::watch::Receiver<bool>>,
        _build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        anyhow::bail!("coordinator does not support read-only spectator publication")
    }

    async fn unregister_local_client(&self, player_id: &PlayerId) -> anyhow::Result<()>;

    async fn should_process_message(
        &self,
        message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<bool>;

    async fn mark_message_processed(
        &self,
        message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()>;

    async fn handle_bus_message(
        &self,
        message: crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()>;

    async fn handle_membership_update(
        &self,
        update: crate::coordination::MembershipUpdate,
    ) -> anyhow::Result<()> {
        let _ = update;
        Ok(())
    }
}

/// Membership-update extension seam for a future remote coordinator.
#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
pub struct MembershipUpdate {
    #[allow(dead_code)]
    pub instance_id: String,
}

#[cfg(test)]
mod room_signal_tests;

#[cfg(test)]
mod tests {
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
        for (phase, expected_index) in [(0, None), (1, None), (2, Some(0)), (3, Some(1)), (4, None)]
        {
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

        let second_guard =
            tokio::time::timeout(ROOM_EVENT_PROGRESS_TIMEOUT, sequencer.lock(room_id))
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

        async fn routed_player_ids(
            &self,
            _room_id: &RoomId,
        ) -> anyhow::Result<Option<Vec<PlayerId>>> {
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
            self.broadcasts_except.lock().await.push((
                *room_id,
                *except_player,
                (*message).clone(),
            ));
            Ok(())
        }

        async fn broadcast_to_room_with_hook<'a>(
            &'a self,
            room_id: &RoomId,
            message: Arc<ServerMessage>,
            before_send: Box<
                dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a,
            >,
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
            before_send: Box<
                dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a,
            >,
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
            before_send: Box<
                dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a,
            >,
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
            clear_assignment: Box<
                dyn FnOnce() -> Option<(ClientDeliveryHandle, u32, u64)> + Send + 'a,
            >,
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
                .broadcast_to_room_except_with_borrowed_message(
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
            .register_local_client_with_initial_message(
                player,
                room_id,
                handle,
                Box::new(test_message),
            )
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
                Box::new(|| {
                    game_data_message(Some(2), Some(1), Some(DeliveryClass::Volatile), None)
                }),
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
        let (sender, mut receiver) =
            outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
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
        let (sender, mut receiver) =
            outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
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
        let (sender, mut receiver) =
            outbound_queue::channel_with_metrics(1, 1, Arc::clone(&metrics));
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
}
