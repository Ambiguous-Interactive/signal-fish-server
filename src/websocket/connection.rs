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
#[cfg(all(test, signal_fish_repository_tests))]
use crate::protocol::{Topology, Transport};
use crate::protocol_core::{decide_handshake_version, HandshakeVersionDecision};
use crate::server::{
    AddressedTarget, ClientLifecycle, EnhancedGameServer, NegotiatedProtocol, RegisterClientError,
    SocketTaskGuard,
};
#[cfg(all(test, signal_fish_repository_tests))]
use crate::session_capability::dedup_preserving_order;
use crate::session_capability::negotiate_capabilities;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rand::RngExt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::Instant;

use super::batching::{
    classify_send_error, complete_selected_write, guard_reliable_sojourn, send_batch, send_queued,
    write_live_selection, MessageBatcher, QueueWriteError, WritePhase,
};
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

#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Clone, Copy, Debug)]
enum SocketFailureKind {
    SupervisorPanic,
    SupervisorReconnected,
    SupervisorBeforeTasks,
    ReaderAbort,
    WriterAbort,
    StatsAbort,
}

#[cfg(all(test, signal_fish_repository_tests))]
struct SocketFailureInjection {
    kind: SocketFailureKind,
    player_id: std::sync::Mutex<Option<PlayerId>>,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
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
}

/// The size of each long-lived task's future, recorded where it is spawned,
/// for each connection by its request id. One test process can run several
/// connections at once, and two of them can have the same peer address, so a
/// test reads only the sizes of its own connection's request id.
#[cfg(all(test, signal_fish_repository_tests))]
static LONG_LIVED_TASK_FUTURE_BYTES: std::sync::LazyLock<dashmap::DashMap<String, [usize; 3]>> =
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

#[derive(Clone, Copy, Debug)]
struct PingWriteTiming {
    completed_at: Instant,
    outbound_generation: u64,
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

#[derive(Clone, Debug, Default)]
pub(super) struct PingProbeState {
    inbound_generation: u64,
    outbound_generation: u64,
    inbound_processing: bool,
    /// Allocated only while a Ping probe is waiting for its answer (#636).
    active: Option<Box<ActivePingProbe>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PingProbeResolution {
    MatchingPong(Duration),
    InboundActivity { generation: u64 },
    OutboundActivity { generation: u64 },
    TimedOut,
}

/// The writer-owned state of a connection's WebSocket Ping schedule and probe.
///
/// The writer is the only task that starts and resolves a probe; the reader
/// publishes activity through the shared probe channel. Keeping this state in
/// one small box keeps the writer's task cell small and removes the separate
/// Ping task and its mailbox from every connection (#636).
struct PingLoop {
    probe_states: lite_watch::Receiver<PingProbeState>,
    timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    pong_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    consumed_inbound: u64,
    consumed_outbound: u64,
}

enum PingEvent {
    Tick,
    ProbeChanged(Result<(), lite_watch::RecvError>),
    PongDeadline,
}

enum WriteLoopEvent {
    Ping(PingEvent),
    PendingReportDeadline,
    Received(Result<Option<outbound_queue::QueuedOutbound>, TryReceiveError>),
}

impl PingLoop {
    fn start(state: &lite_watch::Sender<PingProbeState>, interval_secs: u64) -> Option<Box<Self>> {
        if interval_secs == 0 {
            return None;
        }
        let probe_states = state.subscribe();
        let initial = probe_states.borrow().clone();
        let timer = crate::deadline::after(Instant::now(), Duration::from_secs(interval_secs))
            .map(|deadline| Box::pin(tokio::time::sleep_until(deadline)));
        Some(Box::new(Self {
            probe_states,
            timer,
            pong_sleep: None,
            consumed_inbound: initial.inbound_generation,
            consumed_outbound: initial.outbound_generation,
        }))
    }

    async fn wait_event(&mut self) -> PingEvent {
        if self.pong_sleep.is_some() {
            return self.wait_pong_event().await;
        }
        if let Some(timer) = self.timer.as_mut() {
            timer.as_mut().await;
            return PingEvent::Tick;
        }
        std::future::pending().await
    }

    async fn wait_pong_event(&mut self) -> PingEvent {
        if let Some(pong_sleep) = self.pong_sleep.as_mut() {
            tokio::select! {
                changed = self.probe_states.changed() => PingEvent::ProbeChanged(changed),
                () = pong_sleep.as_mut() => PingEvent::PongDeadline,
            }
        } else {
            std::future::pending().await
        }
    }

