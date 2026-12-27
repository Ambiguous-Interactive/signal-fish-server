use crate::coordination::lite_watch;
use crate::coordination::outbound_queue::{
    self, OutboundReceiver, OutboundSender, TryEnqueueError, TryReceiveError,
};
use crate::coordination::{
    deliver_or_disconnect, ClientDeliveryHandle, CloseReason, ConnectionCloseListener,
    ConnectionCloseSignal, DeliveryOutcome,
};
use crate::protocol::compact::GameDataCodecSet;
use crate::protocol::{
    ClientMessage, ErrorCode, GameDataEncoding, GameDataLimitPayload, PlayerId,
    PlayerNameRulesPayload, ProtocolInfoPayload, RateLimitInfo, ServerMessage,
    ADDRESSED_BINARY_GAME_DATA_CAPABILITY, COMPACT_GAME_DATA_CAPABILITY,
    GAME_DATA_CODECS_CAPABILITY, PROTOCOL_INFO_TRANSPORT_WEBSOCKET, ROOM_OPERATION_IDS_CAPABILITY,
    SPECTATOR_RELAY_CAPABILITY,
};
#[cfg(test)]
use crate::protocol::{Topology, Transport};
use crate::protocol_core::{decide_handshake_version, HandshakeVersionDecision};
use crate::server::{
    AddressedTarget, ClientLifecycle, EnhancedGameServer, NegotiatedProtocol, RegisterClientError,
    SocketTaskGuard,
};
#[cfg(test)]
use crate::session_capability::dedup_preserving_order;
use crate::session_capability::negotiate_capabilities;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rand::RngExt;
use std::future::Future;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, RwLock};
use tokio::time::Instant;

use super::batching::{
    classify_send_error, complete_selected_write, guard_reliable_sojourn, send_batch, send_queued,
    write_live_selection, MessageBatcher, QueueWriteError, WritePhase,
};
use super::ping_mailbox::ping_mailbox;
use super::sending::{
    send_immediate_server_message, write_pending_unsupported_report, ImmediateSendError,
};
use super::socket_child::{Child, ChildError, ChildHandle, ChildSpawner};
use super::token_binding::{
    parse_binary_message, parse_client_text_frame, parse_compact_binary_message,
    TokenBindingHandshake,
};
use super::{
    complete_before_deadline, deadline_after, CONNECTION_CLOSE_WRITE_TIMEOUT as CLOSE_WRITE_TIMEOUT,
};

const SERVER_PING_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
enum SocketFailureKind {
    SupervisorPanic,
    SupervisorReconnected,
    SupervisorBeforeTasks,
    ReaderAbort,
    WriterAbort,
    PingAbort,
    StatsAbort,
}

#[cfg(test)]
struct SocketFailureInjection {
    kind: SocketFailureKind,
    player_id: std::sync::Mutex<Option<PlayerId>>,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
static SOCKET_FAILURE_INJECTIONS: std::sync::LazyLock<
    dashmap::DashMap<String, Arc<SocketFailureInjection>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
static RECEIVE_OWNERSHIP_PAUSES: std::sync::LazyLock<
    dashmap::DashMap<PlayerId, Arc<ReceiveOwnershipPause>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
struct ReceiveOwnershipPause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    finished: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
struct ReceiveFrameCompletion(Arc<ReceiveOwnershipPause>);

#[cfg(all(test, signal_fish_repository_tests))]
impl Drop for ReceiveFrameCompletion {
    fn drop(&mut self) {
        self.0.finished.notify_one();
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
fn arm_receive_ownership_pause(player_id: PlayerId) -> Arc<ReceiveOwnershipPause> {
    let pause = Arc::new(ReceiveOwnershipPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        finished: tokio::sync::Notify::new(),
    });
    RECEIVE_OWNERSHIP_PAUSES.insert(player_id, Arc::clone(&pause));
    pause
}

/// What the receive loop does after one of its boxed steps.
enum ReceiveLoop {
    Break,
    Continue,
    Proceed,
}

/// A connection's tasks that live as long as the connection (#2019).
#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Clone, Copy, Debug)]
enum LongLivedTask {
    Supervisor,
    Send,
    Receive,
    Ping,
}

/// The size of each long-lived task's future, recorded where it is spawned,
/// for each connection by its request id. One test process can run several
/// connections at once, and two of them can have the same peer address, so a
/// test reads only the sizes of its own connection's request id.
#[cfg(all(test, signal_fish_repository_tests))]
static LONG_LIVED_TASK_FUTURE_BYTES: std::sync::LazyLock<dashmap::DashMap<String, [usize; 4]>> =
    std::sync::LazyLock::new(dashmap::DashMap::new);

/// Takes the request id by value: a borrowed copy in the supervisor would
/// stay in its future's state, and the test would measure a larger future.
#[cfg(all(test, signal_fish_repository_tests))]
fn record_long_lived_task_future<F>(request_id: String, task: LongLivedTask, future: &F) {
    let mut sizes = LONG_LIVED_TASK_FUTURE_BYTES.entry(request_id).or_default();
    let size = &mut sizes[task as usize];
    *size = (*size).max(std::mem::size_of_val(future));
}

#[cfg(all(test, signal_fish_repository_tests))]
static WRITER_SELECTION_PAUSES: std::sync::LazyLock<
    dashmap::DashMap<PlayerId, Arc<WriterSelectionPause>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
struct WriterSelectionPause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    queue: std::sync::Mutex<Option<outbound_queue::OutboundSender>>,
}

#[cfg(all(test, signal_fish_repository_tests))]
struct WriterSelectionPauseRegistration {
    player_id: PlayerId,
    pause: Arc<WriterSelectionPause>,
}

#[cfg(all(test, signal_fish_repository_tests))]
impl Drop for WriterSelectionPauseRegistration {
    fn drop(&mut self) {
        WRITER_SELECTION_PAUSES.remove(&self.player_id);
        self.pause.release.notify_one();
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
fn arm_writer_selection_pause(player_id: PlayerId) -> WriterSelectionPauseRegistration {
    let pause = Arc::new(WriterSelectionPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        queue: std::sync::Mutex::new(None),
    });
    WRITER_SELECTION_PAUSES.insert(player_id, Arc::clone(&pause));
    WriterSelectionPauseRegistration { player_id, pause }
}

async fn send_outbound_too_large_close(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
) {
    let reason = CloseReason::OutboundMessageTooLarge;
    let close_frame = Message::Close(Some(axum::extract::ws::CloseFrame {
        code: reason.websocket_close_code(),
        reason: reason.close_frame_reason().into(),
    }));
    let _ = tokio::time::timeout(CLOSE_WRITE_TIMEOUT, sender.send(close_frame)).await;
}

async fn handle_immediate_send_error(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    error: &ImmediateSendError,
) {
    if matches!(error, ImmediateSendError::MessageTooLarge { .. }) {
        send_outbound_too_large_close(sender).await;
    }
}

/// Refuse a WebSocket registration that failed admission (per-IP cap or the
/// server-wide ceiling): best-effort token-binding challenge, one `Error`
/// frame, then a bounded close. Shared by both admission-refusal variants so
/// their wire behavior stays identical.
async fn refuse_websocket_registration(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    token_binding: Option<&TokenBindingHandshake>,
    addr: SocketAddr,
    refusal_message: String,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) {
    if !send_token_binding_challenge(sender, token_binding, addr, max_outbound_message_size).await {
        return;
    }
    let error_message = ServerMessage::Error {
        message: refusal_message,
        error_code: Some(ErrorCode::TooManyConnections),
    };
    match tokio::time::timeout(
        CLOSE_WRITE_TIMEOUT,
        send_immediate_server_message(sender, &error_message, max_outbound_message_size, metrics),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            handle_immediate_send_error(sender, &err).await;
            tracing::debug!(
                client_addr = %addr,
                error = %err,
                "Failed to send connection-limit error frame"
            );
        }
        Err(_elapsed) => {
            tracing::debug!(
                client_addr = %addr,
                "Timed out sending connection-limit error frame"
            );
        }
    }
    match tokio::time::timeout(CLOSE_WRITE_TIMEOUT, sender.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::debug!(
                client_addr = %addr,
                error = %err,
                "Failed to close connection-limited WebSocket registration"
            );
        }
        Err(_elapsed) => {
            tracing::debug!(
                client_addr = %addr,
                "Timed out closing connection-limited WebSocket registration"
            );
        }
    }
}

/// Convert a relative duration into an absolute deadline without changing an
/// overflow into an already-expired instant.
fn checked_deadline(start: Instant, duration: Duration) -> Instant {
    crate::deadline::saturating_after(start, duration)
}

fn random_ping_nonce() -> u64 {
    let mut rng = rand::rng();
    loop {
        let nonce = rng.random::<u64>();
        if nonce != 0 {
            return nonce;
        }
    }
}

async fn send_token_binding_challenge(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    binding: Option<&TokenBindingHandshake>,
    addr: SocketAddr,
    max_outbound_message_size: usize,
) -> bool {
    let Some(binding) = binding else {
        return true;
    };
    let challenge = serde_json::json!({
        "type": "TokenBindingChallenge",
        "data": binding.challenge,
    });
    let challenge = challenge.to_string();
    if challenge.len() > max_outbound_message_size {
        tracing::error!(
            client_addr = %addr,
            size = challenge.len(),
            max = max_outbound_message_size,
            "Token-binding challenge exceeds outbound message-size limit"
        );
        send_outbound_too_large_close(sender).await;
        return false;
    }
    match tokio::time::timeout(
        CLOSE_WRITE_TIMEOUT,
        sender.send(Message::Text(challenge.into())),
    )
    .await
    {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::debug!(client_addr = %addr, error = %err, "Failed to send token-binding challenge");
            false
        }
        Err(_elapsed) => {
            tracing::debug!(client_addr = %addr, "Timed out sending token-binding challenge");
            false
        }
    }
}

#[repr(u32)]
enum RegisteredConnectionCloseStep {
    FlushQueuedMessages,
    /// The coalesced unsupported-format report, written after the drain because
    /// the drain itself can discover further undeliverable payloads.
    FinalDeliveryReport,
    SemanticCloseFrame,
    SinkClose,
    Count,
}

pub(super) const REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS: u32 =
    RegisteredConnectionCloseStep::Count as u32;

struct ServerPingCommand {
    nonce: u64,
    baseline_generation: u64,
    baseline_outbound_generation: u64,
    write_outcome: oneshot::Sender<PingWriteOutcome>,
}

#[derive(Clone, Copy, Debug)]
struct PingWriteTiming {
    completed_at: Instant,
    outbound_generation: u64,
}

