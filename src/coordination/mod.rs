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
    tx: lite_watch::Sender<Option<Box<ConnectionCloseRequest>>>,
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
        self.tx.send_if_modified(|current| {
            match (current.as_deref().map(|request| request.reason), reason) {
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
                    *current = Some(Box::new(ConnectionCloseRequest {
                        reason,
                        requested_at: tokio::time::Instant::now(),
                    }));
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
                    if let Some(request) = current.as_deref_mut() {
                        request.reason = CloseReason::Shutdown;
                    }
                    true
                }
                (Some(_), _) => false,
            }
        })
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
        self.tx.borrow().as_deref().map(|request| request.reason)
    }

    pub(crate) fn requested_at(&self) -> Option<tokio::time::Instant> {
        self.tx
            .borrow()
            .as_deref()
            .map(|request| request.requested_at)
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
                *current = Some(Box::new(ConnectionCloseRequest {
                    reason: CloseReason::SlowConsumer,
                    requested_at: tokio::time::Instant::now(),
                }));
            }
            initiated_close
        })
    }
}

/// Listener half of [`ConnectionCloseSignal`], owned by a connection's I/O
/// tasks.
#[derive(Debug, Clone)]
pub struct ConnectionCloseListener {
    rx: lite_watch::Receiver<Option<Box<ConnectionCloseRequest>>>,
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
        self.rx
            .borrow_and_update()
            .as_deref()
            .map(|request| request.reason)
    }

    /// Non-blocking peek at the requested close reason, if any.
    ///
    /// Racing futures can make a connection's write loop end on its own
    /// (queue senders dropped by unregistration) in the same instant a close
    /// reason was requested; an unbiased `select!` may then take the
    /// loop-ended arm and lose the reason — and with it the semantic close
    /// code. Terminal paths consult this before concluding "no reason".
    pub fn requested_reason(&self) -> Option<CloseReason> {
        self.rx.borrow().as_deref().map(|request| request.reason)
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
    #[cfg(signal_fish_repository_tests)]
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

    /// Send a source refusal on a socket whose close cancels pending capacity.
    ///
    /// The in-memory coordinator cancels a backpressured reply wait when the
    /// source closes and accounts the pending delivery as dropped. A started
    /// coordinator delivery still owns its completion.
    #[doc(hidden)]
    async fn send_refusal_on_socket(
        &self,
        player_id: &PlayerId,
        close: &ConnectionCloseSignal,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        self.send_to_player_on_socket(player_id, close, message)
            .await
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

#[cfg(all(test, signal_fish_repository_tests))]
mod room_signal_tests;

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "coordination_tests.rs"]
mod tests;