    fn advance_tick(&mut self, interval_secs: u64) {
        let Some(timer) = self.timer.as_mut() else {
            return;
        };
        let scheduled = timer.as_ref().get_ref().deadline();
        let next = crate::deadline::next_skipping_deadline(
            scheduled,
            Instant::now(),
            Duration::from_secs(interval_secs),
        );
        match next {
            Some(deadline) => timer.as_mut().reset(deadline),
            None => self.timer = None,
        }
    }

    fn pong_deadline(&self) -> Option<Instant> {
        self.pong_sleep
            .as_ref()
            .map(|sleep| sleep.as_ref().get_ref().deadline())
    }
}

fn active_ping_probe_nonce(state: &lite_watch::Sender<PingProbeState>) -> Option<u64> {
    state.borrow().active.as_deref().map(|probe| probe.nonce)
}

fn resolve_active_ping_probe(
    state: &lite_watch::Sender<PingProbeState>,
    deadline_at: Instant,
    deadline_reached: bool,
) -> Option<PingProbeResolution> {
    let nonce = active_ping_probe_nonce(state)?;
    resolve_ping_probe(state, nonce, deadline_at, deadline_reached)
}

async fn apply_ping_resolution(
    resolution: PingProbeResolution,
    ping: &mut PingLoop,
    player_id: &Arc<RwLock<PlayerId>>,
    server: &EnhancedGameServer,
    close_signal: &ConnectionCloseSignal,
) -> bool {
    ping.pong_sleep = None;
    match resolution {
        PingProbeResolution::MatchingPong(rtt) => {
            server.metrics().record_websocket_ping_rtt(rtt).await;
        }
        PingProbeResolution::InboundActivity { generation } => {
            ping.consumed_inbound = generation;
            server
                .metrics()
                .increment_websocket_ping_probes_cancelled_activity();
        }
        PingProbeResolution::OutboundActivity { generation } => {
            ping.consumed_outbound = generation;
            server
                .metrics()
                .increment_websocket_ping_probes_cancelled_activity();
        }
        PingProbeResolution::TimedOut => {
            if close_signal.request_close(CloseReason::ActivityTimeout) {
                let current_player_id = *player_id.read().await;
                let timeout_secs = server.config().websocket_config.pong_timeout_secs;
                tracing::info!(
                    %current_player_id,
                    timeout_secs,
                    "WebSocket Pong timeout - closing connection"
                );
                server.metrics().increment_websocket_ping_timeouts();
            }
            return false;
        }
    }
    true
}

/// Await one writer operation while a Ping probe is outstanding.
///
/// A Pong timeout must close the connection with `ActivityTimeout` even when
/// a socket write is stalled. The operation is kept pinned across Ping events
/// so activity that satisfies the probe does not cancel the write.
async fn write_with_pong_watch<F>(
    write: std::pin::Pin<Box<F>>,
    ping: &mut PingLoop,
    probe_state: &lite_watch::Sender<PingProbeState>,
    player_id: &Arc<RwLock<PlayerId>>,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
) -> Option<F::Output>
where
    F: Future,
{
    let mut write = write;
    loop {
        let Some(deadline_at) = ping.pong_deadline() else {
            return Some(write.as_mut().await);
        };
        if let Some(resolution) = resolve_active_ping_probe(probe_state, deadline_at, false) {
            if !Box::pin(apply_ping_resolution(
                resolution,
                ping,
                player_id,
                server,
                close_signal,
            ))
            .await
            {
                return None;
            }
            continue;
        }
        let event = tokio::select! {
            biased;
            event = ping.wait_pong_event() => event,
            result = write.as_mut() => return Some(result),
        };
        match event {
            PingEvent::PongDeadline => {
                let deadline_at = ping.pong_deadline().unwrap_or_else(Instant::now);
                let resolution = resolve_active_ping_probe(probe_state, deadline_at, true)
                    .unwrap_or(PingProbeResolution::TimedOut);
                if !Box::pin(apply_ping_resolution(
                    resolution,
                    ping,
                    player_id,
                    server,
                    close_signal,
                ))
                .await
                {
                    return None;
                }
            }
            PingEvent::ProbeChanged(Ok(())) => {}
            PingEvent::ProbeChanged(Err(_)) => return None,
            PingEvent::Tick => {}
        }
    }
}

async fn write_live_with_pong(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    batcher: &mut MessageBatcher,
    rx: &mut OutboundReceiver,
    message: outbound_queue::QueuedOutbound,
    effective_player_id: &Arc<RwLock<PlayerId>>,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
    ping: &mut Option<Box<PingLoop>>,
) -> Option<Result<(), QueueWriteError>> {
    if let Some(active_ping) = ping
        .as_mut()
        .filter(|loop_state| loop_state.pong_sleep.is_some())
    {
        write_with_pong_watch(
            Box::pin(write_live_selection(
                sender,
                batcher,
                rx,
                message,
                effective_player_id,
                server,
                close_signal,
                probe_state,
                max_sojourn,
            )),
            active_ping,
            probe_state,
            effective_player_id,
            server,
            close_signal,
        )
        .await
    } else {
        Some(
            write_live_selection(
                sender,
                batcher,
                rx,
                message,
                effective_player_id,
                server,
                close_signal,
                probe_state,
                max_sojourn,
            )
            .await,
        )
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_idle_report_with_pong(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    rx: &OutboundReceiver,
    player_id: &PlayerId,
    effective_player_id: &Arc<RwLock<PlayerId>>,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
    ping: &mut Option<Box<PingLoop>>,
) -> Option<Result<bool, QueueWriteError>> {
    if let Some(active_ping) = ping
        .as_mut()
        .filter(|loop_state| loop_state.pong_sleep.is_some())
    {
        write_with_pong_watch(
            Box::pin(write_idle_unsupported_report(
                sender,
                rx,
                player_id,
                server,
                close_signal,
                max_sojourn,
            )),
            active_ping,
            probe_state,
            effective_player_id,
            server,
            close_signal,
        )
        .await
    } else {
        Some(
            write_idle_unsupported_report(sender, rx, player_id, server, close_signal, max_sojourn)
                .await,
        )
    }
}

async fn run_ping_tick(
    sender: &mut futures_util::stream::SplitSink<axum::extract::ws::WebSocket, Message>,
    ping: &mut PingLoop,
    probe_state: &lite_watch::Sender<PingProbeState>,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
) -> bool {
    let interval_secs = server.config().websocket_config.server_ping_interval_secs;
    ping.advance_tick(interval_secs);
    let (inbound_processing, inbound_generation, outbound_generation) = {
        let current_state = ping.probe_states.borrow_and_update();
        (
            current_state.inbound_processing,
            current_state.inbound_generation,
            current_state.outbound_generation,
        )
    };
    if inbound_processing || inbound_generation != ping.consumed_inbound {
        ping.consumed_inbound = inbound_generation;
        ping.consumed_outbound = outbound_generation;
        server
            .metrics()
            .increment_websocket_ping_probes_skipped_activity();
        return true;
    }

    let write_started_at = Instant::now();
    let nonce = random_ping_nonce();
    if let Err(inbound_generation) =
        begin_ping_probe(probe_state, ping.consumed_inbound, nonce, write_started_at)
    {
        clear_ping_probe(probe_state, nonce);
        ping.consumed_inbound = inbound_generation;
        ping.consumed_outbound = probe_state.borrow().outbound_generation;
        ping.probe_states.borrow_and_update();
        server
            .metrics()
            .increment_websocket_ping_probes_skipped_activity();
        return true;
    }

    let outbound_advanced = probe_state.borrow().outbound_generation != ping.consumed_outbound;
    let max_sojourn = Duration::from_millis(server.config().websocket_config.max_sojourn_ms);
    let (ping_write_timeout, ping_write_timeout_reason) = ping_write_timeout_policy(
        outbound_advanced,
        max_sojourn,
        Duration::from_millis(server.config().websocket_config.slow_consumer_timeout_ms),
    );
    let payload = nonce.to_be_bytes().to_vec().into();
    match complete_ping_write(
        write_started_at,
        ping_write_timeout,
        ping_write_timeout_reason,
        sender.send(Message::Ping(payload)),
        probe_state,
        nonce,
        close_signal,
        server,
    )
    .await
    {
        Ok(timing) => {
            if timing.outbound_generation != ping.consumed_outbound {
                clear_ping_probe(probe_state, nonce);
                ping.consumed_outbound = timing.outbound_generation;
                ping.probe_states.borrow_and_update();
                server
                    .metrics()
                    .increment_websocket_ping_probes_cancelled_activity();
                return true;
            }
            let pong_timeout =
                Duration::from_secs(server.config().websocket_config.pong_timeout_secs);
            ping.pong_sleep = Some(Box::pin(tokio::time::sleep_until(checked_deadline(
                timing.completed_at,
                pong_timeout,
            ))));
            true
        }
        Err(PingWriteFailure::Socket(err)) => {
            tracing::debug!(error = %err, "Failed to write WebSocket Ping");
            false
        }
        Err(PingWriteFailure::DeadlineElapsed) => {
            tracing::info!(
                timeout_secs = ping_write_timeout.as_secs(),
                ?ping_write_timeout_reason,
                "WebSocket Ping write timed out - closing connection"
            );
            false
        }
    }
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
    #[cfg(all(test, signal_fish_repository_tests))]
    arms: u64,
}

impl InboundDeadlineTimer {
    fn new() -> Self {
        Self {
            sleep: Box::pin(tokio::time::sleep_until(Instant::now())),
            armed_for: None,
            #[cfg(all(test, signal_fish_repository_tests))]
            arms: 0,
        }
    }

    fn arm(&mut self, deadline: Instant) {
        self.sleep.as_mut().reset(deadline);
        self.armed_for = Some(deadline);
        #[cfg(all(test, signal_fish_repository_tests))]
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
            current.active = Some(Box::new(ActivePingProbe {
                nonce,
                started_at,
                evidence: None,
            }));
            result = Ok(());
        } else {
            result = Err(current.inbound_generation);
        }
    });
    result
}

/// Whether a probe-state update must wake the writer's Ping wait (#1941).
///
/// The writer reads the state on each tick, and waits for a change only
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
        if current
            .active
            .as_deref()
            .is_some_and(|active| active.nonce == nonce)
        {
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
        let Some(active) = current.active.as_deref() else {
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
#[cfg(all(test, signal_fish_repository_tests))]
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
    stats_task: Option<ChildHandle>,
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
        .chain(std::iter::once(supervision.stats_task))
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
    let mut receive_task_close = close_listener;

    // One coalescing O(1) state connects the writer's Ping schedule and the
    // reader. It records inbound activity before application handling can
    // block, and retains only the first evidence for the single active probe.
    let (ping_probe_state_tx, _) = lite_watch::channel(PingProbeState::default());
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
    #[cfg(all(test, signal_fish_repository_tests))]
    let socket_failure_injection = SOCKET_FAILURE_INJECTIONS.remove(&request_id);
    #[cfg(all(test, signal_fish_repository_tests))]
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
        supervision.stats_task = Some(children.spawn(Child::Stats, async move {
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
        let mut ping = PingLoop::start(
            &ping_probe_state_for_send,
            config.websocket_config.server_ping_interval_secs,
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
                        // Resolve a probe that activity already satisfied before
                        // this iteration waits for the next writer event.
                        if let Some(active_ping) = ping.as_mut() {
                            if let Some(deadline_at) = active_ping.pong_deadline() {
                                if let Some(resolution) = resolve_active_ping_probe(
                                    &ping_probe_state_for_send,
                                    deadline_at,
                                    false,
                                ) {
                                    if !Box::pin(apply_ping_resolution(
                                        resolution,
                                        active_ping,
                                        &effective_player_id_for_send,
                                        &server_clone,
                                        &send_task_close_signal,
                                    ))
                                    .await
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        // Read outside the `select!`: the deadline arm only needs
                        // the value, and borrowing `rx` inside the select would
                        // conflict with the `&mut` receive arm.
                        let pending_flush_deadline = rx.pending_unsupported_flush_deadline();
                        let event = tokio::select! {
                            biased;
                            event = async {
                                match ping.as_mut() {
                                    Some(active_ping) => active_ping.wait_event().await,
                                    None => std::future::pending().await,
                                }
                            } => WriteLoopEvent::Ping(event),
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
                            } => WriteLoopEvent::PendingReportDeadline,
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
                            } => WriteLoopEvent::Received(received),
                        };
                        match event {
                            WriteLoopEvent::Ping(event) => {
                                match event {
                                    PingEvent::Tick => {
                                        let Some(active_ping) = ping.as_mut() else {
                                            continue;
                                        };
                                        // Boxed: a Ping write runs about once per
                                        // interval, so the writer does not reserve its
                                        // state while it waits (#2019).
                                        if !Box::pin(run_ping_tick(
                                            &mut sender,
                                            active_ping,
                                            &ping_probe_state_for_send,
                                            &server_clone,
                                            &send_task_close_signal,
                                        ))
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                    PingEvent::ProbeChanged(Ok(())) => {}
                                    PingEvent::ProbeChanged(Err(_)) => break,
                                    PingEvent::PongDeadline => {
                                        let Some(active_ping) = ping.as_mut() else {
                                            continue;
                                        };
                                        let now = Instant::now();
                                        let deadline_at = active_ping.pong_deadline().unwrap_or(now);
                                        let resolution = resolve_active_ping_probe(
                                            &ping_probe_state_for_send,
                                            deadline_at,
                                            true,
                                        )
                                        .unwrap_or(PingProbeResolution::TimedOut);
                                        if !Box::pin(apply_ping_resolution(
                                            resolution,
                                            active_ping,
                                            &effective_player_id_for_send,
                                            &server_clone,
                                            &send_task_close_signal,
                                        ))
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                }
                                continue;
                            }
                            WriteLoopEvent::PendingReportDeadline => {
                                let current_player_id =
                                    *effective_player_id_for_send.read().await;
                                // Boxed: an idle connection's task must not
                                // reserve this write's state (#2019).
                                match Box::pin(write_idle_report_with_pong(
                                    &mut sender,
                                    &rx,
                                    &current_player_id,
                                    &effective_player_id_for_send,
                                    &server_clone,
                                    &send_task_close_signal,
                                    &ping_probe_state_for_send,
                                    max_sojourn,
                                    &mut ping,
                                ))
                                .await
                                {
                                    Some(Ok(true)) => {
                                        record_outbound_probe_activity(
                                            &ping_probe_state_for_send,
                                            Instant::now(),
                                        );
                                    }
                                    Some(Ok(false)) => {}
                                    Some(Err(_)) | None => break,
                                }
                                continue;
                            }
                            WriteLoopEvent::Received(received) => match received {
                                Ok(Some(message)) => {
                                    // Boxed: the write path's state is several
                                    // KiB, and an idle connection's task would
                                    // otherwise reserve it while it waits (#2019).
                                    match Box::pin(write_live_with_pong(
                                        &mut sender,
                                        &mut batcher,
                                        &mut rx,
                                        message,
                                        &effective_player_id_for_send,
                                        &server_clone,
                                        &send_task_close_signal,
                                        &ping_probe_state_for_send,
                                        max_sojourn,
                                        &mut ping,
                                    ))
                                    .await
                                    {
                                        Some(Ok(())) => {}
                                        Some(Err(_)) | None => break,
                                    }
                                }
                                Ok(None) => break,
                                Err(TryReceiveError::AccountabilityFailed) => {
                                    if send_task_close_signal
                                        .request_close(CloseReason::SlowConsumer)
                                    {
                                        server_clone
                                            .metrics()
                                            .increment_websocket_slow_consumer_disconnects();
                                    }
                                    break;
                                }
                                Err(TryReceiveError::Empty | TryReceiveError::Disconnected) => {
                                    break;
                                }
                            },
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
                                        .resolve_app_id_for_connection(&app_id, addr.ip())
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
                                                .require_connect_token()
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
                                            server_clone.set_client_resolved_app_context(
                                                &active_player_id,
                                                info.clone(),
                                            );
                                            if let Some(context) = info.configured_context() {
                                                server_clone.apply_app_bandwidth_policy(context);
                                            }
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
                                                app_name = %info.name(),
                                                app_id = %app_id,
                                                ?sdk_version,
                                                ?platform,
                                                protocol_version = negotiated_version,
                                                ?negotiated_transports,
                                                ?negotiated_topologies,
                                                "Public app ID accepted"
                                            );

                                            // Send success response
                                            let app_rate_limits = info.rate_limits();
                                            let auth_response = ServerMessage::Authenticated {
                                                app_name: info.name().to_string(),
                                                organization: info
                                                    .organization()
                                                    .map(str::to_string),
                                                rate_limits: RateLimitInfo {
                                                    per_minute: app_rate_limits.per_minute,
                                                    per_hour: app_rate_limits.per_hour,
                                                    per_day: app_rate_limits.per_day,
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
    #[cfg(all(test, signal_fish_repository_tests))]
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
            SocketFailureKind::StatsAbort => &supervision.stats_task,
        };
        task.as_ref().expect("injected child is enabled").abort();
    }

    enum CompletedSocketTask {
        Socket(usize),
        Background,
    }

    let [send_task, receive_task] = &mut supervision.socket_tasks;
    let stats_task = &mut supervision.stats_task;
    let (completed_socket_task, task_result) = tokio::select! {
        result = wait_socket_child(send_task) => (CompletedSocketTask::Socket(0), result),
        result = wait_socket_child(receive_task) => (CompletedSocketTask::Socket(1), result),
        result = wait_socket_child(stats_task) => (CompletedSocketTask::Background, result),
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
        CompletedSocketTask::Background => drop(supervision.stats_task.take()),
    }
    // A failed socket half cannot signal its own close. An exited watcher
    // also ends the connection. Wake the surviving tasks before ordered room
    // cleanup can wait on the lifecycle gate.
    if task_result.is_err() || matches!(completed_socket_task, CompletedSocketTask::Background) {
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "connection_tests.rs"]
mod tests;