#[derive(Clone, Copy, Debug)]
enum PingWriteOutcome {
    Written(PingWriteTiming),
    SkippedActivity {
        inbound_generation: u64,
        outbound_generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PingProbeEvidence {
    MatchingPong { received_at: Instant },
    InboundActivity { received_at: Instant },
    OutboundActivity { completed_at: Instant },
}

#[derive(Clone, Copy, Debug)]
struct ActivePingProbe {
    nonce: u64,
    started_at: Instant,
    evidence: Option<PingProbeEvidence>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PingProbeState {
    inbound_generation: u64,
    outbound_generation: u64,
    inbound_processing: bool,
    active: Option<ActivePingProbe>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PingProbeResolution {
    MatchingPong(Duration),
    InboundActivity { generation: u64 },
    OutboundActivity { generation: u64 },
    TimedOut,
}

#[derive(Debug, PartialEq, Eq)]
enum InboundRead<T> {
    CloseRequested(Option<CloseReason>),
    DeadlineElapsed,
    Completed(T),
}

/// The one timer of a connection's inbound deadline (issue #2018).
///
/// Every frame moves the idle deadline later. Re-arming a timer per frame
/// locks the runtime's timer wheel twice per frame (register, then cancel).
/// This timer is re-armed only when it fires before the current deadline, or
/// when the deadline moves earlier. So a busy connection re-arms it about once
/// per idle window, and the deadline is never late.
struct InboundDeadlineTimer {
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    /// The instant the timer is armed for, or `None` before the first arm.
    armed_for: Option<Instant>,
    /// Test-only count of re-arms.
    #[cfg(test)]
    arms: u64,
}

impl InboundDeadlineTimer {
    fn new() -> Self {
        Self {
            sleep: Box::pin(tokio::time::sleep_until(Instant::now())),
            armed_for: None,
            #[cfg(test)]
            arms: 0,
        }
    }

    fn arm(&mut self, deadline: Instant) {
        self.sleep.as_mut().reset(deadline);
        self.armed_for = Some(deadline);
        #[cfg(test)]
        {
            self.arms += 1;
        }
    }
}

/// Read one inbound item while preserving the connection's lifecycle
/// precedence and the exclusive deadline contract.
///
/// A close already requested when this future is polled wins over both the
/// timer and a ready frame. With no deadline, only close or input can resolve.
/// The timer may be armed for an earlier instant than `deadline` (an earlier
/// frame's deadline); when it fires early, it is re-armed for `deadline`.
async fn read_before_deadline<F>(
    close: &mut ConnectionCloseListener,
    timer: &mut InboundDeadlineTimer,
    deadline: Option<Instant>,
    read: F,
) -> InboundRead<F::Output>
where
    F: Future,
{
    tokio::pin!(read);
    let Some(deadline) = deadline else {
        return tokio::select! {
            biased;
            reason = close.closed() => InboundRead::CloseRequested(reason),
            output = &mut read => InboundRead::Completed(output),
        };
    };
    if timer.armed_for.is_none_or(|armed_for| deadline < armed_for) {
        timer.arm(deadline);
    }
    loop {
        tokio::select! {
            biased;
            reason = close.closed() => return InboundRead::CloseRequested(reason),
            () = timer.sleep.as_mut() => {
                if Instant::now() >= deadline {
                    return InboundRead::DeadlineElapsed;
                }
                timer.arm(deadline);
            }
            output = &mut read => return InboundRead::Completed(output),
        }
    }
}

async fn run_until_close<F>(
    close: &mut ConnectionCloseListener,
    operation: std::pin::Pin<&mut F>,
) -> Option<Option<CloseReason>>
where
    F: Future<Output = ()>,
{
    tokio::select! {
        biased;
        reason = close.closed() => Some(reason),
        () = operation => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboundDeadlineKind {
    Authentication,
    Idle,
}

impl InboundDeadlineKind {
    const fn close_reason(self) -> CloseReason {
        match self {
            Self::Authentication => CloseReason::AuthTimeout,
            Self::Idle => CloseReason::IdleTimeout,
        }
    }

    const fn error_code(self) -> ErrorCode {
        match self {
            Self::Authentication => ErrorCode::AuthenticationTimeout,
            Self::Idle => ErrorCode::ConnectionIdleTimeout,
        }
    }

    fn error_message(self, timeout_secs: u64) -> String {
        match self {
            Self::Authentication => {
                format!("Authentication timeout - must authenticate within {timeout_secs} seconds")
            }
            Self::Idle => {
                format!("Idle timeout - no messages received for {timeout_secs} seconds")
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct InboundDeadline {
    at: Option<Instant>,
    kind: InboundDeadlineKind,
    timeout_secs: u64,
}

impl InboundDeadline {
    fn for_connection(
        app_handshake_complete: bool,
        auth_deadline: Instant,
        auth_timeout_secs: u64,
        idle_timeout: Option<Duration>,
        idle_timeout_secs: u64,
    ) -> Self {
        if app_handshake_complete {
            Self {
                at: idle_timeout.and_then(|window| deadline_after(Instant::now(), window)),
                kind: InboundDeadlineKind::Idle,
                timeout_secs: idle_timeout_secs,
            }
        } else {
            Self {
                at: Some(auth_deadline),
                kind: InboundDeadlineKind::Authentication,
                timeout_secs: auth_timeout_secs,
            }
        }
    }

    // Not `async`: an `async fn` would keep a copy of `self` in the future that
    // the receive task holds while it waits for a frame (#2019).
    fn read<'a, F>(
        self,
        close: &'a mut ConnectionCloseListener,
        timer: &'a mut InboundDeadlineTimer,
        read: F,
    ) -> impl Future<Output = InboundRead<F::Output>> + 'a
    where
        F: Future + 'a,
    {
        read_before_deadline(close, timer, self.at, read)
    }

    fn expire(
        self,
        tx: &OutboundSender,
        close_signal: &ConnectionCloseSignal,
        player_id: &PlayerId,
    ) {
        enqueue_farewell_message(
            tx,
            close_signal,
            player_id,
            ServerMessage::Error {
                message: self.kind.error_message(self.timeout_secs),
                error_code: Some(self.kind.error_code()),
            },
            match self.kind {
                InboundDeadlineKind::Authentication => "authentication timeout",
                InboundDeadlineKind::Idle => "idle timeout error",
            },
        );
        close_signal.request_close(self.kind.close_reason());
    }
}

fn ping_write_timeout_policy(
    outbound_advanced: bool,
    max_sojourn: Duration,
    slow_consumer_timeout: Duration,
) -> (Duration, CloseReason) {
    if outbound_advanced {
        (
            max_sojourn.min(slow_consumer_timeout),
            CloseReason::SlowConsumer,
        )
    } else {
        (SERVER_PING_WRITE_TIMEOUT, CloseReason::ActivityTimeout)
    }
}

#[derive(Debug)]
enum PingWriteFailure<E> {
    Socket(E),
    DeadlineElapsed,
}

#[allow(clippy::too_many_arguments)]
async fn complete_ping_write<F, E>(
    write_started_at: Instant,
    timeout: Duration,
    timeout_reason: CloseReason,
    write: F,
    probe_state: &lite_watch::Sender<PingProbeState>,
    nonce: u64,
    close_signal: &ConnectionCloseSignal,
    server: &EnhancedGameServer,
) -> Result<PingWriteTiming, PingWriteFailure<E>>
where
    F: Future<Output = Result<(), E>>,
{
    let write = std::pin::pin!(write);
    match complete_before_deadline(checked_deadline(write_started_at, timeout), write).await {
        Ok(Ok(())) => Ok(PingWriteTiming {
            completed_at: Instant::now(),
            outbound_generation: probe_state.borrow().outbound_generation,
        }),
        Ok(Err(error)) => {
            clear_ping_probe(probe_state, nonce);
            if close_signal.request_close(timeout_reason)
                && timeout_reason == CloseReason::SlowConsumer
            {
                server
                    .metrics()
                    .increment_websocket_slow_consumer_disconnects();
            }
            Err(PingWriteFailure::Socket(error))
        }
        Err(_) => {
            clear_ping_probe(probe_state, nonce);
            if close_signal.request_close(timeout_reason)
                && timeout_reason == CloseReason::SlowConsumer
            {
                server
                    .metrics()
                    .increment_websocket_slow_consumer_disconnects();
            }
            Err(PingWriteFailure::DeadlineElapsed)
        }
    }
}

fn begin_ping_probe(
    state: &lite_watch::Sender<PingProbeState>,
    baseline_generation: u64,
    nonce: u64,
    started_at: Instant,
) -> Result<(), u64> {
    let mut result = Err(baseline_generation);
    state.send_modify(|current| {
        if current.inbound_generation == baseline_generation
            && !current.inbound_processing
            && current.active.is_none()
        {
            current.active = Some(ActivePingProbe {
                nonce,
                started_at,
                evidence: None,
            });
            result = Ok(());
        } else {
            result = Err(current.inbound_generation);
        }
    });
    result
}

/// Whether a probe-state update must wake the ping task (#1941).
///
/// The ping task reads the state on each tick, and waits for a change only
/// while a probe is active. Without an active probe, `resolve_ping_probe`
/// gives `None` whatever else changed, so the update is silent: `borrow`
/// still sees it, but the channel skips its wakeup, which locks the wait list
/// with no waiter in it.
const fn probe_waiter_needs_wake(state: &PingProbeState) -> bool {
    state.active.is_some()
}

fn record_inbound_probe_activity(state: &lite_watch::Sender<PingProbeState>, received_at: Instant) {
    state.send_if_modified(|current| {
        current.inbound_generation = current.inbound_generation.wrapping_add(1);
        current.inbound_processing = true;
        if let Some(active) = current.active.as_mut() {
            if active.evidence.is_none() && received_at >= active.started_at {
                active.evidence = Some(PingProbeEvidence::InboundActivity { received_at });
            }
        }
        probe_waiter_needs_wake(current)
    });
}

pub(super) fn record_outbound_probe_activity(
    state: &lite_watch::Sender<PingProbeState>,
    completed_at: Instant,
) {
    state.send_if_modified(|current| {
        current.outbound_generation = current.outbound_generation.wrapping_add(1);
        if let Some(active) = current.active.as_mut() {
            if active.evidence.is_none() && completed_at >= active.started_at {
                active.evidence = Some(PingProbeEvidence::OutboundActivity { completed_at });
            }
        }
        probe_waiter_needs_wake(current)
    });
}

struct InboundProbeActivityGuard {
    state: lite_watch::Sender<PingProbeState>,
}

impl InboundProbeActivityGuard {
    fn begin(state: &lite_watch::Sender<PingProbeState>, received_at: Instant) -> Self {
        record_inbound_probe_activity(state, received_at);
        Self {
            state: state.clone(),
        }
    }
}

impl Drop for InboundProbeActivityGuard {
    fn drop(&mut self) {
        self.state.send_if_modified(|current| {
            if current.inbound_processing {
                current.inbound_processing = false;
                probe_waiter_needs_wake(current)
            } else {
                false
            }
        });
    }
}

fn try_record_matching_pong(
    state: &lite_watch::Sender<PingProbeState>,
    nonce: u64,
    received_at: Instant,
) -> bool {
    let mut recorded = false;
    state.send_if_modified(|current| {
        let Some(active) = current.active.as_mut() else {
            return false;
        };
        if active.nonce != nonce || active.evidence.is_some() || received_at < active.started_at {
            return false;
        }
        active.evidence = Some(PingProbeEvidence::MatchingPong { received_at });
        recorded = true;
        true
    });
    recorded
}

fn clear_ping_probe(state: &lite_watch::Sender<PingProbeState>, nonce: u64) {
    state.send_if_modified(|current| {
        if current.active.is_some_and(|active| active.nonce == nonce) {
            current.active = None;
            true
        } else {
            false
        }
    });
}

fn resolve_ping_probe(
    state: &lite_watch::Sender<PingProbeState>,
    nonce: u64,
    deadline_at: Instant,
    deadline_reached: bool,
) -> Option<PingProbeResolution> {
    let mut resolution = None;
    state.send_if_modified(|current| {
        let Some(active) = current.active else {
            return false;
        };
        if active.nonce != nonce {
            return false;
        }

        resolution = match active.evidence {
            Some(PingProbeEvidence::MatchingPong { received_at }) if received_at <= deadline_at => {
                Some(PingProbeResolution::MatchingPong(
                    received_at.duration_since(active.started_at),
                ))
            }
            Some(PingProbeEvidence::InboundActivity { received_at })
                if received_at <= deadline_at =>
            {
                Some(PingProbeResolution::InboundActivity {
                    generation: current.inbound_generation,
                })
            }
            Some(PingProbeEvidence::OutboundActivity { completed_at })
                if completed_at <= deadline_at =>
            {
                Some(PingProbeResolution::OutboundActivity {
                    generation: current.outbound_generation,
                })
            }
            _ if deadline_reached => Some(PingProbeResolution::TimedOut),
            _ => None,
        };
        if resolution.is_some() {
            current.active = None;
            true
        } else {
            false
        }
    });
    resolution
}

/// Enqueue a message on this connection's own outbound queue, honoring the
/// server-wide no-silent-drop contract: backpressure while the queue is
/// momentarily full, then a loud slow-consumer close if it never drains.
/// Used for control messages (auth responses, protocol info, timeout errors)
/// that are sent outside the message coordinator.
async fn enqueue_connection_message(
    tx: &OutboundSender,
    close_signal: &ConnectionCloseSignal,
    server: &Arc<EnhancedGameServer>,
    slow_consumer_timeout: Duration,
    player_id: &PlayerId,
    message: ServerMessage,
    context: &'static str,
) -> bool {
    let handle = ClientDeliveryHandle::classified(tx.clone(), close_signal.clone());
    let metrics = server.metrics();
    let outcome = deliver_or_disconnect(
        &metrics,
        slow_consumer_timeout,
        player_id,
        &handle,
        Arc::new(message),
    )
    .await;
    if outcome != DeliveryOutcome::Delivered {
        tracing::warn!(
            %player_id,
            ?outcome,
            context,
            "Connection control message was not delivered"
        );
    }
    outcome == DeliveryOutcome::Delivered
}

/// Best-effort enqueue of a pre-close farewell on this connection's own queue.
///
/// Never waits and never escalates to a slow-consumer close: the caller is
/// about to terminate the connection, and the close itself (with its
/// lifecycle reason) is the authoritative, loud signal — this frame is
/// advisory. The send task's final drain flushes it when the queue has room.
fn enqueue_farewell_message(
    tx: &OutboundSender,
    close_signal: &ConnectionCloseSignal,
    player_id: &PlayerId,
    message: ServerMessage,
    context: &'static str,
) {
    #[cfg(feature = "trace-validation")]
    close_signal.record_trace(
        crate::trace_validation::DeliveryTraceAction::Unsupported,
        None,
        Some("direct-v2-farewell-enqueue"),
    );
    #[cfg(not(feature = "trace-validation"))]
    let _ = close_signal;
    match tx.try_enqueue_control(Arc::new(message)) {
        Ok(_) => {}
        Err(TryEnqueueError::Full(_, _)) => {
            tracing::debug!(
                %player_id,
                context,
                "Farewell not enqueued: outbound queue full on a closing connection"
            );
        }
        Err(
            TryEnqueueError::Closed(_)
            | TryEnqueueError::AccountabilityUnavailable(_)
            | TryEnqueueError::InvalidMetadata(_),
        ) => {
            tracing::debug!(%player_id, context, "Farewell not enqueued: connection already closed");
        }
    }
}

fn resolve_final_close_reason(
    observed_reason: Option<CloseReason>,
    close_listener: &ConnectionCloseListener,
) -> Option<CloseReason> {
    match close_listener.requested_reason() {
        Some(CloseReason::Shutdown) => Some(CloseReason::Shutdown),
        current_reason => observed_reason.or(current_reason),
    }
}

fn close_frame_reason_for_server(
    reason: Option<CloseReason>,
    server: &EnhancedGameServer,
) -> CloseReason {
    if server.is_draining() {
        CloseReason::Shutdown
    } else {
        reason.unwrap_or(CloseReason::Unregistered)
    }
}

async fn registered_close_write_timeout<F, T>(
    _step: RegisteredConnectionCloseStep,
    operation: std::pin::Pin<&mut F>,
) -> Result<T, tokio::time::error::Elapsed>
where
    F: std::future::Future<Output = T>,
{
    tokio::time::timeout(CLOSE_WRITE_TIMEOUT, operation).await
}

/// Bound timer-driven omission reports by the same write-progress deadline as
/// queued reports. The heartbeat task waits for this writer and cannot time
/// out a report that prevents it from starting the next Ping.
async fn write_idle_unsupported_report(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    rx: &OutboundReceiver,
    player_id: &PlayerId,
    server: &EnhancedGameServer,
    close_signal: &ConnectionCloseSignal,
    max_sojourn: Duration,
) -> Result<bool, QueueWriteError> {
    let metrics = server.metrics();
    let write = write_pending_unsupported_report(
        sender,
        rx,
        player_id,
        server.config().max_outbound_message_size,
        &metrics,
    );
    let result = if max_sojourn.is_zero() {
        write.await
    } else {
        complete_selected_write(
            deadline_after(Instant::now(), max_sojourn),
            std::pin::pin!(write),
            player_id,
            server,
            close_signal,
            max_sojourn,
        )
        .await?
    };
    result.map_err(|error| classify_send_error(error, player_id, close_signal))
}

/// Write whatever exact omission accounting is still coalesced for this
/// recipient, once no further frame will carry it.
///
/// Best-effort by nature — a wedged socket is one reason this path runs — but on
/// a healthy teardown it means the last burst of undeliverable data is still
/// reported rather than dying with the connection. Callers must invoke this
/// after the last queued write on their path, because each write can discover
/// further undeliverable payloads whose advisory (and therefore whose report
/// flush) the rate limiter may suppress.
async fn flush_pending_unsupported_report(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    rx: &OutboundReceiver,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
    metrics: &crate::metrics::ServerMetrics,
) -> bool {
    // `DeliveryReport` is v3-only and `send_immediate_server_message` carries
    // no recipient version, so this final flush fail-closes like the live
    // write path (`websocket::sending::write_pending_unsupported_report`).
    // Pending ranges can only exist on a queue that negotiated v3 (record-time
    // accumulation gate plus the Authenticate-first rule), so the gate is
    // unreachable defense: a violation leaves the ranges pending rather than
    // leaking the frame onto a v2 wire.
    if rx.report_write_is_ambiguous() || !rx.supports_v3() {
        return false;
    }
    let Some(report) = rx.pending_unsupported_report() else {
        return false;
    };
    // Counted as its own step in `RegisteredConnectionCloseStep`, so the derived
    // shutdown settle timeout covers this budget too. The ranges are retired
    // only after the frame is written, so a timed-out or failed write leaves the
    // accounting recorded rather than silently dropped.
    let report_write = rx.begin_report_write();
    match registered_close_write_timeout(
        RegisteredConnectionCloseStep::FinalDeliveryReport,
        std::pin::pin!(send_immediate_server_message(
            sender,
            &ServerMessage::DeliveryReport(Box::new(report.clone())),
            max_outbound_message_size,
            metrics,
        )),
    )
    .await
    {
        Ok(Ok(())) => {
            rx.commit_pending_unsupported_report(&report);
            report_write.resolve();
            false
        }
        Ok(Err(ImmediateSendError::MessageTooLarge { size, max })) => {
            report_write.resolve();
            tracing::warn!(%player_id, size, max, "Final delivery report exceeds outbound message-size limit");
            true
        }
        Ok(Err(err)) => {
            tracing::debug!(%player_id, error = %err, "Failed to flush final delivery report");
            false
        }
        Err(_elapsed) => {
            tracing::debug!(%player_id, "Timed out flushing final delivery report");
            false
        }
    }
}

fn promote_normal_close_to_outbound_too_large(reason: &mut Option<CloseReason>) {
    if matches!(reason, None | Some(CloseReason::Unregistered)) {
        *reason = Some(CloseReason::OutboundMessageTooLarge);
    }
}

/// Final actions of the send task once a server-side close was requested.
///
/// - Slow consumer: the queue contents are abandoned **by design** (the
///   recipient proved unable to drain them); they are counted as dropped, and
///   a best-effort farewell error tells the client why it is being closed.
/// - Unregistration (or all delivery handles dropped): the recipient is
///   healthy — flush whatever is already queued (e.g. a final error emitted
///   just before unregistering), then close.
async fn finalize_closed_connection(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    rx: &mut OutboundReceiver,
    batcher: &mut MessageBatcher,
    reason: Option<CloseReason>,
    player_id: &PlayerId,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
) {
    let mut terminal_reason = reason;
    #[cfg(feature = "trace-validation")]
    if reason.is_none() {
        // Dropping every delivery handle closes the receiver without an
        // explicit watch reason. The trace abstraction makes that implicit
        // Open -> CloseRequested boundary visible before replaying teardown.
        close_signal.record_trace(
            crate::trace_validation::DeliveryTraceAction::LifecycleClose,
            None,
            Some("implicit-unregistration"),
        );
    }
    // Freeze the producer set before inspecting or draining queued state. A
    // stale routing snapshot may still hold a sender clone, but it can no
    // longer enqueue behind the teardown's final accounting snapshot.
    rx.close();
    #[cfg(feature = "trace-validation")]
    close_signal.record_trace_queue_closed();

    match reason {
        Some(CloseReason::SlowConsumer) => {
            // Nothing more will be written from the queue on this path — it is
            // abandoned below — so the coalesced omissions are flushed here,
            // before the counters that make the farewell terminal.
            flush_pending_unsupported_report(
                sender,
                rx,
                player_id,
                server.config().max_outbound_message_size,
                &server.metrics(),
            )
            .await;
            // `send_batch` pops messages one at a time, so a cancelled
            // in-flight write leaves everything unsent inside the batcher;
            // the count below misses at most the items of the write that was
            // actively (partially) on the wire when the close fired: one item,
            // or up to 16 items of a coalesced write (#1928).
            let abandoned = rx.len().saturating_add(batcher.len());
            record_abandoned_by_class(rx, batcher);
            server
                .metrics()
                .add_websocket_messages_dropped(abandoned as u64);
            tracing::warn!(
                %player_id,
                abandoned_messages = abandoned,
                "Closing slow-consumer connection; abandoning its undeliverable queue"
            );

            let farewell = ServerMessage::Error {
                message: format!(
                    "Disconnected because outbound delivery could not make accountable progress \
                     (backpressure limit {} ms; maximum sojourn {} ms)",
                    server.config().websocket_config.slow_consumer_timeout_ms,
                    server.config().websocket_config.max_sojourn_ms,
                ),
                error_code: Some(ErrorCode::SlowConsumer),
            };
            match tokio::time::timeout(
                CLOSE_WRITE_TIMEOUT,
                send_immediate_server_message(
                    sender,
                    &farewell,
                    server.config().max_outbound_message_size,
                    &server.metrics(),
                ),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::debug!(%player_id, error = %err, "Failed to write slow-consumer farewell frame");
                }
                Err(_elapsed) => {
                    tracing::debug!(%player_id, "Timed out writing slow-consumer farewell frame");
                }
            }
        }
        Some(CloseReason::OutboundMessageTooLarge) => {
            // The triggering application message was rejected before any
            // socket write. Later queued messages belong to state after a gap
            // the client cannot observe, so abandon them and close with 1009.
            let abandoned = rx.len().saturating_add(batcher.len());
            record_abandoned_by_class(rx, batcher);
            server
                .metrics()
                .add_websocket_messages_dropped(abandoned as u64);
            tracing::warn!(
                %player_id,
                abandoned_messages = abandoned,
                "Closing after oversized outbound message; abandoning later queued messages"
            );
            // An oversized queued report carrier dies before its own
            // post-write flush, so coalesced omissions can still be pending
            // and writable here. They remain exact and describe frames this
            // recipient already saw skipped; a report never advances the data
            // sequence, so flushing them cannot open a hole of its own.
            flush_pending_unsupported_report(
                sender,
                rx,
                player_id,
                server.config().max_outbound_message_size,
                &server.metrics(),
            )
            .await;
        }
        _ if rx.abandoned_in_flight_write() => {
            // A queued payload was abandoned while a socket write owned it, so
            // its wire position is unknown (the sink may have taken the frame
            // into its own buffer before the close cancelled the write, or the
            // cancellation may have landed first). Everything still queued sits
            // BEHIND that payload, so flushing it here is exactly how a
            // recipient ends up observing a delivered sequence that skips one
            // it was never told about — an unexplained hole no `DeliveryReport`
            // covers. Abandon the remainder instead: a gap-free prefix that
            // stops early is a legal stream, a hole is not.
            let abandoned = rx.len().saturating_add(batcher.len());
            record_abandoned_by_class(rx, batcher);
            server
                .metrics()
                .add_websocket_messages_dropped(abandoned as u64);
            tracing::debug!(
                %player_id,
                abandoned_messages = abandoned,
                "Socket write was abandoned in flight while closing; abandoning the queue behind it \
                 rather than writing past an unaccountable sequence"
            );
            // Coalesced omissions may still be reported after cancelling game
            // data. If a report write itself was cancelled, its retained copy
            // and counter frontier are uncertain: the flush helper preserves
            // that evidence without submitting another report.
            flush_pending_unsupported_report(
                sender,
                rx,
                player_id,
                server.config().max_outbound_message_size,
                &server.metrics(),
            )
            .await;
        }
        Some(
            CloseReason::Shutdown
            | CloseReason::AuthTimeout
            | CloseReason::ActivityTimeout
            | CloseReason::IdleTimeout
            | CloseReason::RoomInactive
            | CloseReason::InboundRateLimited
            | CloseReason::Kicked
            | CloseReason::Unregistered,
        )
        | None => {
            // Drain whatever is already buffered and flush it, bounded by the
            // close-write budget: an unregistered connection is usually
            // healthy (flush completes in milliseconds), but if its socket is
            // wedged this must not pin the task — the whole point of the
            // close path is to reclaim the connection. Both terminal channel
            // states end the drain: `Empty` means the flush is complete, and
            // `Disconnected` means every delivery handle is gone AND the
            // buffer is empty — also a completed flush.
            let flush = registered_close_write_timeout(
                RegisteredConnectionCloseStep::FlushQueuedMessages,
                std::pin::pin!(async {
                    if !batcher.is_empty() {
                        send_batch(
                            sender,
                            batcher,
                            rx,
                            player_id,
                            server,
                            close_signal,
                            ping_probe_state,
                            max_sojourn,
                            WritePhase::CloseFlush,
                        )
                        .await?;
                    }
                    // Not a `while let`: the repo-wide try_recv policy
                    // (tests/async_timeout_policy_scan.rs) requires both terminal
                    // channel states to be matched explicitly.
                    loop {
                        match rx.try_recv() {
                            Ok(message) => {
                                send_queued(
                                    sender,
                                    message,
                                    None,
                                    rx,
                                    player_id,
                                    server,
                                    close_signal,
                                    ping_probe_state,
                                    max_sojourn,
                                    WritePhase::CloseFlush,
                                )
                                .await?;
                            }
                            Err(TryReceiveError::Empty | TryReceiveError::Disconnected) => break,
                            Err(TryReceiveError::AccountabilityFailed) => {
                                return Err(QueueWriteError::AccountabilityFailed);
                            }
                        }
                    }
                    Ok(())
                }),
            )
            .await;
            let flush_timed_out = flush.is_err();
            if matches!(&flush, Ok(Err(QueueWriteError::OutboundMessageTooLarge))) {
                promote_normal_close_to_outbound_too_large(&mut terminal_reason);
            }
            match flush {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => {
                    // Whatever the flush could not deliver dies with the
                    // connection. `SendAccounting::drop` already accounts for
                    // the one item owned by an interrupted socket write; this
                    // snapshot covers only the queued and batched remainder.
                    let abandoned = rx.len().saturating_add(batcher.len());
                    record_abandoned_by_class(rx, batcher);
                    server
                        .metrics()
                        .add_websocket_messages_dropped(abandoned as u64);
                    tracing::debug!(
                        %player_id,
                        abandoned_messages = abandoned,
                        flush_timed_out,
                        "Flush failed while closing unregistered connection; abandoning remainder"
                    );
                }
            }
            // After the drain, not before it: the drain itself writes queued
            // items and can discover further undeliverable payloads, and a
            // suppressed advisory leaves those coalesced. Flushing first would
            // leave exactly the tail this change exists to preserve unreported.
            if flush_pending_unsupported_report(
                sender,
                rx,
                player_id,
                server.config().max_outbound_message_size,
                &server.metrics(),
            )
            .await
            {
                promote_normal_close_to_outbound_too_large(&mut terminal_reason);
            }
        }
    }

    // Semantic close frame (issue #136, F1): the farewell `Error` above is
    // best-effort and may never survive the congested socket it escapes, but
    // the close frame's code travels in the closing handshake itself, so a
    // client that observes only the stream termination can still attribute
    // it (4000 shutdown, 4001 auth timeout, 4002 slow consumer, 4003
    // activity timeout, 4004 idle timeout, 4005 inactive-room cleanup, or
    // standard 1009 for an oversized outbound message; plain unregistration
    // closes with a normal 1000).
    // A `None` reason — every close signal clone dropped without an explicit
    // request, i.e. the connection was simply unregistered everywhere — is
    // the same normal closure, so the coded frame is TOTAL over server-side
    // teardowns: no path falls back to a bare, code-less close.
    let reason = close_frame_reason_for_server(terminal_reason, server);
    if reason == CloseReason::Shutdown {
        // Counted at the coded close fan-out, after every override above, so
        // the counter observes exactly the teardowns that close 4000 (issue
        // #727). The drain close request count stays in the shutdown log;
        // this counter counts the closes themselves.
        server.metrics().increment_websocket_shutdown_disconnects();
    }
    let close_frame = Message::Close(Some(axum::extract::ws::CloseFrame {
        code: reason.websocket_close_code(),
        reason: reason.close_frame_reason().into(),
    }));
    match registered_close_write_timeout(
        RegisteredConnectionCloseStep::SemanticCloseFrame,
        std::pin::pin!(sender.send(close_frame)),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::debug!(%player_id, error = %err, "Failed to write semantic close frame");
        }
        Err(_elapsed) => {
            tracing::debug!(%player_id, "Timed out writing semantic close frame");
        }
    }

    match registered_close_write_timeout(
        RegisteredConnectionCloseStep::SinkClose,
        std::pin::pin!(sender.close()),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::debug!(%player_id, error = %err, "WebSocket close handshake failed");
        }
        Err(_elapsed) => {
            tracing::debug!(%player_id, "Timed out closing WebSocket sink");
        }
    }

    #[cfg(feature = "trace-validation")]
    close_signal.record_trace(
        crate::trace_validation::DeliveryTraceAction::CloseFinish,
        None,
        None,
    );
}

fn record_abandoned_by_class(rx: &OutboundReceiver, batcher: &MessageBatcher) {
    let queued = rx.count_by_class();
    let batched = batcher.count_by_class();
    for ((class, queued_count), (_, batched_count)) in queued.into_iter().zip(batched) {
        let count = queued_count.saturating_add(batched_count);
        if count > 0 {
            rx.record_abandoned(class, count);
        }
    }
}

/// Merge SDK compatibility capabilities with negotiated wire extensions.
///
/// `room_operation_ids` is reserved for explicit connection negotiation. A
/// deployment cannot accidentally advertise it through the SDK compatibility
/// manifest, and a duplicate client request still produces one token.
fn protocol_info_capabilities(
    mut compatibility_capabilities: Vec<String>,
    room_operation_ids: bool,
    addressed_binary: bool,
    compact_game_data: bool,
    game_data_codecs: bool,
    protocol_version: u16,
) -> Vec<String> {
    compatibility_capabilities.retain(|capability| {
        capability != ROOM_OPERATION_IDS_CAPABILITY
            && capability != ADDRESSED_BINARY_GAME_DATA_CAPABILITY
            && capability != SPECTATOR_RELAY_CAPABILITY
            && capability != COMPACT_GAME_DATA_CAPABILITY
            && capability != GAME_DATA_CODECS_CAPABILITY
    });
    if protocol_version >= 3 {
        compatibility_capabilities.push(SPECTATOR_RELAY_CAPABILITY.to_string());
    }
    if room_operation_ids {
        compatibility_capabilities.push(ROOM_OPERATION_IDS_CAPABILITY.to_string());
    }
    if addressed_binary {
        compatibility_capabilities.push(ADDRESSED_BINARY_GAME_DATA_CAPABILITY.to_string());
    }
    if compact_game_data {
        compatibility_capabilities.push(COMPACT_GAME_DATA_CAPABILITY.to_string());
    }
    if game_data_codecs {
        compatibility_capabilities.push(GAME_DATA_CODECS_CAPABILITY.to_string());
    }
    compatibility_capabilities
}

/// The codecs that a connection negotiates (#2057): none unless the
/// deployment switch is on, the connection negotiated compact frames, and
/// the client requested the capability. Then the ids that the client lists
/// and the server knows. Unknown and reserved ids are ignored.
fn negotiate_game_data_codecs(
    enabled: bool,
    compact_game_data: bool,
    requested: bool,
    client_ids: Option<&[u8]>,
) -> GameDataCodecSet {
    if !(enabled && compact_game_data && requested) {
        return GameDataCodecSet::EMPTY;
    }
    client_ids.map_or(GameDataCodecSet::EMPTY, GameDataCodecSet::from_ids)
}

fn decode_addressed_binary_ingress(
    frame: bytes::Bytes,
) -> Option<(Option<PlayerId>, bytes::Bytes)> {
    match frame.first().copied()? {
        0 => Some((None, frame.slice(1..))),
        1 => {
            let target: [u8; 16] = frame.get(1..17)?.try_into().ok()?;
            Some((Some(PlayerId::from_bytes(target)), frame.slice(17..)))
        }
        _ => None,
    }
}

// `default_protocol_version` is the fallback used when the client omits
// `Authenticate.protocol_version`: `2` for the `/v2/ws` path, `3` for `/v3/ws`.
/// Serve one socket and wait until its supervisor ends. The server detaches
/// the supervisor instead ([`spawn_socket_supervisor`]); tests wait on it.
#[cfg(test)]
async fn handle_socket(
    socket: WebSocket,
    socket_task: SocketTaskGuard,
    addr: SocketAddr,
    token_binding: Option<Box<TokenBindingHandshake>>,
    default_protocol_version: u16,
    request_id: String,
) {
    let task = spawn_socket_supervisor(
        socket,
        socket_task,
        addr,
        token_binding,
        default_protocol_version,
        request_id,
    );
    if let Err(error) = task.await {
        log_failed_socket_supervisor(error.is_panic(), error.is_cancelled());
    }
}

/// Spawn the supervisor of one socket and return its handle. Dropping the
/// handle detaches the supervisor, which then still serves the socket to its
/// end: it owns registration, both socket halves and the shutdown guard, and
/// it logs its own panic.
///
/// The upgrade callback detaches it, so axum's upgrade task ends at once and
/// holds nothing for the connection's life (#2019).
pub(super) fn spawn_socket_supervisor(
    socket: WebSocket,
    socket_task: SocketTaskGuard,
    addr: SocketAddr,
    token_binding: Option<Box<TokenBindingHandshake>>,
    default_protocol_version: u16,
    request_id: String,
) -> tokio::task::JoinHandle<()> {
    #[cfg(all(test, signal_fish_repository_tests))]
    let sizes_key = request_id.clone();
    // The socket supervisor owns registration and both socket halves. Keep
    // its lifetime intact if the caller stops waiting, as room transactions
    // can still be committing when that caller is canceled.
    let supervisor = handle_socket_owned(
        Box::new(SocketArgs {
            socket,
            addr,
            token_binding,
            default_protocol_version,
            request_id,
        }),
        socket_task,
    );
    // A combinator, not an `async` block: a block would store the
    // supervisor twice, once as its capture and once inside `catch_unwind`.
    let supervisor = std::panic::AssertUnwindSafe(supervisor)
        .catch_unwind()
        .map(|result| {
            if result.is_err() {
                log_failed_socket_supervisor(true, false);
            }
        });
    #[cfg(all(test, signal_fish_repository_tests))]
    record_long_lived_task_future(sizes_key, LongLivedTask::Supervisor, &supervisor);
    tokio::spawn(supervisor)
}

fn log_failed_socket_supervisor(panicked: bool, canceled: bool) {
    tracing::error!(panicked, canceled, "Owned WebSocket task failed");
}

#[derive(Default)]
struct SocketSupervisorState {
    lifecycle: Option<Arc<ClientLifecycle>>,
    close_signal: Option<ConnectionCloseSignal>,
    socket_tasks: [Option<ChildHandle>; 2],
    background_tasks: [Option<ChildHandle>; 2],
}

async fn wait_socket_child(task: &mut Option<ChildHandle>) -> Result<(), ChildError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// Discard in-flight frames until the peer closes so unread TCP input cannot
/// reset the socket and erase the semantic close tail during normal teardown.
///
/// The receiver is taken by value and dropped when the drain ends. A closing
/// connection's room cleanup can wait behind every other closing connection,
/// and the socket's TLS and WebSocket buffers need not wait with it (#2019).
async fn drain_peer_close<S, E>(mut receiver: S, deadline: Instant)
where
    S: futures_util::Stream<Item = Result<Message, E>> + Unpin,
{
    while Instant::now() < deadline {
        match complete_before_deadline(deadline, std::pin::pin!(receiver.next())).await {
            Ok(Some(Ok(Message::Close(_))) | Some(Err(_)) | None) | Err(_) => return,
            Ok(Some(Ok(_))) => tokio::task::consume_budget().await,
        }
    }
}

/// The arguments of one socket's supervisor.
///
/// An `async fn` keeps room for its arguments for as long as its future
/// lives, and the supervisor lives as long as the connection. Boxed, they
/// take one pointer there, and the supervisor unpacks them before its first
/// await (#2019).
struct SocketArgs {
    socket: WebSocket,
    addr: SocketAddr,
    token_binding: Option<Box<TokenBindingHandshake>>,
    default_protocol_version: u16,
    request_id: String,
}

impl SocketArgs {
    /// Move the arguments out and free the box now. A box moved out of in
    /// place is freed only when its variable leaves scope, which for the
    /// supervisor is when the connection ends.
    fn unbox(self: Box<Self>) -> Self {
        *self
    }
}

async fn handle_socket_owned(args: Box<SocketArgs>, socket_task: SocketTaskGuard) {
    let mut supervision = SocketSupervisorState::default();
    // Only the panic flag outlives the wait, and the server is borrowed again
    // after it: this task's state is kept in a cell that tokio rounds up to
    // 128 bytes, and 8 more bytes here would add a whole step (#2019).
    let panicked = std::panic::AssertUnwindSafe(handle_socket_supervised(
        args,
        Arc::clone(socket_task.server()),
        &mut supervision,
    ))
    .catch_unwind()
    .await
    .is_err();
    if panicked {
        // Keep registration and child handles outside the unwind boundary.
        // Close the physical socket before async room cleanup; the lifecycle
        // follows reconnect identity moves without touching a replacement.
        if let Some(signal) = &supervision.close_signal {
            signal.request_close(CloseReason::Unregistered);
        }
        if let Some(lifecycle) = supervision.lifecycle.take() {
            socket_task
                .server()
                .unregister_client_with_lifecycle(lifecycle)
                .await;
        }
    }
    // Dropping a JoinHandle detaches its task. Join every retained child before
    // dropping shutdown tracking, including children left by an unwind.
    let mut child_panicked = false;
    let mut child_canceled = false;
    for task in supervision
        .socket_tasks
        .into_iter()
        .chain(supervision.background_tasks)
        .flatten()
    {
        if let Err(error) = task.await {
            child_panicked |= error.is_panic();
            child_canceled |= error.is_cancelled();
        }
    }
    if child_panicked || child_canceled {
        tracing::warn!(
            panicked = child_panicked,
            canceled = child_canceled,
            "WebSocket child task failed"
        );
    }
    if panicked {
        tracing::error!("Owned WebSocket supervisor panicked");
    }
}

/// Serve one socket and record its child tasks for supervised cleanup.
/// Enqueue Authenticate refusal replies before applying the checked close/retry action.
async fn handle_socket_supervised(
    args: Box<SocketArgs>,
    server: Arc<EnhancedGameServer>,
    supervision: &mut SocketSupervisorState,
) {
    let SocketArgs {
        socket,
        addr,
        token_binding,
        default_protocol_version,
        request_id,
    } = args.unbox();
    let (mut sender, mut receiver) = socket.split();
    // Validated >= 1 at startup; clamp anyway because `mpsc::channel` panics on 0.
    let queue_capacity = server.config().websocket_config.send_queue_capacity.max(1);
    // Validated >= 2 at startup: StartGame reserves GameStarting plus the
    // optional SessionPlan before its durable CAS. Clamp direct library
    // construction too so it cannot create a self-deadlocking one-slot queue.
    let control_queue_capacity = server
        .config()
        .websocket_config
        .control_queue_capacity
        .max(2);
    let slow_consumer_timeout = Duration::from_millis(
        server
            .config()
            .websocket_config
            .slow_consumer_timeout_ms
            .max(1),
    );
    let (tx, mut rx) = outbound_queue::channel_with_metrics(
        queue_capacity,
        control_queue_capacity,
        server.metrics(),
    );

    // One close signal per connection: the delivery layer requests closes
    // through its registered handle (slow consumer) or via unregistration;
    // both socket tasks listen and tear the connection down (as does the
    // optional RelayStats ticker spawned below).
    #[cfg(feature = "trace-validation")]
    let trace_output =
        std::env::var_os("SIGNAL_FISH_DELIVERY_TRACE_PATH").map(std::path::PathBuf::from);
    #[cfg(feature = "trace-validation")]
    let trace = if trace_output.is_some() {
        match crate::trace_validation::DeliveryTraceRecorder::new(
            crate::trace_validation::DeliveryTraceRecorder::next_trace_id("socket"),
            queue_capacity,
        ) {
            Ok(trace) => Some(Arc::new(trace)),
            Err(error) => {
                tracing::error!(%error, "Unable to initialize delivery trace recorder");
                return;
            }
        }
    } else {
        None
    };
    #[cfg(feature = "trace-validation")]
    let (close_signal, close_listener) = if let Some(trace) = &trace {
        ConnectionCloseSignal::channel_with_trace(Arc::clone(trace))
    } else {
        ConnectionCloseSignal::channel()
    };
    #[cfg(not(feature = "trace-validation"))]
    let (close_signal, close_listener) = ConnectionCloseSignal::channel();
    supervision.close_signal = Some(close_signal.clone());
    let mut send_task_close = close_listener.clone();
    let stats_task_close = close_listener.clone();
    let ping_task_close = close_listener.clone();
    let mut receive_task_close = close_listener;

    // Socket-internal ping commands are deliberately separate from both
    // application delivery lanes. At most one probe is outstanding, so one
    // slot is sufficient and cannot accumulate stale probes. A one-slot
    // mailbox holds about 1.8 KB less per connection than a tokio channel in
    // a local heap profile (#2019).
    let (ping_command_tx, mut ping_command_rx) = ping_mailbox::<ServerPingCommand>();
    // One coalescing O(1) state connects ticker, writer, and reader. It records
    // inbound activity before application handling can block, and retains only
    // the first evidence for the single active probe.
    let (ping_probe_state_tx, ping_probe_state_rx) = lite_watch::channel(PingProbeState::default());
    let ping_probe_state_for_send = ping_probe_state_tx.clone();
    let server_ping_interval_secs = server.config().websocket_config.server_ping_interval_secs;
    let ping_probe_state_for_receive =
        (server_ping_interval_secs > 0).then(|| ping_probe_state_tx.clone());

    // Keep a clone of tx for sending auth responses
    let tx_clone = tx.clone();

    // Register client with server. This supervisor lives as long as the
    // connection, so its one-time setup awaits (registration, refusal and the
    // token-binding challenge) are boxed and do not reserve state for the
    // connection's whole life (#2019).
    let player_id = match Box::pin(server.register_classified_client_with_close(
        tx.clone(),
        close_signal.clone(),
        addr,
    ))
    .await
    {
        Ok(player_id) => player_id,
        Err(
            err @ (RegisterClientError::IpLimitExceeded { .. }
            | RegisterClientError::CapacityExceeded { .. }),
        ) => {
            // The error's Display is the single source of the client-facing
            // refusal text for both admission refusals.
            Box::pin(refuse_websocket_registration(
                &mut sender,
                token_binding.as_deref(),
                addr,
                err.to_string(),
                server.config().max_outbound_message_size,
                &server.metrics(),
            ))
            .await;
            return;
        }
        Err(
            error @ (RegisterClientError::ServerDraining | RegisterClientError::AdmissionFailed),
        ) => {
            let (code, reason) = if matches!(error, RegisterClientError::ServerDraining)
                || server.is_draining()
                || close_signal.requested_reason() == Some(CloseReason::Shutdown)
            {
                (
                    CloseReason::Shutdown.websocket_close_code(),
                    CloseReason::Shutdown.close_frame_reason(),
                )
            } else {
                (1011, "admission_failed")
            };
            let close_frame = Message::Close(Some(axum::extract::ws::CloseFrame {
                code,
                reason: reason.into(),
            }));
            // Boxed, as are the supervisor's other once-per-connection steps
            // below whose state is larger than its wait for the socket tasks:
            // the wait must not reserve it (#2019).
            match Box::pin(tokio::time::timeout(
                CLOSE_WRITE_TIMEOUT,
                sender.send(close_frame),
            ))
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::debug!(
                        client_addr = %addr,
                        error = %err,
                        "Failed to send WebSocket registration close frame"
                    );
                }
                Err(_elapsed) => {
                    tracing::debug!(
                        client_addr = %addr,
                        "Timed out sending WebSocket registration close frame"
                    );
                }
            }
            match tokio::time::timeout(CLOSE_WRITE_TIMEOUT, sender.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::debug!(
                        client_addr = %addr,
                        error = %err,
                        "Failed to close WebSocket registration"
                    );
                }
                Err(_elapsed) => {
                    tracing::debug!(
                        client_addr = %addr,
                        "Timed out closing WebSocket registration"
                    );
                }
            }
            return;
        }
    };
    let Some(connection_lifecycle) = server.client_lifecycle(&player_id) else {
        tracing::warn!(%player_id, "Registered connection disappeared before socket tasks started");
        return;
    };
    supervision.lifecycle = Some(Arc::clone(&connection_lifecycle));
    let children = ChildSpawner::new(&server, &connection_lifecycle);
    #[cfg(test)]
    let socket_failure_injection = SOCKET_FAILURE_INJECTIONS.remove(&request_id);
    #[cfg(test)]
    if let Some((_, injection)) = &socket_failure_injection {
        *injection
            .player_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(player_id);
        if matches!(injection.kind, SocketFailureKind::SupervisorBeforeTasks) {
            injection.reached.notify_one();
            injection.release.notified().await;
            panic!("Injected WebSocket supervisor failure before socket tasks");
        }
    }
    tracing::info!(%player_id, client_addr = %addr, "WebSocket connection established");

    // Registration remains the admission boundary, but a token-bound client
    // still receives the challenge before every application message or error.
    if !Box::pin(send_token_binding_challenge(
        &mut sender,
        token_binding.as_deref(),
        addr,
        server.config().max_outbound_message_size,
    ))
    .await
    {
        Box::pin(server.unregister_client(&player_id)).await;
        return;
    }
    let reconnection_identity = token_binding
        .as_ref()
        .filter(|binding| binding.verifier.require_fingerprint)
        .and_then(|binding| binding.fingerprint.as_ref())
        .map(|fingerprint| Arc::clone(&fingerprint.fingerprint));
    server.set_client_reconnection_identity(&player_id, reconnection_identity);

    // Open app-ID-policy endpoints normally use their path version immediately. A
    // deployment floor above that endpoint cannot be satisfied without lying
    // about the client's capabilities, so reject before starting socket tasks.
    // Tenant-credential enforcement (issue #574) keeps the handshake
    // incomplete instead — the endpoint default never governs, so the explicit
    // `Authenticate` negotiation decides (and may retry) below.
    if !server.config().app_id_allowlist_enabled
        && !server.connect_token_required()
        && default_protocol_version < server.protocol_config().min_protocol_version
    {
        let minimum = server.protocol_config().min_protocol_version;
        let error = ServerMessage::AuthenticationError {
            error: format!(
                "Endpoint protocol version {default_protocol_version} is below the server minimum {minimum}"
            ),
            error_code: ErrorCode::UnsupportedProtocolVersion,
        };
        let send_result = Box::pin(tokio::time::timeout(
            CLOSE_WRITE_TIMEOUT,
            send_immediate_server_message(
                &mut sender,
                &error,
                server.config().max_outbound_message_size,
                &server.metrics(),
            ),
        ))
        .await;
        if let Ok(Err(error)) = &send_result {
            Box::pin(handle_immediate_send_error(&mut sender, error)).await;
        }
        let _ = tokio::time::timeout(CLOSE_WRITE_TIMEOUT, sender.close()).await;
        Box::pin(server.unregister_client(&player_id)).await;
        return;
    }

    // Track the frozen wire handshake state; open policy starts complete —
    // unless tenant-credential enforcement is armed (issue #574): an
    // enforcing deployment must not admit legacy skip-`Authenticate`
    // clients through the endpoint default, so the socket stays incomplete
    // until a token-bearing `Authenticate` lands (pre-auth application
    // frames are refused with `MISSING_APP_ID`, and silence hits the
    // `4001 auth_timeout` deadline).
    let mut app_handshake_complete =
        !server.config().app_id_allowlist_enabled && !server.connect_token_required();
    let mut authenticate_processed = false;
    let mut received_application_message = false;
    // Capability publication can precede the two handshake responses in the
    // open app-ID-policy endpoint-default path. Delivery advisories must wait until
    // both responses are queued; clients cannot interpret v3 accountability
    // before ProtocolInfo establishes the negotiated mode.
    let protocol_handshake_complete = Arc::new(AtomicBool::new(false));

    // With an open app-ID policy, legacy clients may skip Authenticate entirely
    // (when tenant-credential enforcement is NOT armed — see above). In that
    // mode the endpoint default still applies, so `/v3/ws` starts as v3
    // relay-only while `/v2/ws` remains pure v2. A later first Authenticate can
    // still refine transports/topologies.
    if app_handshake_complete {
        let cfg = server.protocol_config();
        let negotiated_version = cfg.negotiate_protocol_version(Some(default_protocol_version));
        let (negotiated_transports, negotiated_topologies) =
            negotiate_capabilities(negotiated_version, None, None);
        server.set_client_protocol(
            &player_id,
            NegotiatedProtocol {
                version: negotiated_version,
                transports: negotiated_transports,
                topologies: negotiated_topologies,
            },
        );
    }

    // Track connection time for authentication timeout
    let connection_start = Instant::now();
    let auth_timeout = Duration::from_secs(server.config().websocket_config.auth_timeout_secs);

    let effective_player_id = Arc::new(RwLock::new(player_id));

    if server_ping_interval_secs > 0 {
        let ping_commands = ping_command_tx.clone();
        let ping_close_signal = close_signal.clone();
        let mut ping_task_close = ping_task_close;
        let mut probe_states = ping_probe_state_rx;
        let probe_state_updates = ping_probe_state_tx.clone();
        let server_for_ping = server.clone();
        let effective_player_id_for_ping = Arc::clone(&effective_player_id);
        // Made before the task starts, so the task does not also keep the
        // interval's setting for the connection's life (#2019).
        let mut ticker = crate::deadline::interval(Duration::from_secs(server_ping_interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let ping_future = async move {
            let initial_state = *probe_states.borrow();
            let mut consumed_generation = initial_state.inbound_generation;
            let mut consumed_outbound_generation = initial_state.outbound_generation;
            // Start probing one full interval after this task first runs. The
            // supervisor made the ticker, and this task can first run late.
            ticker.restart();
            loop {
                tokio::select! {
                    reason = ping_task_close.closed() => {
                        tracing::debug!(?reason, "Connection closing; ending WebSocket ping probes");
                        break;
                    }
                    _ = ticker.tick() => {}
                }

                let current_state = *probe_states.borrow_and_update();
                let observed_generation = current_state.inbound_generation;
                let observed_outbound_generation = current_state.outbound_generation;
                if current_state.inbound_processing || observed_generation != consumed_generation {
                    consumed_generation = observed_generation;
                    consumed_outbound_generation = observed_outbound_generation;
                    server_for_ping
                        .metrics()
                        .increment_websocket_ping_probes_skipped_activity();
                    continue;
                }

                // Boxed: a probe runs about once per interval, so the task does
                // not reserve the probe's state while it waits for the next tick
                // (#2019).
                let step = Box::pin(async {
                    let nonce = random_ping_nonce();
                    let (write_outcome_tx, write_outcome_rx) = oneshot::channel();
                    let command = ServerPingCommand {
                        nonce,
                        baseline_generation: consumed_generation,
                        baseline_outbound_generation: consumed_outbound_generation,
                        write_outcome: write_outcome_tx,
                    };
                    tokio::select! {
                        reason = ping_task_close.closed() => {
                            tracing::debug!(?reason, "Connection closing before WebSocket Ping write");
                            return ControlFlow::Break(());
                        }
                        result = ping_commands.send(command) => {
                            if result.is_err() {
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    let write_outcome = tokio::select! {
                        reason = ping_task_close.closed() => {
                            tracing::debug!(?reason, "Connection closing during WebSocket Ping write");
                            return ControlFlow::Break(());
                        }
                        result = write_outcome_rx => {
                            let Ok(write_outcome) = result else {
                                return ControlFlow::Break(());
                            };
                            write_outcome
                        }
                    };
                    let write_timing = match write_outcome {
                        PingWriteOutcome::Written(timing) => timing,
                        PingWriteOutcome::SkippedActivity {
                            inbound_generation,
                            outbound_generation,
                        } => {
                            consumed_generation = inbound_generation;
                            consumed_outbound_generation = outbound_generation;
                            probe_states.borrow_and_update();
                            server_for_ping
                                .metrics()
                                .increment_websocket_ping_probes_skipped_activity();
                            return ControlFlow::Continue(());
                        }
                    };
                    if write_timing.outbound_generation != consumed_outbound_generation {
                        // The Ping was still written so a read-only client can
                        // return an automatic Pong and refresh the independent
                        // inbound-activity reaper. Do not enforce this particular
                        // Pong deadline: application output completed since the
                        // previous probe boundary and may still be ahead of the
                        // Ping on a constrained connection.
                        clear_ping_probe(&probe_state_updates, nonce);
                        consumed_outbound_generation = write_timing.outbound_generation;
                        probe_states.borrow_and_update();
                        server_for_ping
                            .metrics()
                            .increment_websocket_ping_probes_cancelled_activity();
                        return ControlFlow::Continue(());
                    }

                    // Read here, not kept in the task's state: only a probe
                    // uses it (#2019).
                    let pong_timeout = Duration::from_secs(
                        server_for_ping.config().websocket_config.pong_timeout_secs,
                    );
                    let deadline_at = checked_deadline(write_timing.completed_at, pong_timeout);
                    let deadline = tokio::time::sleep_until(deadline_at);
                    tokio::pin!(deadline);
                    let resolution = loop {
                        if let Some(resolution) =
                            resolve_ping_probe(&probe_state_updates, nonce, deadline_at, false)
                        {
                            break resolution;
                        }
                        tokio::select! {
                            reason = ping_task_close.closed() => {
                                tracing::debug!(?reason, "Connection closing while awaiting WebSocket Pong");
                                return ControlFlow::Break(());
                            }
                            changed = probe_states.changed() => {
                                if changed.is_err() {
                                    return ControlFlow::Break(());
                                }
                            }
                            () = &mut deadline => {
                                break resolve_ping_probe(
                                    &probe_state_updates,
                                    nonce,
                                    deadline_at,
                                    true,
                                )
                                .unwrap_or(PingProbeResolution::TimedOut);
                            }
                        }
                    };
                    match resolution {
                        PingProbeResolution::MatchingPong(rtt) => {
                            server_for_ping
                                .metrics()
                                .record_websocket_ping_rtt(rtt)
                                .await;
                        }
                        PingProbeResolution::InboundActivity { generation } => {
                            consumed_generation = generation;
                            server_for_ping
                                .metrics()
                                .increment_websocket_ping_probes_cancelled_activity();
                        }
                        PingProbeResolution::OutboundActivity { generation } => {
                            consumed_outbound_generation = generation;
                            server_for_ping
                                .metrics()
                                .increment_websocket_ping_probes_cancelled_activity();
                        }
                        PingProbeResolution::TimedOut => {
                            if ping_close_signal.request_close(CloseReason::ActivityTimeout) {
                                let current_player_id = *effective_player_id_for_ping.read().await;
                                tracing::info!(
                                    %current_player_id,
                                    timeout_secs = pong_timeout.as_secs(),
                                    "WebSocket Pong timeout - closing connection"
                                );
                                server_for_ping
                                    .metrics()
                                    .increment_websocket_ping_timeouts();
                            }
                            return ControlFlow::Break(());
                        }
                    }
                    ControlFlow::Continue(())
                })
                .await;
                if step.is_break() {
                    break;
                }
            }
        };
        #[cfg(all(test, signal_fish_repository_tests))]
        record_long_lived_task_future(request_id.clone(), LongLivedTask::Ping, &ping_future);
        supervision.background_tasks[0] = Some(children.spawn(Child::Ping, ping_future));
    } else {
        drop(ping_task_close);
        drop(ping_probe_state_rx);
    }

    // Periodic per-connection RelayStats emission (protocol v3, opt-in via
    // `websocket.delivery_stats_interval_secs`; default 0 = disabled, so no
    // task is spawned at all). The v3 gate is enforced at EMISSION on every
    // tick — a pre-v3 connection on a stats-enabled deployment never observes
    // the frame — and re-reads the effective player id so the ticker follows
    // a reconnection reassignment.
    let delivery_stats_interval_secs = server
        .config()
        .websocket_config
        .delivery_stats_interval_secs;
    if delivery_stats_interval_secs > 0 {
        let server_for_stats = server.clone();
        let stats_tx = tx_clone.clone();
        let effective_player_id_for_stats = Arc::clone(&effective_player_id);
        let protocol_handshake_complete_for_stats = Arc::clone(&protocol_handshake_complete);
        let mut stats_task_close = stats_task_close;
        supervision.background_tasks[1] = Some(children.spawn(Child::Stats, async move {
            let mut ticker =
                crate::deadline::interval(Duration::from_secs(delivery_stats_interval_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // An interval's first tick resolves immediately; consume it so
            // frames arrive one full interval after the connection starts.
            ticker.tick().await;
            loop {
                tokio::select! {
                    reason = stats_task_close.closed() => {
                        tracing::debug!(?reason, "Connection closing; ending RelayStats emission");
                        break;
                    }
                    _ = ticker.tick() => {
                        if !protocol_handshake_complete_for_stats.load(Ordering::Acquire) {
                            continue;
                        }
                        let current_player_id = *effective_player_id_for_stats.read().await;
                        if !server_for_stats.client_supports_v3(&current_player_id) {
                            continue;
                        }
                        let Some(stats) = server_for_stats
                            .metrics()
                            .connection_delivery_stats(&current_player_id)
                        else {
                            continue;
                        };
                        let message = ServerMessage::RelayStats {
                            interval_ms: delivery_stats_interval_secs.saturating_mul(1_000),
                            sent_to_you: stats.sent_to_you.load(Ordering::Relaxed),
                            dropped_for_you: stats.dropped_for_you.load(Ordering::Relaxed),
                            backpressure_events: stats
                                .backpressure_events
                                .load(Ordering::Relaxed),
                        };
                        // Advisory frame on the connection's own queue: the
                        // counters are cumulative, so a frame skipped under
                        // load loses nothing — never wait on (or escalate
                        // over) a full queue, and never count the frame in
                        // the statistics it reports.
                        // Queue both atomically with the report trailing. With
                        // one available slot only the report is queued; with
                        // two, RelayStats precedes it. Exact future gaps can
                        // therefore append without an advisory causing a
                        // healthy connection to fail closed.
                        match stats_tx.try_enqueue_delivery_advisories(Arc::new(message)) {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::debug!(
                                    %current_player_id,
                                    "RelayStats skipped: preserving causal report capacity"
                                );
                            }
                            Err(TryEnqueueError::Full(_, _)) => {
                                tracing::debug!(
                                    %current_player_id,
                                    "Delivery advisories skipped: control queue full"
                                );
                            }
                            Err(
                                TryEnqueueError::Closed(_)
                                | TryEnqueueError::AccountabilityUnavailable(_)
                                | TryEnqueueError::InvalidMetadata(_),
                            ) => break,
                        }
                    }
                }
            }
        }));
    } else {
        // No ticker: the pre-cloned listener is simply unused (a watch
        // receiver clone; dropping it here keeps intent explicit).
        drop(stats_task_close);
    }

    // Spawn task to handle outgoing messages
    let server_clone = server.clone();
    let effective_player_id_for_send = Arc::clone(&effective_player_id);
    let lifecycle_for_send = Arc::clone(&connection_lifecycle);
    let send_task_close_signal = close_signal.clone();
    #[cfg(feature = "trace-validation")]
    let trace_for_output = trace;
    #[cfg(feature = "trace-validation")]
    let trace_output_for_send = trace_output;
    let send_future = async move {
        let config = server_clone.config();
        let batching_enabled = config.websocket_config.enable_batching;
        let max_sojourn = Duration::from_millis(config.websocket_config.max_sojourn_ms);
        let mut batcher = MessageBatcher::new(
            config.websocket_config.batch_size,
            config.websocket_config.batch_interval_ms,
        );

        // The write loop runs INSIDE this select so a close request interrupts
        // it at ANY await point — including a socket write wedged against a
        // peer that stopped reading, which is precisely the slow-consumer
        // state that triggers the close. Handling the close as a sibling loop
        // arm would only observe it BETWEEN writes, and a wedged write never
        // finishes; the sink half would then never drop and the connection
        // would linger as a zombie socket.
        let close_request = run_until_close(
            &mut send_task_close,
            std::pin::pin!(async {
                // Reliable admission can happen while a Ping, report, or batch
                // wait already owns the writer. Watch the queue independently of
                // those operations and preserve the selected write's own deadline.
                let reliable_expiry = std::pin::pin!(rx.reliable_sojourn_expired(max_sojourn));
                let _ = guard_reliable_sojourn(
                reliable_expiry,
                std::pin::pin!(async {
                    loop {
                        #[cfg(all(test, signal_fish_repository_tests))]
                        if let Some(pause) = WRITER_SELECTION_PAUSES
                            .get(&player_id)
                            .map(|entry| Arc::clone(entry.value()))
                        {
                            {
                                let mut queue = pause.queue.lock()
                                    .unwrap_or_else(|error| error.into_inner());
                                if queue.is_none() {
                                    *queue = Some(rx.sender_for_test());
                                }
                            }
                            pause.reached.notify_one();
                            pause.release.notified().await;
                        }
                        // Read outside the `select!`: the arm below only needs the
                        // deadline value, and borrowing `rx` inside the select would
                        // conflict with the `&mut` receive arm.
                        let pending_flush_deadline = rx.pending_unsupported_flush_deadline();
                        let received = tokio::select! {
                            biased;
                            command = ping_command_rx.recv() => {
                                let Some(command) = command else {
                                    break;
                                };
                                let write_started_at = Instant::now();
                                let probe = begin_ping_probe(
                                    &ping_probe_state_for_send,
                                    command.baseline_generation,
                                    command.nonce,
                                    write_started_at,
                                );
                                if let Err(inbound_generation) = probe {
                                    clear_ping_probe(&ping_probe_state_for_send, command.nonce);
                                    let _ = command.write_outcome.send(
                                        PingWriteOutcome::SkippedActivity {
                                            inbound_generation,
                                            outbound_generation: ping_probe_state_for_send
                                                .borrow()
                                                .outbound_generation,
                                        }
                                    );
                                    continue;
                                }
                                let outbound_advanced = ping_probe_state_for_send
                                    .borrow()
                                    .outbound_generation
                                    != command.baseline_outbound_generation;
                                let (ping_write_timeout, ping_write_timeout_reason) =
                                    ping_write_timeout_policy(
                                        outbound_advanced,
                                        max_sojourn,
                                        // Read here, not kept in the task's
                                        // state: only a Ping write uses it
                                        // (#2019).
                                        Duration::from_millis(
                                            server_clone
                                                .config()
                                                .websocket_config
                                                .slow_consumer_timeout_ms,
                                        ),
                                    );
                                let payload = command.nonce.to_be_bytes().to_vec().into();
                                // Boxed: a Ping write runs about once per interval, so
                                // the writer does not reserve its state while it waits
                                // (#2019).
                                match Box::pin(complete_ping_write(
                                    write_started_at,
                                    ping_write_timeout,
                                    ping_write_timeout_reason,
                                    sender.send(Message::Ping(payload)),
                                    &ping_probe_state_for_send,
                                    command.nonce,
                                    &send_task_close_signal,
                                    &server_clone,
                                ))
                                .await
                                {
                                    Ok(timing) => {
                                        let _ = command.write_outcome.send(
                                            PingWriteOutcome::Written(timing)
                                        );
                                        continue;
                                    }
                                    Err(PingWriteFailure::Socket(err)) => {
                                        tracing::debug!(
                                            error = %err,
                                            "Failed to write WebSocket Ping"
                                        );
                                    }
                                    Err(PingWriteFailure::DeadlineElapsed) => {
                                        tracing::info!(
                                            timeout_secs = ping_write_timeout.as_secs(),
                                            ?ping_write_timeout_reason,
                                            "WebSocket Ping write timed out - closing connection"
                                        );
                                    }
                                }
                                break;
                            }
                            // An idle recipient must still learn about coalesced
                            // omissions within a bounded time: without this the last
                            // range of a burst would wait for the next omission or
                            // for the connection to close. `recv`/`recv_batched` are
                            // cancel-safe, so losing this race costs nothing.
                            () = async {
                                match pending_flush_deadline {
                                    // Boxed: a deadline waits only while a report
                                    // does, so an idle connection's task must not
                                    // reserve a timer for it (#2019).
                                    Some(deadline) => {
                                        Box::pin(tokio::time::sleep_until(deadline)).await;
                                    }
                                    None => std::future::pending().await,
                                }
                            } => {
                                let current_player_id =
                                    *effective_player_id_for_send.read().await;
                                // Boxed: an idle connection's task must not
                                // reserve this write's state (#2019).
                                match Box::pin(write_idle_unsupported_report(
                                    &mut sender,
                                    &rx,
                                    &current_player_id,
                                    &server_clone,
                                    &send_task_close_signal,
                                    max_sojourn,
                                ))
                                .await
                                {
                                    Ok(true) => {
                                        record_outbound_probe_activity(
                                            &ping_probe_state_for_send,
                                            Instant::now(),
                                        );
                                    }
                                    Ok(false) => {}
                                    Err(_) => break,
                                }
                                continue;
                            }
                            received = async {
                                if batching_enabled {
                                    // Boxed: batching is off by default, and its
                                    // receive holds a batch timer that a connection
                                    // without batching must not reserve. Its
                                    // settings are read here for the same reason
                                    // (#2019).
                                    let websocket_config = &server_clone.config().websocket_config;
                                    Box::pin(rx.recv_batched(
                                        websocket_config.batch_size,
                                        Duration::from_millis(
                                            websocket_config.batch_interval_ms.max(1),
                                        ),
                                    ))
                                    .await
                                } else {
                                    rx.recv().await
                                }
                            } => received,
                        };
                        match received {
                            Ok(Some(message)) => {
                                // Boxed: the write path's state is several
                                // KiB, and an idle connection's task would
                                // otherwise reserve it while it waits (#2019).
                                if Box::pin(write_live_selection(
                                    &mut sender,
                                    &mut batcher,
                                    &mut rx,
                                    message,
                                    &effective_player_id_for_send,
                                    &server_clone,
                                    &send_task_close_signal,
                                    &ping_probe_state_for_send,
                                    max_sojourn,
                                ))
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(TryReceiveError::AccountabilityFailed) => {
                                if send_task_close_signal.request_close(CloseReason::SlowConsumer) {
                                    server_clone
                                        .metrics()
                                        .increment_websocket_slow_consumer_disconnects();
                                }
                                break;
                            }
                            Err(TryReceiveError::Empty | TryReceiveError::Disconnected) => break,
                        }
                    }
                }),
                &player_id,
                &server_clone,
                &send_task_close_signal,
                max_sojourn,
            )
            .await;
            }),
        )
        .await;

        // A close was requested (slow consumer, unregistration): the write
        // loop above was cancelled wherever it was; run the bounded farewell/
        // flush/close sequence. When the loop ended by itself there is nothing
        // more to write, but the drop metric must stay honest: a clean
        // channel-close exits only after a full flush (nothing buffered),
        // while a socket write error abandons whatever is still buffered with
        // the dead connection — count that instead of losing it silently from
        // an observability standpoint.
        // A terminal write error can end the loop while the reader is still
        // dispatching. Signal this socket before the bounded final writes or
        // ordered cleanup can wait. A reason already requested keeps priority.
        if close_request.is_none() {
            send_task_close_signal.request_close(CloseReason::Unregistered);
        }
        let reason = resolve_final_close_reason(close_request.flatten(), &send_task_close);
        let current_player_id = *effective_player_id_for_send.read().await;
        // Boxed: the close sequence runs once per connection, and its state
        // would otherwise be reserved for the connection's whole life (#2019).
        Box::pin(finalize_closed_connection(
            &mut sender,
            &mut rx,
            &mut batcher,
            reason,
            &current_player_id,
            &server_clone,
            &send_task_close_signal,
            &ping_probe_state_for_send,
            max_sojourn,
        ))
        .await;
        // Nothing is written after the farewell. Free this half of the socket,
        // the queue and the staging batch before the room cleanup, which can
        // wait behind every other closing connection (#2019).
        drop(sender);
        drop(rx);
        drop(batcher);

        // Cleanup when send task ends
        server_clone
            .unregister_client_with_lifecycle(lifecycle_for_send)
            .await;
        #[cfg(feature = "trace-validation")]
        if let (Some(trace), Some(path)) = (trace_for_output, trace_output_for_send) {
            if trace.has_delivery_attempts() {
                if let Err(error) = trace.append_jsonl(&path) {
                    tracing::error!(
                        %error,
                        path = %path.display(),
                        "Unable to append production socket delivery trace"
                    );
                }
            }
        }
    };
    #[cfg(all(test, signal_fish_repository_tests))]
    record_long_lived_task_future(request_id.clone(), LongLivedTask::Send, &send_future);
    let send_task = children.spawn(Child::Send, send_future);

    supervision.socket_tasks[0] = Some(send_task);

    // Handle incoming messages
    let token_binding_for_receive = token_binding;
    let server_clone = server.clone();
    let effective_player_id_for_receive = Arc::clone(&effective_player_id);
    let lifecycle_for_receive = Arc::clone(&connection_lifecycle);
    let auth_timeout_secs = server.config().websocket_config.auth_timeout_secs;
    let close_signal_for_receive = close_signal.clone();
    #[cfg(all(test, signal_fish_repository_tests))]
    let receive_sizes_key = request_id.clone();
    let request_id_for_receive = request_id;
    // This task lives as long as the connection. Its message handlers, queued
    // replies and error replies are boxed where they are awaited, so an idle
    // connection does not reserve their state while it waits for a frame
    // (#2019).
    // The task uses `token_binding_for_receive`, `request_id_for_receive` and
    // `close_signal_for_receive` where they are captured: a moved copy would
    // store each value twice in the task's state.
    let receive_future = async move {
        let mut active_player_id = player_id;
        let auth_deadline = checked_deadline(connection_start, auth_timeout);
        // Every inbound WebSocket frame — Text, Binary, Ping, Pong, Close —
        // counts as received activity (it also resets the idle window).
        let mut received_frames: u64 = 0;

        // Post-handshake idle timeout (0 = disabled). Wrapping each `receiver.next()`
        // means ANY inbound frame — Text, Binary, Ping, Pong, Close — counts as
        // activity and resets the window. The pre-handshake phase below is
        // bounded by the (stricter) handshake deadline instead.
        let idle_timeout_secs = server_clone.config().websocket_config.idle_timeout_secs;
        let idle_timeout = (idle_timeout_secs > 0).then(|| Duration::from_secs(idle_timeout_secs));

        let mut inbound_timer = InboundDeadlineTimer::new();
        loop {
            let inbound_deadline = InboundDeadline::for_connection(
                app_handshake_complete,
                auth_deadline,
                auth_timeout_secs,
                idle_timeout,
                idle_timeout_secs,
            );
            let msg = match inbound_deadline
                .read(&mut receive_task_close, &mut inbound_timer, receiver.next())
                .await
            {
                InboundRead::CloseRequested(reason) => {
                    tracing::debug!(
                        %active_player_id,
                        ?reason,
                        "Connection close requested; ending receive task"
                    );
                    break;
                }
                InboundRead::Completed(Some(msg)) => {
                    received_frames = received_frames.saturating_add(1);
                    msg
                }
                InboundRead::Completed(None) => break,
                InboundRead::DeadlineElapsed => {
                    // The upgrade's request id ties this cut to the accepted-
                    // upgrade log and the edge's own request logs, so "the
                    // upgrade succeeded but no client data arrived" is
                    // provable from the server's output alone.
                    let elapsed_ms =
                        u64::try_from(connection_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    match inbound_deadline.kind {
                        InboundDeadlineKind::Authentication => {
                            tracing::warn!(
                                %active_player_id,
                                request_id = %request_id_for_receive,
                                received_frames,
                                elapsed_ms,
                                timeout_secs = inbound_deadline.timeout_secs,
                                "Authentication timeout, closing connection"
                            );
                        }
                        InboundDeadlineKind::Idle => {
                            tracing::info!(
                                %active_player_id,
                                request_id = %request_id_for_receive,
                                received_frames,
                                elapsed_ms,
                                timeout_secs = inbound_deadline.timeout_secs,
                                "Idle timeout, closing connection"
                            );
                        }
                    }
                    if received_frames == 0 {
                        server_clone
                            .metrics()
                            .increment_websocket_zero_frame_timeout_disconnects();
                    }
                    // Timeout farewells use this connection's own outbound
                    // channel and never wait for capacity. The semantic close
                    // reason is pinned before generic unregistration can win.
                    inbound_deadline.expire(
                        &tx_clone,
                        &close_signal_for_receive,
                        &active_player_id,
                    );
                    break;
                }
            };

            // Process the message
            let msg = match msg {
                Ok(msg) => msg,
                Err(e) => {
                    tracing::warn!(%active_player_id, "WebSocket error: {}", e);
                    break;
                }
            };
            // The other socket half can finish unregistering while this
            // receive task holds an already-read frame. A replacement may
            // then reconnect under the same player ID. Stop the old task
            // before it reads policy or sends a response for that ID.
            if !server_clone
                .client_lifecycle(&active_player_id)
                .is_some_and(|current| Arc::ptr_eq(&current, &lifecycle_for_receive))
            {
                break;
            }
            #[cfg(all(test, signal_fish_repository_tests))]
            let _receive_frame_completion =
                if let Some((_, pause)) = RECEIVE_OWNERSHIP_PAUSES.remove(&active_player_id) {
                    pause.reached.notify_one();
                    pause.release.notified().await;
                    Some(ReceiveFrameCompletion(pause))
                } else {
                    None
                };
            let received_at = Instant::now();
            let _inbound_activity_guard = if !matches!(&msg, Message::Pong(_)) {
                // Publish transport liveness before parsing or any awaited
                // application work. Reliable delivery can backpressure the
                // handler, but it must not hide an already-decoded frame from
                // the idle-probe state machine.
                ping_probe_state_for_receive
                    .as_ref()
                    .map(|state| InboundProbeActivityGuard::begin(state, received_at))
            } else {
                None
            };

            // Boxed: a frame's locals and its handler's state live only while
            // the frame is handled, so a connection that waits for a frame does
            // not reserve them (#2019). The handlers run inline in this box, so
            // a frame still makes one allocation.
            let step = Box::pin(async {
                match msg {
                    Message::Text(text) => {
                        // Check message size limit
                        let max_size = server_clone.config().max_message_size;
                        if text.len() > max_size {
                            tracing::warn!(
                                %active_player_id,
                                size = text.len(),
                                max = max_size,
                                "Message exceeds size limit"
                            );
                            let _ = server_clone.send_error_to_player_from_lifecycle(
                                &active_player_id,
                                format!(
                                    "Message too large ({} bytes, max {} bytes)",
                                    text.len(),
                                    max_size
                                ),
                                Some(ErrorCode::MessageTooLarge),
                                Arc::clone(&lifecycle_for_receive),
                            )
                            .await;
                            return ReceiveLoop::Continue;
                        }

                        let client_message =
                            match parse_client_text_frame(&text, token_binding_for_receive.as_deref()) {
                                Ok(message) => message,
                                Err(err) => {
                                    tracing::warn!(
                                        %active_player_id,
                                        error = %err,
                                        "Rejected client WebSocket frame"
                                    );
                                    if err.should_disconnect() {
                                        // Farewell semantics: closing immediately, so
                                        // never wait or escalate on a full queue.
                                        enqueue_farewell_message(
                                            &tx_clone,
                                            &close_signal_for_receive,
                                            &active_player_id,
                                            ServerMessage::Error {
                                                message: err.user_message().to_string(),
                                                error_code: Some(err.error_code()),
                                            },
                                            "rejected frame (disconnecting)",
                                        );
                                        return ReceiveLoop::Break;
                                    }
                                    // Connection stays alive: the rejection notice
                                    // rides the reliable delivery path.
                                    let _ = server_clone.send_error_to_player_from_lifecycle(
                                        &active_player_id,
                                        err.user_message().to_string(),
                                        Some(err.error_code()),
                                        Arc::clone(&lifecycle_for_receive),
                                    )
                                    .await;
                                    return ReceiveLoop::Continue;
                                }
                            };

                        match client_message {
                            ClientMessage::Authenticate {
                                app_id,
                                connect_token,
                                sdk_version,
                                platform,
                                game_data_format,
                                protocol_version,
                                supported_transports,
                                supported_topologies,
                                requested_capabilities,
                                game_data_codecs,
                            } => {
                                // Boxed: Authenticate runs once per connection, so the receive
                                // task must not reserve its state for the connection's life (#2019).
                                let next = Box::pin(async {
                                    let _source_guard = lifecycle_for_receive.lock().await;
                                    if lifecycle_for_receive.player_id() != active_player_id
                                        || !server_clone
                                            .client_lifecycle(&active_player_id)
                                            .is_some_and(|current| {
                                                Arc::ptr_eq(&current, &lifecycle_for_receive)
                                            })
                                    {
                                        return ReceiveLoop::Break;
                                    }
                                    if server_clone.config().app_id_allowlist_enabled
                                        && app_handshake_complete
                                    {
                                        tracing::warn!(%active_player_id, "App-ID handshake already completed");
                                        let _ = server_clone
                                            .send_error_to_player(
                                                &active_player_id,
                                                "Authenticate already completed on this connection"
                                                    .to_string(),
                                                Some(ErrorCode::InvalidInput),
                                            )
                                            .await;
                                        return ReceiveLoop::Continue;
                                    }
                                    if !server_clone.config().app_id_allowlist_enabled
                                        && (authenticate_processed || received_application_message)
                                    {
                                        tracing::warn!(
                                            %active_player_id,
                                            "Authenticate must be the first client message"
                                        );
                                        // `authenticate_processed` survives a reconnect
                                        // identity swap, so this refusal also covers a
                                        // re-Authenticate on an already-swapped socket.
                                        let refusal = if authenticate_processed {
                                            "Authenticate already completed on this connection"
                                        } else {
                                            "Authenticate must be the first application message"
                                        };
                                        let _ = server_clone
                                            .send_error_to_player(
                                                &active_player_id,
                                                refusal.to_string(),
                                                Some(ErrorCode::InvalidInput),
                                            )
                                            .await;
                                        return ReceiveLoop::Continue;
                                    }

                                    // Validate App ID. In allowlist mode the
                                    // connection's source keys the per-source share of
                                    // the app rate budget; open mode resolves an
                                    // unauthenticated default context with no
                                    // app-level budget (per-connection bounds still
                                    // apply).
                                    match server_clone
                                        .app_id_allowlist
                                        .resolve_app_id(&app_id, addr.ip())
                                        .await
                                    {
                                        Ok(info) => {
                                            // Optional tenant credential (issue
                                            // #517): verified after the allowlist
                                            // resolves the app and before any
                                            // capability negotiation. When the
                                            // deployment (or the resolved app's
                                            // registration) requires the
                                            // credential (issue #574), its absence
                                            // is refused the same way — retryable,
                                            // so it charges the per-connection
                                            // error-reply budget (issue #518)
                                            // exactly like a failed verification,
                                            // and mutates no admission state
                                            // (`app_handshake_complete` is only
                                            // committed on full success).
                                            let token_required = info
                                                .require_connect_token
                                                .unwrap_or_else(|| server_clone.connect_token_required());
                                            if let Some(token) = connect_token.as_deref() {
                                                if let Err(error) =
                                                    server_clone.verify_connect_token(&app_id, token)
                                                {
                                                    let error_message = error.to_string();
                                                    tracing::warn!(
                                                        %active_player_id,
                                                        app_id = %app_id,
                                                        error = %error_message,
                                                        "Connect token rejected"
                                                    );
                                                    if !server_clone
                                                        .charge_error_reply(&active_player_id)
                                                        .await
                                                    {
                                                        return ReceiveLoop::Break;
                                                    }
                                                    let _ = enqueue_connection_message(
                                                        &tx_clone,
                                                        &close_signal_for_receive,
                                                        &server_clone,
                                                        slow_consumer_timeout,
                                                        &active_player_id,
                                                        ServerMessage::AuthenticationError {
                                                            error: error_message,
                                                            error_code: ErrorCode::ConnectTokenInvalid,
                                                        },
                                                        "connect token error",
                                                    )
                                                    .await;
                                                    return ReceiveLoop::Continue;
                                                }
                                            } else if token_required {
                                                tracing::warn!(
                                                    %active_player_id,
                                                    app_id = %app_id,
                                                    "Connect token required but absent"
                                                );
                                                if !server_clone.charge_error_reply(&active_player_id).await
                                                {
                                                    return ReceiveLoop::Break;
                                                }
                                                let _ = enqueue_connection_message(
                                                    &tx_clone,
                                                    &close_signal_for_receive,
                                                    &server_clone,
                                                    slow_consumer_timeout,
                                                    &active_player_id,
                                                    ServerMessage::AuthenticationError {
                                                        error: ErrorCode::ConnectTokenRequired
                                                            .description()
                                                            .to_string(),
                                                        error_code: ErrorCode::ConnectTokenRequired,
                                                    },
                                                    "connect token required",
                                                )
                                                .await;
                                                return ReceiveLoop::Continue;
                                            }

                                            let compatibility = match server_clone
                                                .protocol_config()
                                                .sdk_compatibility
                                                .evaluate(platform.as_deref(), sdk_version.as_deref())
                                            {
                                                Ok(report) => report,
                                                Err(err) => {
                                                    let error_message = err.to_string();
                                                    tracing::warn!(
                                                        %active_player_id,
                                                        app_id = %app_id,
                                                        ?sdk_version,
                                                        ?platform,
                                                        error = %error_message,
                                                        "SDK compatibility check failed"
                                                    );
                                                    // A retryable handshake refusal is a
                                                    // polite per-frame reply: it charges
                                                    // the per-connection error-reply
                                                    // budget (issue #518), so a
                                                    // bad-handshake loop cannot buy
                                                    // unbounded replies.
                                                    if !server_clone
                                                        .charge_error_reply(&active_player_id)
                                                        .await
                                                    {
                                                        return ReceiveLoop::Break;
                                                    }
                                                    let _ = enqueue_connection_message(
                                                        &tx_clone,
                                                        &close_signal_for_receive,
                                                        &server_clone,
                                                        slow_consumer_timeout,
                                                        &active_player_id,
                                                        ServerMessage::AuthenticationError {
                                                            error: error_message,
                                                            error_code: ErrorCode::SdkVersionUnsupported,
                                                        },
                                                        "SDK compatibility error",
                                                    )
                                                    .await;
                                                    return ReceiveLoop::Continue;
                                                }
                                            };

                                            let cfg = server_clone.protocol_config();
                                            let version_decision = decide_handshake_version(
                                                protocol_version,
                                                default_protocol_version,
                                                cfg.min_protocol_version,
                                                cfg.max_protocol_version,
                                                app_handshake_complete,
                                            );
                                            let negotiated_version = match version_decision {
                                                HandshakeVersionDecision::Accepted(version) => version,
                                                HandshakeVersionDecision::Retry(negotiated_version)
                                                | HandshakeVersionDecision::Close(negotiated_version) => {
                                                    let error_message = format!(
                                                    "Client protocol version {negotiated_version} is below the server minimum {}",
                                                    cfg.min_protocol_version
                                                );
                                                    tracing::warn!(
                                                        %active_player_id,
                                                        client_protocol_version = negotiated_version,
                                                        server_min_protocol_version = cfg.min_protocol_version,
                                                        "Protocol version negotiation failed"
                                                    );
                                                    // Charged like the SDK-refusal above
                                                    // (issue #518): a retryable refusal is
                                                    // still a one-write-one-reply channel.
                                                    if !server_clone
                                                        .charge_error_reply(&active_player_id)
                                                        .await
                                                    {
                                                        return ReceiveLoop::Break;
                                                    }
                                                    let _ = enqueue_connection_message(
                                                        &tx_clone,
                                                        &close_signal_for_receive,
                                                        &server_clone,
                                                        slow_consumer_timeout,
                                                        &active_player_id,
                                                        ServerMessage::AuthenticationError {
                                                            error: error_message,
                                                            error_code:
                                                                ErrorCode::UnsupportedProtocolVersion,
                                                        },
                                                        "protocol version compatibility error",
                                                    )
                                                    .await;
                                                    if matches!(
                                                        version_decision,
                                                        HandshakeVersionDecision::Close(_)
                                                    ) {
                                                        return ReceiveLoop::Break;
                                                    }
                                                    return ReceiveLoop::Continue;
                                                }
                                            };

                                            app_handshake_complete = true;
                                            authenticate_processed = true;
                                            server_clone
                                                .set_client_app_context(&active_player_id, info.clone());
                                            server_clone.apply_app_bandwidth_policy(&info);
                                            let supported_formats = server_clone
                                                .protocol_config()
                                                .supported_game_data_formats();
                                            let negotiated_format = match game_data_format {
                                                Some(format) if supported_formats.contains(&format) => {
                                                    format
                                                }
                                                Some(format) => {
                                                    let supported_list: Vec<String> = supported_formats
                                                        .iter()
                                                        .map(|format| format.as_wire_str().to_string())
                                                        .collect();
                                                    let error_message = format!(
                                                        "Requested game data format '{}' is not supported. Server supports: {}. Falling back to JSON.",
                                                        format.as_wire_str(),
                                                        supported_list.join(", ")
                                                    );
                                                    tracing::warn!(
                                                        %active_player_id,
                                                        requested_format = format.as_wire_str(),
                                                        supported_formats = %supported_list.join(", "),
                                                        "Client requested unsupported game_data_format"
                                                    );
                                                    // The capability-mismatch warning is
                                                    // a polite per-frame reply: it
                                                    // charges the error-reply budget
                                                    // (issue #518) like every other
                                                    // refusal, for contract uniformity.
                                                    // Authentication runs at most once
                                                    // per socket, so this arm fires at
                                                    // most once.
                                                    if server_clone
                                                        .charge_error_reply(&active_player_id)
                                                        .await
                                                    {
                                                        let _ = enqueue_connection_message(
                                                            &tx_clone,
                                                            &close_signal_for_receive,
                                                            &server_clone,
                                                            slow_consumer_timeout,
                                                            &active_player_id,
                                                            ServerMessage::Error {
                                                                message: error_message,
                                                                error_code: Some(
                                                                    ErrorCode::UnsupportedGameDataFormat,
                                                                ),
                                                            },
                                                            "game data format error",
                                                        )
                                                        .await;
                                                    }
                                                    GameDataEncoding::Json
                                                }
                                                None => GameDataEncoding::Json,
                                            };
                                            server_clone.set_client_game_data_format(
                                                &active_player_id,
                                                negotiated_format,
                                            );

                                            let (negotiated_transports, negotiated_topologies) =
                                                negotiate_capabilities(
                                                    negotiated_version,
                                                    supported_transports,
                                                    supported_topologies,
                                                );
                                            let room_operation_ids = negotiated_version >= 3
                                                && requested_capabilities.as_ref().is_some_and(
                                                    |capabilities| {
                                                        capabilities.iter().any(|capability| {
                                                            capability == ROOM_OPERATION_IDS_CAPABILITY
                                                        })
                                                    },
                                                );

                                            let requested = |token: &str| {
                                                requested_capabilities.as_ref().is_some_and(
                                                    |capabilities| {
                                                        capabilities
                                                            .iter()
                                                            .any(|capability| capability == token)
                                                    },
                                                )
                                            };
                                            // Compact frames (#2049): v3 only, behind
                                            // the deployment switch, and only on request.
                                            let compact_game_data =
                                                server_clone.protocol_config().enable_compact_game_data
                                                    && negotiated_version >= 3
                                                    && requested(COMPACT_GAME_DATA_CAPABILITY);
                                            server_clone.set_client_compact_game_data(
                                                &active_player_id,
                                                compact_game_data,
                                            );
                                            // Codecs (#2057): only on a compact
                                            // connection, behind their own switch.
                                            let game_data_codecs = negotiate_game_data_codecs(
                                                server_clone.protocol_config().enable_game_data_codecs,
                                                compact_game_data,
                                                requested(GAME_DATA_CODECS_CAPABILITY),
                                                game_data_codecs.as_deref(),
                                            );
                                            server_clone.set_client_game_data_codecs(
                                                &active_player_id,
                                                game_data_codecs,
                                            );
                                            // A compact connection sends binary frames
                                            // in every format, so it can also address.
                                            let addressed_binary = server_clone
                                                .supports_addressed_game_data()
                                                && negotiated_version >= 3
                                                && (negotiated_format != GameDataEncoding::Json
                                                    || compact_game_data)
                                                && requested(ADDRESSED_BINARY_GAME_DATA_CAPABILITY);
                                            server_clone.set_client_addressed_binary(
                                                &active_player_id,
                                                addressed_binary,
                                            );

                                            let min_protocol_version = cfg.min_protocol_version;
                                            let max_protocol_version = cfg.max_protocol_version;

                                            server_clone.set_client_protocol(
                                                &active_player_id,
                                                NegotiatedProtocol {
                                                    version: negotiated_version,
                                                    transports: negotiated_transports.clone(),
                                                    topologies: negotiated_topologies.clone(),
                                                },
                                            );
                                            server_clone.set_client_room_operation_ids(
                                                &active_player_id,
                                                room_operation_ids,
                                            );

                                            tracing::info!(
                                                %active_player_id,
                                                app_name = %info.name,
                                                app_id = %app_id,
                                                ?sdk_version,
                                                ?platform,
                                                protocol_version = negotiated_version,
                                                ?negotiated_transports,
                                                ?negotiated_topologies,
                                                "Public app ID accepted"
                                            );

                                            // Send success response
                                            let auth_response = ServerMessage::Authenticated {
                                                app_name: info.name.clone(),
                                                organization: info.organization.clone(),
                                                rate_limits: RateLimitInfo {
                                                    per_minute: info.rate_limits.per_minute,
                                                    per_hour: info.rate_limits.per_hour,
                                                    per_day: info.rate_limits.per_day,
                                                },
                                            };

                                            let player_name_rules =
                                                PlayerNameRulesPayload::from_protocol_config(
                                                    server_clone.protocol_config(),
                                                );
                                            let (
                                                response_protocol_version,
                                                response_min_protocol_version,
                                                response_max_protocol_version,
                                                response_transports,
                                            ) = if negotiated_version >= 3 {
                                                (
                                                    Some(negotiated_version),
                                                    Some(min_protocol_version),
                                                    Some(max_protocol_version),
                                                    Some(vec![
                                                        PROTOCOL_INFO_TRANSPORT_WEBSOCKET.to_string()
                                                    ]),
                                                )
                                            } else {
                                                (None, None, None, None)
                                            };
                                            // Computed before `supported_formats` moves into the
                                            // payload: the disclosure is projection-only, so the
                                            // borrow must end before the field consumes the vec.
                                            // v2 connections keep the frozen wire shape: no
                                            // disclosure even when caps are configured.
                                            // A codec connection gets the ceiling of every
                                            // format, the frame cap included, so a codec
                                            // sender can keep each compressed body within
                                            // the limit the server applies (#2057).
                                            let game_data_limits = if negotiated_version < 3 {
                                                None
                                            } else if game_data_codecs.is_empty() {
                                                GameDataLimitPayload::disclosure_for(
                                                    server_clone.config().max_game_data_bytes.as_ref(),
                                                    &supported_formats,
                                                )
                                            } else {
                                                Some(GameDataLimitPayload::effective_for(
                                                    server_clone.config().max_game_data_bytes.as_ref(),
                                                    server_clone.config().max_message_size,
                                                    &supported_formats,
                                                ))
                                            };
                                            let protocol_info = ServerMessage::ProtocolInfo(Box::new(
                                                ProtocolInfoPayload {
                                                    platform: compatibility.platform.clone(),
                                                    sdk_version: compatibility.sdk_version.clone(),
                                                    minimum_version: compatibility.minimum_version.clone(),
                                                    recommended_version: compatibility
                                                        .recommended_version
                                                        .clone(),
                                                    capabilities: protocol_info_capabilities(
                                                        compatibility.capabilities.clone(),
                                                        room_operation_ids,
                                                        addressed_binary,
                                                        compact_game_data,
                                                        !game_data_codecs.is_empty(),
                                                        negotiated_version,
                                                    ),
                                                    notes: compatibility.notes.clone(),
                                                    game_data_formats: supported_formats,
                                                    player_name_rules: Some(player_name_rules),
                                                    protocol_version: response_protocol_version,
                                                    min_protocol_version: response_min_protocol_version,
                                                    max_protocol_version: response_max_protocol_version,
                                                    transports: response_transports,
                                                    max_outbound_message_size: (negotiated_version >= 3)
                                                        .then_some(
                                                            server_clone.config().max_outbound_message_size,
                                                        ),
                                                    implementation_version: (negotiated_version >= 3)
                                                        .then(|| env!("CARGO_PKG_VERSION").to_string()),
                                                    game_data_limits,
                                                    game_data_codecs: (!game_data_codecs.is_empty())
                                                        .then_some(game_data_codecs),
                                                },
                                            ));

                                            let auth_response_queued =
                                                enqueue_connection_message(
                                                    &tx_clone,
                                                    &close_signal_for_receive,
                                                    &server_clone,
                                                    slow_consumer_timeout,
                                                    &active_player_id,
                                                    auth_response,
                                                    "authentication success response",
                                                )
                                                .await;
                                            let protocol_info_queued =
                                                enqueue_connection_message(
                                                    &tx_clone,
                                                    &close_signal_for_receive,
                                                    &server_clone,
                                                    slow_consumer_timeout,
                                                    &active_player_id,
                                                    protocol_info,
                                                    "protocol info response",
                                                )
                                                .await;
                                            if auth_response_queued && protocol_info_queued {
                                                protocol_handshake_complete.store(true, Ordering::Release);
                                            }
                                        }
                                        Err(e) => {
                                            // Debug-escaped deliberately: this arm
                                            // runs when the log-safety gate already
                                            // rejected the ID, so a raw `%` field
                                            // would let control characters forge
                                            // this log line.
                                            tracing::warn!(%active_player_id, ?app_id, "Public app ID rejected: {:?}", e);

                                            // Send error response.
                                            // The AppIdExpired, AppIdRevoked, and AppIdSuspended
                                            // variants are not currently returned by
                                            // `resolve_app_id`, but are retained for future
                                            // backend implementations (e.g., app status management
                                            // or admin-controlled app suspension).
                                            let error_code = match e {
                                                crate::auth::AuthError::DuplicateAppId => {
                                                    ErrorCode::InternalError
                                                }
                                                crate::auth::AuthError::InvalidAppId => {
                                                    ErrorCode::InvalidAppId
                                                }
                                                crate::auth::AuthError::AppIdExpired => {
                                                    ErrorCode::AppIdExpired
                                                }
                                                crate::auth::AuthError::AppIdRevoked => {
                                                    ErrorCode::AppIdRevoked
                                                }
                                                crate::auth::AuthError::AppIdSuspended => {
                                                    ErrorCode::AppIdSuspended
                                                }
                                                crate::auth::AuthError::RateLimitExceeded => {
                                                    ErrorCode::RateLimitExceeded
                                                }
                                            };

                                            // Farewell semantics: the connection is
                                            // closed immediately below, so this frame
                                            // is advisory and must not wait/escalate.
                                            enqueue_farewell_message(
                                                &tx_clone,
                                                &close_signal_for_receive,
                                                &active_player_id,
                                                ServerMessage::AuthenticationError {
                                                    error: format!("{e:?}"),
                                                    error_code,
                                                },
                                                "authentication failure response",
                                            );

                                            // Close connection after auth failure
                                            return ReceiveLoop::Break;
                                        }
                                    }
                                    ReceiveLoop::Proceed
                                })
                                .await;
                                match next {
                                    ReceiveLoop::Break => return ReceiveLoop::Break,
                                    ReceiveLoop::Continue => return ReceiveLoop::Continue,
                                    ReceiveLoop::Proceed => {}
                                }
                            }
                            other => {
                                if !app_handshake_complete {
                                    tracing::warn!(%active_player_id, "Received message before app-ID handshake");
                                    // Farewell semantics: closing immediately.
                                    enqueue_farewell_message(
                                        &tx_clone,
                                        &close_signal_for_receive,
                                        &active_player_id,
                                        ServerMessage::Error {
                                            message: "Authentication required".to_string(),
                                            error_code: Some(ErrorCode::MissingAppId),
                                        },
                                        "message before authentication",
                                    );
                                    return ReceiveLoop::Break;
                                }

                                received_application_message = true;
                                match other {
                                    ClientMessage::Reconnect {
                                        player_id: reconnect_player_id,
                                        room_id,
                                        auth_token,
                                    } => {
                                        if server_clone
                                            .handle_reconnect_with_identity_operation_from_lifecycle(
                                                &active_player_id,
                                                &reconnect_player_id,
                                                &room_id,
                                                &auth_token,
                                                Arc::clone(&effective_player_id_for_receive),
                                                None,
                                                Arc::clone(&lifecycle_for_receive),
                                            )
                                            .await
                                        {
                                            active_player_id = reconnect_player_id;
                                        }
                                    }
                                    ClientMessage::RoomOperation {
                                        operation_id,
                                        operation,
                                    } => match *operation {
                                        crate::protocol::RoomOperationRequest::Reconnect {
                                            player_id: reconnect_player_id,
                                            room_id,
                                            auth_token,
                                        } if server_clone
                                            .client_supports_room_operation_ids(&active_player_id) =>
                                        {
                                            if server_clone
                                                .handle_reconnect_with_identity_operation_from_lifecycle(
                                                    &active_player_id,
                                                    &reconnect_player_id,
                                                    &room_id,
                                                    &auth_token,
                                                    Arc::clone(&effective_player_id_for_receive),
                                                    Some(operation_id),
                                                    Arc::clone(&lifecycle_for_receive),
                                                )
                                                .await
                                            {
                                                active_player_id = reconnect_player_id;
                                            }
                                        }
                                        operation => {
                                            server_clone
                                                .handle_client_message_from_lifecycle(
                                                    &active_player_id,
                                                    ClientMessage::RoomOperation {
                                                        operation_id,
                                                        operation: Box::new(operation),
                                                    },
                                                    Arc::clone(&lifecycle_for_receive),
                                                )
                                                .await;
                                        }
                                    },
                                    other => {
                                        server_clone
                                            .handle_client_message_from_lifecycle(
                                                &active_player_id,
                                                other,
                                                Arc::clone(&lifecycle_for_receive),
                                            )
                                            .await;
                                    }
                                }
                                if !server_clone.config().app_id_allowlist_enabled
                                    && !authenticate_processed
                                {
                                    protocol_handshake_complete.store(true, Ordering::Release);
                                }
                            }
                        }
                    }
                    Message::Binary(payload) => {
                        // Negotiated at authentication: every later binary frame
                        // of this connection is a compact frame (#2049).
                        let compact = server_clone.client_supports_compact_game_data(&active_player_id);
                        let payload = if let Some(binding) = token_binding_for_receive.as_ref() {
                            let verified = if compact {
                                parse_compact_binary_message(&payload, binding)
                                    .map(|frame_len| payload.slice(..frame_len))
                            } else {
                                parse_binary_message(&payload, binding).map(bytes::Bytes::from)
                            };
                            match verified {
                                Ok(payload) => payload,
                                Err(err) => {
                                    tracing::warn!(
                                        %active_player_id,
                                        error = %err,
                                        "Rejected token-bound binary frame"
                                    );
                                    enqueue_farewell_message(
                                        &tx_clone,
                                        &close_signal_for_receive,
                                        &active_player_id,
                                        ServerMessage::Error {
                                            message: err.user_message().to_string(),
                                            error_code: Some(err.error_code()),
                                        },
                                        "invalid token-bound binary frame",
                                    );
                                    return ReceiveLoop::Break;
                                }
                            }
                        } else {
                            payload
                        };

                        if !app_handshake_complete {
                            tracing::warn!(%active_player_id, "Received binary message before app-ID handshake");
                            // Farewell semantics: closing immediately.
                            enqueue_farewell_message(
                                &tx_clone,
                                &close_signal_for_receive,
                                &active_player_id,
                                ServerMessage::Error {
                                    message: "Authentication required before sending binary data"
                                        .to_string(),
                                    error_code: Some(ErrorCode::MissingAppId),
                                },
                                "binary before authentication",
                            );
                            return ReceiveLoop::Break;
                        }

                        received_application_message = true;
                        if compact {
                            server_clone.handle_compact_game_data_frame_from_lifecycle(
                                &active_player_id,
                                payload,
                                Arc::clone(&lifecycle_for_receive),
                            )
                            .await;
                            if !server_clone.config().app_id_allowlist_enabled
                                && !authenticate_processed
                            {
                                protocol_handshake_complete.store(true, Ordering::Release);
                            }
                            return ReceiveLoop::Continue;
                        }
                        let encoding = server_clone.client_game_data_format(&active_player_id);
                        if encoding == GameDataEncoding::Json {
                            tracing::warn!(
                                %active_player_id,
                                "Client negotiated JSON game data but sent binary payload; dropping"
                            );
                            let _ = server_clone.send_error_to_player_from_lifecycle(
                                &active_player_id,
                                "Binary payloads are disabled for this connection".to_string(),
                                Some(ErrorCode::InvalidInput),
                                Arc::clone(&lifecycle_for_receive),
                            )
                            .await;
                            if !server_clone.config().app_id_allowlist_enabled
                                && !authenticate_processed
                            {
                                protocol_handshake_complete.store(true, Ordering::Release);
                            }
                            return ReceiveLoop::Continue;
                        }

                        let decoded =
                            if server_clone.client_supports_addressed_binary(&active_player_id) {
                                decode_addressed_binary_ingress(payload)
                            } else {
                                Some((None, payload))
                            };
                        match decoded {
                            Some((Some(recipient), payload)) => {
                                    server_clone.handle_addressed_game_data_binary_from_lifecycle(
                                        &active_player_id,
                                        encoding,
                                        payload,
                                        Arc::clone(&lifecycle_for_receive),
                                        AddressedTarget::Player(recipient),
                                    )
                                .await;
                            }
                            Some((None, payload)) => {
                                server_clone.handle_game_data_binary_from_lifecycle(
                                    &active_player_id,
                                    encoding,
                                    payload,
                                    Arc::clone(&lifecycle_for_receive),
                                )
                                .await;
                            }
                            None => {
                                let _ = server_clone.send_error_to_player_from_lifecycle(
                                    &active_player_id,
                                    "Invalid negotiated binary game data frame".into(),
                                    Some(ErrorCode::InvalidInput),
                                    Arc::clone(&lifecycle_for_receive),
                                )
                                .await;
                            }
                        }
                        if !server_clone.config().app_id_allowlist_enabled && !authenticate_processed {
                            protocol_handshake_complete.store(true, Ordering::Release);
                        }
                    }
                    Message::Close(_) => {
                        tracing::info!(%active_player_id, "WebSocket connection closed");
                        return ReceiveLoop::Break;
                    }
                    Message::Pong(payload) => {
                        if let Ok(bytes) = <[u8; 8]>::try_from(payload.as_ref()) {
                            let nonce = u64::from_be_bytes(bytes);
                            if let Some(state) = &ping_probe_state_for_receive {
                                try_record_matching_pong(state, nonce, received_at);
                            }
                        }
                        // Publish the probe observation before a potentially slow
                        // activity refresh so deadline evaluation stays independent.
                        server_clone.record_transport_activity_from_lifecycle(
                            &active_player_id,
                            Arc::clone(&lifecycle_for_receive),
                        )
                        .await;
                    }
                    Message::Ping(_) => {
                        // A compliant client keepalive is inbound transport
                        // activity. It already suppressed this window's own probe
                        // via the inbound-activity guard, so liveness must be
                        // refreshed here too — otherwise a Ping-only client
                        // starves the activity reaper and is deterministically
                        // evicted while fully healthy.
                        server_clone.record_transport_activity_from_lifecycle(
                            &active_player_id,
                            Arc::clone(&lifecycle_for_receive),
                        )
                        .await;
                    }
                }
                ReceiveLoop::Continue
            })
            .await;
            if matches!(step, ReceiveLoop::Break) {
                break;
            }
        }

        // Stop the live writer as soon as the reader exits. Room cleanup can
        // wait for an admitted operation that still owns the socket lifecycle.
        close_signal_for_receive.request_close(CloseReason::Unregistered);
        let close_read_deadline = checked_deadline(
            close_signal_for_receive
                .requested_at()
                .unwrap_or_else(Instant::now),
            CLOSE_WRITE_TIMEOUT.saturating_mul(REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS),
        );
        // Boxed: the close sequence runs once per connection (#2019).
        Box::pin(async {
            tokio::join!(
                server_clone.unregister_client_with_lifecycle(lifecycle_for_receive),
                drain_peer_close(receiver, close_read_deadline),
            )
        })
        .await;
    };
    #[cfg(all(test, signal_fish_repository_tests))]
    record_long_lived_task_future(receive_sizes_key, LongLivedTask::Receive, &receive_future);
    let receive_task = children.spawn(Child::Receive, receive_future);

    supervision.socket_tasks[1] = Some(receive_task);
    #[cfg(test)]
    if let Some((_, injection)) = socket_failure_injection {
        injection.reached.notify_one();
        injection.release.notified().await;
        let task = match injection.kind {
            SocketFailureKind::SupervisorPanic | SocketFailureKind::SupervisorReconnected => {
                panic!("Injected WebSocket supervisor failure");
            }
            SocketFailureKind::SupervisorBeforeTasks => unreachable!("early injection already ran"),
            SocketFailureKind::ReaderAbort => &supervision.socket_tasks[1],
            SocketFailureKind::WriterAbort => &supervision.socket_tasks[0],
            SocketFailureKind::PingAbort => &supervision.background_tasks[0],
            SocketFailureKind::StatsAbort => &supervision.background_tasks[1],
        };
        task.as_ref().expect("injected child is enabled").abort();
    }

    enum CompletedSocketTask {
        Socket(usize),
        Background(usize),
    }

    let [send_task, receive_task] = &mut supervision.socket_tasks;
    let [ping_task, stats_task] = &mut supervision.background_tasks;
    let (completed_socket_task, task_result) = tokio::select! {
        result = wait_socket_child(send_task) => (CompletedSocketTask::Socket(0), result),
        result = wait_socket_child(receive_task) => (CompletedSocketTask::Socket(1), result),
        result = wait_socket_child(ping_task) => (CompletedSocketTask::Background(0), result),
        result = wait_socket_child(stats_task) => (CompletedSocketTask::Background(1), result),
    };
    // Remove the completed handle before diagnostics or cleanup can unwind.
    // A completed JoinHandle cannot be polled a second time.
    match completed_socket_task {
        CompletedSocketTask::Socket(index) => drop(
            supervision
                .socket_tasks
                .get_mut(index)
                .and_then(Option::take),
        ),
        CompletedSocketTask::Background(index) => {
            drop(
                supervision
                    .background_tasks
                    .get_mut(index)
                    .and_then(Option::take),
            );
        }
    }
    // A failed socket half cannot signal its own close. An exited watcher
    // also ends the connection. Wake the surviving tasks before ordered room
    // cleanup can wait on the lifecycle gate.
    if task_result.is_err() || matches!(completed_socket_task, CompletedSocketTask::Background(_)) {
        close_signal.request_close(CloseReason::Unregistered);
    }
    let current_player_id = *effective_player_id.read().await;
    match task_result {
        Ok(()) => tracing::info!(%current_player_id, "Socket task completed"),
        Err(error) => {
            tracing::warn!(%current_player_id, panicked = error.is_panic(), canceled = error.is_cancelled(), "Socket task failed")
        }
    }

    // Keep the supervisor alive through the other half's bounded teardown.
    // The wrapper joins that half and the optional tickers.
    Box::pin(server.unregister_client_with_lifecycle(connection_lifecycle)).await;
}

#[cfg(test)]
mod tests {
    #[cfg(signal_fish_repository_tests)]
    include!("reconnect_partial_write_tests.rs");

    use super::*;
    use crate::database::DatabaseConfig;
    use crate::protocol::{ClientMessage, ServerMessage};
    use crate::server::ServerConfig;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicBool;
    use std::task::Context;
    use tokio_tungstenite::{connect_async, tungstenite::Message as TungsteniteMessage};

    #[tokio::test(start_paused = true)]
    async fn peer_close_reader_bounds_silence_and_does_not_restart_on_data() {
        let budget = CLOSE_WRITE_TIMEOUT.saturating_mul(REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS);
        let started = Instant::now();
        let mut silent = futures_util::stream::pending::<Result<Message, ()>>();
        drain_peer_close(&mut silent, started + budget).await;
        assert_eq!(started.elapsed(), budget);

        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let producer_count = Arc::clone(&produced);
        let mut data = futures_util::stream::unfold((), move |()| {
            let count = Arc::clone(&producer_count);
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                count.fetch_add(1, Ordering::Relaxed);
                Some((
                    Ok::<_, ()>(Message::Text("late application frame".into())),
                    (),
                ))
            }
        })
        .boxed();
        let started = Instant::now();
        drain_peer_close(&mut data, started + budget).await;
        assert_eq!(started.elapsed(), budget);
        assert_eq!(produced.load(Ordering::Relaxed), 7);

        let polled = AtomicBool::new(false);
        let mut ready = futures_util::stream::poll_fn(|_| {
            polled.store(true, Ordering::Relaxed);
            std::task::Poll::Ready(Some(Ok::<_, ()>(Message::Text("late".into()))))
        });
        drain_peer_close(&mut ready, Instant::now()).await;
        assert!(!polled.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn peer_close_reader_yields_while_peer_data_stays_ready() {
        let reached = Arc::new(tokio::sync::Notify::new());
        let observed = Arc::clone(&reached);
        let deadline = Instant::now() + Duration::from_secs(4);
        let task = tokio::spawn(async move {
            let mut ready = futures_util::stream::poll_fn(|_| {
                observed.notify_one();
                std::task::Poll::Ready(Some(Ok::<_, ()>(Message::Text("late".into()))))
            });
            drain_peer_close(&mut ready, deadline).await;
        });
        reached.notified().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        task.await
            .expect("ready peer data cannot starve the close deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn peer_close_reader_stops_on_close_error_or_eof() {
        for terminal in [Some(Ok(Message::Close(None))), Some(Err(())), None] {
            let has_terminal = terminal.is_some();
            let mut frames = futures_util::stream::iter(
                std::iter::once(Ok(Message::Text("in flight".into())))
                    .chain(terminal)
                    .chain(has_terminal.then_some(Ok(Message::Text("unread tail".into())))),
            );
            let started = Instant::now();
            drain_peer_close(&mut frames, started + Duration::from_secs(4)).await;
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert_eq!(frames.next().await.is_some(), has_terminal);
        }
    }

    async fn test_server() -> Arc<EnhancedGameServer> {
        test_server_with_config(ServerConfig::default()).await
    }

    async fn test_server_with_config(config: ServerConfig) -> Arc<EnhancedGameServer> {
        EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("construct connection test server")
    }

    #[tokio::test(start_paused = true)]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn old_socket_receive_frame_cannot_affect_restored_player() {
        use crate::protocol::ServerMessage;

        // Real socket readiness must use the real clock before any I/O starts.
        // A paused clock can expire the timeout before the OS finishes the handshake.
        tokio::time::resume();

        let repeated_auth = ClientMessage::Authenticate {
            app_id: "public".to_string(),
            connect_token: None,
            sdk_version: None,
            platform: None,
            game_data_format: None,
            protocol_version: None,
            supported_transports: None,
            supported_topologies: None,
            requested_capabilities: None,
            game_data_codecs: None,
        };
        for stale_frame in [
            TungsteniteMessage::Text("{".into()),
            TungsteniteMessage::Ping(Vec::new().into()),
            TungsteniteMessage::Pong(Vec::new().into()),
            TungsteniteMessage::Binary(vec![1, 2, 3].into()),
            TungsteniteMessage::Text(serde_json::to_string(&repeated_auth).unwrap().into()),
        ] {
            let server = test_server_with_config(ServerConfig {
                heartbeat_throttle: Duration::ZERO,
                rate_limit_config: crate::rate_limit::RateLimitConfig {
                    max_inbound_error_replies: 1,
                    ..crate::rate_limit::RateLimitConfig::default()
                },
                ..ServerConfig::default()
            })
            .await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind socket test listener");
            let addr = listener.local_addr().expect("read socket test address");
            let app = super::super::routes::create_standalone_router("http://localhost:3000")
                .with_state(Arc::clone(&server));
            let serve_task = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .expect("serve socket test");
            });
            let (mut old_socket, _) = tokio::time::timeout(
                Duration::from_secs(10),
                connect_async(format!("ws://{addr}/v3/ws")),
            )
            .await
            .expect("old socket connect timeout")
            .expect("connect old socket");
            let join = ClientMessage::JoinRoom {
                game_name: "stale-receive".to_string(),
                room_code: None,
                player_name: "old".to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,
                password: None,
                join_only: None,
            };
            old_socket
                .send(TungsteniteMessage::Text(
                    serde_json::to_string(&join).unwrap().into(),
                ))
                .await
                .expect("join from old socket");
            let join_deadline = Instant::now() + Duration::from_secs(10);
            let (old_id, room_id, token) = loop {
                let frame = tokio::time::timeout_at(join_deadline, old_socket.next())
                    .await
                    .expect("join response timeout")
                    .expect("join response frame")
                    .expect("read join response");
                if let TungsteniteMessage::Text(text) = frame {
                    if let ServerMessage::RoomJoined(payload) =
                        serde_json::from_str::<ServerMessage>(&text).expect("decode join response")
                    {
                        break (
                            payload.player_id,
                            payload.room_id,
                            payload.reconnection_token.expect("v3 reconnect token"),
                        );
                    }
                }
            };

            let pause = arm_receive_ownership_pause(old_id);
            old_socket
                .send(stale_frame.clone())
                .await
                .expect("send stale frame");
            tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                .await
                .expect("old frame did not reach receive pause");
            server.unregister_client(&old_id).await;

            let (replacement_tx, mut replacement_rx) = tokio::sync::mpsc::channel(16);
            let transient_id = server
                .register_client(replacement_tx, "127.0.0.1:48180".parse().unwrap())
                .await
                .expect("register replacement");
            server.set_client_protocol(
                &transient_id,
                NegotiatedProtocol {
                    version: 3,
                    transports: vec![Transport::Relay],
                    topologies: vec![Topology::Relay],
                },
            );
            assert!(
                server
                    .handle_reconnect(&transient_id, &old_id, &room_id, &token)
                    .await
            );
            let baseline = tokio::time::timeout(Duration::from_secs(10), replacement_rx.recv())
                .await
                .expect("reconnect baseline timeout")
                .expect("replacement channel stays open");
            assert!(matches!(baseline.as_ref(), ServerMessage::Reconnected(_)));
            let authority = replacement_rx.try_recv().expect("restored authority event");
            assert!(matches!(
                authority.as_ref(),
                ServerMessage::AuthorityChanged {
                    authority_player: Some(player_id),
                    you_are_authority: true,
                } if *player_id == old_id
            ));
            match replacement_rx.try_recv() {
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                other => panic!("unexpected message after reconnect baseline: {other:?}"),
            }

            let heartbeat_updates_before =
                server.metrics().heartbeat_updates.load(Ordering::Relaxed);
            pause.release.notify_one();
            tokio::time::timeout(Duration::from_secs(10), pause.finished.notified())
                .await
                .expect("old frame did not finish");
            match replacement_rx.try_recv() {
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                other => panic!("old frame affected replacement: {stale_frame:?}, {other:?}"),
            }
            assert_eq!(
                server.metrics().heartbeat_updates.load(Ordering::Relaxed),
                heartbeat_updates_before,
                "old control frame refreshed replacement activity: {stale_frame:?}"
            );

            server
                .send_error_to_player_from_lifecycle(
                    &old_id,
                    "current refusal".to_string(),
                    Some(ErrorCode::InvalidInput),
                    server
                        .client_lifecycle(&old_id)
                        .expect("replacement lifecycle"),
                )
                .await
                .expect("current socket refusal");
            let current_reply =
                tokio::time::timeout(Duration::from_secs(10), replacement_rx.recv())
                    .await
                    .expect("current refusal timeout")
                    .expect("replacement channel stays open");
            assert!(
                matches!(current_reply.as_ref(), ServerMessage::Error { message, error_code: Some(ErrorCode::InvalidInput) } if message == "current refusal"),
                "old frame charged the replacement's only reply: {stale_frame:?}, {current_reply:?}"
            );

            drop(old_socket);
            server.unregister_client(&old_id).await;
            assert_eq!(
                server
                    .wait_for_shutdown_connections(
                        crate::websocket::registered_connection_shutdown_settle_timeout(),
                    )
                    .await,
                0,
                "old socket handler must finish before releasing the server"
            );
            serve_task.abort();
            let _ = serve_task.await;
        }
    }

    /// A05/A06: cut two real TCP sockets after the server serialized the
    /// baseline, before the relay delivers it to the client. This controls
    /// post-write loss, not partial writes, TLS, or a pre-commit disconnect.
    #[tokio::test]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn test_lost_reconnected_wire_response_requires_fresh_join() {
        use tokio::io::{AsyncRead, AsyncWrite};
        use tokio_tungstenite::{accept_async, WebSocketStream};

        async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
            socket: &mut WebSocketStream<S>,
        ) -> ServerMessage {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let frame = tokio::time::timeout_at(deadline, socket.next())
                    .await
                    .expect("server response timeout")
                    .expect("server response stream ended")
                    .expect("server response socket error");
                if let TungsteniteMessage::Text(text) = frame {
                    return serde_json::from_str(&text).expect("decode server response");
                }
            }
        }

        async fn send<S: AsyncRead + AsyncWrite + Unpin>(
            socket: &mut WebSocketStream<S>,
            message: &ClientMessage,
        ) {
            tokio::time::timeout(
                Duration::from_secs(10),
                socket.send(TungsteniteMessage::Text(
                    serde_json::to_string(message).unwrap().into(),
                )),
            )
            .await
            .expect("client send timeout")
            .expect("client send error");
        }

        for lose_response in [false, true] {
            let server = test_server().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind reconnect server");
            let addr = listener.local_addr().unwrap();
            let url = format!("ws://{addr}/v3/ws");
            let app = super::super::routes::create_standalone_router("http://localhost:3000")
                .with_state(Arc::clone(&server));
            let serve_task = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .expect("serve reconnect server");
            });
            let mut proxy_task = None;
            let exchange = async {
                let join = |room_code, player_name: &str| ClientMessage::JoinRoom {
                    game_name: "lost-reconnect-wire".to_string(),
                    room_code,
                    player_name: player_name.to_string(),
                    max_players: Some(2),
                    supports_authority: Some(true),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                };
                let (mut incumbent, _) = connect_async(&url).await.unwrap();
                send(&mut incumbent, &join(None, "incumbent")).await;
                let ServerMessage::RoomJoined(room) = receive(&mut incumbent).await else {
                    panic!("incumbent must create room");
                };
                let (mut original, _) = connect_async(&url).await.unwrap();
                send(
                    &mut original,
                    &join(Some(room.room_code.clone()), "recovering"),
                )
                .await;
                let ServerMessage::RoomJoined(original_join) = receive(&mut original).await else {
                    panic!("original socket must join room");
                };
                let player_id = original_join.player_id;
                let old_token = original_join.reconnection_token.expect("original v3 token");
                // A physical drop must create the pending record; do not call unregister.
                drop(original);
                let manager = server.reconnection_manager().expect("reconnect manager");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !manager.has_pending_reconnection(&player_id).await {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("original TCP loss did not arm reconnect");

                let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind response-loss relay");
                let proxy_addr = proxy_listener.local_addr().unwrap();
                let upstream_url = url.clone();
                proxy_task = Some(tokio::spawn(async move {
                    let (tcp, _) = proxy_listener.accept().await.unwrap();
                    let mut downstream = accept_async(tcp).await.unwrap();
                    let (mut upstream, _) = connect_async(upstream_url).await.unwrap();
                    loop {
                        tokio::select! {
                            frame = downstream.next() => {
                                upstream.send(frame.expect("client relay frame").unwrap())
                                    .await.expect("forward client frame");
                            }
                            frame = upstream.next() => {
                                let frame = frame.expect("server relay frame").unwrap();
                                let baseline = match &frame {
                                    TungsteniteMessage::Text(text) => {
                                        match serde_json::from_str::<ServerMessage>(text).unwrap() {
                                            ServerMessage::Reconnected(payload) => Some(payload),
                                            _ => None,
                                        }
                                    }
                                    _ => None,
                                };
                                if let Some(payload) = baseline {
                                    if !lose_response {
                                        downstream.send(frame).await.expect("forward baseline control");
                                    }
                                    // Drop both real transports without a WebSocket Close.
                                    // The client never receives the lost baseline bytes.
                                    drop(upstream);
                                    drop(downstream);
                                    return payload;
                                }
                                downstream.send(frame).await.expect("forward server frame");
                            }
                        }
                    }
                }));
                let (mut reconnecting, _) =
                    connect_async(format!("ws://{proxy_addr}")).await.unwrap();
                let reconnect = |auth_token| ClientMessage::Reconnect {
                    player_id,
                    room_id: room.room_id,
                    auth_token,
                };
                send(&mut reconnecting, &reconnect(old_token.clone())).await;
                let intercepted_result = tokio::time::timeout(
                    Duration::from_secs(10),
                    proxy_task.as_mut().expect("relay task"),
                )
                .await;
                // A completed handle cannot be polled twice during cleanup.
                let intercepted = match intercepted_result {
                    Ok(joined) => {
                        drop(proxy_task.take());
                        joined.expect("relay panicked")
                    }
                    Err(_) => panic!("relay never intercepted baseline"),
                };
                assert_eq!(intercepted.player_id, player_id);
                assert_eq!(intercepted.room_id, room.room_id);
                let rotated_token = intercepted.reconnection_token.expect("rotated wire token");
                assert!(
                    rotated_token != old_token,
                    "wire baseline must rotate the credential"
                );
                if lose_response {
                    let end = tokio::time::timeout(Duration::from_secs(10), reconnecting.next())
                        .await
                        .expect("cut client transport remained open");
                    assert!(
                        matches!(end, None | Some(Err(_))),
                        "lost-response client must observe transport loss without an application frame"
                    );
                } else {
                    let ServerMessage::Reconnected(observed) = receive(&mut reconnecting).await
                    else {
                        panic!("forwarding control must deliver baseline");
                    };
                    assert!(observed.reconnection_token.as_ref() == Some(&rotated_token));
                }
                drop(reconnecting);
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !manager.has_pending_reconnection(&player_id).await {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("relay TCP loss did not arm reconnect");
                assert!(
                    manager
                        .validate_reconnection(&player_id, &room.room_id, &rotated_token)
                        .await
                        .is_ok(),
                    "physical loss must retain the rotated credential"
                );

                let (mut retry, _) = connect_async(&url).await.unwrap();
                send(&mut retry, &reconnect(old_token.clone())).await;
                assert!(
                    matches!(
                        receive(&mut retry).await,
                        ServerMessage::ReconnectionFailed {
                            error_code: ErrorCode::ReconnectionTokenInvalid,
                            ..
                        }
                    ),
                    "spent credential must fail after wire loss"
                );
                if lose_response {
                    // Use only the credential state the application actually received.
                    send(
                        &mut retry,
                        &join(Some(room.room_code.clone()), "recovering"),
                    )
                    .await;
                    let ServerMessage::RoomJoined(fresh) = receive(&mut retry).await else {
                        panic!("fresh join must recover after lost response");
                    };
                    assert_eq!(fresh.room_id, room.room_id);
                    assert_ne!(fresh.player_id, player_id);
                    assert!(fresh.reconnection_token.is_some());
                    let members = server
                        .database()
                        .get_room_players(&room.room_id)
                        .await
                        .expect("read recovered room membership");
                    assert!(
                        members
                            .iter()
                            .any(|member| member.id == fresh.player_id
                                && member.name == "recovering"),
                        "fresh identity must retain the requested player name"
                    );
                    assert!(
                        !members.iter().any(|member| member.id == player_id),
                        "lost identity must remain absent from live membership"
                    );
                    assert!(
                        manager.has_pending_reconnection(&player_id).await,
                        "fresh join must not consume the unknown credential's pending record"
                    );
                } else {
                    send(&mut retry, &reconnect(rotated_token)).await;
                    assert!(
                        matches!(receive(&mut retry).await,
                        ServerMessage::Reconnected(payload) if payload.player_id == player_id),
                        "delivered credential must restore the original identity"
                    );
                }
                drop(retry);
                drop(incumbent);
            };
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                std::panic::AssertUnwindSafe(exchange).catch_unwind(),
            )
            .await;
            if let Some(proxy) = proxy_task.take() {
                proxy.abort();
                let _ = proxy.await;
            }
            server.begin_shutdown_drain();
            server.close_connections_for_shutdown();
            let remaining = server
                .wait_for_shutdown_connections(
                    crate::websocket::registered_connection_shutdown_settle_timeout(),
                )
                .await;
            serve_task.abort();
            let _ = serve_task.await;
            assert_eq!(remaining, 0, "reconnect experiment leaked socket handlers");
            match result {
                Ok(Ok(())) => {}
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(_) => panic!("reconnect wire experiment exceeded its deadline"),
            }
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

    #[tokio::test(start_paused = true)]
    async fn inbound_deadlines_reject_frames_ready_at_or_after_boundary() {
        for (kind, advance_by, context) in [
            (
                InboundDeadlineKind::Authentication,
                Duration::from_millis(10),
                "authentication input at deadline",
            ),
            (
                InboundDeadlineKind::Authentication,
                Duration::from_millis(11),
                "authentication input after deadline",
            ),
            (
                InboundDeadlineKind::Idle,
                Duration::from_millis(10),
                "idle input at deadline",
            ),
            (
                InboundDeadlineKind::Idle,
                Duration::from_millis(11),
                "idle input after deadline",
            ),
        ] {
            let (_signal, mut close) = ConnectionCloseSignal::channel();
            let (release, read) = tokio::sync::oneshot::channel();
            let deadline = Instant::now() + Duration::from_millis(10);
            let policy = InboundDeadline::for_connection(
                kind == InboundDeadlineKind::Idle,
                deadline,
                10,
                Some(Duration::from_millis(10)),
                10,
            );
            assert_eq!(policy.kind, kind, "{context}: selected policy");
            let mut timer = InboundDeadlineTimer::new();
            let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

            assert!(
                futures_util::poll!(&mut bounded).is_pending(),
                "{context}: read must first be observed pending"
            );
            tokio::time::advance(advance_by).await;
            release.send(()).expect("release inbound frame");

            assert!(
                matches!(bounded.await, InboundRead::DeadlineElapsed),
                "{context}: expired input must not be admitted for {kind:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_deadlines_accept_frames_strictly_before_boundary() {
        for kind in [
            InboundDeadlineKind::Authentication,
            InboundDeadlineKind::Idle,
        ] {
            let (_signal, mut close) = ConnectionCloseSignal::channel();
            let (release, read) = tokio::sync::oneshot::channel();
            let deadline = Instant::now() + Duration::from_millis(10);
            let policy = InboundDeadline::for_connection(
                kind == InboundDeadlineKind::Idle,
                deadline,
                10,
                Some(Duration::from_millis(10)),
                10,
            );
            assert_eq!(policy.kind, kind);
            let mut timer = InboundDeadlineTimer::new();
            let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

            assert!(
                futures_util::poll!(&mut bounded).is_pending(),
                "{kind:?}: read must first be observed pending"
            );
            tokio::time::advance(Duration::from_millis(9)).await;
            release.send(()).expect("release inbound frame");

            assert!(
                matches!(bounded.await, InboundRead::Completed(Ok(()))),
                "{kind:?}: input strictly before the deadline must remain healthy"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_reads_with_a_later_deadline_arm_the_timer_once() {
        // Issue #2018: every frame moves the idle deadline later. The timer is
        // armed for the first deadline only; later frames re-arm nothing.
        let (_close_signal, mut close) = ConnectionCloseSignal::channel();
        let mut timer = InboundDeadlineTimer::new();
        for frame in 0..100_u32 {
            let deadline = Instant::now() + Duration::from_secs(30);
            assert_eq!(
                read_before_deadline(&mut close, &mut timer, Some(deadline), async { frame }).await,
                InboundRead::Completed(frame),
            );
            tokio::time::advance(Duration::from_millis(5)).await;
        }
        assert_eq!(
            timer.arms, 1,
            "100 frames must not re-arm the inbound timer"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_deadline_expires_on_time_after_frames_moved_it() {
        let (_close_signal, mut close) = ConnectionCloseSignal::channel();
        let mut timer = InboundDeadlineTimer::new();
        // 100 frames, 5 ms apart (500 ms), with a 100 ms window.
        for frame in 0..100_u32 {
            let deadline = Instant::now() + Duration::from_millis(100);
            assert_eq!(
                read_before_deadline(&mut close, &mut timer, Some(deadline), async { frame }).await,
                InboundRead::Completed(frame),
            );
            tokio::time::advance(Duration::from_millis(5)).await;
        }
        let arms_after_frames = timer.arms;
        assert!(
            arms_after_frames <= 6,
            "the timer re-arms about once per window, not per frame: {arms_after_frames} arms"
        );
        // The timer is still armed for the first frame's deadline, which is
        // past. The current deadline is 100 ms after the last read starts.
        let started = Instant::now();
        let deadline = started + Duration::from_millis(100);
        let (_release, read) = tokio::sync::oneshot::channel::<()>();
        let outcome = read_before_deadline(&mut close, &mut timer, Some(deadline), read).await;
        assert_eq!(outcome, InboundRead::DeadlineElapsed);
        assert_eq!(
            Instant::now(),
            deadline,
            "the deadline must elapse exactly at the current deadline, not at a stale one"
        );
        assert!(
            timer.arms <= arms_after_frames + 1,
            "at most one re-arm when a stale timer fires early: {} arms",
            timer.arms
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_inbound_deadline_re_arms_the_timer_at_once() {
        let (_close_signal, mut close) = ConnectionCloseSignal::channel();
        let mut timer = InboundDeadlineTimer::new();
        let late = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            read_before_deadline(&mut close, &mut timer, Some(late), async { 1 }).await,
            InboundRead::Completed(1),
        );
        let early = Instant::now() + Duration::from_millis(10);
        let (_release, read) = tokio::sync::oneshot::channel::<()>();
        assert_eq!(
            read_before_deadline(&mut close, &mut timer, Some(early), read).await,
            InboundRead::DeadlineElapsed,
        );
        assert_eq!(
            Instant::now(),
            early,
            "an earlier deadline must not wait for the later timer"
        );
        assert_eq!(timer.arms, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_close_request_precedes_ready_deadline_and_frame() {
        let (signal, mut close) = ConnectionCloseSignal::channel();
        let (release, read) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(10);
        let policy = InboundDeadline::for_connection(false, deadline, 10, None, 0);
        let mut timer = InboundDeadlineTimer::new();
        let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

        assert!(
            futures_util::poll!(&mut bounded).is_pending(),
            "read must first be observed pending"
        );
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(signal.request_close(CloseReason::Shutdown));
        release.send(()).expect("release inbound frame");

        assert!(matches!(
            bounded.await,
            InboundRead::CloseRequested(Some(CloseReason::Shutdown))
        ));
    }

    /// #2019: the writer's deadline and close helpers must lend their
    /// operation, not own it. An `async fn` keeps its parameters in its future
    /// beside its locals, so a helper that takes a future by value and pins it
    /// stores that future twice, and each nesting level doubles it again. Before
    /// this guard, that made each connection's send task about 37.8 KB.
    #[tokio::test]
    async fn writer_helpers_hold_their_operation_by_reference() {
        const OPERATION_BYTES: usize = 8192;
        const HELPER_CEILING: usize = 1024;
        let server = test_server().await;
        let player_id = PlayerId::from_u128(1);
        let (signal, mut close) = ConnectionCloseSignal::channel();
        let mut operation = std::pin::pin!(async {
            let held = [0_u8; OPERATION_BYTES];
            std::future::pending::<()>().await;
            std::hint::black_box(held);
        });
        assert!(
            std::mem::size_of_val(&*operation) >= OPERATION_BYTES,
            "the operation must hold its buffer across the await"
        );
        // A large expiry too, so a guard that stores its expiry future by
        // value fails the ceiling.
        let mut expiry = std::pin::pin!(async {
            let held = [0_u8; OPERATION_BYTES];
            std::future::pending::<()>().await;
            std::hint::black_box(held);
        });
        assert!(
            std::mem::size_of_val(&*expiry) >= OPERATION_BYTES,
            "the expiry must hold its buffer across the await"
        );

        // One statement per helper: each future and its borrow end there.
        let run_until_close_size =
            std::mem::size_of_val(&run_until_close(&mut close, operation.as_mut()));
        let guard_size = std::mem::size_of_val(&guard_reliable_sojourn(
            expiry.as_mut(),
            operation.as_mut(),
            &player_id,
            &server,
            &signal,
            Duration::from_secs(1),
        ));
        let selected_write_size = std::mem::size_of_val(&complete_selected_write(
            None,
            operation.as_mut(),
            &player_id,
            &server,
            &signal,
            Duration::from_secs(1),
        ));
        let deadline_size = std::mem::size_of_val(
            &super::super::complete_before_optional_deadline(None, operation.as_mut()),
        );
        let close_write_size = std::mem::size_of_val(&registered_close_write_timeout(
            RegisteredConnectionCloseStep::SinkClose,
            operation.as_mut(),
        ));
        let sizes = [
            ("run_until_close", run_until_close_size),
            ("guard_reliable_sojourn", guard_size),
            ("complete_selected_write", selected_write_size),
            ("complete_before_optional_deadline", deadline_size),
            ("registered_close_write_timeout", close_write_size),
        ];
        for (helper, size) in sizes {
            assert!(
                size <= HELPER_CEILING,
                "{helper} future is {size} bytes with an {OPERATION_BYTES}-byte operation: \
                 it must hold the operation by pinned reference"
            );
        }
    }

    #[tokio::test]
    async fn send_loop_close_request_precedes_ready_socket_work() {
        let (signal, mut close) = ConnectionCloseSignal::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_by_operation = Arc::clone(&completed);
        let operation = async move {
            gate.await.expect("send-loop gate released");
            completed_by_operation.store(true, Ordering::Release);
        };
        let operation = std::pin::pin!(operation);
        let mut send_loop = Box::pin(run_until_close(&mut close, operation));

        assert!(
            futures_util::poll!(&mut send_loop).is_pending(),
            "send loop must first be pending"
        );
        assert!(signal.request_close(CloseReason::Shutdown));
        release.send(()).expect("make socket work ready");

        assert_eq!(send_loop.await, Some(Some(CloseReason::Shutdown)));
        assert!(
            !completed.load(Ordering::Acquire),
            "an already-requested close must cancel simultaneously-ready socket work"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_read_without_deadline_remains_enabled_after_time_advances() {
        let (_signal, mut close) = ConnectionCloseSignal::channel();
        let (release, read) = tokio::sync::oneshot::channel();
        let policy = InboundDeadline::for_connection(true, Instant::now(), 10, None, 0);
        assert_eq!(policy.at, None);
        let mut timer = InboundDeadlineTimer::new();
        let mut unbounded = Box::pin(policy.read(&mut close, &mut timer, read));

        assert!(
            futures_util::poll!(&mut unbounded).is_pending(),
            "read must first be observed pending"
        );
        tokio::time::advance(Duration::from_secs(86_400)).await;
        release.send(()).expect("release inbound frame");

        assert!(
            matches!(unbounded.await, InboundRead::Completed(Ok(()))),
            "disabled idle enforcement must not synthesize a deadline"
        );
    }

    #[tokio::test]
    async fn inbound_timeout_kinds_pin_expected_close_reason_and_error() {
        for (kind, close_reason, error_code, expected_message) in [
            (
                InboundDeadlineKind::Authentication,
                CloseReason::AuthTimeout,
                ErrorCode::AuthenticationTimeout,
                "Authentication timeout - must authenticate within 7 seconds",
            ),
            (
                InboundDeadlineKind::Idle,
                CloseReason::IdleTimeout,
                ErrorCode::ConnectionIdleTimeout,
                "Idle timeout - no messages received for 7 seconds",
            ),
        ] {
            assert_eq!(kind.close_reason(), close_reason);
            assert_eq!(kind.error_code(), error_code);
            assert_eq!(kind.error_message(7), expected_message);

            let (signal, listener) = ConnectionCloseSignal::channel();
            let (tx, mut rx) = outbound_queue::channel(2, 2);
            let policy = InboundDeadline {
                at: Some(Instant::now()),
                kind,
                timeout_secs: 7,
            };
            policy.expire(&tx, &signal, &PlayerId::from_u128(1));
            assert_eq!(listener.requested_reason(), Some(close_reason));
            let farewell = rx
                .try_recv()
                .expect("timeout farewell must be queued synchronously");
            let crate::coordination::outbound_queue::OutboundPayload::Message(message) =
                farewell.payload
            else {
                panic!("{kind:?}: timeout farewell must be a server message");
            };
            let ServerMessage::Error {
                message,
                error_code: observed_code,
            } = message.as_ref()
            else {
                panic!("{kind:?}: timeout farewell must use ServerMessage::Error");
            };
            assert_eq!(
                message, expected_message,
                "{kind:?}: production timeout handler must preserve exact text"
            );
            assert_eq!(
                *observed_code,
                Some(error_code),
                "{kind:?}: production timeout handler must preserve exact error code"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ping_write_expiry_clears_probe_and_preserves_reason_ownership() {
        for (reason, expected_metric) in [
            (CloseReason::ActivityTimeout, 0),
            (CloseReason::SlowConsumer, 1),
        ] {
            for (advance_by, context) in [
                (Duration::from_millis(10), "exact deadline"),
                (Duration::from_millis(11), "after deadline"),
            ] {
                let server = test_server().await;
                let (close, close_listener) = ConnectionCloseSignal::channel();
                let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
                let nonce = 7;
                let started_at = Instant::now();
                assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));
                let (release, gate) = tokio::sync::oneshot::channel();
                let completed = Arc::new(AtomicBool::new(false));
                let completed_by_write = Arc::clone(&completed);
                let write = async move {
                    gate.await.expect("Ping-write gate released");
                    completed_by_write.store(true, Ordering::Release);
                    Ok::<(), ()>(())
                };
                let mut ping_write = Box::pin(complete_ping_write(
                    started_at,
                    Duration::from_millis(10),
                    reason,
                    write,
                    &probe_state,
                    nonce,
                    &close,
                    &server,
                ));

                assert!(
                    futures_util::poll!(&mut ping_write).is_pending(),
                    "{reason:?}, {context}: Ping write must first be pending"
                );
                tokio::time::advance(advance_by).await;
                release.send(()).expect("make Ping write ready");

                assert!(
                    matches!(ping_write.await, Err(PingWriteFailure::DeadlineElapsed)),
                    "{reason:?}, {context}: Ping must expire through the production seam"
                );
                assert!(
                    !completed.load(Ordering::Acquire),
                    "{reason:?}, {context}: expired Ping send must be cancelled"
                );
                assert!(
                    probe_state.borrow().active.is_none(),
                    "{reason:?}, {context}: expired Ping probe must be cleared"
                );
                assert_eq!(
                    close_listener.requested_reason(),
                    Some(reason),
                    "{reason:?}, {context}: policy-selected close reason must win"
                );
                assert_eq!(
                    server
                        .metrics()
                        .websocket_slow_consumer_disconnects
                        .load(Ordering::Relaxed),
                    expected_metric,
                    "{reason:?}, {context}: only close 4002 increments the slow-consumer metric"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ping_write_completes_strictly_before_deadline_and_keeps_probe_active() {
        let server = test_server().await;
        let (close, close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let nonce = 7;
        let started_at = Instant::now();
        assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));
        let (release, gate) = tokio::sync::oneshot::channel();
        let mut ping_write = Box::pin(complete_ping_write(
            started_at,
            Duration::from_millis(10),
            CloseReason::ActivityTimeout,
            async move {
                gate.await.expect("Ping-write gate released");
                Ok::<(), ()>(())
            },
            &probe_state,
            nonce,
            &close,
            &server,
        ));

        assert!(
            futures_util::poll!(&mut ping_write).is_pending(),
            "Ping write must first be pending"
        );
        tokio::time::advance(Duration::from_millis(9)).await;
        release.send(()).expect("make Ping write ready");

        let timing = ping_write.await.expect("just-before Ping write succeeds");
        assert_eq!(timing.completed_at, Instant::now());
        assert!(
            probe_state.borrow().active.is_some(),
            "successful Ping write keeps the probe active for Pong resolution"
        );
        assert_eq!(close_listener.requested_reason(), None);
    }

    #[tokio::test]
    async fn ping_socket_error_clears_probe_and_requests_policy_reason() {
        let server = test_server().await;
        let (close, close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let nonce = 7;
        let started_at = Instant::now();
        assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));

        let result = complete_ping_write(
            started_at,
            Duration::from_secs(1),
            CloseReason::ActivityTimeout,
            async { Err::<(), _>("socket closed") },
            &probe_state,
            nonce,
            &close,
            &server,
        )
        .await;

        assert!(matches!(
            result,
            Err(PingWriteFailure::Socket("socket closed"))
        ));
        assert!(probe_state.borrow().active.is_none());
        assert_eq!(
            close_listener.requested_reason(),
            Some(CloseReason::ActivityTimeout)
        );
    }

    #[test]
    fn ping_probe_state_distinguishes_skip_pong_activity_and_timeout() {
        let (state, _updates) = lite_watch::channel(PingProbeState::default());
        let started_at = Instant::now();
        let deadline_at = started_at + Duration::from_millis(10);

        let activity = InboundProbeActivityGuard::begin(&state, started_at);
        assert_eq!(begin_ping_probe(&state, 0, 1, started_at), Err(1));
        drop(activity);

        assert_eq!(begin_ping_probe(&state, 1, 2, started_at), Ok(()));
        assert!(!try_record_matching_pong(
            &state,
            99,
            started_at + Duration::from_millis(1)
        ));
        assert!(try_record_matching_pong(
            &state,
            2,
            started_at + Duration::from_millis(2)
        ));
        let activity =
            InboundProbeActivityGuard::begin(&state, started_at + Duration::from_millis(3));
        assert_eq!(
            resolve_ping_probe(&state, 2, deadline_at, false),
            Some(PingProbeResolution::MatchingPong(Duration::from_millis(2))),
            "the first valid probe evidence must win"
        );
        drop(activity);

        assert_eq!(begin_ping_probe(&state, 2, 3, started_at), Ok(()));
        let activity =
            InboundProbeActivityGuard::begin(&state, started_at + Duration::from_millis(4));
        assert_eq!(
            resolve_ping_probe(&state, 3, deadline_at, false),
            Some(PingProbeResolution::InboundActivity { generation: 3 })
        );
        drop(activity);

        assert_eq!(begin_ping_probe(&state, 3, 4, started_at), Ok(()));
        assert_eq!(
            resolve_ping_probe(&state, 4, deadline_at, true),
            Some(PingProbeResolution::TimedOut)
        );
    }

    /// #1941: only the ping task waits on probe-state changes, and only while
    /// a probe is active. Activity without an active probe updates the state
    /// silently; activity during a probe still wakes the waiter.
    #[test]
    fn probe_activity_wakes_the_ping_task_only_during_a_probe() {
        let (state, mut updates) = lite_watch::channel(PingProbeState::default());
        let at = Instant::now();

        let activity = InboundProbeActivityGuard::begin(&state, at);
        assert!(!updates.has_changed().unwrap(), "inbound begin, no probe");
        drop(activity);
        assert!(!updates.has_changed().unwrap(), "inbound end, no probe");
        record_outbound_probe_activity(&state, at);
        assert!(!updates.has_changed().unwrap(), "outbound, no probe");
        let seen = *updates.borrow_and_update();
        assert_eq!(seen.inbound_generation, 1, "the silent update is kept");
        assert_eq!(seen.outbound_generation, 1, "the silent update is kept");
        assert!(!seen.inbound_processing, "the silent update is kept");

        assert_eq!(begin_ping_probe(&state, 1, 7, at), Ok(()));
        updates.borrow_and_update();
        record_outbound_probe_activity(&state, at + Duration::from_millis(1));
        assert!(updates.has_changed().unwrap(), "outbound during a probe");
        updates.borrow_and_update();
        let activity = InboundProbeActivityGuard::begin(&state, at + Duration::from_millis(2));
        assert!(updates.has_changed().unwrap(), "inbound during a probe");
        updates.borrow_and_update();
        drop(activity);
        assert!(updates.has_changed().unwrap(), "inbound end during a probe");
    }

    #[test]
    fn ping_probe_deadline_is_inclusive_and_late_evidence_cannot_satisfy_it() {
        let (state, _updates) = lite_watch::channel(PingProbeState::default());
        let started_at = Instant::now();
        let deadline_at = started_at + Duration::from_millis(5);

        assert_eq!(begin_ping_probe(&state, 0, 7, started_at), Ok(()));
        assert!(try_record_matching_pong(&state, 7, deadline_at));
        assert_eq!(
            resolve_ping_probe(&state, 7, deadline_at, true),
            Some(PingProbeResolution::MatchingPong(Duration::from_millis(5)))
        );

        assert_eq!(begin_ping_probe(&state, 0, 8, started_at), Ok(()));
        assert!(try_record_matching_pong(
            &state,
            8,
            deadline_at + Duration::from_nanos(1)
        ));
        assert_eq!(
            resolve_ping_probe(&state, 8, deadline_at, true),
            Some(PingProbeResolution::TimedOut)
        );

        assert_eq!(begin_ping_probe(&state, 0, 9, started_at), Ok(()));
        record_outbound_probe_activity(&state, deadline_at);
        record_outbound_probe_activity(&state, deadline_at + Duration::from_nanos(1));
        assert_eq!(
            resolve_ping_probe(&state, 9, deadline_at, true),
            Some(PingProbeResolution::OutboundActivity { generation: 2 }),
            "the first outbound evidence must stay latched when a late write follows it"
        );

        assert_eq!(begin_ping_probe(&state, 0, 10, started_at), Ok(()));
        record_outbound_probe_activity(&state, deadline_at + Duration::from_nanos(1));
        assert_eq!(
            resolve_ping_probe(&state, 10, deadline_at, true),
            Some(PingProbeResolution::TimedOut),
            "late-only outbound progress cannot satisfy the expired probe"
        );
    }

    #[test]
    fn ping_probe_nonces_never_use_idle_sentinel() {
        for _ in 0..1_024 {
            assert_ne!(random_ping_nonce(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn extreme_idle_timeout_does_not_become_immediate_expiry() {
        let deadline = InboundDeadline::for_connection(
            true,
            Instant::now(),
            10,
            Some(Duration::from_secs(u64::MAX)),
            u64::MAX,
        );

        assert_eq!(
            deadline.at, None,
            "an unrepresentable positive idle timeout is beyond the process lifetime"
        );
        assert_eq!(deadline.kind, InboundDeadlineKind::Idle);

        let (_close_signal, mut close) = ConnectionCloseSignal::channel();
        let mut timer = InboundDeadlineTimer::new();
        assert_eq!(
            deadline.read(&mut close, &mut timer, async { 7 }).await,
            InboundRead::Completed(7),
            "the production inbound-read seam must still accept ready input"
        );
    }

    #[test]
    fn extreme_deadlines_do_not_invert_into_immediate_expiry() {
        let start = Instant::now();
        let unrepresentable = Duration::from_secs(u64::MAX);

        assert!(
            checked_deadline(start, unrepresentable) > start,
            "an unrepresentable positive duration is beyond the process lifetime, \
             not already expired"
        );
        assert_eq!(
            checked_deadline(start, Duration::from_secs(30)),
            start + Duration::from_secs(30),
            "representable deadlines keep their exact absolute instant"
        );
    }

    #[test]
    fn ping_write_timeout_uses_delivery_budget_after_outbound_progress() {
        let max_sojourn = Duration::from_secs(15);
        let slow_consumer_timeout = Duration::from_secs(5);
        assert_eq!(
            ping_write_timeout_policy(false, max_sojourn, slow_consumer_timeout),
            (SERVER_PING_WRITE_TIMEOUT, CloseReason::ActivityTimeout),
            "an idle probe retains the prompt transport-liveness timeout"
        );
        assert_eq!(
            ping_write_timeout_policy(true, max_sojourn, slow_consumer_timeout),
            (slow_consumer_timeout, CloseReason::SlowConsumer),
            "a Ping behind progressing application output must inherit the delivery boundary"
        );
        assert_eq!(
            ping_write_timeout_policy(true, Duration::from_secs(3), slow_consumer_timeout,),
            (Duration::from_secs(3), CloseReason::SlowConsumer),
            "maximum sojourn remains the owner when it is the earlier delivery boundary"
        );
    }

    #[test]
    fn negotiate_capabilities_v2_is_relay_only_even_if_p2p_advertised() {
        // A connection negotiated below v3 must be relay-only regardless of what
        // it advertised — P2P is a v3+ upgrade and must not leak to a v2 peer.
        let (transports, topologies) = negotiate_capabilities(
            2,
            Some(vec![Transport::WebRtc, Transport::Direct]),
            Some(vec![Topology::Mesh, Topology::Host]),
        );
        assert_eq!(transports, vec![Transport::Relay]);
        assert_eq!(topologies, vec![Topology::Relay]);
    }

    #[test]
    fn negotiate_capabilities_v3_forces_relay_floor_and_dedups() {
        // Client advertised P2P but omitted Relay and repeated WebRtc: Relay is
        // forced in, duplicates removed, preference order preserved.
        let (transports, topologies) = negotiate_capabilities(
            3,
            Some(vec![
                Transport::WebRtc,
                Transport::Direct,
                Transport::WebRtc,
            ]),
            Some(vec![Topology::Mesh, Topology::Mesh]),
        );
        assert_eq!(
            transports,
            vec![Transport::WebRtc, Transport::Direct, Transport::Relay]
        );
        assert_eq!(topologies, vec![Topology::Mesh, Topology::Relay]);
    }

    #[test]
    fn negotiate_capabilities_v3_defaults_to_relay_when_unspecified() {
        let (transports, topologies) = negotiate_capabilities(3, None, None);
        assert_eq!(transports, vec![Transport::Relay]);
        assert_eq!(topologies, vec![Topology::Relay]);
    }

    /// #1464: check version isolation, relay insertion, first occurrence, and axis wiring.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn negotiate_capabilities_matches_first_occurrence_contract() {
        let mut offers = vec![None];
        for length in 0_u32..=4 {
            for mut encoded in 0..3_usize.pow(length) {
                let mut offer = Vec::new();
                for _ in 0..length {
                    offer.push(encoded % 3);
                    encoded /= 3;
                }
                offers.push(Some(offer));
            }
        }
        let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
        let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
        let expected_indices = |version: u16, offer: &Option<Vec<usize>>| {
            if version < 3 {
                return vec![0];
            }
            let input = offer.as_deref().unwrap_or_default();
            let mut positions: Vec<_> = (0..3)
                .filter_map(|axis| {
                    input
                        .iter()
                        .position(|value| *value == axis)
                        .or_else(|| (axis == 0).then_some(input.len()))
                        .map(|position| (position, axis))
                })
                .collect();
            positions.sort_unstable();
            positions.into_iter().map(|(_, axis)| axis).collect()
        };
        for version in [0, 1, 2, 3, 4, u16::MAX] {
            for transport_offer in &offers {
                for topology_offer in &offers {
                    let actual = negotiate_capabilities(
                        version,
                        transport_offer
                            .as_ref()
                            .map(|items| items.iter().map(|index| transports[*index]).collect()),
                        topology_offer
                            .as_ref()
                            .map(|items| items.iter().map(|index| topologies[*index]).collect()),
                    );
                    let expected = (
                        expected_indices(version, transport_offer)
                            .into_iter()
                            .map(|index| transports[index])
                            .collect::<Vec<_>>(),
                        expected_indices(version, topology_offer)
                            .into_iter()
                            .map(|index| topologies[index])
                            .collect::<Vec<_>>(),
                    );
                    assert_eq!(
                        actual, expected,
                        "version={version} transports={transport_offer:?} topologies={topology_offer:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn reserved_room_operation_capability_requires_explicit_negotiation() {
        let compatibility = vec![
            "sdk_feature".to_string(),
            ROOM_OPERATION_IDS_CAPABILITY.to_string(),
            ROOM_OPERATION_IDS_CAPABILITY.to_string(),
        ];
        assert_eq!(
            protocol_info_capabilities(compatibility.clone(), false, false, false, false, 2),
            vec!["sdk_feature"],
            "a compatibility manifest cannot pre-enable a reserved wire extension"
        );
        assert_eq!(
            protocol_info_capabilities(compatibility, true, false, false, false, 2),
            vec![
                "sdk_feature".to_string(),
                ROOM_OPERATION_IDS_CAPABILITY.to_string()
            ],
            "explicit negotiation advertises the reserved token exactly once"
        );
    }

    #[test]
    fn compact_capability_requires_explicit_negotiation() {
        let manifest = vec![
            "sdk_feature".to_string(),
            COMPACT_GAME_DATA_CAPABILITY.to_string(),
        ];
        assert_eq!(
            protocol_info_capabilities(manifest.clone(), false, false, false, false, 3),
            vec![
                "sdk_feature".to_string(),
                SPECTATOR_RELAY_CAPABILITY.to_string()
            ],
            "a compatibility manifest cannot pre-enable compact frames"
        );
        assert_eq!(
            protocol_info_capabilities(manifest, false, false, true, false, 3),
            vec![
                "sdk_feature".to_string(),
                SPECTATOR_RELAY_CAPABILITY.to_string(),
                COMPACT_GAME_DATA_CAPABILITY.to_string()
            ],
            "negotiation echoes the token exactly once"
        );
    }

    #[test]
    fn codec_capability_requires_explicit_negotiation() {
        let manifest = vec![
            "sdk_feature".to_string(),
            GAME_DATA_CODECS_CAPABILITY.to_string(),
        ];
        assert_eq!(
            protocol_info_capabilities(manifest.clone(), false, false, true, false, 3),
            vec![
                "sdk_feature".to_string(),
                SPECTATOR_RELAY_CAPABILITY.to_string(),
                COMPACT_GAME_DATA_CAPABILITY.to_string()
            ],
            "a compatibility manifest cannot pre-enable codecs"
        );
        assert_eq!(
            protocol_info_capabilities(manifest, false, false, true, true, 3),
            vec![
                "sdk_feature".to_string(),
                SPECTATOR_RELAY_CAPABILITY.to_string(),
                COMPACT_GAME_DATA_CAPABILITY.to_string(),
                GAME_DATA_CODECS_CAPABILITY.to_string()
            ],
            "negotiation echoes the token exactly once"
        );
    }

    #[test]
    fn codec_negotiation_needs_every_condition() {
        let all = GameDataCodecSet::all();
        let ids: &[u8] = &[0, 1, 2, 7, 1];
        assert_eq!(negotiate_game_data_codecs(true, true, true, Some(ids)), all);
        for (enabled, compact, requested) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            assert!(
                negotiate_game_data_codecs(enabled, compact, requested, Some(ids)).is_empty(),
                "enabled={enabled} compact={compact} requested={requested}"
            );
        }
        assert!(negotiate_game_data_codecs(true, true, true, None).is_empty());
        assert!(negotiate_game_data_codecs(true, true, true, Some(&[2, 3])).is_empty());
        assert_eq!(
            negotiate_game_data_codecs(true, true, true, Some(&[1])),
            GameDataCodecSet::EMPTY.with(crate::protocol::compact::GameDataCodec::ZstdStream)
        );
    }

    #[test]
    fn spectator_relay_capability_is_server_owned_and_v3_only() {
        for version in [2, 3, 4] {
            let result = protocol_info_capabilities(
                vec![
                    "sdk_feature".into(),
                    SPECTATOR_RELAY_CAPABILITY.into(),
                    SPECTATOR_RELAY_CAPABILITY.into(),
                ],
                false,
                false,
                false,
                false,
                version,
            );
            assert_eq!(
                result
                    .iter()
                    .filter(|s| s.as_str() == SPECTATOR_RELAY_CAPABILITY)
                    .count(),
                usize::from(version >= 3)
            );
            assert_eq!(result.first().map(String::as_str), Some("sdk_feature"));
        }
    }

    #[test]
    fn dedup_preserving_order_drops_non_adjacent_repeats() {
        // Non-adjacent duplicates (the case `Vec::dedup` misses) are removed,
        // first-occurrence order is preserved.
        let mut transports = vec![
            Transport::WebRtc,
            Transport::Relay,
            Transport::WebRtc,
            Transport::Direct,
            Transport::Relay,
        ];
        dedup_preserving_order(&mut transports);
        assert_eq!(
            transports,
            vec![Transport::WebRtc, Transport::Relay, Transport::Direct]
        );

        // Already-unique and empty inputs are unchanged.
        let mut unique = vec![Topology::Relay, Topology::Mesh, Topology::Host];
        dedup_preserving_order(&mut unique);
        assert_eq!(
            unique,
            vec![Topology::Relay, Topology::Mesh, Topology::Host]
        );

        let mut empty: Vec<Transport> = Vec::new();
        dedup_preserving_order(&mut empty);
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn final_close_reason_prefers_current_shutdown_after_older_wake_reason() {
        let (signal, mut listener) = ConnectionCloseSignal::channel();

        assert!(signal.request_close(CloseReason::ActivityTimeout));
        let observed_reason =
            closed_with_timeout(&mut listener, "initial activity-timeout close").await;
        assert_eq!(observed_reason, Some(CloseReason::ActivityTimeout));

        assert!(
            signal.request_close(CloseReason::Shutdown),
            "shutdown drain must be able to supersede an earlier lifecycle reason"
        );

        assert_eq!(
            resolve_final_close_reason(observed_reason, &listener),
            Some(CloseReason::Shutdown),
            "the close frame must use the current shutdown reason, not the older wake reason"
        );
    }

    #[tokio::test]
    async fn close_frame_reason_prefers_shutdown_started_after_reason_resolution() {
        let server = EnhancedGameServer::new(
            ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("failed to construct test server");

        assert_eq!(
            close_frame_reason_for_server(Some(CloseReason::ActivityTimeout), &server),
            CloseReason::ActivityTimeout
        );

        assert!(
            server.begin_shutdown_drain().started_by_this_call,
            "test must transition the server into draining"
        );

        assert_eq!(
            close_frame_reason_for_server(Some(CloseReason::ActivityTimeout), &server),
            CloseReason::Shutdown,
            "shutdown drain that starts during final flush must still own the close frame"
        );
        assert_eq!(
            close_frame_reason_for_server(None, &server),
            CloseReason::Shutdown,
            "plain unregistration also becomes shutdown once drain is active"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn test_websocket_connection() {
        // Add overall test timeout to prevent infinite hanging
        let test_result = tokio::time::timeout(
            tokio::time::Duration::from_secs(30),
            test_websocket_connection_impl(),
        )
        .await;

        match test_result {
            Ok(Ok(_)) => {} // Test completed successfully
            // A failed setup/exchange MUST fail the test loudly — never a silent
            // `return` that lets CI pass while the server never became reachable.
            Ok(Err(error)) => panic!("websocket connection test failed: {error:#}"),
            Err(_) => panic!("Test timed out after 30 seconds"),
        }
    }

    /// A connection's supervisor, send, receive and Ping tasks live as long as
    /// the connection, and most of that time they wait. A future reserves room
    /// for everything it awaits inline, and an `async fn` for its arguments, so
    /// these tasks box their large, brief awaits (the write path, the Ping
    /// write, the handling of each received frame, the Authenticate step, the
    /// close sequence, the setup and teardown steps, each Ping probe, and the
    /// batch receive and report flush timer that most connections never use),
    /// the supervisor takes its arguments in a box, the token-binding
    /// handshake is boxed, and the writer's sojourn guard takes its timer
    /// pinned (#2019). The receive task boxes a whole frame, not each handler:
    /// a frame's own locals live across its handler's awaits, and a box per
    /// handler would leave them in the task's state. The close wait, the
    /// watch wait and the Ping tick keep `self` once, and the tasks read
    /// settings that only a rare step uses where that step runs. A queued
    /// row boxes its rare delivery report, so the writer's select holds 112
    /// bytes for its received row instead of 208.
    ///
    /// Tokio keeps each task in a cell that it rounds up to 128 bytes, so a
    /// few bytes can decide a whole step. In a release build with the pinned
    /// toolchain the supervisor, send, receive and Ping cells are 1,024,
    /// 1,280, 768 and 384 bytes, and their futures can grow by 16, 32, 80 and
    /// 8 bytes before a cell grows (check with `RUSTC_BOOTSTRAP=1 cargo rustc
    /// --release -- -Zprint-type-sizes`; nightly lays futures out
    /// differently).
    ///
    /// The ceilings are for test builds, which make larger futures than release
    /// builds. With every await inline, a test build made the supervisor, send
    /// and receive futures 14,200, 6,648 and 4,736 bytes, with the first boxes
    /// 7,216, 2,128 and 2,800 bytes, and with a box per handler 4,832, 1,928
    /// and 1,648 bytes. Now they are 2,872, 1,240 and 704 bytes, and the Ping
    /// task's is 280 bytes. A release build with the pinned toolchain makes
    /// them 904, 1,144, 584 and 272 bytes.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn long_lived_connection_task_futures_stay_small() {
        const CEILINGS: [(LongLivedTask, usize); 4] = [
            (LongLivedTask::Supervisor, 3_300),
            (LongLivedTask::Send, 1_400),
            (LongLivedTask::Receive, 800),
            (LongLivedTask::Ping, 320),
        ];
        let request_id =
            tokio::time::timeout(Duration::from_secs(30), test_websocket_connection_impl())
                .await
                .expect("connection test timed out after 30 s")
                .expect("connection test failed");
        let (_, sizes) = LONG_LIVED_TASK_FUTURE_BYTES
            .remove(&request_id)
            .expect("the connection recorded its tasks");
        for (task, ceiling) in CEILINGS {
            let size = sizes[task as usize];
            assert!(size > 0, "the connection did not spawn its {task:?} task");
            assert!(
                size <= ceiling,
                "the {task:?} task's future is {size} bytes, over its {ceiling}-byte ceiling: \
                 box the large, brief awaits it holds inline"
            );
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn pending_http_upgrade_remains_tracked_during_drain() {
        assert_pending_http_upgrade_releases_drain(false).await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn failed_http_upgrade_releases_drain_tracking() {
        assert_pending_http_upgrade_releases_drain(true).await;
    }

    async fn assert_pending_http_upgrade_releases_drain(fail_upgrade: bool) {
        let server = test_server().await;
        let response_ready = Arc::new(tokio::sync::Notify::new());
        let release_response = Arc::new(tokio::sync::Notify::new());
        let app = axum::Router::new()
            .route("/v3/ws", super::super::routes::websocket_route_v3("*"))
            .with_state(Arc::clone(&server))
            .layer(axum::middleware::from_fn({
                let response_ready = Arc::clone(&response_ready);
                let release_response = Arc::clone(&release_response);
                move |request, next: axum::middleware::Next| {
                    let response_ready = Arc::clone(&response_ready);
                    let release_response = Arc::clone(&release_response);
                    async move {
                        let response = next.run(request).await;
                        if response.status() == axum::http::StatusCode::SWITCHING_PROTOCOLS {
                            response_ready.notify_one();
                            release_response.notified().await;
                        }
                        response
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upgrade listener");
        let addr = listener.local_addr().expect("listener address");
        let serve_task = tokio::spawn(async move {
            if fail_upgrade {
                // A plain Hyper connection sends the response but cannot
                // fulfill OnUpgrade without its upgrade adapter.
                let (stream, peer_addr) = listener.accept().await.expect("accept HTTP connection");
                let app = app.layer(axum::Extension(axum::extract::ConnectInfo(peer_addr)));
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        hyper_util::rt::TokioIo::new(stream),
                        hyper_util::service::TowerToHyperService::new(app),
                    )
                    .await
                    .expect("serve HTTP without handing off the transport");
            } else {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .expect("serve upgrade route");
            }
        });
        let mut connect = tokio::spawn(connect_async(format!("ws://{addr}/v3/ws")));
        let limit = Duration::from_secs(5);
        tokio::select! {
            ready = tokio::time::timeout(limit, response_ready.notified()) => {
                ready.expect("handler prepared its upgrade response");
            }
            outcome = &mut connect => panic!("upgrade completed before reaching the hold: {outcome:?}"),
        }

        assert!(
            server.has_active_socket_tasks(),
            "the accepted HTTP upgrade must count before the socket handler starts"
        );
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let drain = {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                crate::server::run_drain_choreography(&server, shutdown_tx).await;
            })
        };
        shutdown_rx
            .wait_for(|started| *started)
            .await
            .expect("drain starts before the held upgrade is released");
        assert!(!drain.is_finished(), "drain waits for the accepted upgrade");
        release_response.notify_one();
        let (mut client, _) = tokio::time::timeout(limit, connect)
            .await
            .expect("held upgrade completes")
            .expect("connect task succeeds")
            .expect("client receives the upgrade response");
        if !fail_upgrade {
            let message = tokio::time::timeout(limit, client.next())
                .await
                .expect("pending upgrade receives a shutdown close")
                .expect("socket delivers close before EOF")
                .expect("receive shutdown close");
            let TungsteniteMessage::Close(Some(close)) = message else {
                panic!("expected shutdown close, got {message:?}");
            };
            assert_eq!(u16::from(close.code), 4000);
            assert_eq!(close.reason, "server_shutdown");
        }
        tokio::time::timeout(limit, drain)
            .await
            .expect("completed upgrade releases the drain")
            .expect("drain task succeeds");
        assert!(!server.has_active_socket_tasks());
        let upgrades = server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_upgrades;
        assert_eq!(upgrades.failed_after_accept, u64::from(fail_upgrade));
        if fail_upgrade {
            serve_task.await.expect("HTTP connection ends");
        } else {
            serve_task.abort();
            assert!(serve_task.await.unwrap_err().is_cancelled());
        }
    }

    // Returns `Result` so EVERY setup/exchange failure propagates and fails the
    // test (the wrapper panics on `Err`). A bare `return` here would let a broken
    // server silently pass CI — the exact regression this shape prevents (and the
    // `tests/loud_test_failures_scan.rs` guard enforces repo-wide).
    /// Returns the connection's request id, from the upgrade response.
    async fn test_websocket_connection_impl() -> anyhow::Result<String> {
        use anyhow::Context as _;

        // Start test server
        let addr: SocketAddr = "127.0.0.1:0".parse().context("parse test address")?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .context("bind test listener")?;
        let addr = listener
            .local_addr()
            .context("read local listener address")?;

        let game_server = EnhancedGameServer::new(
            ServerConfig::default(),
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            crate::config::MetricsConfig::default(),
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .context("create game server")?;
        // Shut the server down at the end instead of leaving it running.
        // Aborting the serve task alone is not enough: the upgraded WebSocket
        // handler is its own task holding room, queue, and reconnection state,
        // so the whole server stays live and LeakSanitizer intermittently
        // reports all of it at process exit (issue #209 — 29 allocations
        // spanning `EnhancedGameServer::new`, `handle_join_room`,
        // `handle_socket`, and `register_disconnection`, all of it this one
        // server). This mirrors `RunningTestServer::shutdown` in
        // tests/test_helpers.rs, which integration tests already use and whose
        // `Drop` asserts it was called.
        let server_for_shutdown = std::sync::Arc::clone(&game_server);
        let app =
            super::super::routes::create_router("http://localhost:3000").with_state(game_server);

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            if let Err(e) = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            {
                tracing::error!("Test server failed: {}", e);
            }
        });

        // Every `?` below must still reach the teardown, so the exchange runs
        // inside its own future and its result is returned after the abort.
        let exchange: anyhow::Result<String> = async {
            // Poll the server until it accepts a WebSocket connection, rather than a
            // fixed startup sleep (zero-flakiness policy, .llm/context-testing.md): a
            // fixed sleep flakes when an oversubscribed runner has not bound the
            // listener yet. The happy path connects on the first attempt (typically
            // within a few ms of the spawn); the generous deadline only bites under
            // pathological load.
            let url = format!("ws://{addr}/ws");
            let ready_deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);
            let (ws_stream, upgrade_response) = loop {
                match tokio::time::timeout(tokio::time::Duration::from_secs(5), connect_async(&url))
                    .await
                {
                    Ok(Ok((stream, response))) => break (stream, response),
                    outcome => {
                        anyhow::ensure!(
                            tokio::time::Instant::now() < ready_deadline,
                            "WebSocket server did not become ready within 30s: {outcome:?}"
                        );
                        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
                    }
                }
            };
            let request_id = upgrade_response
                .headers()
                .get(crate::websocket::WEBSOCKET_REQUEST_ID_HEADER)
                .context("the upgrade response names its request id")?
                .to_str()
                .context("read the request id")?
                .to_owned();
            let (mut ws_sender, mut ws_receiver) = ws_stream.split();

            // Send join room message
            let join_message = ClientMessage::JoinRoom {
                game_name: "test_game".to_string(),
                room_code: None,
                player_name: "TestPlayer".to_string(),
                max_players: Some(4),
                supports_authority: Some(true),
                relay_transport: None,

                password: None,
                join_only: None,
            };

            let json_message =
                serde_json::to_string(&join_message).context("serialize join message")?;
            ws_sender
                .send(TungsteniteMessage::Text(json_message.into()))
                .await
                .context("send join message")?;

            // Receive response with timeout — propagate the elapsed, closed-stream,
            // and transport-error cases instead of swallowing any of them.
            let msg = tokio::time::timeout(tokio::time::Duration::from_secs(5), ws_receiver.next())
                .await
                .context("timed out waiting for join response after 5s")?
                .context("websocket closed before sending a join response")?
                .context("receive websocket message")?;

            let TungsteniteMessage::Text(text) = msg else {
                anyhow::bail!("expected a Text websocket frame, got {msg:?}");
            };
            let server_message: ServerMessage =
                serde_json::from_str(&text).context("deserialize server message")?;
            match server_message {
                ServerMessage::RoomJoined(_) => Ok(request_id),
                ServerMessage::RoomJoinFailed { reason, .. } => {
                    anyhow::bail!("room join failed: {reason}")
                }
                other => anyhow::bail!("unexpected server message: {other:?}"),
            }
        }
        .await;

        // Teardown, in the same order as `RunningTestServer::shutdown`: stop
        // accepting, close registered connections, wait for their handler tasks
        // to actually finish, then join the serve task. Dropping the client
        // sockets above is not sufficient on its own — the server-side handler
        // has to observe the close and unwind before its state is released.
        let settle = crate::websocket::registered_connection_shutdown_settle_timeout();
        let _drain = server_for_shutdown.begin_shutdown_drain();
        let _ = shutdown_tx.send(());
        server_for_shutdown.close_connections_for_shutdown();
        // Hard failure, not a warning. Upgraded WebSocket handlers are tracked
        // separately from `axum::serve`, so the serve join below can succeed
        // while handlers are still live — and a warning here would let the test
        // pass in exactly the leaky state this teardown exists to prevent.
        // `RunningTestServer::shutdown` asserts on this for the same reason.
        let remaining = server_for_shutdown
            .wait_for_shutdown_connections(settle)
            .await;
        anyhow::ensure!(
            remaining == 0,
            "test server retained {remaining} WebSocket handler(s) after shutdown"
        );
        // `&mut` matters: passing the handle by value would drop it on timeout,
        // and dropping a `JoinHandle` detaches the task rather than cancelling
        // it — leaving the serve task and any still-registered handlers alive,
        // which is the exact failure mode this teardown exists to prevent.
        let mut server_task = server_task;
        match tokio::time::timeout(settle, &mut server_task).await {
            Ok(joined) => {
                joined.context("test server task panicked")?;
            }
            Err(_) => {
                server_task.abort();
                let _ = server_task.await;
                anyhow::bail!("test server task did not stop after connection drain");
            }
        }
        exchange
    }

    /// One real upgraded WebSocket: the production sink type on the server
    /// half, and the client half of the same TCP connection. Nothing here is
    /// mocked — the teardown path under test writes real frames that the
    /// client either observes or does not.
    struct UpgradedSocketPair {
        server_sink: futures_util::stream::SplitSink<WebSocket, Message>,
        _server_stream: futures_util::stream::SplitStream<WebSocket>,
        client: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        serve_task: tokio::task::JoinHandle<()>,
    }

    impl UpgradedSocketPair {
        async fn connect() -> Self {
            Self::connect_with_small_client_recv_buffer(None).await
        }

        async fn connect_with_small_client_recv_buffer(clamped_recv_buffer: Option<u32>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind upgraded-pair listener");
            let addr = listener.local_addr().expect("read upgraded-pair address");
            let (socket_tx, socket_rx) = tokio::sync::oneshot::channel::<WebSocket>();
            let socket_tx = Arc::new(std::sync::Mutex::new(Some(socket_tx)));
            let app = axum::Router::new().route(
                "/ws",
                axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                    let socket_tx = Arc::clone(&socket_tx);
                    async move {
                        upgrade.on_upgrade(move |socket| async move {
                            let handoff = socket_tx
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take()
                                .expect("upgraded-pair handoff is used once");
                            let _ = handoff.send(socket);
                        })
                    }
                }),
            );
            let serve_task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let client = match clamped_recv_buffer {
                Some(recv_buffer_bytes) => {
                    let socket = tokio::net::TcpSocket::new_v4()
                        .expect("create IPv4 TCP socket for upgraded pair");
                    socket
                        .set_recv_buffer_size(recv_buffer_bytes)
                        .expect("clamp SO_RCVBUF before upgraded-pair connect");
                    let stream = socket.connect(addr).await.expect("upgraded-pair connect");
                    let url = format!("ws://{addr}/ws");
                    tokio_tungstenite::client_async(
                        url,
                        tokio_tungstenite::MaybeTlsStream::Plain(stream),
                    )
                    .await
                    .expect("clamped upgraded-pair client upgrade")
                    .0
                }
                None => {
                    connect_async(format!("ws://{addr}/ws"))
                        .await
                        .expect("client upgrade")
                        .0
                }
            };
            let socket = socket_rx.await.expect("server socket handoff");
            let (server_sink, server_stream) = socket.split();
            Self {
                server_sink,
                _server_stream: server_stream,
                client,
                serve_task,
            }
        }

        /// Fill the real transport until a write stalls for 50 ms on the real
        /// clock. A first Pending poll can be transient socket readiness, and
        /// kernel buffering differs by OS. Bound setup to sixteen frames.
        async fn stall_server_sink(&mut self) -> usize {
            for frames in 1..=16 {
                match tokio::time::timeout(
                    Duration::from_millis(50),
                    self.server_sink
                        .send(Message::Binary(vec![0_u8; 8 << 20].into())),
                )
                .await
                {
                    Err(_) => return frames,
                    Ok(result) => result.expect("pressure frame write"),
                }
            }
            panic!("non-reading peer accepted 128 MiB without a stalled write");
        }

        /// Drain the client until the server's close frame arrives, returning
        /// the `n` values of every `GameData` frame that reached the wire.
        async fn drain_written_game_data(&mut self) -> Vec<u64> {
            let mut written = Vec::new();
            let drain = async {
                while let Some(frame) = self.client.next().await {
                    match frame.expect("client frame") {
                        TungsteniteMessage::Text(text) => {
                            let message: ServerMessage = serde_json::from_str(&text)
                                .unwrap_or_else(|error| panic!("decode {text}: {error}"));
                            if let ServerMessage::GameData { data, .. } = message {
                                written.push(
                                    data.get("n")
                                        .and_then(serde_json::Value::as_u64)
                                        .expect("ledger frame carries its n"),
                                );
                            }
                        }
                        TungsteniteMessage::Close(_) => return,
                        _other_frame => continue,
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), drain)
                .await
                .expect("server never closed the upgraded socket");
            written
        }

        async fn read_exact_close(&mut self) -> (u16, String) {
            match tokio::time::timeout(Duration::from_secs(10), self.client.next()).await {
                Ok(Some(Ok(TungsteniteMessage::Close(Some(frame))))) => {
                    (frame.code.into(), frame.reason.to_string())
                }
                Ok(Some(Ok(frame))) => panic!("application frame leaked before close: {frame:?}"),
                Ok(Some(Err(error))) => panic!("transport error before close: {error}"),
                Ok(None) => panic!("socket ended without a close frame"),
                Err(_elapsed) => panic!("timed out waiting for close frame"),
            }
        }

        async fn shutdown(self) {
            self.serve_task.abort();
            let _ = self.serve_task.await;
        }
    }

    /// Server-side transport counters for the coalesced-write tests (#1928):
    /// each socket write that moved bytes, and a switch that parks writes.
    #[derive(Default)]
    struct TransportWrites {
        writes: std::sync::atomic::AtomicUsize,
        parked: std::sync::atomic::AtomicBool,
    }

    struct CountingStream {
        socket: tokio::net::TcpStream,
        transport: Arc<TransportWrites>,
    }

    impl tokio::io::AsyncRead for CountingStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.socket).poll_read(cx, buffer)
        }
    }

    impl tokio::io::AsyncWrite for CountingStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            // A parked write never completes. The tests cancel it.
            if self.transport.parked.load(Ordering::Acquire) {
                return std::task::Poll::Pending;
            }
            let result = std::pin::Pin::new(&mut self.socket).poll_write(cx, bytes);
            if matches!(result, std::task::Poll::Ready(Ok(written)) if written > 0) {
                self.transport.writes.fetch_add(1, Ordering::AcqRel);
            }
            result
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.socket).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.socket).poll_shutdown(cx)
        }
    }

    struct CountingListener {
        listener: tokio::net::TcpListener,
        transport: Arc<TransportWrites>,
    }

    impl axum::serve::Listener for CountingListener {
        type Io = CountingStream;
        type Addr = std::net::SocketAddr;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            let (socket, address) = self
                .listener
                .accept()
                .await
                .expect("accept counting socket");
            (
                CountingStream {
                    socket,
                    transport: Arc::clone(&self.transport),
                },
                address,
            )
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            self.listener.local_addr()
        }
    }

    /// An upgraded pair whose server transport counts its socket writes.
    async fn counting_socket_pair() -> (UpgradedSocketPair, Arc<TransportWrites>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind counting listener");
        let addr = listener.local_addr().expect("read counting address");
        let transport = Arc::new(TransportWrites::default());
        let (socket_tx, socket_rx) = tokio::sync::oneshot::channel::<WebSocket>();
        let socket_tx = Arc::new(std::sync::Mutex::new(Some(socket_tx)));
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                let socket_tx = Arc::clone(&socket_tx);
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let handoff = socket_tx
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take()
                            .expect("counting handoff is used once");
                        let _ = handoff.send(socket);
                    })
                }
            }),
        );
        let counting = CountingListener {
            listener,
            transport: Arc::clone(&transport),
        };
        let serve_task = tokio::spawn(async move {
            let _ = axum::serve(counting, app).await;
        });
        let client = connect_async(format!("ws://{addr}/ws"))
            .await
            .expect("client upgrade")
            .0;
        let socket = socket_rx.await.expect("server socket handoff");
        let (server_sink, server_stream) = socket.split();
        (
            UpgradedSocketPair {
                server_sink,
                _server_stream: server_stream,
                client,
                serve_task,
            },
            transport,
        )
    }

    impl UpgradedSocketPair {
        /// Read `count` application messages and the payload bytes the
        /// client saw.
        async fn read_messages(&mut self, count: usize) -> (Vec<ServerMessage>, usize) {
            let mut seen = Vec::with_capacity(count);
            let mut bytes = 0_usize;
            while seen.len() < count {
                let frame = tokio::time::timeout(Duration::from_secs(5), self.client.next())
                    .await
                    .unwrap_or_else(|_| {
                        panic!("message {} never arrived; saw {seen:?}", seen.len())
                    })
                    .expect("client stream ended")
                    .expect("client frame");
                let TungsteniteMessage::Text(text) = frame else {
                    panic!("unexpected frame {frame:?}");
                };
                bytes = bytes.saturating_add(text.len());
                seen.push(
                    serde_json::from_str::<ServerMessage>(&text)
                        .unwrap_or_else(|error| panic!("decode {text}: {error}")),
                );
            }
            (seen, bytes)
        }

        /// Read `count` `GameData` frames. Returns each frame's `n` and the
        /// payload bytes the client saw.
        async fn read_game_data(&mut self, count: usize) -> (Vec<u64>, usize) {
            let (messages, bytes) = self.read_messages(count).await;
            (messages.iter().map(ledger_n).collect(), bytes)
        }
    }

    /// The `n` of a ledger `GameData` message.
    fn ledger_n(message: &ServerMessage) -> u64 {
        match message {
            ServerMessage::GameData { data, .. } => data
                .get("n")
                .and_then(serde_json::Value::as_u64)
                .expect("ledger frame carries its n"),
            other => panic!("expected ledger data, got {other:?}"),
        }
    }

    /// Reliable ledger data whose JSON carries `pad` filler bytes.
    fn padded_ledger_data(
        seq: u64,
        pad: usize,
    ) -> crate::coordination::outbound_queue::OutboundData {
        let from_player = PlayerId::from_u128(9);
        let class = crate::protocol::DeliveryClass::Reliable;
        crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player,
                data: serde_json::json!({ "n": seq, "pad": "x".repeat(pad) }),
                seq: Some(seq),
                epoch: Some(1),
                class: Some(class),
                key: None,
                sender_index: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                class,
                key: None,
                from_player,
                room_id: crate::protocol::RoomId::from_u128(11),
                epoch: 1,
                seq,
            },
        )
    }

    /// One live coalesced write of `first`, with fresh close and probe state.
    async fn coalesce_once(
        pair: &mut UpgradedSocketPair,
        batcher: &mut MessageBatcher,
        rx: &crate::coordination::outbound_queue::OutboundReceiver,
        first: crate::coordination::outbound_queue::QueuedOutbound,
        server: &Arc<EnhancedGameServer>,
    ) -> Result<(), QueueWriteError> {
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        crate::websocket::batching::send_coalesced(
            &mut pair.server_sink,
            batcher,
            rx,
            first,
            &PlayerId::from_u128(9),
            server,
            &close_signal,
            &probe_state,
            Duration::from_secs(10),
        )
        .await
    }

    /// #1928: data queued behind the selected item reaches the socket in one
    /// transport write, in order. Each item counts as delivered once, and the
    /// egress charge equals the payload bytes the client saw.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_sends_queued_data_in_one_transport_write() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=8 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        transport.writes.store(0, Ordering::Release);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        crate::websocket::batching::send_coalesced(
            &mut pair.server_sink,
            &mut batcher,
            &rx,
            first,
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(10),
        )
        .await
        .expect("coalesced write");
        let transport_writes = transport.writes.load(Ordering::Acquire);
        assert_eq!(
            probe_state.borrow().outbound_generation,
            1,
            "one flush records outbound activity once"
        );
        let (seen, client_bytes) = pair.read_game_data(8).await;

        assert_eq!(seen, (1..=8).collect::<Vec<_>>(), "queue order on the wire");
        assert_eq!(transport_writes, 1, "one flush, one transport write");
        let metrics = server.metrics();
        assert_eq!(metrics.delivery_metrics_by_class().reliable.delivered, 8);
        assert_eq!(
            metrics.websocket_egress_bytes_total.load(Ordering::Relaxed),
            u64::try_from(client_bytes).unwrap_or(u64::MAX)
        );
        assert!(!rx.abandoned_in_flight_write());
        assert_eq!((rx.len(), batcher.len()), (0, 0));
        pair.shutdown().await;
    }

    /// Queued control keeps its priority: it ends the batch before any data
    /// behind it, and stays queued for the next selection.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_stops_at_queued_control() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        tx.try_enqueue_control(Arc::new(ServerMessage::Error {
            message: "control behind the selected data".to_string(),
            error_code: None,
        }))
        .expect("queue control");
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);

        coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
            .await
            .expect("coalesced write");

        assert_eq!(pair.read_game_data(1).await.0, vec![1]);
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            1
        );
        assert_eq!(batcher.len(), 0);
        let next = rx.try_recv().expect("control is still queued");
        assert!(next.is_control(), "control is next, ahead of seq 2");
        assert_eq!(rx.len(), 2, "seq 2 and 3 are still queued");

        // A selected control item takes the single-item path: data behind it
        // does not join its write.
        coalesce_once(&mut pair, &mut batcher, &rx, next, &server)
            .await
            .expect("control write");
        let (messages, _) = pair.read_messages(1).await;
        assert!(
            matches!(&messages[0], ServerMessage::Error { .. }),
            "{messages:?}"
        );
        assert_eq!(rx.len(), 2, "seq 2 and 3 are still queued after control");
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            1
        );
        pair.shutdown().await;
    }

    /// A coalesced flush that passes the batch's sojourn deadline requests a
    /// slow-consumer close, fences the queue, and abandons the batch.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn expired_coalesced_flush_closes_as_slow_consumer() {
        let server = test_server().await;
        let (mut pair, transport) = counting_socket_pair().await;
        transport.parked.store(true, Ordering::Release);
        // Socket setup ran on the real clock. From here the clock moves only
        // when the runtime is idle, so the 50 ms deadline starts at the enqueue
        // and fires only after the writer parked with every item in its batch.
        tokio::time::pause();
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
        for seq in 2..=3 {
            tx.try_enqueue_data(class_ledger_data(
                seq,
                crate::protocol::DeliveryClass::Volatile,
                None,
            ))
            .unwrap_or_else(|_| panic!("queue volatile seq {seq}"));
        }
        // Seq 1 has waited 20 ms of its 50 ms sojourn: enough budget left to
        // form a batch. Its queue-age deadline, not a fresh write-progress
        // deadline, bounds the batch.
        tokio::time::advance(Duration::from_millis(20)).await;
        let first = rx.try_recv().expect("select seq 1");
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, close_listener) = ConnectionCloseSignal::channel();
        let write_started_at = Instant::now();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            crate::websocket::batching::send_coalesced(
                &mut pair.server_sink,
                &mut batcher,
                &rx,
                first,
                &PlayerId::from_u128(9),
                &server,
                &close_signal,
                &probe_state,
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("the sojourn deadline ends the parked flush");
        let expired_after = write_started_at.elapsed();
        tokio::time::resume();

        assert_eq!(result, Err(QueueWriteError::SojournExpired));
        assert!(
            expired_after < Duration::from_millis(50),
            "seq 1's queue age sets the deadline: expired after {expired_after:?}"
        );
        assert_eq!(
            close_listener.requested_reason(),
            Some(CloseReason::SlowConsumer)
        );
        assert!(rx.abandoned_in_flight_write());
        let by_class = server.metrics().delivery_metrics_by_class();
        assert_eq!(
            (
                by_class.reliable.delivered,
                by_class.reliable.abandoned,
                by_class.volatile.abandoned
            ),
            (0, 1, 2)
        );
        assert_eq!((rx.len(), batcher.len()), (0, 0));
        pair.shutdown().await;
    }

    /// An item that cannot join the batch waits in the batcher, ahead of the
    /// rest of the queue, and the frames before it are written. The cases: an
    /// item over the outbound size limit, which then takes today's
    /// rejected-before-write path, and an item past the byte budget.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_stages_an_item_that_cannot_join() {
        use crate::websocket::batching::MAX_COALESCED_BYTES;

        let over_limit = ServerConfig::default().max_outbound_message_size;
        let third = MAX_COALESCED_BYTES / 3;
        for (context, pads, written, too_large) in [
            ("over the size limit", [0, over_limit, 0], vec![1], true),
            (
                "past the byte budget",
                [third, third, third],
                vec![1, 2],
                false,
            ),
        ] {
            let server = test_server().await;
            let (tx, mut rx) =
                crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
            tx.set_protocol_version(3);
            for (seq, pad) in (1..).zip(pads.into_iter().chain([0])) {
                tx.try_enqueue_data(padded_ledger_data(seq, pad))
                    .unwrap_or_else(|_| panic!("{context}: queue seq {seq}"));
            }
            let first = rx.try_recv().expect("select seq 1");
            let mut pair = UpgradedSocketPair::connect().await;
            let mut batcher = MessageBatcher::new(1, 1);

            coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
                .await
                .unwrap_or_else(|error| panic!("{context}: coalesced write {error:?}"));

            assert_eq!(
                pair.read_game_data(written.len()).await.0,
                written,
                "{context}"
            );
            let staged_seq = u64::try_from(written.len()).unwrap_or(u64::MAX) + 1;
            assert_eq!(
                batcher.len(),
                1,
                "{context}: the next item waits in the batcher"
            );
            assert_eq!(
                rx.len(),
                4 - written.len() - 1,
                "{context}: the rest stays queued"
            );
            assert!(
                !rx.abandoned_in_flight_write(),
                "{context}: nothing was fenced"
            );
            assert_eq!(
                server
                    .metrics()
                    .delivery_metrics_by_class()
                    .reliable
                    .delivered,
                u64::try_from(written.len()).unwrap_or(u64::MAX),
                "{context}"
            );
            let staged = batcher.pop_front().expect("staged item");
            assert_eq!(
                staged.metadata.expect("stamped").seq,
                staged_seq,
                "{context}"
            );
            let next_queued = rx.try_recv().expect("the rest stays queued");
            assert_eq!(
                next_queued.metadata.expect("stamped").seq,
                staged_seq + 1,
                "{context}: the staged item is next in queue order"
            );
            if too_large {
                let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
                let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
                let rejected = send_queued(
                    &mut pair.server_sink,
                    staged,
                    None,
                    &rx,
                    &PlayerId::from_u128(9),
                    &server,
                    &close_signal,
                    &probe_state,
                    Duration::from_secs(10),
                    WritePhase::Live,
                )
                .await;
                assert_eq!(rejected, Err(QueueWriteError::OutboundMessageTooLarge));
                assert!(
                    !rx.abandoned_in_flight_write(),
                    "{context}: a rejected item does not fence"
                );
                assert_eq!(
                    server
                        .metrics()
                        .delivery_metrics_by_class()
                        .reliable
                        .abandoned,
                    1
                );
            }
            pair.shutdown().await;
        }
    }

    /// A pending unsupported-format report goes before the next data frame.
    /// The coalesced writer leaves that write to the single-item path, which
    /// writes the report first. Then coalescing resumes.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_lets_a_pending_report_go_first() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        let from_player = PlayerId::from_u128(9);
        let undeliverable = |seq: u64| {
            crate::coordination::outbound_queue::OutboundData::new(
                Arc::new(ServerMessage::GameDataBinary {
                    from_player,
                    encoding: crate::protocol::GameDataEncoding::MessagePack,
                    payload: bytes::Bytes::from_static(&[0xc1]),
                    seq: Some(seq),
                    epoch: Some(1),
                    class: None,
                    key: None,
                    sender_index: None,
                    codec: None,
                }),
                crate::coordination::outbound_queue::DataDeliveryMetadata {
                    class: crate::protocol::DeliveryClass::Reliable,
                    key: None,
                    from_player,
                    room_id: crate::protocol::RoomId::from_u128(11),
                    epoch: 1,
                    seq,
                },
            )
        };
        tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
        for seq in 2..=3 {
            tx.try_enqueue_data(undeliverable(seq))
                .unwrap_or_else(|_| panic!("queue undeliverable seq {seq}"));
        }
        for seq in 4..=5 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        let first = rx.try_recv().expect("select seq 1");
        coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
            .await
            .expect("seq 1 alone: seq 2 cannot join");
        // The first omission writes its report with the sender's notice. The
        // notice is rate limited, so the second omission's report waits. The
        // paused clock keeps both omissions inside one notice interval. A
        // running blocking task stops the current-thread runtime from
        // auto-advancing that clock, even if a socket write waits.
        let (release_clock, hold_clock) = std::sync::mpsc::channel::<()>();
        let clock_hold = tokio::task::spawn_blocking(move || {
            let _released = hold_clock.recv();
        });
        tokio::time::pause();
        for seq in 2..=3 {
            let selected = rx.try_recv().expect("select an undeliverable item");
            assert!(!selected.is_coalescible(rx.game_data_format()));
            send_queued(
                &mut pair.server_sink,
                selected,
                None,
                &rx,
                &PlayerId::from_u128(9),
                &server,
                &close_signal,
                &probe_state,
                Duration::from_secs(10),
                WritePhase::Live,
            )
            .await
            .unwrap_or_else(|error| panic!("seq {seq} is counted: {error:?}"));
        }
        assert!(rx.has_pending_unsupported_report(), "seq 3's report waits");
        tokio::time::resume();
        release_clock.send(()).expect("release the clock hold");
        clock_hold.await.expect("clock hold task");
        for seq in 4..=5 {
            let selected = rx.try_recv().expect("select ledger data");
            coalesce_once(&mut pair, &mut batcher, &rx, selected, &server)
                .await
                .unwrap_or_else(|error| panic!("seq {seq}: {error:?}"));
            assert!(!rx.has_pending_unsupported_report(), "seq {seq}");
        }

        let (messages, _) = pair.read_messages(6).await;
        let labels: Vec<String> = messages
            .iter()
            .map(|message| match message {
                ServerMessage::GameData { .. } => format!("data {}", ledger_n(message)),
                ServerMessage::DeliveryReport(report) => {
                    format!("report {}", report.per_class.reliable.unsupported_format)
                }
                ServerMessage::Error { .. } => "notice".to_string(),
                other => panic!("unexpected message {other:?}"),
            })
            .collect();
        assert_eq!(
            labels,
            ["data 1", "report 1", "notice", "report 2", "data 4", "data 5"]
        );
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            3
        );
        assert_eq!((rx.len(), batcher.len()), (0, 0));
        pair.shutdown().await;
    }

    /// After a report write whose wire position is unknown, the single-item
    /// path refuses to write data. The coalesced writer must refuse too.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_refuses_data_after_an_ambiguous_report_write() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=2 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        drop(rx.begin_report_write());
        assert!(rx.report_write_is_ambiguous());
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);

        let result = coalesce_once(&mut pair, &mut batcher, &rx, first, &server).await;

        assert_eq!(result, Err(QueueWriteError::SocketClosed));
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            0
        );
        assert_eq!((rx.len(), batcher.len()), (1, 0), "seq 2 stays queued");
        pair.shutdown().await;
    }

    /// An item already staged in the batcher goes before anything still
    /// queued, so the selected item takes the single-item path and no queued
    /// item joins its write.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_lets_a_staged_item_go_first() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        let mut batcher = MessageBatcher::new(1, 1);
        let staged = rx.try_recv().expect("stage seq 2");
        batcher.queue(staged);
        let mut pair = UpgradedSocketPair::connect().await;

        coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
            .await
            .expect("seq 1 alone");

        assert_eq!(pair.read_game_data(1).await.0, vec![1]);
        assert_eq!(
            (batcher.len(), rx.len()),
            (1, 1),
            "seq 2 staged, seq 3 queued"
        );
        pair.shutdown().await;
    }

    /// One live writer-loop write of `selected`, as the send task makes it.
    async fn live_select_once(
        pair: &mut UpgradedSocketPair,
        batcher: &mut MessageBatcher,
        rx: &mut crate::coordination::outbound_queue::OutboundReceiver,
        selected: crate::coordination::outbound_queue::QueuedOutbound,
        server: &Arc<EnhancedGameServer>,
        close_signal: &ConnectionCloseSignal,
    ) -> Result<(), QueueWriteError> {
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        write_live_selection(
            &mut pair.server_sink,
            batcher,
            rx,
            selected,
            &RwLock::new(PlayerId::from_u128(9)),
            server,
            close_signal,
            &probe_state,
            Duration::from_secs(10),
        )
        .await
    }

    /// #1928: with batching off, the live writer sends the data queued
    /// behind a selected item with one flush, so one transport write carries
    /// every frame.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_coalesces_queued_data_when_batching_is_off() {
        let server = test_server().await;
        assert!(!server.config().websocket_config.enable_batching);
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=8 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let selected = rx.try_recv().expect("select seq 1");
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        transport.writes.store(0, Ordering::Release);

        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("live write");
        let transport_writes = transport.writes.load(Ordering::Acquire);

        assert_eq!(pair.read_game_data(8).await.0, (1..=8).collect::<Vec<_>>());
        assert_eq!(transport_writes, 1, "one flush for the queued data");
        let flushes = server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_flush_frames;
        assert_eq!(
            (flushes.count, flushes.frames),
            (1, 8),
            "one live write that flushed 8 frames"
        );
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            8
        );
        assert_eq!((rx.len(), batcher.len()), (0, 0));
        pair.shutdown().await;
    }

    /// #2009: on a connection that coalesced recently, a fan-out that
    /// becomes runnable together with the writer joins the writer's flush.
    /// On this current-thread runtime, the spawned task runs only when the
    /// writer yields. A first 2-frame write (seq 1-2) sets the connection's
    /// credit. The writer then yields once after it stages seq 3, so the task
    /// queues seq 4-6 before the drain, and one flush carries all four.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_lets_a_runnable_fan_out_join_the_flush() {
        let server = test_server().await;
        assert!(!server.config().websocket_config.enable_batching);
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        for seq in 1..=2 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let selected = rx.try_recv().expect("select seq 1");
        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("first live write");
        assert!(
            batcher.yields_before_drain(),
            "a 2-frame write sets the credit"
        );

        tx.try_enqueue_data(ledger_data(3)).expect("queue seq 3");
        let selected = rx.try_recv().expect("select seq 3");
        let fan_out = tokio::spawn(async move {
            for seq in 4..=6 {
                tx.try_enqueue_data(ledger_data(seq))
                    .unwrap_or_else(|_| panic!("queue seq {seq}"));
            }
            tx
        });
        transport.writes.store(0, Ordering::Release);
        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("second live write");
        let transport_writes = transport.writes.load(Ordering::Acquire);
        let _tx = fan_out.await.expect("fan-out task");

        let flushes = server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_flush_frames;
        assert_eq!(
            (flushes.count, flushes.frames),
            (2, 6),
            "two live writes: seq 1-2, then seq 3 with the fan-out's 3 frames"
        );
        assert_eq!(transport_writes, 1, "one flush for seq 3 and the fan-out");
        assert_eq!(pair.read_game_data(6).await.0, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            6
        );
        assert_eq!((rx.len(), batcher.len()), (0, 0));
        pair.shutdown().await;
    }

    /// #2009: a connection that has not coalesced recently skips the yield,
    /// because it cannot gain a frame (a recipient with one sender). On a
    /// fresh connection the writer flushes seq 1 alone, and the fan-out's
    /// frames stay queued for the next write.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_skips_the_yield_without_recent_coalescing() {
        let server = test_server().await;
        assert!(!server.config().websocket_config.enable_batching);
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
        let selected = rx.try_recv().expect("select seq 1");
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        assert!(
            !batcher.yields_before_drain(),
            "a fresh connection has no credit"
        );
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let fan_out = tokio::spawn(async move {
            for seq in 2..=4 {
                tx.try_enqueue_data(ledger_data(seq))
                    .unwrap_or_else(|_| panic!("queue seq {seq}"));
            }
            tx
        });
        transport.writes.store(0, Ordering::Release);

        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("live write");
        let transport_writes = transport.writes.load(Ordering::Acquire);
        let _tx = fan_out.await.expect("fan-out task");

        let flushes = server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_flush_frames;
        assert_eq!(
            (flushes.count, flushes.frames),
            (1, 1),
            "no yield: seq 1 flushes alone"
        );
        assert_eq!(transport_writes, 1);
        assert_eq!(pair.read_game_data(1).await.0, vec![1]);
        assert!(
            !batcher.yields_before_drain(),
            "a 1-frame write sets no credit"
        );
        assert_eq!(
            (rx.len(), batcher.len()),
            (3, 0),
            "seq 2-4 wait in the queue"
        );
        pair.shutdown().await;
    }

    /// Control keeps its priority over coalesced data: queued data, data,
    /// control reaches the wire as control, data, data in at most 2 writes.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_writes_control_first_then_coalesced_data() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=2 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        tx.try_enqueue_control(Arc::new(ServerMessage::Error {
            message: "control queued after data".to_string(),
            error_code: None,
        }))
        .expect("queue control");
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        transport.writes.store(0, Ordering::Release);

        while !rx.is_empty() {
            let selected = rx
                .recv()
                .await
                .expect("receive succeeds")
                .expect("an item is ready");
            live_select_once(
                &mut pair,
                &mut batcher,
                &mut rx,
                selected,
                &server,
                &close_signal,
            )
            .await
            .expect("live write");
        }
        let transport_writes = transport.writes.load(Ordering::Acquire);

        let (messages, _) = pair.read_messages(3).await;
        assert!(
            matches!(&messages[0], ServerMessage::Error { .. }),
            "control goes first: {messages:?}"
        );
        assert_eq!(
            messages[1..].iter().map(ledger_n).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            transport_writes <= 2,
            "control, then one coalesced write: {transport_writes} writes"
        );
        pair.shutdown().await;
    }

    /// With timer batching on, the live writer keeps one write per item.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_does_not_coalesce_when_batching_is_on() {
        let mut config = ServerConfig::default();
        config.websocket_config.enable_batching = true;
        let server = test_server_with_config(config).await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let selected = rx.try_recv().expect("select seq 1");
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();

        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("live write");

        assert_eq!(pair.read_game_data(1).await.0, vec![1]);
        assert_eq!(rx.len(), 2, "seq 2 and 3 stay queued");
        let flushes = server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_flush_frames;
        assert_eq!(
            (flushes.count, flushes.frames),
            (1, 1),
            "timer batching flushes each frame on its own"
        );
        pair.shutdown().await;
    }

    /// The close flush keeps one write per item, even with batching off.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn close_flush_batch_does_not_coalesce() {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let mut batcher = MessageBatcher::new(1, 1);
        let staged = rx.try_recv().expect("stage seq 1");
        batcher.queue(staged);
        let mut pair = UpgradedSocketPair::connect().await;
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        send_batch(
            &mut pair.server_sink,
            &mut batcher,
            &mut rx,
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(10),
            WritePhase::CloseFlush,
        )
        .await
        .expect("close-flush write");

        assert_eq!(pair.read_game_data(1).await.0, vec![1]);
        assert_eq!(rx.len(), 2, "the close flush writes the rest one by one");
        assert_eq!(
            server
                .metrics()
                .snapshot()
                .await
                .connections
                .websocket_flush_frames
                .count,
            0,
            "a close flush is not a live write"
        );
        pair.shutdown().await;
    }

    /// #1928 step 5: a traced connection coalesces too. The recorder traces
    /// the batch as `WriterStart`, one `WriterFeed` per joined item, and one
    /// `WriterDrain` per item in FIFO order, and the teardown after it as
    /// `LifecycleClose`, `QueueClose` and `CloseFinish`. The captured JSONL is
    /// the checked-in fixture that `scripts/run-delivery-trace-fixtures.sh`
    /// replays through TLC.
    #[cfg(feature = "trace-validation")]
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn live_selection_coalesces_and_traces_a_traced_connection() {
        let server = test_server().await;
        // Connect first: the batch must form well inside the sojourn budget.
        let mut pair = UpgradedSocketPair::connect().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        let trace = Arc::new(
            crate::trace_validation::DeliveryTraceRecorder::new("recorder-coalesced-capture", 16)
                .expect("valid trace recorder"),
        );
        let (close_signal, _close_listener) =
            ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));
        // Protocol v2 data: the projection traces the reliable FIFO.
        let handle =
            crate::coordination::ClientDeliveryHandle::classified(tx.clone(), close_signal.clone());
        for seq in 1..=3_u64 {
            let message = Arc::new(ServerMessage::GameData {
                from_player: PlayerId::from_u128(9),
                data: serde_json::json!({ "n": seq }),
                seq: None,
                epoch: None,
                class: None,
                key: None,
                sender_index: None,
            });
            assert_eq!(
                crate::coordination::deliver_or_disconnect(
                    &server.metrics(),
                    Duration::from_secs(1),
                    &PlayerId::from_u128(7),
                    &handle,
                    message,
                )
                .await,
                crate::coordination::DeliveryOutcome::Delivered,
                "deliver seq {seq}"
            );
        }
        let selected = rx.try_recv().expect("select seq 1");
        let mut batcher = MessageBatcher::new(1, 1);

        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("live write");
        assert_eq!(rx.len(), 0, "seq 2 and 3 joined the write");

        close_signal.request_close(CloseReason::Unregistered);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::Unregistered),
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        let mut captured = Vec::new();
        trace
            .write_jsonl_to(&mut captured)
            .expect("serialize captured trace");
        // Read at run time: the published package has no formal/ directory,
        // and its lib tests still compile with every feature.
        let fixture = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/formal/traces/recorder-coalesced-capture.jsonl"
        ))
        .expect("read the replayed fixture");
        assert_eq!(
            String::from_utf8(captured).expect("trace JSONL is UTF-8"),
            fixture,
            "the recorder's coalesced-write trace drifted from the replayed fixture"
        );
        assert_eq!(pair.read_game_data(3).await.0, vec![1, 2, 3]);
    }

    /// A batch shares its first item's deadline. With less than half of the
    /// sojourn budget left, the item goes alone, so the fresh items behind it
    /// keep their own deadlines. With more left, the batch forms.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn coalesced_write_sends_a_nearly_expired_item_alone() {
        for (age, written, queued) in [
            (Duration::from_secs(6), vec![1], 2),
            (Duration::from_secs(4), vec![1, 2, 3], 0),
        ] {
            let server = test_server().await;
            let mut pair = UpgradedSocketPair::connect().await;
            // A running blocking task stops the paused clock from
            // auto-advancing while a socket write waits.
            let (release_clock, hold_clock) = std::sync::mpsc::channel::<()>();
            let clock_hold = tokio::task::spawn_blocking(move || {
                let _released = hold_clock.recv();
            });
            tokio::time::pause();
            let (tx, mut rx) =
                crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
            tx.set_protocol_version(3);
            for seq in 1..=3 {
                tx.try_enqueue_data(ledger_data(seq))
                    .unwrap_or_else(|_| panic!("queue seq {seq}"));
            }
            tokio::time::advance(age).await;
            let first = rx.try_recv().expect("select seq 1");
            let mut batcher = MessageBatcher::new(1, 1);
            let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

            crate::websocket::batching::send_coalesced(
                &mut pair.server_sink,
                &mut batcher,
                &rx,
                first,
                &PlayerId::from_u128(9),
                &server,
                &close_signal,
                &probe_state,
                Duration::from_secs(10),
            )
            .await
            .unwrap_or_else(|error| panic!("age {age:?}: {error:?}"));
            tokio::time::resume();
            release_clock.send(()).expect("release the clock hold");
            clock_hold.await.expect("clock hold task");

            assert_eq!(
                pair.read_game_data(written.len()).await.0,
                written,
                "age {age:?}"
            );
            assert_eq!(rx.len(), queued, "age {age:?}");
            pair.shutdown().await;
        }
    }

    /// A coalesced flush that is cancelled fences the queue and counts every
    /// item it owned as abandoned. Items it did not pop stay queued, so
    /// written + abandoned + queued = enqueued.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn cancelled_coalesced_flush_fences_and_abandons_the_batch() {
        use crate::websocket::sending::MAX_COALESCED_FRAMES;

        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(32, 4, server.metrics());
        tx.set_protocol_version(3);
        let enqueued = MAX_COALESCED_FRAMES + 2;
        for seq in 1..=u64::try_from(enqueued).unwrap_or(u64::MAX) {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        let (mut pair, transport) = counting_socket_pair().await;
        let mut batcher = MessageBatcher::new(1, 1);
        transport.parked.store(true, Ordering::Release);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            coalesce_once(&mut pair, &mut batcher, &rx, first, &server),
        )
        .await;
        assert!(cancelled.is_err(), "the parked flush must not finish");

        let metrics = server.metrics();
        let by_class = metrics.delivery_metrics_by_class();
        assert!(
            rx.abandoned_in_flight_write(),
            "a cancelled batch fences the queue"
        );
        assert_eq!(by_class.reliable.delivered, 0);
        assert_eq!(
            by_class.reliable.abandoned,
            u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
        );
        assert_eq!(
            metrics.websocket_messages_dropped.load(Ordering::Relaxed),
            u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
        );
        assert_eq!((rx.len(), batcher.len()), (2, 0));
        assert_eq!(
            by_class.reliable.delivered + by_class.reliable.abandoned + 2,
            u64::try_from(enqueued).unwrap_or(u64::MAX)
        );

        // Teardown after the fence writes nothing that was still queued. The
        // close write can still flush frames the batch fed, so the client sees
        // a gap-free prefix of the batch, never seq 17 or 18.
        transport.parked.store(false, Ordering::Release);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::Unregistered),
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;
        let written = pair.drain_written_game_data().await;
        let prefix_len = u64::try_from(written.len()).unwrap_or(u64::MAX);
        assert_eq!(
            written,
            (1..=prefix_len).collect::<Vec<_>>(),
            "a gap-free prefix"
        );
        assert!(
            written.len() <= MAX_COALESCED_FRAMES,
            "nothing queued behind the fence: {written:?}"
        );
        pair.shutdown().await;
    }

    // Regression #835: caller cancellation must retain the live socket tracker.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn canceled_socket_caller_preserves_tracking_until_connection_closes() {
        let server = test_server().await;
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let socket = server_sink.reunite(server_stream).expect("reunite socket");
        let handler = tokio::spawn(handle_socket(
            socket,
            server.track_socket_task(),
            "127.0.0.1:45555".parse().unwrap(),
            None,
            2,
            "handler-cancellation-audit".to_string(),
        ));
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::JoinRoom {
                    game_name: "handler-cancellation-audit".to_string(),
                    room_code: None,
                    player_name: "player".to_string(),
                    max_players: Some(2),
                    supports_authority: Some(true),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .expect("send join");
        let player_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = client
                    .next()
                    .await
                    .expect("join stream")
                    .expect("join frame");
                if let TungsteniteMessage::Text(text) = frame {
                    if let ServerMessage::RoomJoined(joined) = serde_json::from_str(&text).unwrap()
                    {
                        break joined.player_id;
                    }
                }
            }
        })
        .await
        .expect("join deadline");
        assert!(server.has_active_socket_tasks());
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        let tracked_after_abort = server.has_active_socket_tasks();
        let registered_after_abort = server.client_lifecycle(&player_id).is_some();
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
            ))
            .await
            .expect("send post-cancellation ping");
        let post_abort_pong = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(frame) = client.next().await {
                match frame.expect("post-cancellation frame") {
                    TungsteniteMessage::Text(text) => {
                        if matches!(
                            serde_json::from_str::<ServerMessage>(&text).unwrap(),
                            ServerMessage::Pong
                        ) {
                            return true;
                        }
                    }
                    TungsteniteMessage::Close(_) => return false,
                    _ => {}
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        client.close(None).await.expect("client close");
        let remaining = server
            .wait_for_shutdown_connections(Duration::from_secs(5))
            .await;
        let registered_after_close = server.client_lifecycle(&player_id).is_some();
        serve_task.abort();
        let _ = serve_task.await;
        assert!(
            tracked_after_abort,
            "live socket must retain its lifetime tracker after caller cancellation"
        );
        assert!(
            registered_after_abort,
            "caller cancellation must preserve the owned socket"
        );
        assert!(
            post_abort_pong,
            "owned socket must continue processing frames"
        );
        assert_eq!(
            remaining, 0,
            "client close must finish the owned supervisor"
        );
        assert!(
            !registered_after_close,
            "client close must remove the connection"
        );
    }

    /// Room cleanup after a disconnect can wait behind every other closing
    /// connection. The socket must not wait with it: its TLS and WebSocket
    /// buffers made a mass disconnect raise the server's memory peak (#2019).
    #[cfg(signal_fish_repository_tests)]
    #[tokio::test]
    async fn closed_socket_is_released_before_room_cleanup_finishes() {
        use tokio::io::AsyncReadExt;

        let server = test_server().await;
        let gate = server.install_reconnect_teardown_test_gate();
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let handler = tokio::spawn(handle_socket(
            server_sink.reunite(server_stream).expect("reunite socket"),
            server.track_socket_task(),
            "127.0.0.1:45562".parse().unwrap(),
            None,
            3,
            "socket-release-before-cleanup".to_string(),
        ));
        let joined = join_socket_audit_room(&mut client, "socket-release", None).await;
        client
            .send(TungsteniteMessage::Close(None))
            .await
            .expect("client close");
        tokio::time::timeout(Duration::from_secs(5), gate.wait_until_armed())
            .await
            .expect("unregister reaches the reconnect registration pause");

        // Cleanup is held at the pause. The server has already dropped its
        // socket, so the client's TCP stream reaches its end.
        let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = client.get_mut() else {
            panic!("plain test transport");
        };
        let mut buffer = [0_u8; 256];
        let released = tokio::time::timeout(Duration::from_secs(5), async {
            while matches!(tcp.read(&mut buffer).await, Ok(read) if read > 0) {}
        })
        .await;
        let still_registered = server.client_lifecycle(&joined.player_id).is_some();
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), handler)
            .await
            .expect("cleanup finishes after the pause")
            .expect("handler succeeds");
        serve_task.abort();
        let _ = serve_task.await;
        assert!(
            released.is_ok(),
            "the server kept its socket open while room cleanup waited"
        );
        assert!(
            still_registered,
            "the socket was released while cleanup was still held"
        );
        assert!(!server.has_active_socket_tasks());
    }

    async fn join_socket_audit_room(
        client: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        game_name: &str,
        room_code: Option<String>,
    ) -> crate::protocol::RoomJoinedPayload {
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::JoinRoom {
                    game_name: game_name.to_string(),
                    room_code,
                    player_name: "player".to_string(),
                    max_players: Some(2),
                    supports_authority: Some(true),
                    relay_transport: None,
                    password: None,
                    join_only: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .expect("audit join");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = client
                    .next()
                    .await
                    .expect("join stream")
                    .expect("join frame");
                if let TungsteniteMessage::Text(text) = frame {
                    if let ServerMessage::RoomJoined(joined) = serde_json::from_str(&text).unwrap()
                    {
                        break *joined;
                    }
                }
            }
        })
        .await
        .expect("audit join deadline")
    }

    #[tokio::test]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn shutdown_close_preserves_semantic_frame_with_unread_peer_data() {
        let server = test_server().await;
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(8192)).await;
        let mut handler = tokio::spawn(handle_socket(
            server_sink.reunite(server_stream).expect("reunite socket"),
            server.track_socket_task(),
            "127.0.0.1:45568".parse().unwrap(),
            None,
            3,
            "shutdown-unread-peer-data".to_string(),
        ));
        let joined = join_socket_audit_room(&mut client, "shutdown-unread-peer-data", None).await;
        let pause = arm_receive_ownership_pause(joined.player_id);
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
            ))
            .await
            .expect("select held inbound frame");
        tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("reader holds selected frame");
        for _ in 0..4 {
            server
                .send_error_to_player(&joined.player_id, "x".repeat(32 * 1024), None)
                .await
                .expect("queue outbound tail");
        }
        for _ in 0..64 {
            client
                .send(TungsteniteMessage::Text(
                    serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
                ))
                .await
                .expect("retain unread inbound frames");
        }
        server.begin_shutdown_drain();
        assert_eq!(server.close_connections_for_shutdown(), 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.client_lifecycle(&joined.player_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer completes and unregisters before reader release");
        let activity = server.metrics().heartbeat_updates.load(Ordering::Relaxed);
        pause.release.notify_one();
        let completed_before_ack = tokio::time::timeout(Duration::from_millis(100), &mut handler)
            .await
            .is_ok();
        let close = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match client.next().await {
                    Some(Ok(TungsteniteMessage::Close(close))) => break Ok(close),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break Err(error.to_string()),
                    None => break Err("stream ended before semantic close".to_string()),
                }
            }
        })
        .await
        .expect("close reaches reader within existing close budget");
        let _ = client.flush().await;
        if !completed_before_ack {
            tokio::time::timeout(Duration::from_secs(5), &mut handler)
                .await
                .expect("peer acknowledgment finishes handler")
                .expect("handler succeeds");
        }
        serve_task.abort();
        let _ = serve_task.await;
        eprintln!(
            "SHUTDOWN_UNREAD_DATA completed_before_ack={completed_before_ack} close={close:?}"
        );
        assert!(
            !completed_before_ack,
            "socket ownership must outlive the peer close acknowledgment"
        );
        let close = close
            .expect("unread inbound frames must not reset the semantic close")
            .expect("coded close");
        assert_eq!(u16::from(close.code), 4000);
        assert_eq!(close.reason, "server_shutdown");
        assert_eq!(
            server.metrics().heartbeat_updates.load(Ordering::Relaxed),
            activity
        );
        assert!(!server.has_active_socket_tasks());
    }

    #[tokio::test]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn late_close_reader_keeps_original_close_request_deadline() {
        let server = test_server().await;
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let mut handler = tokio::spawn(handle_socket(
            server_sink.reunite(server_stream).expect("reunite socket"),
            server.track_socket_task(),
            "127.0.0.1:45569".parse().unwrap(),
            None,
            3,
            "late-shutdown-reader".to_string(),
        ));
        let joined = join_socket_audit_room(&mut client, "late-shutdown-reader", None).await;
        let pause = arm_receive_ownership_pause(joined.player_id);
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
            ))
            .await
            .expect("select held inbound frame");
        tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("reader holds selected frame");
        server.begin_shutdown_drain();
        assert_eq!(server.close_connections_for_shutdown(), 1);
        let close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next().await {
                    Some(Ok(TungsteniteMessage::Close(close))) => break Ok(close),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break Err(error.to_string()),
                    None => break Err("stream ended before writer close".to_string()),
                }
            }
        })
        .await
        .expect("writer sends close while reader is held")
        .expect("writer close reaches the client")
        .expect("coded close");
        assert_eq!(u16::from(close.code), 4000);
        assert_eq!(close.reason, "server_shutdown");
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.client_lifecycle(&joined.player_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer cleanup finishes");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        pause.release.notify_one();
        let settled = tokio::time::timeout(Duration::from_secs(3), &mut handler).await;
        tokio::time::resume();
        let _ = client.flush().await;
        if settled.is_err() {
            tokio::time::timeout(Duration::from_secs(5), &mut handler)
                .await
                .expect("cleanup after withheld acknowledgment")
                .expect("handler succeeds");
        }
        serve_task.abort();
        let _ = serve_task.await;
        settled
            .expect("late reader must use the first close request, not add a fresh four seconds")
            .expect("handler succeeds");
        assert!(!server.has_active_socket_tasks());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_supervisor_panic_closes_registration_and_retains_tracking() {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::SupervisorPanic,
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_reconnected_supervisor_panic_closes_registration_and_retains_tracking()
    {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::SupervisorReconnected,
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_reader_abort_closes_registration_and_retains_tracking() {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::ReaderAbort,
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_writer_abort_closes_registration_and_retains_tracking() {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::WriterAbort,
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_ping_abort_closes_registration_and_retains_tracking() {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::PingAbort,
        )
        .await;
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failure_stats_abort_closes_registration_and_retains_tracking() {
        assert_socket_failure_closes_registration_and_retains_tracking(
            SocketFailureKind::StatsAbort,
        )
        .await;
    }

    /// With per-core runtimes, the children of a connection report through their
    /// runners (#2128), and the supervisor must see the same ends, also from
    /// children that moved to a core.
    #[cfg(all(feature = "core-runtimes", unix))]
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn socket_failures_on_a_core_close_registration_and_retain_tracking() {
        let kinds = [
            SocketFailureKind::SupervisorPanic,
            SocketFailureKind::SupervisorReconnected,
            SocketFailureKind::ReaderAbort,
            SocketFailureKind::WriterAbort,
            SocketFailureKind::PingAbort,
            SocketFailureKind::StatsAbort,
        ];
        let count = kinds.len().try_into().unwrap();
        let min_connections = 3.try_into().unwrap();
        let cores = crate::websocket::CoreThreads::start(count, min_connections);
        let cores = cores.await.expect("a core for each kind");
        let failures = kinds.into_iter().zip(0..).map(|(kind, index)| {
            let core = cores.runtimes().core(index).expect("a core");
            let tasks = cores.handles()[usize::from(index)].metrics();
            check_socket_failure(
                kind,
                |server| server.run_larger_rooms_on(&cores),
                async move |lifecycle| {
                    // The room is too small for a core.
                    lifecycle.home().expect("a home").move_to(core);
                    let children = if matches!(kind, SocketFailureKind::StatsAbort) {
                        4
                    } else {
                        3
                    };
                    let moved = async {
                        while tasks.num_alive_tasks() < children {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    };
                    let moved = tokio::time::timeout(Duration::from_secs(5), moved).await;
                    moved.unwrap_or_else(|_| panic!("{kind:?}: some children did not move"));
                },
            )
        });
        futures_util::future::join_all(failures).await;
        cores.stop().await;
    }

    async fn assert_socket_failure_closes_registration_and_retains_tracking(
        kind: SocketFailureKind,
    ) {
        check_socket_failure(kind, |_| {}, async |_| {}).await;
    }

    /// `prepare` runs before the first connection, and `before_failure` when the
    /// connection that will fail is in its room.
    async fn check_socket_failure(
        kind: SocketFailureKind,
        prepare: impl FnOnce(&EnhancedGameServer),
        before_failure: impl AsyncFnOnce(&crate::server::ClientLifecycle),
    ) {
        // Unique, also when several tests run in one process.
        let thread = std::thread::current().id();
        let request_id = format!("socket-failure-audit-{kind:?}-{thread:?}");
        let injection = Arc::new(SocketFailureInjection {
            kind,
            player_id: std::sync::Mutex::new(None),
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        SOCKET_FAILURE_INJECTIONS.insert(request_id.clone(), Arc::clone(&injection));
        let mut config = ServerConfig::default();
        if matches!(kind, SocketFailureKind::PingAbort) {
            config.websocket_config.server_ping_interval_secs = 1;
        }
        if matches!(kind, SocketFailureKind::StatsAbort) {
            config.websocket_config.delivery_stats_interval_secs = 1;
        }
        let server = test_server_with_config(config).await;
        prepare(&server);
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let socket = server_sink.reunite(server_stream).expect("reunite socket");
        let handler = tokio::spawn(handle_socket(
            socket,
            server.track_socket_task(),
            "127.0.0.1:45556".parse().unwrap(),
            None,
            3,
            request_id,
        ));
        tokio::time::timeout(Duration::from_secs(5), injection.reached.notified())
            .await
            .expect("supervisor reached failure boundary");
        let transient_id = injection
            .player_id
            .lock()
            .unwrap()
            .expect("transient identity");
        let physical_lifecycle = server
            .client_lifecycle(&transient_id)
            .expect("physical lifecycle");
        #[cfg(all(feature = "core-runtimes", unix))]
        assert_eq!(
            physical_lifecycle.home().is_some(),
            server.core_runtimes().is_some(),
            "a connection has a home exactly when the server has core runtimes"
        );
        let player_id = if matches!(kind, SocketFailureKind::SupervisorReconnected) {
            let UpgradedSocketPair {
                server_sink,
                _server_stream: server_stream,
                client: mut original_client,
                serve_task: original_serve_task,
            } = UpgradedSocketPair::connect().await;
            let original_handler = tokio::spawn(handle_socket(
                server_sink.reunite(server_stream).expect("original socket"),
                server.track_socket_task(),
                "127.0.0.1:45559".parse().unwrap(),
                None,
                3,
                "original-before-supervisor-failure".to_string(),
            ));
            let original =
                join_socket_audit_room(&mut original_client, "socket-failure-audit", None).await;
            drop(original_client);
            tokio::time::timeout(Duration::from_secs(5), original_handler)
                .await
                .expect("original unregister deadline")
                .expect("original caller");
            original_serve_task.abort();
            let _ = original_serve_task.await;
            client
                .send(TungsteniteMessage::Text(
                    serde_json::to_string(&ClientMessage::Reconnect {
                        player_id: original.player_id,
                        room_id: original.room_id,
                        auth_token: original.reconnection_token.expect("original token"),
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .expect("reconnect before supervisor failure");
            let restored_id = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame = client
                        .next()
                        .await
                        .expect("reconnect stream")
                        .expect("reconnect frame");
                    if let TungsteniteMessage::Text(text) = frame {
                        if let ServerMessage::Reconnected(reconnected) =
                            serde_json::from_str(&text).unwrap()
                        {
                            break reconnected.player_id;
                        }
                    }
                }
            })
            .await
            .expect("reconnect baseline deadline");
            assert_eq!(restored_id, original.player_id);
            assert!(server.client_lifecycle(&transient_id).is_none());
            assert!(Arc::ptr_eq(
                &physical_lifecycle,
                &server
                    .client_lifecycle(&restored_id)
                    .expect("restored lifecycle")
            ));
            restored_id
        } else {
            join_socket_audit_room(&mut client, "socket-failure-audit", None)
                .await
                .player_id
        };
        before_failure(&physical_lifecycle).await;
        #[cfg(signal_fish_repository_tests)]
        let lifecycle_guard = if matches!(
            kind,
            SocketFailureKind::ReaderAbort | SocketFailureKind::WriterAbort
        ) {
            Some(physical_lifecycle.lock().await)
        } else {
            None
        };
        #[cfg(signal_fish_repository_tests)]
        let cleanup_attempts = physical_lifecycle.lock_attempt_count_for_test();
        #[cfg(signal_fish_repository_tests)]
        let held_reader = if matches!(
            kind,
            SocketFailureKind::SupervisorPanic | SocketFailureKind::WriterAbort
        ) {
            let pause = arm_receive_ownership_pause(player_id);
            client
                .send(TungsteniteMessage::Text(
                    serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
                ))
                .await
                .expect("hold reader during supervisor cleanup");
            tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
                .await
                .expect("reader holds a frame");
            Some(pause)
        } else {
            None
        };
        injection.release.notify_one();
        // Regression #826: a failed socket half cannot request its own close.
        // Hold the lifecycle until the surviving half has stopped live work.
        #[cfg(signal_fish_repository_tests)]
        if let Some(guard) = lifecycle_guard {
            tokio::time::timeout(
                Duration::from_secs(5),
                physical_lifecycle.wait_for_lock_attempt_after_for_test(cleanup_attempts),
            )
            .await
            .expect("supervisor starts ordered cleanup");
            if let Some(pause) = &held_reader {
                pause.release.notify_one();
                tokio::time::timeout(Duration::from_secs(5), pause.finished.notified())
                    .await
                    .expect("writer abort must release the selected Ping before cleanup");
            } else {
                let close = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let frame = client
                            .next()
                            .await
                            .expect("close stream")
                            .expect("close frame");
                        if let TungsteniteMessage::Close(close) = frame {
                            break close.expect("coded close");
                        }
                    }
                })
                .await
                .expect("reader abort must send Close before cleanup");
                assert_eq!(
                    u16::from(close.code),
                    CloseReason::Unregistered.websocket_close_code()
                );
            }
            assert!(server.client_lifecycle(&player_id).is_some());
            assert!(server.has_active_socket_tasks());
            drop(guard);
        }
        #[cfg(signal_fish_repository_tests)]
        if let Some(pause) =
            held_reader.filter(|_| matches!(kind, SocketFailureKind::SupervisorPanic))
        {
            tokio::time::timeout(Duration::from_secs(5), async {
                while server.client_lifecycle(&player_id).is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("panic cleanup removed registration");
            let tracked_while_reader_held = server.has_active_socket_tasks();
            let supervisor_waits_for_reader = !handler.is_finished();
            pause.release.notify_one();
            assert!(
                tracked_while_reader_held,
                "tracking must outlive registration until the held reader ends"
            );
            assert!(
                supervisor_waits_for_reader,
                "supervisor must join the held reader before returning"
            );
        }
        // The client never answers the Close, so the server waits 4 s for it.
        tokio::time::timeout(Duration::from_secs(8), handler)
            .await
            .unwrap_or_else(|_| panic!("{kind:?}: failure cleanup deadline"))
            .expect("caller completed");
        let registered = server.client_lifecycle(&player_id).is_some();
        let tracked = server.has_active_socket_tasks();
        // Settle the pre-repair zombie before asserting so the red test
        // leaves no live socket tasks behind.
        if registered {
            server.unregister_client(&player_id).await;
        }
        let _ = client.close(None).await;
        serve_task.abort();
        let _ = serve_task.await;
        assert!(
            !registered,
            "{kind:?}: failed socket must unregister before its supervisor returns"
        );
        assert!(
            !tracked,
            "{kind:?}: all socket halves must finish before tracking ends"
        );
    }

    #[cfg(signal_fish_repository_tests)]
    async fn assert_pending_admission_terminal_close(fail: bool, draining: bool) {
        let server = test_server().await;
        let addr = if fail {
            "127.0.0.1:45561"
        } else {
            "127.0.0.1:45560"
        }
        .parse()
        .unwrap();
        let (reached, release) = if fail {
            server.fail_admission_for_test(addr)
        } else {
            server.pause_admission_for_test(addr)
        };
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let socket = server_sink.reunite(server_stream).expect("reunite socket");
        let mut handler = tokio::spawn(handle_socket(
            socket,
            server.track_socket_task(),
            addr,
            None,
            3,
            "pending-admission-shutdown-audit".to_string(),
        ));
        let exchange = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(Duration::from_secs(5), reached.notified())
                .await
                .expect("admission callback is pending");
            assert_eq!(
                server.metrics().active_connections.load(Ordering::Relaxed),
                1
            );
            assert!(server.has_active_socket_tasks());
            if fail {
                if draining {
                    // The fault lands during the drain grace window, before
                    // close fanout. Global shutdown still wins the close code.
                    server.begin_shutdown_drain();
                }
                release.notify_one();
            } else {
                server.begin_shutdown_drain();
                assert_eq!(server.close_connections_for_shutdown(), 1);
            }
            let close = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match client
                        .next()
                        .await
                        .expect("shutdown stream")
                        .expect("shutdown frame")
                    {
                        TungsteniteMessage::Close(Some(close)) => break close,
                        TungsteniteMessage::Close(None) => {
                            panic!("shutdown close must carry a code")
                        }
                        _ => continue,
                    }
                }
            })
            .await
            .expect("pending admission must receive its terminal close");
            assert_eq!(
                u16::from(close.code),
                if fail && !draining { 1011 } else { 4000 }
            );
            assert_eq!(
                close.reason,
                if fail && !draining {
                    "admission_failed"
                } else {
                    "server_shutdown"
                }
            );
            let _ = tokio::time::timeout(Duration::from_secs(5), client.flush()).await;
            tokio::time::timeout(Duration::from_secs(5), &mut handler)
                .await
                .expect("pending admission handler finishes")
                .expect("pending admission caller completes");
            assert_eq!(
                server.metrics().active_connections.load(Ordering::Relaxed),
                0
            );
            assert!(!server.has_active_socket_tasks());
            assert_eq!(
                server
                    .wait_for_shutdown_connections(Duration::from_secs(1))
                    .await,
                0
            );
        })
        .catch_unwind()
        .await;
        // Shutdown succeeds without opening the callback gate. The failure
        // cell opens it to inject the panic. Cleanup releases either gate.
        release.notify_one();
        if !handler.is_finished() {
            handler.abort();
            let _ = handler.await;
        }
        drop(client);
        server.begin_shutdown_drain();
        server.close_connections_for_shutdown();
        let _ = server
            .wait_for_shutdown_connections(Duration::from_secs(5))
            .await;
        serve_task.abort();
        let _ = serve_task.await;
        if let Err(panic) = exchange {
            std::panic::resume_unwind(panic);
        }
    }

    // Regression #839: a pending callback cannot delay the shutdown close.
    #[tokio::test]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn shutdown_during_pending_admission_writes_4000_and_finishes_tracking() {
        assert_pending_admission_terminal_close(false, false).await;
    }

    // Callback failure reaches the client without rethrowing a production panic.
    #[tokio::test]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn admission_callback_panic_writes_1011_and_finishes_tracking() {
        for draining in [false, true] {
            assert_pending_admission_terminal_close(true, draining).await;
        }
    }

    // Regression #839: registration cleanup also covers pre-reader unwinds.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn early_socket_supervisor_panic_unregisters_before_children_start() {
        let request_id = "early-supervisor-audit".to_string();
        let injection = Arc::new(SocketFailureInjection {
            kind: SocketFailureKind::SupervisorBeforeTasks,
            player_id: std::sync::Mutex::new(None),
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        SOCKET_FAILURE_INJECTIONS.insert(request_id.clone(), Arc::clone(&injection));
        let server = test_server().await;
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let socket = server_sink.reunite(server_stream).expect("reunite socket");
        let handler = tokio::spawn(handle_socket(
            socket,
            server.track_socket_task(),
            "127.0.0.1:45557".parse().unwrap(),
            None,
            2,
            request_id,
        ));
        tokio::time::timeout(Duration::from_secs(5), injection.reached.notified())
            .await
            .expect("early failure boundary");
        let player_id = injection
            .player_id
            .lock()
            .unwrap()
            .expect("registered identity");
        assert!(server.client_lifecycle(&player_id).is_some());
        assert!(server.has_active_socket_tasks());
        injection.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), handler)
            .await
            .expect("early unwind cleanup deadline")
            .expect("caller completed");
        assert!(server.client_lifecycle(&player_id).is_none());
        assert!(!server.has_active_socket_tasks());
        assert_eq!(
            server.metrics().active_connections.load(Ordering::Relaxed),
            0
        );
        drop(client);
        serve_task.abort();
        let _ = serve_task.await;
    }

    // Runtime destruction cannot execute asynchronous teardown. This
    // characterization pins why embedders must drain or discard the instance.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn runtime_loss_leaves_retained_server_state_unusable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("first runtime");
        let (server, player_id, client, handler, serve_task) = runtime.block_on(async {
            let server = test_server().await;
            let UpgradedSocketPair {
                server_sink,
                _server_stream: server_stream,
                mut client,
                serve_task,
            } = UpgradedSocketPair::connect().await;
            let socket = server_sink.reunite(server_stream).expect("reunite socket");
            let handler = tokio::spawn(handle_socket(
                socket,
                server.track_socket_task(),
                "127.0.0.1:45558".parse().unwrap(),
                None,
                2,
                "runtime-loss-audit".to_string(),
            ));
            let player_id = join_socket_audit_room(
                &mut client,
                "runtime-loss-audit",
                Some("RLOSS1".to_string()),
            )
            .await
            .player_id;
            assert!(server.has_active_socket_tasks());
            (server, player_id, client, handler, serve_task)
        });
        drop(runtime);
        assert!(
            handler.is_finished(),
            "runtime destruction terminates the caller"
        );
        assert!(
            serve_task.is_finished(),
            "runtime destruction terminates the listener"
        );
        assert!(
            !server.has_active_socket_tasks(),
            "no socket task survives runtime loss"
        );
        let replacement_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("inspection runtime");
        replacement_runtime.block_on(async {
            assert!(
                server.client_lifecycle(&player_id).is_some(),
                "registration outlives the lost runtime"
            );
            let room = server
                .database()
                .get_room("runtime-loss-audit", "RLOSS1")
                .await
                .unwrap()
                .expect("retained room");
            assert!(
                room.players.contains_key(&player_id),
                "room membership also outlives runtime loss"
            );
            assert_eq!(
                server.metrics().active_connections.load(Ordering::Relaxed),
                1
            );
        });
        // Discard all stale state. This test does not endorse reconnecting it
        // under the inspection runtime.
        drop(client);
        drop(server);
        drop(replacement_runtime);
    }

    fn ledger_data(seq: u64) -> crate::coordination::outbound_queue::OutboundData {
        class_ledger_data(seq, crate::protocol::DeliveryClass::Reliable, None)
    }

    fn class_ledger_data(
        seq: u64,
        class: crate::protocol::DeliveryClass,
        key: Option<u32>,
    ) -> crate::coordination::outbound_queue::OutboundData {
        let from_player = PlayerId::from_u128(9);
        let room_id = crate::protocol::RoomId::from_u128(11);
        crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player,
                data: serde_json::json!({ "n": seq }),
                seq: Some(seq),
                epoch: Some(1),
                class: Some(class),
                key,
                sender_index: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                class,
                key,
                from_player,
                room_id,
                epoch: 1,
                seq,
            },
        )
    }

    /// Issue #274: a graceful teardown must never write the queue that sits
    /// behind a socket write which was abandoned in flight.
    ///
    /// The live write loop runs inside the close `select!`, so a close request
    /// cancels it wherever it is — including while a socket write owns one
    /// queued payload. That payload's wire position is then unknown, and the
    /// close flush used to keep writing everything queued behind it. The
    /// recipient then observes a delivered sequence that skips a sequence no
    /// `DeliveryReport` ever described: the unexplained mid-stream hole issue
    /// #274 recorded (`expected 90, got 91`).
    ///
    /// Both halves run against a real upgraded socket, so the oracle is the
    /// bytes the client actually received.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn close_flush_never_writes_the_queue_behind_an_abandoned_write() {
        const QUEUED: u64 = 3;
        for reason in [
            None,
            Some(CloseReason::Shutdown),
            Some(CloseReason::AuthTimeout),
            Some(CloseReason::SlowConsumer),
            Some(CloseReason::ActivityTimeout),
            Some(CloseReason::IdleTimeout),
            Some(CloseReason::RoomInactive),
            Some(CloseReason::InboundRateLimited),
            Some(CloseReason::OutboundMessageTooLarge),
            Some(CloseReason::Kicked),
            Some(CloseReason::Unregistered),
        ] {
            for (abandoned_in_flight, mut expected_written, context) in [
                (false, vec![1, 2, 3], "healthy teardown flushes its queue"),
                (
                    true,
                    Vec::new(),
                    "teardown after an abandoned in-flight write writes nothing behind it",
                ),
            ] {
                let discard_by_policy = matches!(
                    reason,
                    Some(CloseReason::SlowConsumer | CloseReason::OutboundMessageTooLarge)
                );
                if discard_by_policy {
                    expected_written.clear();
                }
                let server = test_server().await;
                let player_id = PlayerId::from_u128(9);
                let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
                tx.set_protocol_version(3);
                for seq in 1..=QUEUED + u64::from(abandoned_in_flight) {
                    tx.try_enqueue_data(ledger_data(seq))
                        .unwrap_or_else(|_| panic!("{context}: queue seq {seq}"));
                }

                let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
                let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
                if abandoned_in_flight {
                    // Cancel the selected first payload before the sink accepts it.
                    // The queue now starts at seq 2, which cannot legally reach the
                    // client without seq 1 or an exact omission report.
                    let selected = rx.try_recv().expect("select seq 1 for its socket write");
                    assert_eq!(selected.metadata.expect("stamped payload").seq, 1);
                    drop(selected);
                    let accounting = crate::websocket::sending::SendAccounting::new(
                        &rx,
                        &server,
                        &probe_state,
                        player_id,
                        Some(crate::protocol::DeliveryClass::Reliable),
                    );
                    drop(accounting);
                }

                let mut pair = UpgradedSocketPair::connect().await;
                let mut batcher = MessageBatcher::new(1, 1);
                finalize_closed_connection(
                    &mut pair.server_sink,
                    &mut rx,
                    &mut batcher,
                    reason,
                    &player_id,
                    &server,
                    &close_signal,
                    &probe_state,
                    Duration::from_secs(5),
                )
                .await;

                let written = pair.drain_written_game_data().await;
                assert_eq!(
                    written, expected_written,
                    "{context}: close reason {reason:?} must preserve the stream prefix"
                );
                let expected_dropped = if abandoned_in_flight || discard_by_policy {
                    QUEUED
                } else {
                    0
                } + u64::from(abandoned_in_flight);
                assert_eq!(
                    server
                        .metrics()
                        .websocket_messages_dropped
                        .load(Ordering::Relaxed),
                    expected_dropped,
                    "{context}: abandoned payloads must be counted, never lost silently"
                );
                pair.shutdown().await;
            }
        }
    }

    /// The timer path must enforce the same write budget as queued reports.
    /// A real non-reading peer holds bytes in the sink; virtual time makes the
    /// expiry deterministic and avoids waiting for an unrelated heartbeat.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn idle_omission_report_write_expires_on_a_stalled_socket() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        assert!(rx.record_unsupported_format(ledger_data(1).metadata.expect("stamped fixture")));
        let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
            CLIENT_CLAMPED_RECV_BUFFER_BYTES,
        ))
        .await;
        pair.stall_server_sink().await;
        tokio::time::pause();
        let budget = Duration::from_millis(20);
        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        {
            let write = write_idle_unsupported_report(
                &mut pair.server_sink,
                &rx,
                &player_id,
                &server,
                &close_signal,
                budget,
            );
            tokio::pin!(write);
            assert!(futures_util::poll!(write.as_mut()).is_pending());
            tokio::time::advance(budget).await;
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_millis(2), write).await,
                    Ok(Err(QueueWriteError::SojournExpired))
                ),
                "an idle report must stop at its deadline once the timer driver runs"
            );
        }
        assert_eq!(
            close_signal.requested_reason(),
            Some(CloseReason::SlowConsumer)
        );
        assert!(
            rx.pending_unsupported_report().is_some(),
            "an incomplete write must preserve exact omission evidence"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1
        );
        pair.shutdown().await;
    }

    /// Cancellation may leave the report inside SplitSink even though its
    /// ledger commit did not run. Teardown must not enqueue a second copy.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn canceled_idle_report_is_not_replayed_when_the_peer_recovers() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        assert!(rx.record_unsupported_format(ledger_data(1).metadata.expect("stamped fixture")));
        let expected_report = rx
            .pending_unsupported_report()
            .expect("exact pending report");
        tx.try_enqueue_data(ledger_data(2))
            .expect("queue successor behind report");
        let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
            CLIENT_CLAMPED_RECV_BUFFER_BYTES,
        ))
        .await;
        // This raw frame is transport pressure, not a valid game-data frame.
        // The oracle below covers exact report bytes and terminal ordering.
        let pressure_frames = pair.stall_server_sink().await;
        tokio::time::pause();
        let budget = Duration::from_millis(20);
        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        {
            let write = write_idle_unsupported_report(
                &mut pair.server_sink,
                &rx,
                &player_id,
                &server,
                &close_signal,
                budget,
            );
            tokio::pin!(write);
            assert!(futures_util::poll!(write.as_mut()).is_pending());
            tokio::time::advance(budget).await;
            assert!(matches!(
                tokio::time::timeout(Duration::from_millis(2), write).await,
                Ok(Err(QueueWriteError::SojournExpired))
            ));
        }
        assert!(
            rx.pending_unsupported_report().is_some(),
            "unconfirmed evidence must remain available"
        );
        tokio::time::resume();
        let UpgradedSocketPair {
            mut server_sink,
            mut client,
            serve_task,
            ..
        } = pair;
        let drain = tokio::spawn(async move {
            let mut reports = Vec::new();
            let mut binary_frames = 0;
            while let Some(frame) = client.next().await {
                match frame.expect("client stream stays decodable") {
                    TungsteniteMessage::Text(text) => {
                        match serde_json::from_str::<ServerMessage>(&text)
                            .expect("server frame decodes")
                        {
                            ServerMessage::DeliveryReport(report) => reports.push(*report),
                            ServerMessage::Error { .. } => {}
                            other => panic!(
                                "later gameplay must not pass the canceled report: {other:?}"
                            ),
                        }
                    }
                    TungsteniteMessage::Binary(bytes) => {
                        assert_eq!(bytes.len(), 8 << 20);
                        assert!(bytes.iter().all(|byte| *byte == 0));
                        binary_frames += 1;
                    }
                    TungsteniteMessage::Close(Some(close)) => {
                        assert_eq!(u16::from(close.code), 4002);
                        assert_eq!(binary_frames, pressure_frames);
                        return reports;
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
            panic!("server must send a coded close");
        });
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::SlowConsumer),
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            budget,
        )
        .await;
        let reports = tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("recovering peer drains close")
            .expect("client task succeeds");
        serve_task.abort();
        let _ = serve_task.await;
        assert!(rx.report_write_is_ambiguous());
        assert!(
            rx.pending_unsupported_report().is_some(),
            "teardown must preserve unconfirmed evidence without retrying it"
        );
        assert_eq!(
            reports,
            vec![expected_report],
            "the sink-retained report must reach the peer exactly once with unchanged attribution"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn idle_omission_report_commits_only_the_written_ranges() {
        for budget in [Duration::from_secs(5), Duration::ZERO] {
            let server = test_server().await;
            let player_id = PlayerId::from_u128(9);
            let (tx, rx) = crate::coordination::outbound_queue::channel(16, 16);
            tx.set_protocol_version(3);
            let (close_signal, _listener) = ConnectionCloseSignal::channel();
            let mut pair = UpgradedSocketPair::connect().await;
            assert!(!write_idle_unsupported_report(
                &mut pair.server_sink,
                &rx,
                &player_id,
                &server,
                &close_signal,
                budget,
            )
            .await
            .expect("an empty report needs no write"));
            for seq in 1..=2 {
                assert!(rx.record_unsupported_format(
                    ledger_data(seq).metadata.expect("stamped fixture")
                ));
            }
            assert!(write_idle_unsupported_report(
                &mut pair.server_sink,
                &rx,
                &player_id,
                &server,
                &close_signal,
                budget,
            )
            .await
            .expect("a healthy recipient accepts its pending report"));
            assert!(rx.pending_unsupported_report().is_none());
            assert_eq!(close_signal.requested_reason(), None);
            let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                .await
                .expect("report must reach client")
                .expect("open socket")
                .expect("valid frame");
            let TungsteniteMessage::Text(text) = frame else {
                panic!("expected report text, got {frame:?}");
            };
            let ServerMessage::DeliveryReport(report) =
                serde_json::from_str(&text).expect("valid report")
            else {
                panic!("expected report, got {text}");
            };
            assert_eq!(report.gaps.len(), 1);
            assert_eq!((report.gaps[0].from_seq, report.gaps[0].to_seq), (1, 2));
            assert_eq!(report.per_class.reliable.unsupported_format, 2);
            pair.shutdown().await;
        }
    }

    /// Every application frame that reaches the wire charges its exact
    /// payload length to the server-wide egress counter: the recipient-side
    /// twin of the sender-side relay-bytes admission counter, and the
    /// capacity runner's egress sample. The oracle is the bytes the client
    /// actually received on a real upgraded socket — not the frames the
    /// server materialized.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn every_written_application_frame_charges_its_exact_egress_bytes() {
        const QUEUED: u64 = 3;
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        for seq in 1..=QUEUED {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }

        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            None,
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        // Sum every application payload byte the client observed, so the
        // counter must equal the wire, not the queue.
        let mut observed = 0u64;
        let mut observed_frames = 0u64;
        while let Some(frame) = pair.client.next().await {
            match frame.expect("client frame") {
                TungsteniteMessage::Text(text) => {
                    observed += text.len() as u64;
                    observed_frames += 1;
                }
                TungsteniteMessage::Binary(bytes) => {
                    observed += bytes.len() as u64;
                    observed_frames += 1;
                }
                TungsteniteMessage::Close(_) => break,
                _ => {}
            }
        }
        assert_eq!(
            observed_frames, QUEUED,
            "the drain must observe every queued data frame"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_egress_bytes_total
                .load(Ordering::Relaxed),
            observed,
            "egress bytes must equal the application payload bytes the client received"
        );
        assert!(observed > 0, "the fixture must carry non-empty payloads");
        pair.shutdown().await;
    }

    /// Issue #832: run the complete spawned handle_socket writer through the
    /// v3 route. The test gate holds it between selections, so every selection
    /// sees one fresh priority control while reliable data remains queued.
    #[tokio::test(start_paused = true)]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn test_live_writer_priority_controls_expire_reliable_unbatched() {
        run_live_writer_priority_control_history(false).await;
    }

    #[tokio::test(start_paused = true)]
    #[cfg(signal_fish_repository_tests)]
    #[cfg_attr(miri, ignore)]
    async fn test_live_writer_priority_controls_expire_reliable_batched() {
        run_live_writer_priority_control_history(true).await;
    }

    #[cfg(signal_fish_repository_tests)]
    async fn run_live_writer_priority_control_history(batching_enabled: bool) {
        tokio::time::resume();
        let mut config = ServerConfig::default();
        config.websocket_config.enable_batching = batching_enabled;
        config.websocket_config.batch_size = 4;
        config.websocket_config.batch_interval_ms = 1;
        config.websocket_config.max_sojourn_ms = 5_000;
        config.websocket_config.server_ping_interval_secs = 0;
        config.websocket_config.idle_timeout_secs = 0;
        config.websocket_config.auth_timeout_secs = 60;
        config.websocket_config.control_queue_capacity = 2;
        config.websocket_config.send_queue_capacity = 4;
        let server = test_server_with_config(config).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind live writer listener");
        let addr = listener.local_addr().expect("live writer address");
        let app = super::super::routes::create_standalone_router("http://localhost:3000")
            .with_state(Arc::clone(&server));
        let serve_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve live writer test");
        });
        let (mut client, _) = tokio::time::timeout(
            Duration::from_secs(10),
            connect_async(format!("ws://{addr}/v3/ws")),
        )
        .await
        .expect("live writer connect deadline")
        .expect("live writer connect");
        let auth = ClientMessage::Authenticate {
            app_id: "public".into(),
            connect_token: None,
            sdk_version: None,
            platform: None,
            game_data_format: None,
            protocol_version: Some(3),
            supported_transports: None,
            supported_topologies: None,
            requested_capabilities: None,
            game_data_codecs: None,
        };
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&auth).expect("serialize auth").into(),
            ))
            .await
            .expect("authenticate live writer");
        let handshake_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frame = tokio::time::timeout_at(handshake_deadline, client.next())
                .await
                .expect("v3 auth response deadline")
                .expect("v3 auth stream open")
                .expect("v3 auth frame decodes");
            if let TungsteniteMessage::Text(text) = frame {
                if matches!(
                    serde_json::from_str::<ServerMessage>(&text).expect("v3 auth JSON"),
                    ServerMessage::ProtocolInfo(_)
                ) {
                    break;
                }
            }
        }
        let join = ClientMessage::JoinRoom {
            game_name: "writer-starvation".into(),
            room_code: None,
            player_name: "recipient".into(),
            max_players: Some(2),
            supports_authority: Some(true),
            relay_transport: None,
            password: None,
            join_only: None,
        };
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&join).expect("serialize join").into(),
            ))
            .await
            .expect("join live writer room");
        let join_deadline = Instant::now() + Duration::from_secs(10);
        let (player_id, room_id) = loop {
            let frame = tokio::time::timeout_at(join_deadline, client.next())
                .await
                .expect("live writer join deadline")
                .expect("join stream open")
                .expect("join frame decodes");
            if let TungsteniteMessage::Text(text) = frame {
                if let ServerMessage::RoomJoined(payload) =
                    serde_json::from_str::<ServerMessage>(&text).expect("join JSON")
                {
                    break (payload.player_id, payload.room_id);
                }
            }
        };
        assert!(
            server.client_supports_v3(&player_id),
            "true v3 writer is negotiated"
        );
        let registration = arm_writer_selection_pause(player_id);
        let pause = &registration.pause;
        server
            .send_error_to_player(&player_id, "writer bootstrap".into(), None)
            .await
            .expect("wake writer with bootstrap control");
        tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
            .await
            .expect("live writer reaches selection gate");
        let queue = pause
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .expect("armed gate exposes real registered queue")
            .clone();
        // A pending join advisory can reach the gate before the bootstrap.
        // Drain each finite bootstrap selection under the gate first. Queue
        // depth zero proves all bootstrap writes completed before data admission.
        for _ in 0..8 {
            if queue.depth_and_oldest().0 == 0 {
                break;
            }
            pause.release.notify_one();
            tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                .await
                .expect("bootstrap writer selection completes");
        }
        assert_eq!(
            queue.depth_and_oldest().0,
            0,
            "bootstrap queue is fully drained"
        );
        let bootstrap_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frame = tokio::time::timeout_at(bootstrap_deadline, client.next())
                .await
                .expect("bootstrap frame deadline")
                .expect("bootstrap stream open")
                .expect("bootstrap frame decodes");
            if let TungsteniteMessage::Text(text) = frame {
                if matches!(serde_json::from_str::<ServerMessage>(&text)
                    .expect("bootstrap JSON"), ServerMessage::Error { message, .. }
                    if message == "writer bootstrap")
                {
                    break;
                }
            }
        }
        tokio::time::pause();
        let reliable = crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player: player_id,
                data: serde_json::json!({"n": 1}),
                seq: Some(1),
                epoch: Some(1),
                class: Some(crate::protocol::DeliveryClass::Reliable),
                key: None,
                sender_index: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                from_player: player_id,
                room_id,
                epoch: 1,
                seq: 1,
                class: crate::protocol::DeliveryClass::Reliable,
                key: None,
            },
        );
        queue
            .try_enqueue_data(reliable)
            .expect("reliable enters the actual writer queue");
        for round in 0..2 {
            tokio::time::advance(Duration::from_secs(2)).await;
            queue
                .try_enqueue_control(Arc::new(ServerMessage::Error {
                    message: format!("live fresh control {round}"),
                    error_code: None,
                }))
                .expect("one fresh priority control has capacity");
            assert_eq!(
                queue.depth_and_oldest().0,
                2,
                "exactly one resident reliable and one fresh control before selection"
            );
            pause.release.notify_one();
            // Reactor waits use real time. This keeps the queue ages set above
            // without auto-advancing unrelated I/O deadlines.
            tokio::time::resume();
            tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
                .await
                .expect("true writer completes the fresh control selection");
            let frame = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("live control frame deadline")
                .expect("live control stream open")
                .expect("live control frame decodes");
            let TungsteniteMessage::Text(text) = frame else {
                panic!("expected live control text");
            };
            assert!(
                matches!(serde_json::from_str::<ServerMessage>(&text).expect("control JSON"),
                ServerMessage::Error { message, .. } if message == format!("live fresh control {round}")),
                "true writer keeps fresh controls first before reliable age expires"
            );
            assert_eq!(
                queue.depth_and_oldest().0,
                1,
                "reliable remains resident after control"
            );
            tokio::time::pause();
        }
        queue
            .try_enqueue_control(Arc::new(ServerMessage::Error {
                message: "live fresh control 2".into(),
                error_code: None,
            }))
            .expect("third bounded priority control enters before deadline");
        assert_eq!(queue.depth_and_oldest().0, 2);
        // Keep the selection gate held: only the independently wired outer
        // watcher can terminate the real writer at this boundary.
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        let drain_deadline = Instant::now() + Duration::from_secs(10);
        let (mut leaked_data, mut late_control, mut close_code) = (0, false, None);
        while let Some(frame) = tokio::time::timeout_at(drain_deadline, client.next())
            .await
            .expect("live writer must close at reliable deadline")
        {
            match frame.expect("live close stream remains decodable") {
                TungsteniteMessage::Text(text) => {
                    match serde_json::from_str::<ServerMessage>(&text).expect("live close JSON") {
                        ServerMessage::GameData { .. } => leaked_data += 1,
                        ServerMessage::Error { message, .. }
                            if message == "live fresh control 2" =>
                        {
                            late_control = true
                        }
                        _ => {}
                    }
                }
                TungsteniteMessage::Close(close) => {
                    close_code = Some(close.expect("live semantic close").code);
                    break;
                }
                _ => {}
            }
        }
        drop(registration);
        drop(queue);
        let _drain = server.begin_shutdown_drain();
        server.close_connections_for_shutdown();
        let remaining = server
            .wait_for_shutdown_connections(
                crate::websocket::registered_connection_shutdown_settle_timeout(),
            )
            .await;
        serve_task.abort();
        let _ = serve_task.await;
        assert_eq!(remaining, 0, "live handler finishes before dropping server");
        assert_eq!(
            close_code,
            Some(4002.into()),
            "batching={batching_enabled}: live writer closes slow consumer"
        );
        assert_eq!(leaked_data, 0, "expired reliable never reaches client");
        assert!(
            !late_control,
            "fresh priority control cannot survive expired resident reliable"
        );
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .abandoned,
            1,
            "true writer abandons reliable exactly once"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1,
            "true writer records one slow-consumer close"
        );
    }

    /// Issue #832: exercise the production receive and write functions over
    /// TCP with one fresh priority control before each selection. This covers
    /// both queue receive modes, but does not run handle_socket's outer select.
    /// The clock is paused only to age the resident data. Real socket I/O uses
    /// the running clock so reactor readiness cannot advance virtual deadlines.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn test_priority_controls_cannot_hide_reliable_socket_deadline_unbatched() {
        run_priority_control_socket_case(
            Some(crate::protocol::DeliveryClass::Reliable),
            0,
            true,
            false,
            Duration::from_secs(5),
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn test_priority_controls_cannot_hide_reliable_socket_deadline_batched() {
        run_priority_control_socket_case(
            Some(crate::protocol::DeliveryClass::Reliable),
            0,
            true,
            true,
            Duration::from_secs(5),
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn test_priority_control_socket_deadline_positive_controls() {
        for (class, age_ms) in [
            (Some(crate::protocol::DeliveryClass::Reliable), 1),
            (Some(crate::protocol::DeliveryClass::Latest), 10_000),
            (Some(crate::protocol::DeliveryClass::Volatile), 10_000),
            (None, 10_000),
        ] {
            for batching_enabled in [false, true] {
                run_priority_control_socket_case(
                    class,
                    age_ms,
                    false,
                    batching_enabled,
                    Duration::from_secs(5),
                )
                .await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn test_priority_control_socket_disabled_deadline_keeps_reliable_data() {
        for batching_enabled in [false, true] {
            run_priority_control_socket_case(
                Some(crate::protocol::DeliveryClass::Reliable),
                10_000,
                false,
                batching_enabled,
                Duration::ZERO,
            )
            .await;
        }
    }

    async fn run_priority_control_socket_case(
        data_class: Option<crate::protocol::DeliveryClass>,
        age_ms: u64,
        expect_expiry: bool,
        batching_enabled: bool,
        max_sojourn: Duration,
    ) {
        {
            tokio::time::resume();
            let server = test_server().await;
            let mut pair = UpgradedSocketPair::connect().await;
            let (tx, mut rx) = crate::coordination::outbound_queue::channel(4, 1);
            tx.set_protocol_version(3);
            let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            let player_id = PlayerId::from_u128(9);
            let mut batcher = MessageBatcher::new(4, 1);
            tokio::time::pause();
            if let Some(class) = data_class {
                tx.try_enqueue_data(class_ledger_data(
                    1,
                    class,
                    (class == crate::protocol::DeliveryClass::Latest).then_some(7),
                ))
                .expect("queue the resident data frame");
            }
            tokio::time::advance(Duration::from_millis(age_ms)).await;
            tokio::time::resume();

            let mut controls_written = 0;
            let mut write_error = None;
            for round in 0..3 {
                if expect_expiry {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(2)).await;
                    tokio::time::resume();
                }
                // Capacity is one and every round adds exactly one control.
                // Refill before selection rather than after a client ACK:
                // an ACK would let the writer drain data before the refill.
                tx.try_enqueue_control(Arc::new(ServerMessage::Error {
                    message: format!("fresh control {round}"),
                    error_code: None,
                }))
                .expect("bounded control lane has one free slot");
                let selected = if batching_enabled {
                    rx.recv_batched(4, Duration::from_millis(1)).await
                } else {
                    rx.recv().await
                }
                .expect("receive succeeds")
                .expect("control is ready");
                assert!(selected.is_control(), "fresh control retains priority");
                let result = send_queued(
                    &mut pair.server_sink,
                    selected,
                    None,
                    &rx,
                    &player_id,
                    &server,
                    &close_signal,
                    &probe_state,
                    max_sojourn,
                    WritePhase::Live,
                )
                .await;
                if let Err(error) = result {
                    write_error = Some(error);
                    break;
                }
                let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                    .await
                    .expect("healthy client receives the written control")
                    .expect("client stream is open")
                    .expect("client frame decodes");
                let TungsteniteMessage::Text(text) = frame else {
                    panic!("expected control text, got {frame:?}");
                };
                let message: ServerMessage = serde_json::from_str(&text).expect("control JSON");
                assert!(matches!(message, ServerMessage::Error { message, .. }
                    if message == format!("fresh control {round}")));
                controls_written += 1;
            }

            let reason = close_signal.requested_reason();
            let remaining = rx.len();
            // A healthy queue still delivers its reliable data after the
            // finite controls stop. Both modes write it through the live
            // writer's own selection write, as handle_socket does.
            let mut data_written = false;
            if !expect_expiry && data_class.is_some() {
                let selected = if batching_enabled {
                    rx.recv_batched(4, Duration::from_millis(1)).await
                } else {
                    rx.recv().await
                }
                .expect("receive resident data")
                .expect("resident data exists");
                write_live_selection(
                    &mut pair.server_sink,
                    &mut batcher,
                    &mut rx,
                    selected,
                    &RwLock::new(player_id),
                    &server,
                    &close_signal,
                    &probe_state,
                    max_sojourn,
                )
                .await
                .expect("healthy resident data reaches the sink");
                let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                    .await
                    .expect("client receives resident data")
                    .expect("client stream remains open")
                    .expect("data frame decodes");
                let TungsteniteMessage::Text(text) = frame else {
                    panic!("expected data text, got {frame:?}");
                };
                let message: ServerMessage = serde_json::from_str(&text).expect("data JSON");
                data_written = matches!(message, ServerMessage::GameData { data, .. }
                    if data.get("n").and_then(serde_json::Value::as_u64) == Some(1));
            }
            pair.shutdown().await;
            tokio::time::pause();
            let context =
                format!("batching={batching_enabled}, class={data_class:?}, age_ms={age_ms}");
            if expect_expiry {
                assert_eq!(reason, Some(CloseReason::SlowConsumer),
                    "{context}: fresh control must not hide expired resident reliable data; controls_written={controls_written}, remaining={remaining}, error={write_error:?}");
                assert_eq!(
                    controls_written, 2,
                    "{context}: controls before the reliable deadline must reach the client"
                );
                assert!(
                    write_error.is_some(),
                    "{context}: expired backlog stops the write"
                );
                assert_eq!(
                    remaining, 1,
                    "{context}: resident reliable frame stays accountable"
                );
            } else {
                assert_eq!(reason, None, "{context}: healthy traffic remains connected");
                assert!(
                    write_error.is_none(),
                    "{context}: healthy controls write successfully"
                );
                assert_eq!(
                    controls_written, 3,
                    "{context}: every bounded control reaches the client"
                );
                if data_class.is_some() {
                    assert!(data_written, "{context}: resident data reaches the client");
                }
            }
        }
    }

    /// Issue #832: a reliable frame behind a latest frame must expire while
    /// recv_batched still waits to fill its batch. No payload is selected.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_reliable_watchdog_closes_socket_during_batch_wait() {
        use super::super::batching::guard_reliable_sojourn;
        let server = test_server().await;
        let pair = UpgradedSocketPair::connect().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(4, 1, server.metrics());
        tx.set_protocol_version(3);
        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
        tokio::time::pause();
        let budget = Duration::from_millis(20);
        tx.try_enqueue_data(class_ledger_data(
            1,
            crate::protocol::DeliveryClass::Latest,
            Some(7),
        ))
        .expect("queue latest before reliable");
        tx.try_enqueue_data(ledger_data(2))
            .expect("queue reliable behind latest");
        {
            let expired = std::pin::pin!(rx.reliable_sojourn_expired(budget));
            let operation = std::pin::pin!(rx.recv_batched(4, Duration::from_secs(3600)));
            let guarded = guard_reliable_sojourn(
                expired,
                operation,
                &player_id,
                &server,
                &close_signal,
                budget,
            );
            tokio::pin!(guarded);
            assert!(
                futures_util::poll!(guarded.as_mut()).is_pending(),
                "undersized batch must still wait before reliable expires"
            );
            tokio::time::advance(budget).await;
            assert!(
                matches!(guarded.await, Err(QueueWriteError::SojournExpired)),
                "resident reliable deadline must interrupt the batch wait"
            );
        }
        assert_eq!(rx.len(), 2, "unselected data remains accountable");
        assert_eq!(
            close_signal.requested_reason(),
            Some(CloseReason::SlowConsumer)
        );
        tokio::time::resume();
        assert_watchdog_socket_teardown(
            pair,
            &mut rx,
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            0,
            2,
        )
        .await;
    }

    /// Issue #832: reliable data can arrive after a control or Ping write
    /// stalls. The resident-age watcher must wake while that write owns the
    /// sink. A clamped, non-reading peer proves real TCP backpressure first.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_reliable_arrival_interrupts_stalled_control_and_ping_socket_writes() {
        use super::super::batching::guard_reliable_sojourn;
        for ping in [false, true] {
            let server = test_server().await;
            let player_id = PlayerId::from_u128(9);
            let (tx, mut rx) =
                crate::coordination::outbound_queue::channel_with_metrics(4, 1, server.metrics());
            tx.set_protocol_version(3);
            let (close_signal, _listener) = ConnectionCloseSignal::channel();
            let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
            let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
                CLIENT_CLAMPED_RECV_BUFFER_BYTES,
            ))
            .await;
            let pressure_frames = pair.stall_server_sink().await;
            tokio::time::pause();
            let budget = Duration::from_millis(20);
            if !ping {
                tx.try_enqueue_control(Arc::new(ServerMessage::Error {
                    message: "stalled fresh control".into(),
                    error_code: None,
                }))
                .expect("queue fresh control");
            }
            let selected = if ping {
                None
            } else {
                Some(
                    rx.recv()
                        .await
                        .expect("receive fresh control")
                        .expect("control ready"),
                )
            };
            {
                let operation = async {
                    if let Some(selected) = selected {
                        // Disable the selected-write budget to isolate the
                        // independent watcher and its enqueue notification.
                        send_queued(
                            &mut pair.server_sink,
                            selected,
                            None,
                            &rx,
                            &player_id,
                            &server,
                            &close_signal,
                            &probe_state,
                            Duration::ZERO,
                            WritePhase::Live,
                        )
                        .await
                        .map_err(|_| ())
                    } else {
                        pair.server_sink
                            .send(Message::Ping(vec![1_u8; 8].into()))
                            .await
                            .map_err(|_| ())
                    }
                };
                let operation = std::pin::pin!(operation);
                let expired = std::pin::pin!(rx.reliable_sojourn_expired(budget));
                let guarded = guard_reliable_sojourn(
                    expired,
                    operation,
                    &player_id,
                    &server,
                    &close_signal,
                    budget,
                );
                tokio::pin!(guarded);
                assert!(
                    futures_util::poll!(guarded.as_mut()).is_pending(),
                    "ping={ping}: operation must stall while queue has no reliable frame"
                );
                tokio::time::advance(budget * 2).await;
                assert!(
                    futures_util::poll!(guarded.as_mut()).is_pending(),
                    "ping={ping}: empty reliable queue must not expire"
                );
                tx.try_enqueue_data(ledger_data(1))
                    .expect("reliable arrives during stalled write");
                assert!(
                    futures_util::poll!(guarded.as_mut()).is_pending(),
                    "ping={ping}: newly enqueued reliable still has its full budget"
                );
                tokio::time::advance(budget).await;
                assert!(
                    matches!(guarded.await, Err(QueueWriteError::SojournExpired)),
                    "ping={ping}: arrival must wake watchdog and cancel the stalled write"
                );
            }
            assert_eq!(rx.len(), 1, "ping={ping}: reliable stays resident");
            assert_eq!(
                close_signal.requested_reason(),
                Some(CloseReason::SlowConsumer)
            );
            tokio::time::resume();
            assert_watchdog_socket_teardown(
                pair,
                &mut rx,
                &player_id,
                &server,
                &close_signal,
                &probe_state,
                pressure_frames,
                if ping { 1 } else { 2 },
            )
            .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn assert_watchdog_socket_teardown(
        pair: UpgradedSocketPair,
        rx: &mut OutboundReceiver,
        player_id: &PlayerId,
        server: &Arc<EnhancedGameServer>,
        close_signal: &ConnectionCloseSignal,
        probe_state: &lite_watch::Sender<PingProbeState>,
        pressure_frames: usize,
        expected_abandoned: u64,
    ) {
        let UpgradedSocketPair {
            mut server_sink,
            mut client,
            serve_task,
            ..
        } = pair;
        let drain = tokio::spawn(async move {
            let mut binary_lengths = Vec::new();
            let mut data_frames = 0;
            let mut close_code = None;
            while let Some(frame) = client.next().await {
                match frame.expect("recovered socket stream stays decodable") {
                    TungsteniteMessage::Binary(bytes) => {
                        assert!(
                            bytes.iter().all(|byte| *byte == 0),
                            "pressure frame payload stays intact"
                        );
                        binary_lengths.push(bytes.len());
                    }
                    TungsteniteMessage::Text(text) => {
                        let message: ServerMessage = serde_json::from_str(&text)
                            .expect("recovered text frame remains valid JSON");
                        if matches!(message, ServerMessage::GameData { .. }) {
                            data_frames += 1;
                        }
                    }
                    TungsteniteMessage::Close(close) => {
                        close_code = Some(close.expect("semantic close code").code);
                        break;
                    }
                    _ => {}
                }
            }
            (binary_lengths, data_frames, close_code)
        });
        let mut batcher = MessageBatcher::new(4, 1);
        finalize_closed_connection(
            &mut server_sink,
            rx,
            &mut batcher,
            Some(CloseReason::SlowConsumer),
            player_id,
            server,
            close_signal,
            probe_state,
            Duration::from_secs(5),
        )
        .await;
        let observed = tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("recovered client finishes close handshake")
            .expect("recovered drain task succeeds");
        serve_task.abort();
        let _ = serve_task.await;
        assert_eq!(
            observed.0,
            vec![8 << 20; pressure_frames],
            "each pressure frame reaches the client whole exactly once"
        );
        assert_eq!(
            observed.1, 0,
            "expired reliable backlog must never reach the client"
        );
        assert_eq!(
            observed.2,
            Some(4002.into()),
            "watchdog emits slow-consumer close"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_messages_dropped
                .load(Ordering::Relaxed),
            expected_abandoned,
            "teardown counts each abandoned queued or selected frame exactly once"
        );
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .abandoned,
            1,
            "resident reliable frame is abandoned exactly once"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            1,
            "watchdog records one disconnect"
        );
    }

    /// Issue #396 sweep pin: on a v3 connection the writer re-checks the
    /// control lane before every data write, so a queued control message
    /// bypasses a staged data batch instead of trailing it
    /// (`OutboundReceiver::try_recv_control` documents the bypass). The data
    /// batch itself keeps its FIFO order.
    ///
    /// The queue-level pins cover `try_recv_control` in isolation; this pins
    /// the writer-level interleave on a real socket, because that drain loop
    /// is exactly the code a batching refactor could silently flatten into
    /// "flush the batch first, controls after". Pre-v3 connections keep
    /// strict legacy-lane FIFO by design, so this negotiates v3.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn send_batch_control_bypasses_the_data_batch_mid_drain() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        for seq in 1..=2 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        // Stage the data batch the way the live writer loop does: popped from
        // the queue, held by the batcher between writes.
        let mut batcher = MessageBatcher::new(1, 1);
        for _ in 0..2 {
            let queued = rx
                .recv()
                .await
                .expect("data item available")
                .expect("receiver open");
            assert_eq!(
                queued.class(),
                Some(crate::protocol::DeliveryClass::Reliable)
            );
            batcher.queue(queued);
        }
        tx.try_enqueue_control(Arc::new(ServerMessage::Error {
            message: "control bypasses the batch".into(),
            error_code: None,
        }))
        .expect("control lane has capacity");

        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let mut pair = UpgradedSocketPair::connect().await;
        send_batch(
            &mut pair.server_sink,
            &mut batcher,
            &mut rx,
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
            WritePhase::Live,
        )
        .await
        .expect("batch drains cleanly");

        let mut observed = Vec::new();
        for _ in 0..3 {
            let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "frame arrives; observed={observed:?} rx_len={} batcher_len={}",
                        rx.len(),
                        batcher.len()
                    )
                })
                .expect("client stream healthy")
                .expect("frame decodes");
            match frame {
                TungsteniteMessage::Text(text) => {
                    let message: ServerMessage = serde_json::from_str(&text)
                        .unwrap_or_else(|error| panic!("decode {text}: {error}"));
                    match message {
                        ServerMessage::GameData { data, .. } => observed.push(format!(
                            "data:{}",
                            data.get("n")
                                .and_then(serde_json::Value::as_u64)
                                .expect("frame carries its n")
                        )),
                        ServerMessage::Error { .. } => observed.push("control".to_string()),
                        other => panic!("unexpected frame {other:?}"),
                    }
                }
                other => panic!("unexpected ws frame {other:?}"),
            }
        }
        assert_eq!(
            observed,
            vec!["control", "data:1", "data:2"],
            "the queued control precedes the staged data batch; the batch stays FIFO"
        );
        pair.shutdown().await;
    }

    /// Issue #396 sweep pin: teardown abandonment accounting covers the batcher
    /// and the queue together, per delivery class, and class-less control
    /// traffic stays out of the per-class ledger.
    ///
    /// Every finalize test stages an empty batcher, so a refactor that dropped
    /// `batcher.len()`/`batcher.count_by_class()` from
    /// `record_abandoned_by_class` (or folded control traffic into a class)
    /// would pass the whole suite. This pins the per-class ledger directly
    /// with a non-empty batcher and a queued control.
    #[tokio::test]
    async fn record_abandoned_by_class_covers_batcher_and_excludes_control() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 16, Arc::clone(&metrics));
        tx.set_protocol_version(3);
        let reliable =
            |seq: u64| class_ledger_data(seq, crate::protocol::DeliveryClass::Reliable, None);
        let latest = |seq: u64, key: u32| {
            class_ledger_data(seq, crate::protocol::DeliveryClass::Latest, Some(key))
        };
        let volatile =
            |seq: u64| class_ledger_data(seq, crate::protocol::DeliveryClass::Volatile, None);
        // Queue holds [reliable, latest, volatile, reliable, latest]; the
        // batcher will stage the first two pops [reliable, latest]. The
        // control stays queued and must appear in no per-class ledger.
        tx.try_enqueue_data(reliable(1)).expect("queue reliable");
        tx.try_enqueue_data(latest(2, 20)).expect("queue latest");
        tx.try_enqueue_data(volatile(3)).expect("queue volatile");
        tx.try_enqueue_data(reliable(4)).expect("queue reliable");
        tx.try_enqueue_data(latest(5, 50)).expect("queue latest");
        let mut batcher = MessageBatcher::new(1, 1);
        for expected_class in [
            crate::protocol::DeliveryClass::Reliable,
            crate::protocol::DeliveryClass::Latest,
        ] {
            let queued = rx
                .recv()
                .await
                .expect("data item available")
                .expect("receiver open");
            assert_eq!(queued.class(), Some(expected_class));
            batcher.queue(queued);
        }
        tx.try_enqueue_control(Arc::new(ServerMessage::Error {
            message: "class-less control".into(),
            error_code: None,
        }))
        .expect("control lane has capacity");
        super::record_abandoned_by_class(&rx, &batcher);

        let by_class = metrics.delivery_metrics_by_class();
        assert_eq!(by_class.reliable.abandoned, 2, "one batched, one queued");
        assert_eq!(by_class.latest.abandoned, 2, "one batched, one queued");
        assert_eq!(by_class.volatile.abandoned, 1, "queued only");
        assert_eq!(batcher.len(), 2, "accounting never drains the batcher");
        assert_eq!(
            rx.len(),
            4,
            "three data items plus the class-less control stay queued"
        );
    }

    /// The server→client messages documented as v3-only must fail closed on a
    /// pre-v3 wire.
    ///
    /// `Signal`, `NewPeer`, `SessionPlan`, `PeerTransportStatus`, `RelayStats`,
    /// `GoingAway`, and `DeliveryReport`, plus the capability-gated
    /// `RoomOperationResult`, exist only on the protocol-v3 wire
    /// (`docs/protocol.md` "New v3 messages"). Every emission site checks the
    /// recipient's negotiated version before enqueueing, but routing and a
    /// reconnect identity swap can race that check (issue #463): the writer is
    /// the last serialization point that owns the recipient's version, so it
    /// suppresses these variants exactly where the per-recipient GameData
    /// stamp projection already lives — accounted, never fenced, never on the
    /// wire of a connection that cannot parse them.
    ///
    /// The no-leak half uses frame order, not a timed wait: `send_queued`
    /// makes the suppress-or-write decision before it returns, so a close
    /// frame enqueued afterwards sits at the end of the single ordered TCP
    /// stream. The client observing that close (or clean EOF) as its FIRST
    /// event proves nothing was written ahead of it — the same oracle a
    /// fixed 500 ms negative-wait approximated, minus the 8 × 500 ms of
    /// real sleeping that set this test's multi-second floor (and any leak
    /// slower than the wait window was invisible to it).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn v3_only_messages_fail_closed_on_a_pre_v3_wire() {
        use crate::protocol::{
            RoomOperationId, RoomOperationResult, SessionGeneration, SessionPlanPayload, Topology,
            Transport,
        };

        let v3_only_messages: Vec<(&'static str, ServerMessage)> = vec![
            (
                "Signal",
                ServerMessage::Signal {
                    from: PlayerId::from_u128(4),
                    generation: SessionGeneration::from_u128(1),
                    signal: serde_json::json!({ "offer": {} }),
                },
            ),
            (
                "NewPeer",
                ServerMessage::NewPeer {
                    peer_id: PlayerId::from_u128(4),
                    you_initiate: true,
                },
            ),
            (
                "SessionPlan",
                ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
                    generation: SessionGeneration::from_u128(1),
                    topology: Topology::Relay,
                    transport: Transport::Relay,
                    host: None,
                    direct_endpoint: None,
                    peers: Vec::new(),
                    ice_servers: Vec::new(),
                    fallback: Transport::Relay,
                    addressed_binary_peers: None,
                })),
            ),
            (
                "PeerTransportStatus",
                ServerMessage::PeerTransportStatus {
                    peer_id: PlayerId::from_u128(4),
                    transport: Transport::WebRtc,
                    connected: true,
                },
            ),
            (
                "RelayStats",
                ServerMessage::RelayStats {
                    interval_ms: 1_000,
                    sent_to_you: 1,
                    dropped_for_you: 0,
                    backpressure_events: 0,
                },
            ),
            (
                "GoingAway",
                ServerMessage::GoingAway {
                    deadline_ms: 1,
                    retry_after_secs: None,
                },
            ),
            (
                "DeliveryReport",
                ServerMessage::DeliveryReport(Box::default()),
            ),
            (
                "RoomOperationResult",
                ServerMessage::RoomOperationResult {
                    operation_id: RoomOperationId::from_u128(1),
                    result: Box::new(RoomOperationResult::RoomLeft),
                },
            ),
        ];

        for (name, message) in v3_only_messages {
            for (recipient_is_v3, context) in [
                (false, "{name}: pre-v3 queue must suppress the frame"),
                (true, "{name}: v3 queue must still deliver the frame"),
            ] {
                let context = context.replace("{name}", name);
                let server = test_server().await;
                let player_id = PlayerId::from_u128(9);
                let (tx, rx) = crate::coordination::outbound_queue::channel(4, 4);
                if recipient_is_v3 {
                    tx.set_protocol_version(3);
                }

                let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
                let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
                let mut pair = UpgradedSocketPair::connect().await;

                let queued = Arc::new(message.clone());
                send_queued(
                    &mut pair.server_sink,
                    crate::coordination::outbound_queue::QueuedOutbound::test_control(Arc::clone(
                        &queued,
                    )),
                    None,
                    &rx,
                    &player_id,
                    &server,
                    &close_signal,
                    &probe_state,
                    Duration::ZERO,
                    WritePhase::Live,
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("{context}: the suppression must never fail the writer: {error:?}")
                });

                if recipient_is_v3 {
                    let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                        .await
                        .unwrap_or_else(|_elapsed| {
                            panic!("{context}: frame write completed before this read")
                        })
                        .expect("client frame");
                    match frame.expect("client frame") {
                        TungsteniteMessage::Text(text) => {
                            let decoded: ServerMessage = serde_json::from_str(&text)
                                .unwrap_or_else(|error| {
                                    panic!("{context}: decode {text}: {error}")
                                });
                            assert_eq!(
                                std::mem::discriminant(&decoded),
                                std::mem::discriminant(queued.as_ref()),
                                "{context}: the delivered variant must be the queued one"
                            );
                        }
                        other => panic!("{context}: expected a text frame, got {other:?}"),
                    }
                } else {
                    pair.server_sink
                        .send(Message::Close(None))
                        .await
                        .unwrap_or_else(|error| {
                            panic!("{context}: close after the suppression decision: {error:?}")
                        });
                    let terminal =
                        tokio::time::timeout(Duration::from_secs(10), pair.client.next()).await;
                    match terminal {
                        Err(_elapsed) => panic!(
                            "{context}: the enqueued close never reached the client; \
                             the suppression path must not stall the wire"
                        ),
                        Ok(None) => {}
                        Ok(Some(Ok(TungsteniteMessage::Close(_)))) => {}
                        Ok(Some(other)) => panic!(
                            "{context}: unexpected client event ahead of the close: {other:?}"
                        ),
                    }
                    assert!(
                        !rx.abandoned_in_flight_write(),
                        "{context}: a known-rejected-before-write frame must never fence the queue"
                    );
                    assert_eq!(
                        server
                            .metrics()
                            .websocket_messages_dropped
                            .load(Ordering::Relaxed),
                        1,
                        "{context}: the suppressed frame must be accounted, not lost silently"
                    );
                }
                pair.shutdown().await;
            }
        }
    }

    /// A 1009 teardown must flush coalesced unsupported-format omission
    /// reports like every other finalize branch.
    ///
    /// A queued `DeliveryReport` carrier pops with its post-write flush still
    /// ahead of it (`flush_before` is deliberately false for carriers), so an
    /// oversized carrier's own TooLarge failure lands in the
    /// `OutboundMessageTooLarge` finalize branch with writable coalesced
    /// omissions still pending. The recipient already observed those frames
    /// being skipped; letting them die silently leaves them unreported even
    /// though the socket remained writable, contradicting the documented
    /// close-flush promise ("a closing connection flushes them too").
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn too_large_close_still_flushes_coalesced_omission_reports() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        let omitted = |seq| crate::coordination::outbound_queue::DataDeliveryMetadata {
            class: crate::protocol::DeliveryClass::Volatile,
            key: None,
            from_player: PlayerId::from_u128(4),
            room_id: crate::protocol::RoomId::from_u128(11),
            epoch: 1,
            seq,
        };
        assert!(rx.record_unsupported_format(omitted(7)));
        assert!(rx.record_unsupported_format(omitted(8)));
        assert!(
            rx.pending_unsupported_report().is_some(),
            "precondition: coalesced omissions must be pending before teardown"
        );

        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::OutboundMessageTooLarge),
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        // The oracle is the bytes the client received: the omission report
        // must reach the writable socket BEFORE the coded close frame.
        let (reports, close_frame) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut reports = Vec::new();
            let mut close_frame = None;
            while let Some(frame) = pair.client.next().await {
                match frame.expect("client frame") {
                    TungsteniteMessage::Text(text) => {
                        if matches!(
                            serde_json::from_str::<ServerMessage>(&text),
                            Ok(ServerMessage::DeliveryReport(_))
                        ) {
                            reports.push(text);
                        }
                    }
                    TungsteniteMessage::Close(close) => {
                        close_frame =
                            Some(close.expect("the semantic close frame carries its code"));
                        break;
                    }
                    _other_frame => continue,
                }
            }
            (reports, close_frame)
        })
        .await
        .expect("server never closed the upgraded socket");
        assert_eq!(
            reports.len(),
            1,
            "the coalesced omission report must be flushed exactly once on a 1009 close"
        );
        let report: ServerMessage =
            serde_json::from_str(&reports[0]).expect("flushed report decodes");
        let ServerMessage::DeliveryReport(report) = report else {
            panic!("only a DeliveryReport was collected");
        };
        assert_eq!(report.gaps.len(), 1, "contiguous omissions stay one range");
        let gap = &report.gaps[0];
        assert_eq!(gap.from_player, PlayerId::from_u128(4));
        assert_eq!((gap.from_seq, gap.to_seq), (7, 8));
        assert_eq!(
            gap.reason,
            crate::protocol::DeliveryGapReason::UnsupportedFormat,
            "the flushed ranges must be exactly the omissions seeded before teardown"
        );
        let close_frame = close_frame.expect("the teardown ends in its coded close frame");
        assert_eq!(
            close_frame.code,
            1009.into(),
            "the oversized-message close code is unchanged by the flush"
        );
        assert!(
            rx.pending_unsupported_report().is_none(),
            "a flushed report must be retired from pending accounting"
        );
        drop(tx);
        pair.shutdown().await;
    }

    /// The one write path that bypasses the fail-closed v3-only arm
    /// (`write_pending_unsupported_report`) must itself fail closed on a
    /// pre-v3 queue.
    ///
    /// A pre-v3 queue can never accumulate a pending unsupported-format
    /// report: accumulation is v3-gated at record time, and no `Authenticate`
    /// is ever processed after any other client message has been seen (later
    /// attempts are refused, or the connection is closed outright in allowlist
    /// mode), while omissions require room data flow. This pin simulates that
    /// invariant being violated anyway and requires the write path to fail
    /// closed: the v3-only frame never reaches the pre-v3 wire, and the
    /// unwritable ranges stay pending (ranges retire only after the wire,
    /// never before).
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn pending_omission_report_fails_closed_on_a_pre_v3_wire() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        let omitted = |seq| crate::coordination::outbound_queue::DataDeliveryMetadata {
            class: crate::protocol::DeliveryClass::Volatile,
            key: None,
            from_player: PlayerId::from_u128(4),
            room_id: crate::protocol::RoomId::from_u128(11),
            epoch: 1,
            seq,
        };
        assert!(rx.record_unsupported_format(omitted(7)));
        assert!(
            rx.pending_unsupported_report().is_some(),
            "precondition: the omission must be pending before teardown"
        );
        // The only way a pre-v3 queue could hold a pending report: a version
        // regression after v3 accumulation. Unreachable in production; that is
        // exactly why the write path may only fail closed.
        tx.set_protocol_version(2);

        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::OutboundMessageTooLarge),
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        // The oracle is the bytes the client received: no DeliveryReport may
        // appear on the pre-v3 wire, and the coded close still completes.
        let (reports, close_frame) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut reports = Vec::new();
            let mut close_frame = None;
            while let Some(frame) = pair.client.next().await {
                match frame.expect("client frame") {
                    TungsteniteMessage::Text(text) => {
                        if matches!(
                            serde_json::from_str::<ServerMessage>(&text),
                            Ok(ServerMessage::DeliveryReport(_))
                        ) {
                            reports.push(text);
                        }
                    }
                    TungsteniteMessage::Close(close) => {
                        close_frame =
                            Some(close.expect("the semantic close frame carries its code"));
                        break;
                    }
                    _other_frame => continue,
                }
            }
            (reports, close_frame)
        })
        .await
        .expect("server never closed the upgraded socket");
        assert!(
            reports.is_empty(),
            "a v3-only omission report must be fail-closed on a pre-v3 wire"
        );
        let close_frame = close_frame.expect("the teardown ends in its coded close frame");
        assert_eq!(
            close_frame.code,
            1009.into(),
            "the fail-closed bypass must not disturb the teardown close code"
        );
        assert!(
            rx.pending_unsupported_report().is_some(),
            "unwritten ranges stay pending: they retire only after the wire"
        );
        drop(tx);
        pair.shutdown().await;
    }

    /// Issue #415: teardown after an abandoned in-flight write must never hand
    /// the client a corrupt byte stream.
    ///
    /// A large binary frame's write is cancelled mid-flight on a real upgraded
    /// socket (the client clamps its receive buffer tiny and never reads, so
    /// on backpressure-applying platforms part of the frame stays unflushed),
    /// the queue is fenced
    /// exactly as
    /// `SendAccounting::drop` does in production, and then the slow-consumer
    /// teardown — farewell Error plus coded close — writes onto the same sink.
    /// The client must observe the abandoned frame COMPLETE (never truncated),
    /// every later frame on a clean frame boundary, and a decodable stream all
    /// the way through the close handshake.
    /// Client-side SO_RCVBUF clamp used to make kernel buffering (and hence a
    /// cancelled-mid-flush write) deterministic across platforms.
    const CLIENT_CLAMPED_RECV_BUFFER_BYTES: u32 = 4 << 10;

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn teardown_behind_an_abandoned_write_still_delivers_a_clean_stream() {
        const PAYLOAD_BYTES: usize = 8 << 20;
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (_tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        // The client clamps SO_RCVBUF tiny before connecting and then never
        // reads, so the server's socket buffers saturate inside the very first
        // flush on every supported OS and the huge frame cannot complete.
        let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
            CLIENT_CLAMPED_RECV_BUFFER_BYTES,
        ))
        .await;

        // Drive one flush poll, then cancel the write exactly as the close
        // select cancels the live loop: wherever the cancellation lands (part
        // of the frame still unflushed on kernels that apply backpressure,
        // fully accepted into buffers elsewhere), the wire position is unknown
        // to the accounting layer — which is precisely the state teardown must
        // handle cleanly.
        let send =
            pair.server_sink
                .send(axum::extract::ws::Message::Binary(axum::body::Bytes::from(
                    vec![0xAB_u8; PAYLOAD_BYTES],
                )));
        tokio::pin!(send);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        let _polled = send.as_mut().poll(&mut context);
        // Dropping the pinned send future cancels it mid-flight.
        let _cancelled = send;

        // The production fence: a socket write owned one payload and its
        // future was dropped before resolving.
        let accounting = crate::websocket::sending::SendAccounting::new(
            &rx,
            &server,
            &probe_state,
            player_id,
            Some(crate::protocol::DeliveryClass::Reliable),
        );
        drop(accounting);
        assert!(
            rx.abandoned_in_flight_write(),
            "the dropped write must fence the connection"
        );

        // Split the pair so the client half drains concurrently while the
        // server half runs teardown: the bounded farewell writes need an
        // active reader to make progress, exactly like production.
        let UpgradedSocketPair {
            mut server_sink,
            mut client,
            serve_task,
            ..
        } = pair;
        let drain = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(frame) = client.next().await {
                match frame.expect("client stream must stay decodable") {
                    TungsteniteMessage::Close(_) => break,
                    other => frames.push(other),
                }
            }
            frames
        });

        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut server_sink,
            &mut rx,
            &mut batcher,
            Some(CloseReason::SlowConsumer),
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        let frames = tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("client drain must finish in time")
            .expect("client drain task must not panic");
        serve_task.abort();
        let _ = serve_task.await;

        // The abandoned frame must arrive whole: tungstenite retains any
        // unflushed tail inside the sink, so appended teardown bytes continue
        // behind it instead of truncating it.
        assert!(
            matches!(
                frames.first(),
                Some(TungsteniteMessage::Binary(data)) if data.len() == PAYLOAD_BYTES
            ),
            "first client frame must be the complete abandoned binary payload, got {:?}",
            frames.first().map(|frame| match frame {
                TungsteniteMessage::Binary(data) => format!("binary len {}", data.len()),
                other => format!("other {other:?}"),
            })
        );
        // The farewell Error frame must follow on a clean boundary...
        assert!(
            frames
                .iter()
                .any(|frame| matches!(frame, TungsteniteMessage::Text(_))),
            "the slow-consumer farewell must reach the client"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(miri, ignore)]
    async fn oversized_message_discovered_during_normal_close_flush_promotes_close_to_1009() {
        let server = test_server_with_config(ServerConfig {
            max_message_size: 256,
            max_signal_bytes: 256,
            max_outbound_message_size: 1024,
            max_connection_info_bytes: 3,
            ..ServerConfig::default()
        })
        .await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(4, 4);
        let from_player = PlayerId::from_u128(10);
        tx.try_enqueue_data(crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player,
                data: serde_json::json!({"blob": "x".repeat(2048)}),
                seq: Some(1),
                epoch: Some(1),
                class: Some(crate::protocol::DeliveryClass::Reliable),
                key: None,
                sender_index: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                class: crate::protocol::DeliveryClass::Reliable,
                key: None,
                from_player,
                room_id: crate::protocol::RoomId::from_u128(11),
                epoch: 1,
                seq: 1,
            },
        ))
        .expect("enqueue oversized close-flush message");
        drop(tx);

        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);
        finalize_closed_connection(
            &mut pair.server_sink,
            &mut rx,
            &mut batcher,
            None,
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            pair.read_exact_close().await,
            (1009, "outbound_message_too_large".to_string())
        );
        assert_eq!(
            server
                .metrics()
                .websocket_messages_dropped
                .load(Ordering::Relaxed),
            1,
            "the rejected queued item must be counted exactly once"
        );
        pair.shutdown().await;
    }
}
