use crate::coordination::lite_watch;
use crate::coordination::outbound_queue::{
    OutboundPayload, OutboundReceiver, QueuedOutbound, TryReceiveError,
};
use crate::coordination::{CloseReason, ConnectionCloseSignal};
use crate::protocol::{DeliveryReportPayload, PlayerId, ServerMessage};
use axum::extract::ws::{Message, WebSocket};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::Instant;

use crate::server::EnhancedGameServer;

use super::connection::{record_outbound_probe_activity, PingProbeState};
use super::sending::{
    charge_egress_bytes, feedable_payload_len, flush_outbound_frames, outbound_sink_ready,
    preflight_relay_limited, project_outbound_frame, send_single_message, send_single_message_ref,
    start_send_outbound_frame, write_pending_unsupported_report, BatchAccounting,
    BinaryFallbackPreflight, OutboundProjection, SendAccounting, SendDisposition, SendMessageError,
};
use super::{complete_before_optional_deadline, deadline_after};

/// Live writes after a write with more than one frame during which the live
/// writer yields before its drain (#2009).
pub(super) const COALESCE_YIELD_FLUSHES: u8 = 16;

/// Message batcher for WebSocket connections
/// Batches multiple messages together to reduce syscall overhead
pub(super) struct MessageBatcher {
    pending: VecDeque<QueuedOutbound>,
    /// Live writes left during which the writer yields before its drain. See
    /// [`Self::note_live_write`].
    coalesce_credit: u8,
    #[cfg(test)]
    batch_size: usize,
    #[cfg(test)]
    batch_interval: Duration,
    #[cfg(test)]
    last_flush: Instant,
}

impl MessageBatcher {
    pub(super) fn new(_batch_size: usize, _batch_interval_ms: u64) -> Self {
        Self {
            // Do not eagerly allocate from operator-controlled configuration.
            // The queue grows only as messages actually arrive.
            pending: VecDeque::new(),
            coalesce_credit: 0,
            #[cfg(test)]
            batch_size: _batch_size.min(crate::config::websocket::MAX_BATCH_SIZE),
            #[cfg(test)]
            batch_interval: Duration::from_millis(_batch_interval_ms),
            #[cfg(test)]
            last_flush: Instant::now(),
        }
    }

    /// Queue a message for batching
    pub(super) fn queue(&mut self, message: impl Into<QueuedOutbound>) {
        // Without timer batching the writer stages one row at a time, and
        // this queue keeps its capacity for the connection's life: the first
        // allocation holds one row, not the four a `VecDeque` would take
        // (#2019). A second row grows it as before.
        if self.pending.capacity() == 0 {
            self.pending.reserve_exact(1);
        }
        self.pending.push_back(message.into());
    }

    /// Check if batch should be flushed
    #[cfg(test)]
    pub(super) fn should_flush(&self) -> bool {
        // Flush if batch is full or time threshold exceeded
        self.pending.len() >= self.batch_size
            || (!self.pending.is_empty() && self.last_flush.elapsed() >= self.batch_interval)
    }

    /// Flush all pending messages at once (unit-test convenience; production
    /// sends drain incrementally via [`Self::pop_front`] so a cancelled write
    /// cannot lose the rest of the batch).
    #[cfg(test)]
    pub(super) fn flush(&mut self) -> Vec<QueuedOutbound> {
        self.last_flush = Instant::now();
        std::mem::take(&mut self.pending).into_iter().collect()
    }

    /// Record how many frames a live write carried (#2009). A write with more
    /// than one frame shows that this connection's fan-outs overlap, so the
    /// writer yields before its next [`COALESCE_YIELD_FLUSHES`] drains. Each
    /// write with one frame spends one of them. A connection whose writes
    /// carry one frame, such as a recipient with one sender, never yields.
    pub(super) fn note_live_write(&mut self, frames: usize) {
        self.coalesce_credit = if frames > 1 {
            COALESCE_YIELD_FLUSHES
        } else {
            self.coalesce_credit.saturating_sub(1)
        };
    }

    /// Whether the live writer yields before its next drain (#2009).
    pub(super) fn yields_before_drain(&self) -> bool {
        self.coalesce_credit > 0
    }

    /// Take the oldest pending message (FIFO), if any.
    pub(super) fn pop_front(&mut self) -> Option<QueuedOutbound> {
        self.pending.pop_front()
    }

    /// Get pending message count
    pub(super) fn len(&self) -> usize {
        self.pending.len()
    }

    /// Check if batch is empty
    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(super) fn oldest_reliable_enqueued_at(&self) -> Option<Instant> {
        self.pending
            .iter()
            .filter(|message| message.class() == Some(crate::protocol::DeliveryClass::Reliable))
            .map(|message| message.enqueued_at)
            .min()
    }

    pub(super) fn count_by_class(&self) -> [(crate::protocol::DeliveryClass, u64); 3] {
        let mut counts = [
            (crate::protocol::DeliveryClass::Reliable, 0u64),
            (crate::protocol::DeliveryClass::Latest, 0u64),
            (crate::protocol::DeliveryClass::Volatile, 0u64),
        ];
        for class in self.pending.iter().filter_map(QueuedOutbound::class) {
            match class {
                crate::protocol::DeliveryClass::Reliable => {
                    counts[0].1 = counts[0].1.saturating_add(1)
                }
                crate::protocol::DeliveryClass::Latest => {
                    counts[1].1 = counts[1].1.saturating_add(1)
                }
                crate::protocol::DeliveryClass::Volatile => {
                    counts[2].1 = counts[2].1.saturating_add(1)
                }
            }
        }
        counts
    }
}

/// Helper function to send a batch of messages
///
/// Messages are popped one at a time rather than taken out wholesale, so that
/// cancellation (the send task's close-signal select racing an in-flight
/// socket write) leaves every unsent message inside the batcher where the
/// finalize path can still flush or count it. Only the items of the write in
/// progress can be lost with the connection: one item, or up to
/// [`MAX_COALESCED_FRAMES`](super::sending::MAX_COALESCED_FRAMES) items of a
/// coalesced write (#1928). They may already be (partially) on the wire.
pub(super) async fn send_batch(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    batcher: &mut MessageBatcher,
    receiver: &mut OutboundReceiver,
    player_id: &PlayerId,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
    write_phase: WritePhase,
) -> Result<(), QueueWriteError> {
    let mut batch_size = 0_usize;
    while !batcher.is_empty() {
        loop {
            match receiver.try_recv_control() {
                Ok(Some(control)) => {
                    send_queued(
                        sender,
                        control,
                        batcher.oldest_reliable_enqueued_at(),
                        receiver,
                        player_id,
                        server,
                        close_signal,
                        ping_probe_state,
                        max_sojourn,
                        write_phase,
                    )
                    .await?;
                }
                Ok(None) => break,
                Err(TryReceiveError::AccountabilityFailed) => {
                    #[cfg(feature = "trace-validation")]
                    close_signal.record_trace(
                        crate::trace_validation::DeliveryTraceAction::Unsupported,
                        None,
                        Some("writer-accountability-failed"),
                    );
                    if close_signal.request_close(CloseReason::SlowConsumer) {
                        server
                            .metrics()
                            .increment_websocket_slow_consumer_disconnects();
                    }
                    return Err(QueueWriteError::AccountabilityFailed);
                }
                Err(TryReceiveError::Empty | TryReceiveError::Disconnected) => break,
            }
        }

        let Some(message) = batcher.pop_front() else {
            break;
        };
        // With timer batching off, a live data write also takes the
        // coalescible data already queued behind it (#1928). A close flush
        // keeps one write per item.
        if write_phase == WritePhase::Live && !server.config().websocket_config.enable_batching {
            send_coalesced(
                sender,
                batcher,
                receiver,
                message,
                player_id,
                server,
                close_signal,
                ping_probe_state,
                max_sojourn,
            )
            .await?;
        } else {
            send_queued(
                sender,
                message,
                batcher.oldest_reliable_enqueued_at(),
                receiver,
                player_id,
                server,
                close_signal,
                ping_probe_state,
                max_sojourn,
                write_phase,
            )
            .await?;
        }
        batch_size = batch_size.saturating_add(1);
    }
    // Only a real batch (2+ batcher messages) is a "batch". With batching off
    // the batcher holds one message per call; `send_coalesced` traces its own
    // multi-frame flushes.
    if batch_size > 1 {
        tracing::trace!(%player_id, batch_size, "Flushed message batch");
    }
    Ok(())
}

/// Write one item that the live writer loop received from the queue.
///
/// A control item is written at once. A data item goes through the batcher.
/// For a data item, the writer can yield once to the runtime, and then reads
/// the player id, both after the item is staged, so a cancelled yield or read
/// leaves it in the batcher, where teardown can still flush or count it. With
/// timer batching off, the yield lets runnable fan-outs queue their frames
/// before [`send_coalesced`] drains the queue, while the connection has
/// recently coalesced (#2009, see [`MessageBatcher::note_live_write`]).
#[allow(clippy::too_many_arguments)]
pub(super) async fn write_live_selection(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    batcher: &mut MessageBatcher,
    receiver: &mut OutboundReceiver,
    selected: QueuedOutbound,
    effective_player_id: &RwLock<PlayerId>,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
) -> Result<(), QueueWriteError> {
    if selected.is_control() {
        let player_id = *effective_player_id.read().await;
        return send_queued(
            sender,
            selected,
            None,
            receiver,
            &player_id,
            server,
            close_signal,
            ping_probe_state,
            max_sojourn,
            WritePhase::Live,
        )
        .await;
    }
    // The receiver holds a batch in the shared queue until it is ready, then
    // releases one item at a time. Never stage multiple undelivered data
    // messages outside the queue: keyed-latest coalescing and exact gap
    // reporting must still see every item not actively being written. The
    // one exception is an item that cannot join a coalesced write: it waits
    // here for the length of that write's flush (see `send_coalesced`).
    batcher.queue(selected);
    // With timer batching off, yield once before the drain while this
    // connection has recently coalesced (#2009). A fan-out that became
    // runnable with this writer then queues its frames for the same flush.
    // Without the yield, under load the writers and the fan-outs interleave,
    // each flush carries about one frame, and the extra writes keep the
    // server in that state. A connection that never coalesces skips the
    // yield, because it cannot gain a frame. The item is staged first, so a
    // cancelled yield leaves it in the batcher, as the player-id read below
    // does.
    if !server.config().websocket_config.enable_batching && batcher.yields_before_drain() {
        tokio::task::yield_now().await;
    }
    let player_id = *effective_player_id.read().await;
    send_batch(
        sender,
        batcher,
        receiver,
        &player_id,
        server,
        close_signal,
        ping_probe_state,
        max_sojourn,
        WritePhase::Live,
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueWriteError {
    SocketClosed,
    SojournExpired,
    AccountabilityFailed,
    OutboundMessageTooLarge,
}

pub(super) fn classify_send_error(
    error: SendMessageError,
    player_id: &PlayerId,
    close_signal: &ConnectionCloseSignal,
) -> QueueWriteError {
    match error {
        SendMessageError::MessageTooLarge { size, max } => {
            let initiated_close = close_signal.request_close(CloseReason::OutboundMessageTooLarge);
            tracing::warn!(
                %player_id,
                size,
                max,
                initiated_close,
                "Closing connection because an encoded outbound message exceeds the advertised limit"
            );
            QueueWriteError::OutboundMessageTooLarge
        }
        SendMessageError::SocketClosed | SendMessageError::Materialization => {
            QueueWriteError::SocketClosed
        }
    }
}

/// Most application payload bytes one coalesced write carries (#1928).
/// This is far below the transport's 128 KiB write buffer, so feeding a
/// small frame normally does not start a socket write before the batch's one
/// flush. The first item is not limited by this budget.
pub(super) const MAX_COALESCED_BYTES: usize = 32 * 1024;

/// The frame and payload length that a queued item adds to a coalesced write,
/// or `None` when the item must take the single-item path.
fn coalescible_frame(
    queued: &QueuedOutbound,
    receiver: &OutboundReceiver,
    recipient_format: crate::protocol::GameDataEncoding,
    player_id: &PlayerId,
    max_outbound_message_size: usize,
) -> Option<(Message, usize)> {
    if !queued.is_coalescible(recipient_format) {
        return None;
    }
    let (message, relay_cache) = match &queued.payload {
        OutboundPayload::Message(message) => (message.as_ref(), None),
        OutboundPayload::Data(delivery) => (delivery.message(), delivery.relay_frame_cache()),
        OutboundPayload::DeliveryReport(_) => return None,
    };
    let (preflight, _) = preflight_relay_limited(
        message,
        receiver.wire_profile(),
        receiver.member_index(queued.generation()),
        relay_cache,
        max_outbound_message_size,
    );
    if !matches!(preflight, BinaryFallbackPreflight::NotNeeded) {
        return None;
    }
    let Ok(OutboundProjection::Frame(frame)) = project_outbound_frame(
        message,
        relay_cache,
        player_id,
        receiver.wire_profile(),
        preflight,
        max_outbound_message_size,
    ) else {
        return None;
    };
    let payload_len = feedable_payload_len(&frame, max_outbound_message_size)?;
    Some((frame, payload_len))
}

/// Write a selected data item and the coalescible items queued behind it
/// with one socket flush (#1928).
///
/// The caller selected `first` and drained queued control first, as
/// [`send_batch`] does. The writer never waits for more items: it takes only items already queued
/// (the live writer can yield once before it calls this, see [`write_live_selection`]),
/// stops at queued control, and stops at
/// [`MAX_COALESCED_FRAMES`](super::sending::MAX_COALESCED_FRAMES) items or
/// [`MAX_COALESCED_BYTES`]. The sink is ready before each pop, so an item
/// stays queued until the sink can take it.
///
/// A later item that cannot join leaves the queue for the length of one
/// flush: it waits in `batcher`, where `Latest` supersession and lossy
/// shedding cannot reach it. Teardown still counts it, and the batch deadline
/// covers it.
///
/// `first` takes the single-item path ([`send_queued`]) when it is not
/// coalescible, when less than half of its sojourn budget is left (the batch
/// would share that deadline), when a pending unsupported-format report must
/// go first,
/// when an earlier report write left the wire position unknown (the single
/// path refuses to write), or when `batcher` is not empty: a staged item goes
/// before anything still queued, so no queued item may join a write ahead of
/// it.
/// A later item that cannot join goes to `batcher` before the flush awaits;
/// the caller writes it next, and teardown counts it if the flush is
/// cancelled. Accounting is [`BatchAccounting`]: one flush resolves every
/// item, and a cancelled write fences the queue and abandons every item.
/// Each write records its frame count in `batcher`
/// ([`MessageBatcher::note_live_write`]): the coalesced write after its flush,
/// the single-item path before its write.
///
/// [`send_batch`] does not use this writer for close-flush writes. On a
/// connection with a delivery-trace recorder, the first item records
/// `WriterStart`, each item that joins records `WriterFeed`, and a written
/// batch records one `WriterDrain` per item, in order.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_coalesced(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    batcher: &mut MessageBatcher,
    receiver: &OutboundReceiver,
    first: QueuedOutbound,
    player_id: &PlayerId,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
) -> Result<(), QueueWriteError> {
    let max_outbound_message_size = server.config().max_outbound_message_size;
    let recipient_format = receiver.game_data_format();
    let batch_started_at = Instant::now();
    // Every queued item that can join this batch is still queued here, and an
    // item queued later has a later deadline, so this deadline covers the
    // whole batch. A later lossy item has the same write-progress deadline.
    let deadline = queued_write_deadline(
        &first,
        batcher.oldest_reliable_enqueued_at(),
        receiver,
        max_sojourn,
        batch_started_at,
        false,
    );
    // The whole batch shares that deadline. When less than half of the
    // sojourn budget is left, write the item alone, so fresh items behind it
    // keep their own deadlines, as with one write per item.
    let near_deadline = deadline.is_some_and(|deadline| {
        deadline
            .saturating_duration_since(batch_started_at)
            .saturating_mul(2)
            < max_sojourn
    });
    let first_frame = if near_deadline
        || !batcher.is_empty()
        || receiver.has_pending_unsupported_report()
        || receiver.report_write_is_ambiguous()
    {
        None
    } else {
        coalescible_frame(
            &first,
            receiver,
            recipient_format,
            player_id,
            max_outbound_message_size,
        )
    };
    let Some((first_frame, first_len)) = first_frame else {
        batcher.note_live_write(1);
        return send_queued(
            sender,
            first,
            batcher.oldest_reliable_enqueued_at(),
            receiver,
            player_id,
            server,
            close_signal,
            ping_probe_state,
            max_sojourn,
            WritePhase::Live,
        )
        .await;
    };
    let mut batch = BatchAccounting::new(receiver, server, *player_id);
    if !batch.push(first.class(), first_len) {
        // A new batch always has room. If it had none, the single-item path
        // still writes and accounts the item.
        batcher.note_live_write(1);
        return send_queued(
            sender,
            first,
            batcher.oldest_reliable_enqueued_at(),
            receiver,
            player_id,
            server,
            close_signal,
            ping_probe_state,
            max_sojourn,
            WritePhase::Live,
        )
        .await;
    }
    #[cfg(feature = "trace-validation")]
    let mut trace_writes: Vec<u64> = traced_message(&first)
        .and_then(|message| close_signal.start_trace_write(message, false))
        .into_iter()
        .collect();
    drop(first);
    let write = async {
        outbound_sink_ready(sender, player_id).await?;
        start_send_outbound_frame(sender, first_frame, player_id)?;
        let mut payload_bytes = first_len;
        while batch.has_room() && payload_bytes < MAX_COALESCED_BYTES {
            outbound_sink_ready(sender, player_id).await?;
            // Queued control, a barrier, and an accountability failure all
            // end the batch. The writer loop's next receive handles them.
            let Ok(Some(item)) = receiver.try_recv_coalescible(recipient_format) else {
                break;
            };
            match coalescible_frame(
                &item,
                receiver,
                recipient_format,
                player_id,
                max_outbound_message_size,
            ) {
                Some((frame, payload_len))
                    if payload_bytes.saturating_add(payload_len) <= MAX_COALESCED_BYTES =>
                {
                    // The loop checked for room before the pop. If the batch
                    // still refuses the item, the next write takes it.
                    if !batch.push(item.class(), payload_len) {
                        batcher.queue(item);
                        break;
                    }
                    #[cfg(feature = "trace-validation")]
                    if let Some(delivery_id) = traced_message(&item)
                        .and_then(|message| close_signal.feed_trace_write(message))
                    {
                        trace_writes.push(delivery_id);
                    }
                    start_send_outbound_frame(sender, frame, player_id)?;
                    payload_bytes = payload_bytes.saturating_add(payload_len);
                }
                _ => {
                    batcher.queue(item);
                    break;
                }
            }
        }
        flush_outbound_frames(sender, player_id).await
    };
    let result = if max_sojourn.is_zero() {
        write.await
    } else {
        complete_selected_write(
            deadline,
            std::pin::pin!(write),
            player_id,
            server,
            close_signal,
            max_sojourn,
        )
        .await?
    };
    result.map_err(|error| classify_send_error(error, player_id, close_signal))?;
    let frames = batch.len();
    batcher.note_live_write(frames);
    let payload_bytes = batch.complete_written();
    charge_egress_bytes(&server.metrics(), Some(payload_bytes));
    server.metrics().record_websocket_flush_frames(frames);
    record_outbound_probe_activity(ping_probe_state, Instant::now());
    #[cfg(feature = "trace-validation")]
    for delivery_id in trace_writes {
        close_signal.finish_trace_write(delivery_id, false);
    }
    if frames > 1 {
        tracing::trace!(%player_id, frames, payload_bytes, "Flushed coalesced write");
    }
    Ok(())
}

/// The message a delivery trace correlates a queued item by. A delivery
/// report never entered the traced queue.
#[cfg(feature = "trace-validation")]
fn traced_message(queued: &QueuedOutbound) -> Option<&ServerMessage> {
    match &queued.payload {
        OutboundPayload::Message(message) => Some(message),
        OutboundPayload::Data(delivery) => Some(delivery.message()),
        OutboundPayload::DeliveryReport(_) => None,
    }
}

/// Whether a queued item belongs to the live writer loop or the bounded final
/// flush after a close request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WritePhase {
    Live,
    CloseFlush,
}

fn queued_write_deadline(
    queued: &QueuedOutbound,
    oldest_reliable_batched: Option<Instant>,
    receiver: &OutboundReceiver,
    max_sojourn: Duration,
    write_started_at: Instant,
    known_unsupported: bool,
) -> Option<Instant> {
    let selected_deadline = if known_unsupported {
        // This payload has a known accounted-drop outcome. Its report uses
        // write progress rather than this payload's queue age. Other unresolved
        // reliable rows still bound the writer below.
        deadline_after(write_started_at, max_sojourn)
    } else {
        match queued.class() {
            Some(crate::protocol::DeliveryClass::Reliable) => {
                deadline_after(queued.enqueued_at, max_sojourn)
            }
            // Control traffic owns its queue-age deadline. In particular, a fresh
            // DeliveryReport must not inherit the age of stale lossy data.
            // A causal DeliveryReport carrier is the one exception to that
            // queue-age rule: the queue deliberately parks it at the control-lane
            // tail (fresh control is inserted ahead of it; gap appends and
            // advisory refreshes mutate it in place without re-stamping), so its
            // queue age measures the server's own parking decision rather than
            // recipient progress. Expiring it by write progress — like the lossy
            // classes — keeps a healthy recipient alive for the whole parked
            // window, while a genuinely stalled write still evicts through this
            // same budget and non-report control items keep their queue-age
            // deadlines.
            None if matches!(&queued.payload, OutboundPayload::DeliveryReport(_)) => {
                deadline_after(write_started_at, max_sojourn)
            }
            None => deadline_after(queued.enqueued_at, max_sojourn),
            // Latest/volatile queue age is resolved by their explicit loss policy.
            // Once selected, retain a bounded write-progress budget so a peer that
            // stops reading cannot wedge the sole socket writer forever.
            Some(
                crate::protocol::DeliveryClass::Latest | crate::protocol::DeliveryClass::Volatile,
            ) => deadline_after(write_started_at, max_sojourn),
        }
    };
    // Priority and lossy writes cannot extend unresolved reliable delivery.
    // Only reliable age contributes: stale lossy data and parked reports keep
    // their own progress policies. Include data staged outside the shared queue.
    let reliable_deadline = receiver
        .oldest_reliable_enqueued_at()
        .into_iter()
        .chain(oldest_reliable_batched)
        .min()
        .and_then(|oldest| deadline_after(oldest, max_sojourn));
    selected_deadline.into_iter().chain(reliable_deadline).min()
}

/// Bound the whole live writer, including waits and writes that bypass queued
/// selection. Request the close before dropping the operation so cancellation
/// cannot let a competing heartbeat claim a different close reason.
///
/// The caller pins `expired`: a future taken by value would be stored twice,
/// once as the argument and once where it is pinned, for as long as the
/// writer lives (#2019).
pub(super) async fn guard_reliable_sojourn<F, G>(
    expired: std::pin::Pin<&mut G>,
    operation: std::pin::Pin<&mut F>,
    player_id: &PlayerId,
    server: &EnhancedGameServer,
    close_signal: &ConnectionCloseSignal,
    max_sojourn: Duration,
) -> Result<F::Output, QueueWriteError>
where
    F: Future,
    G: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = expired => {
            request_sojourn_close(player_id, server, close_signal, max_sojourn);
            Err(QueueWriteError::SojournExpired)
        },
        result = operation => Ok(result),
    }
}

fn request_sojourn_close(
    player_id: &PlayerId,
    server: &EnhancedGameServer,
    close_signal: &ConnectionCloseSignal,
    max_sojourn: Duration,
) {
    #[cfg(feature = "trace-validation")]
    close_signal.record_trace(
        crate::trace_validation::DeliveryTraceAction::Unsupported,
        None,
        Some("writer-sojourn-expired"),
    );
    let initiated_close = close_signal.request_close(CloseReason::SlowConsumer);
    if initiated_close {
        server
            .metrics()
            .increment_websocket_slow_consumer_disconnects();
    }
    tracing::warn!(
        %player_id,
        max_sojourn_ms = u64::try_from(max_sojourn.as_millis()).unwrap_or(u64::MAX),
        initiated_close,
        "Outbound message exceeded the maximum queue sojourn; closing recipient"
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn complete_selected_write<F>(
    deadline: Option<Instant>,
    write: std::pin::Pin<&mut F>,
    player_id: &PlayerId,
    server: &EnhancedGameServer,
    close_signal: &ConnectionCloseSignal,
    max_sojourn: Duration,
) -> Result<F::Output, QueueWriteError>
where
    F: Future,
{
    match complete_before_optional_deadline(deadline, write).await {
        Ok(result) => Ok(result),
        Err(_) => {
            request_sojourn_close(player_id, server, close_signal, max_sojourn);
            Err(QueueWriteError::SojournExpired)
        }
    }
}

/// Materialize and write one queued delivery report, advancing its counter
/// frontier only after the sink's send/flush future succeeds.
///
/// Cancellation leaves the frontier unchanged and marks the report's socket
/// position ambiguous. The sticky fence prevents teardown from writing later
/// reports against an unconfirmed frontier or exposing later game data.
async fn write_queued_report<F, Fut>(
    receiver: &OutboundReceiver,
    mut report: DeliveryReportPayload,
    write: F,
) -> Result<SendDisposition, SendMessageError>
where
    F: FnOnce(Arc<ServerMessage>) -> Fut,
    Fut: Future<Output = Result<SendDisposition, SendMessageError>>,
{
    if receiver.report_write_is_ambiguous() {
        return Err(SendMessageError::SocketClosed);
    }
    receiver.prepare_report_for_wire(&mut report);
    let per_class = report.per_class;
    let report_write = receiver.begin_report_write();
    let disposition = match write(Arc::new(ServerMessage::DeliveryReport(Box::new(report)))).await {
        Ok(disposition) => disposition,
        Err(error @ SendMessageError::MessageTooLarge { .. }) => {
            report_write.resolve();
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if disposition == SendDisposition::Written {
        receiver.confirm_report_written(per_class);
    }
    report_write.resolve();
    Ok(disposition)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_queued(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    queued: QueuedOutbound,
    oldest_reliable_batched: Option<Instant>,
    receiver: &OutboundReceiver,
    player_id: &PlayerId,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    max_sojourn: Duration,
    write_phase: WritePhase,
) -> Result<(), QueueWriteError> {
    #[cfg(feature = "trace-validation")]
    let trace_write = traced_message(&queued).and_then(|message| {
        close_signal.start_trace_write(message, write_phase == WritePhase::CloseFlush)
    });
    let class = queued.class();
    let metadata = queued.metadata;
    let write_started_at = Instant::now();
    let max_outbound_message_size = server.config().max_outbound_message_size;
    let recipient = receiver.wire_profile();
    let member_index = receiver.member_index(queued.generation());
    let (fallback_preflight, codec_withheld) = match &queued.payload {
        OutboundPayload::Message(message) => preflight_relay_limited(
            message,
            recipient,
            member_index,
            None,
            max_outbound_message_size,
        ),
        OutboundPayload::Data(delivery) => preflight_relay_limited(
            delivery.message(),
            recipient,
            member_index,
            delivery.relay_frame_cache(),
            max_outbound_message_size,
        ),
        OutboundPayload::DeliveryReport(_) => (BinaryFallbackPreflight::NotNeeded, None),
    };
    // Every queued item reaches this path once, so each withheld codec
    // delivery counts once (#2057).
    if let Some(reason) = codec_withheld {
        server.metrics().increment_codec_frames_withheld(reason);
    }
    let deadline = queued_write_deadline(
        &queued,
        oldest_reliable_batched,
        receiver,
        max_sojourn,
        write_started_at,
        fallback_preflight.is_unsupported(),
    );
    let carries_queued_report = matches!(queued.payload, OutboundPayload::DeliveryReport(_));
    // Exact accounting owns the head of the stream: a coalesced
    // unsupported-format report must reach this recipient before the next
    // delivered frame, because a recipient may not observe delivered data that
    // skips sequences it was never told about. Two items are handled
    // differently:
    //
    // - another undeliverable payload keeps coalescing instead, which is what
    //   collapses a burst into one report;
    // - a queued `DeliveryReport` is stamped against the wire frontier
    //   immediately before this write, so the flush follows it rather than
    //   preceding it: a flush in front would move a counter that the very next
    //   frame then reports as lower.
    let flush_before = !fallback_preflight.is_unsupported() && !carries_queued_report;
    let mut accounting = SendAccounting::new(receiver, server, ping_probe_state, *player_id, class);
    let write = async {
        if flush_before
            && write_pending_unsupported_report(
                sender,
                receiver,
                player_id,
                max_outbound_message_size,
                &server.metrics(),
            )
            .await?
        {
            record_outbound_probe_activity(ping_probe_state, Instant::now());
        }
        let disposition = match queued.payload {
            OutboundPayload::Message(message) => {
                send_single_message(
                    sender,
                    message,
                    None,
                    player_id,
                    recipient,
                    fallback_preflight,
                    metadata,
                    &mut accounting,
                )
                .await?
            }
            OutboundPayload::Data(delivery) => {
                send_single_message_ref(
                    sender,
                    delivery.message(),
                    delivery.relay_frame_cache(),
                    player_id,
                    recipient,
                    fallback_preflight,
                    metadata,
                    &mut accounting,
                )
                .await?
            }
            OutboundPayload::DeliveryReport(report) => {
                let disposition = write_queued_report(receiver, *report, |message| {
                    send_single_message(
                        sender,
                        message,
                        None,
                        player_id,
                        recipient,
                        fallback_preflight,
                        metadata,
                        &mut accounting,
                    )
                })
                .await?;
                if disposition == SendDisposition::Written {
                    accounting.complete_written();
                    record_outbound_probe_activity(ping_probe_state, Instant::now());
                }
                if write_pending_unsupported_report(
                    sender,
                    receiver,
                    player_id,
                    max_outbound_message_size,
                    &server.metrics(),
                )
                .await?
                {
                    record_outbound_probe_activity(ping_probe_state, Instant::now());
                }
                disposition
            }
        };
        Ok(disposition)
    };
    let result = if max_sojourn.is_zero() {
        write
            .await
            .map_err(|error| classify_send_error(error, player_id, close_signal))
    } else {
        complete_selected_write(
            deadline,
            std::pin::pin!(write),
            player_id,
            server,
            close_signal,
            max_sojourn,
        )
        .await?
        .map_err(|error| classify_send_error(error, player_id, close_signal))
    };
    let disposition = match result {
        Ok(disposition) => disposition,
        Err(QueueWriteError::OutboundMessageTooLarge) => {
            accounting.complete_rejected_before_write();
            return Err(QueueWriteError::OutboundMessageTooLarge);
        }
        Err(error) => return Err(error),
    };
    if disposition == SendDisposition::Written && write_phase == WritePhase::Live {
        // A single-item live write flushes one frame (#1928).
        server.metrics().record_websocket_flush_frames(1);
    }
    finish_send_accounting(
        disposition,
        &mut accounting,
        ping_probe_state,
        close_signal,
        #[cfg(feature = "trace-validation")]
        trace_write,
        write_phase,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_send_accounting(
    disposition: SendDisposition,
    accounting: &mut SendAccounting<'_>,
    ping_probe_state: &lite_watch::Sender<PingProbeState>,
    close_signal: &ConnectionCloseSignal,
    #[cfg(feature = "trace-validation")] trace_write: Option<u64>,
    write_phase: WritePhase,
) {
    if disposition != SendDisposition::Written {
        #[cfg(feature = "trace-validation")]
        close_signal.record_trace(
            crate::trace_validation::DeliveryTraceAction::Unsupported,
            None,
            Some("writer-accounted-drop"),
        );
        return;
    }

    if accounting.is_resolved() {
        return;
    }

    accounting.complete_written();
    record_outbound_probe_activity(ping_probe_state, Instant::now());
    #[cfg(feature = "trace-validation")]
    if let Some(delivery_id) = trace_write {
        close_signal.finish_trace_write(delivery_id, write_phase == WritePhase::CloseFlush);
    }

    #[cfg(not(feature = "trace-validation"))]
    let _ = (close_signal, write_phase);
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::coordination::outbound_queue::{channel, DataDeliveryMetadata, OutboundData};
    use crate::database::DatabaseConfig;
    use crate::protocol::{DeliveryClass, DeliveryCountersByClass, GameDataEncoding, RoomId};
    use crate::server::ServerConfig;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// #2009: a write with more than one frame sets the credit to
    /// [`COALESCE_YIELD_FLUSHES`]; each 1-frame write spends one unit.
    #[test]
    fn coalesce_credit_refills_on_multi_frame_writes_and_drains_on_single_frames() {
        let mut batcher = MessageBatcher::new(1, 1);
        assert!(!batcher.yields_before_drain());
        batcher.note_live_write(1);
        assert!(
            !batcher.yields_before_drain(),
            "1-frame writes set no credit"
        );
        batcher.note_live_write(2);
        for spent in 1..COALESCE_YIELD_FLUSHES {
            batcher.note_live_write(1);
            assert!(batcher.yields_before_drain(), "credit left after {spent}");
        }
        batcher.note_live_write(1);
        assert!(!batcher.yields_before_drain(), "16 1-frame writes spend it");
        batcher.note_live_write(5);
        batcher.note_live_write(1);
        batcher.note_live_write(3);
        for _ in 1..COALESCE_YIELD_FLUSHES {
            batcher.note_live_write(1);
        }
        assert!(
            batcher.yields_before_drain(),
            "a later 3-frame write refills it"
        );
        batcher.note_live_write(0);
        assert!(!batcher.yields_before_drain());
    }

    async fn test_server() -> Arc<EnhancedGameServer> {
        EnhancedGameServer::new(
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
        .expect("construct selected-write test server")
    }

    fn data(class: DeliveryClass, seq: u64) -> OutboundData {
        let from_player = PlayerId::from_u128(1);
        let room_id = RoomId::from_u128(2);
        let key = (class == DeliveryClass::Latest).then_some(1);
        OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player,
                data: json!({ "seq": seq }),
                seq: Some(seq),
                epoch: Some(1),
                class: Some(class),
                key,
                sender_index: None,
            }),
            DataDeliveryMetadata {
                class,
                key,
                from_player,
                room_id,
                epoch: 1,
                seq,
            },
        )
    }

    fn unsupported_binary_data(seq: u64) -> OutboundData {
        let from_player = PlayerId::from_u128(1);
        let room_id = RoomId::from_u128(2);
        OutboundData::new(
            Arc::new(ServerMessage::GameDataBinary {
                from_player,
                encoding: GameDataEncoding::MessagePack,
                payload: bytes::Bytes::from_static(&[0xc1]),
                seq: Some(seq),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            }),
            DataDeliveryMetadata {
                class: DeliveryClass::Reliable,
                key: None,
                from_player,
                room_id,
                epoch: 1,
                seq,
            },
        )
    }

    fn report_frontier(receiver: &OutboundReceiver) -> DeliveryCountersByClass {
        let mut probe = DeliveryReportPayload::default();
        receiver.prepare_report_for_wire(&mut probe);
        probe.per_class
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
    #[tokio::test]
    async fn written_report_with_resolved_accounting_is_not_traced_as_unsupported() {
        let server = test_server().await;
        let (_tx, receiver) = channel(1, 1);
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let trace = Arc::new(
            crate::trace_validation::DeliveryTraceRecorder::new("queued-report", 1)
                .expect("valid trace recorder"),
        );
        let (close, _listener) = ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));
        let mut accounting = SendAccounting::new(
            &receiver,
            &server,
            &probe_state,
            PlayerId::from_u128(1),
            None,
        );
        accounting.complete_written();

        finish_send_accounting(
            SendDisposition::Written,
            &mut accounting,
            &probe_state,
            &close,
            None,
            WritePhase::Live,
        );

        assert!(
            !trace_actions(&trace)
                .iter()
                .any(|action| action == "Unsupported"),
            "an already-accounted queued delivery report must remain a successful write"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn selected_write_expires_at_or_after_deadline_without_completing_accounting() {
        for (advance_by, context) in [
            (Duration::from_millis(10), "exact deadline"),
            (Duration::from_millis(11), "after deadline"),
        ] {
            let server = test_server().await;
            let player_id = PlayerId::from_u128(1);
            let (close, close_listener) = ConnectionCloseSignal::channel();
            let (release, gate) = tokio::sync::oneshot::channel();
            let completed = Arc::new(AtomicBool::new(false));
            let completed_by_write = Arc::clone(&completed);
            let write = async move {
                gate.await.expect("selected-write gate released");
                completed_by_write.store(true, Ordering::Release);
            };
            let deadline = Instant::now() + Duration::from_millis(10);
            let write = std::pin::pin!(write);
            let mut selected = Box::pin(complete_selected_write(
                Some(deadline),
                write,
                &player_id,
                &server,
                &close,
                Duration::from_millis(10),
            ));

            assert!(
                futures_util::poll!(&mut selected).is_pending(),
                "{context}: selected write must first be pending"
            );
            tokio::time::advance(advance_by).await;
            release.send(()).expect("make selected write ready");

            assert_eq!(
                selected.await,
                Err(QueueWriteError::SojournExpired),
                "{context}: selected write must fail with the production outcome"
            );
            assert!(
                !completed.load(Ordering::Acquire),
                "{context}: expired socket work must be cancelled before accounting can complete"
            );
            assert_eq!(
                close_listener.requested_reason(),
                Some(CloseReason::SlowConsumer),
                "{context}: selected-write expiry must own close 4002"
            );
            assert_eq!(
                server
                    .metrics()
                    .websocket_slow_consumer_disconnects
                    .load(Ordering::Relaxed),
                1,
                "{context}: the winning expiry must increment its metric exactly once"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn selected_write_completes_strictly_before_deadline() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(1);
        let (close, close_listener) = ConnectionCloseSignal::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(10);
        let gate = std::pin::pin!(gate);
        let mut selected = Box::pin(complete_selected_write(
            Some(deadline),
            gate,
            &player_id,
            &server,
            &close,
            Duration::from_millis(10),
        ));

        assert!(
            futures_util::poll!(&mut selected).is_pending(),
            "selected write must first be pending"
        );
        tokio::time::advance(Duration::from_millis(9)).await;
        release.send(()).expect("make selected write ready");

        assert_eq!(selected.await, Ok(Ok(())));
        assert_eq!(
            close_listener.requested_reason(),
            None,
            "healthy completion must not request a close"
        );
        assert_eq!(
            server
                .metrics()
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_sojourn_deadline_does_not_expire_selected_write() {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(1);
        let (close, close_listener) = ConnectionCloseSignal::channel();

        assert_eq!(
            complete_selected_write(
                None,
                std::pin::pin!(async { 7 }),
                &player_id,
                &server,
                &close,
                Duration::MAX,
            )
            .await,
            Ok(7),
            "deadline overflow must not turn a fresh write into slow-consumer expiry"
        );
        assert_eq!(close_listener.requested_reason(), None);
        assert_eq!(
            server
                .metrics()
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed),
            0
        );
    }

    /// Issue #218: exercise the production seam used by `send_queued` with a
    /// deterministically controlled socket-send future. The first poll proves
    /// preparation has happened while confirmation has not; success confirms,
    /// while both an explicit send error and cancellation leave the frontier
    /// untouched.
    #[tokio::test]
    async fn queued_report_frontier_confirms_only_after_send_flush_success() {
        let (_tx, receiver) = channel(1, 1);
        let mut baseline = DeliveryCountersByClass::default();
        baseline.latest.superseded = 7;
        receiver.confirm_report_written(baseline);

        let mut successful_report = DeliveryReportPayload::default();
        successful_report.per_class.latest.dropped_full = 3;
        let expected_success = DeliveryCountersByClass {
            latest: crate::protocol::LatestDeliveryCounters {
                superseded: 7,
                dropped_full: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let observed = Arc::new(Mutex::new(None));
        let observed_by_write = Arc::clone(&observed);
        let (release_send, await_send) = tokio::sync::oneshot::channel();
        let mut write = Box::pin(write_queued_report(
            &receiver,
            successful_report,
            move |message| {
                let observed = Arc::clone(&observed_by_write);
                async move {
                    let ServerMessage::DeliveryReport(report) = message.as_ref() else {
                        panic!("queued-report seam wrote a non-report message");
                    };
                    *observed.lock().expect("observed-report mutex poisoned") =
                        Some(report.per_class);
                    await_send.await.expect("test send gate released");
                    Ok(SendDisposition::Written)
                }
            },
        ));

        assert!(
            futures_util::poll!(&mut write).is_pending(),
            "the controlled socket send must remain in flight"
        );
        assert_eq!(
            *observed.lock().expect("observed-report mutex poisoned"),
            Some(expected_success),
            "the report must be prepared before its socket write starts"
        );
        assert_eq!(
            report_frontier(&receiver),
            baseline,
            "the frontier must not move while send/flush is pending"
        );

        release_send.send(()).expect("release controlled send");
        assert_eq!(write.await, Ok(SendDisposition::Written));
        assert_eq!(
            report_frontier(&receiver),
            expected_success,
            "a successful send/flush must confirm the prepared frontier"
        );

        assert_eq!(
            write_queued_report(&receiver, DeliveryReportPayload::default(), |_| async {
                Err(SendMessageError::MessageTooLarge { size: 2, max: 1 })
            })
            .await,
            Err(SendMessageError::MessageTooLarge { size: 2, max: 1 })
        );
        assert!(
            !receiver.report_write_is_ambiguous(),
            "a prewrite size rejection has no retained frame"
        );

        let before_failure = report_frontier(&receiver);
        let mut failed_report = DeliveryReportPayload::default();
        failed_report.per_class.volatile.dropped = 2;
        assert_eq!(
            write_queued_report(&receiver, failed_report, |_| async {
                Err(SendMessageError::SocketClosed)
            })
            .await,
            Err(SendMessageError::SocketClosed)
        );
        assert_eq!(
            report_frontier(&receiver),
            before_failure,
            "a failed socket send must not confirm its report"
        );

        assert!(receiver.report_write_is_ambiguous());
        assert!(receiver.abandoned_in_flight_write());
        let (_tx, receiver) = channel(1, 1);
        receiver.confirm_report_written(before_failure);

        let mut accounted_drop = DeliveryReportPayload::default();
        accounted_drop.per_class.volatile.dropped = 4;
        assert_eq!(
            write_queued_report(&receiver, accounted_drop, |_| async {
                Ok(SendDisposition::AccountedDrop)
            })
            .await,
            Ok(SendDisposition::AccountedDrop)
        );
        assert_eq!(
            report_frontier(&receiver),
            before_failure,
            "a non-written disposition must not confirm its report"
        );

        let mut cancelled_report = DeliveryReportPayload::default();
        cancelled_report.per_class.reliable.abandoned = 5;
        let mut cancelled_write =
            Box::pin(write_queued_report(&receiver, cancelled_report, |_| {
                std::future::pending()
            }));
        assert!(
            futures_util::poll!(&mut cancelled_write).is_pending(),
            "the cancellation boundary must be reached without timing"
        );
        drop(cancelled_write);
        assert_eq!(
            report_frontier(&receiver),
            before_failure,
            "cancelling an in-flight socket send must not confirm its report"
        );
        assert!(receiver.report_write_is_ambiguous());
        assert!(receiver.abandoned_in_flight_write());
        assert_eq!(
            write_queued_report(&receiver, DeliveryReportPayload::default(), |_| async {
                panic!("a terminally ambiguous report must never reach another socket write")
            })
            .await,
            Err(SendMessageError::SocketClosed)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resident_reliable_age_bounds_every_selected_write() {
        let (tx, rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(DeliveryClass::Reliable, 1))
            .expect("enqueue reliable data");
        let oldest = rx.oldest_reliable_enqueued_at().expect("reliable age");
        tokio::time::advance(Duration::from_secs(10)).await;
        let control = QueuedOutbound::test_control(Arc::new(ServerMessage::RoomLeft));
        let mut report = control.clone();
        report.payload = OutboundPayload::DeliveryReport(Box::default());
        let mut selected = vec![("control", control, false), ("report", report, false)];
        let (selected_tx, mut selected_rx) = channel(4, 4);
        selected_tx.set_protocol_version(3);
        for (name, class) in [
            ("reliable", DeliveryClass::Reliable),
            ("latest", DeliveryClass::Latest),
            ("volatile", DeliveryClass::Volatile),
        ] {
            selected_tx
                .try_enqueue_data(data(class, 2))
                .expect("valid selected data");
            selected.push((name, selected_rx.try_recv().expect("selected data"), false));
        }
        selected_tx
            .try_enqueue_data(unsupported_binary_data(3))
            .expect("selected unsupported reliable data");
        selected.push((
            "unsupported",
            selected_rx.try_recv().expect("unsupported data"),
            true,
        ));
        for (name, queued, known_unsupported) in selected {
            assert_eq!(
                queued_write_deadline(
                    &queued,
                    None,
                    &rx,
                    Duration::from_secs(15),
                    Instant::now(),
                    known_unsupported,
                ),
                Some(oldest + Duration::from_secs(15)),
                "{name}: selected traffic cannot extend unrelated reliable delivery"
            );
            assert_eq!(
                queued_write_deadline(
                    &queued,
                    Some(oldest),
                    &selected_rx,
                    Duration::from_secs(15),
                    Instant::now(),
                    known_unsupported
                ),
                Some(oldest + Duration::from_secs(15)),
                "{name}: staged reliable data also bounds selected writes"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writer_deadlines_are_partitioned_by_delivery_class() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(DeliveryClass::Volatile, 1))
            .expect("enqueue stale volatile data");
        let stale_volatile_at = rx.oldest_enqueued_at().expect("volatile timestamp");
        tokio::time::advance(Duration::from_secs(10)).await;

        let control = QueuedOutbound::test_control(Arc::new(ServerMessage::RoomLeft));
        let control_started_at = Instant::now();
        assert_eq!(
            queued_write_deadline(
                &control,
                None,
                &rx,
                Duration::from_secs(15),
                control_started_at,
                false,
            ),
            Some(control.enqueued_at + Duration::from_secs(15)),
            "fresh control must not inherit stale volatile age"
        );

        assert_eq!(
            queued_write_deadline(
                &control,
                None,
                &rx,
                Duration::MAX,
                control_started_at,
                false,
            ),
            None,
            "an unrepresentable internal duration remains beyond the process lifetime"
        );

        let volatile = rx.recv().await.expect("queue open").expect("volatile data");
        let volatile_started_at = Instant::now();
        assert_eq!(volatile.enqueued_at, stale_volatile_at);
        assert_eq!(
            queued_write_deadline(
                &volatile,
                None,
                &rx,
                Duration::from_secs(15),
                volatile_started_at,
                false,
            ),
            Some(volatile_started_at + Duration::from_secs(15)),
            "lossy queue age must not trigger recipient eviction"
        );

        tx.try_enqueue_data(data(DeliveryClass::Reliable, 2))
            .expect("enqueue reliable data");
        let reliable = rx.recv().await.expect("queue open").expect("reliable data");
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(
            queued_write_deadline(
                &reliable,
                None,
                &rx,
                Duration::from_secs(15),
                Instant::now(),
                false,
            ),
            Some(reliable.enqueued_at + Duration::from_secs(15)),
            "reliable delivery must retain its end-to-end sojourn ceiling"
        );

        tx.try_enqueue_data(unsupported_binary_data(3))
            .expect("enqueue unsupported reliable binary data");
        let unsupported = rx
            .recv()
            .await
            .expect("queue open")
            .expect("unsupported data");
        tokio::time::advance(Duration::from_secs(10)).await;
        let report_write_started_at = Instant::now();
        assert_eq!(
            queued_write_deadline(
                &unsupported,
                None,
                &rx,
                Duration::from_secs(15),
                report_write_started_at,
                true,
            ),
            Some(report_write_started_at + Duration::from_secs(15)),
            "a deterministic unsupported outcome must use report write progress, not reliable queue age"
        );
    }

    /// A causal `DeliveryReport` parked at the control-lane tail must not be
    /// evicted by its own queue age.
    ///
    /// The queue deliberately parks the trailing same-generation report (fresh
    /// control is inserted ahead of it; gap appends and advisory refreshes
    /// mutate it in place, keeping its original timestamp), so its queue age
    /// measures the server's own parking decision — sustained same-generation
    /// control progress — not recipient progress. Expiring the carrier by that
    /// age closes a fully healthy connection as a slow consumer exactly when a
    /// room is busiest, and the eviction kills the report together with every
    /// gap it carries. Its write deadline is therefore write progress, like the
    /// lossy classes: a genuinely stalled write still evicts through the same
    /// budget, and non-report control items keep their queue-age deadlines.
    #[tokio::test(start_paused = true)]
    async fn parked_delivery_report_expires_by_write_progress_not_queue_age() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        // Fill the data lane, then drop a volatile arrival: its lossy drop is
        // exactly how a causal gap report is born on the control lane.
        tx.try_enqueue_data(data(DeliveryClass::Reliable, 1))
            .expect("enqueue reliable data");
        let dropped = tx
            .try_enqueue_data(data(DeliveryClass::Volatile, 2))
            .expect("enqueue volatile arrival that must be dropped to create the gap report");
        assert_eq!(
            dropped.losses, 1,
            "precondition: the volatile arrival must be dropped to create the gap report"
        );

        let report = rx.recv().await.expect("queue open").expect("gap report");
        assert!(
            matches!(report.payload, OutboundPayload::DeliveryReport(_)),
            "precondition: the popped carrier must be the causal DeliveryReport"
        );

        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(
            queued_write_deadline(
                &report,
                None,
                &rx,
                Duration::from_secs(15),
                Instant::now(),
                false,
            ),
            rx.oldest_reliable_enqueued_at()
                .map(|at| at + Duration::from_secs(15)),
            "resident reliable data must still bound a parked report"
        );
        let reliable = rx
            .recv()
            .await
            .expect("queue open")
            .expect("reliable filler");
        assert_eq!(reliable.class(), Some(DeliveryClass::Reliable));
        // The filler has now left the queue and completed. Leaving it resident
        // would test reliable starvation, which must bound even a gap report.
        drop(reliable);
        rx.record_written(DeliveryClass::Reliable);
        assert!(rx.oldest_reliable_enqueued_at().is_none());

        // Simulate the parked window: same-generation control keeps overtaking
        // the report for longer than the whole sojourn budget while the writer
        // stays healthy.
        tokio::time::advance(Duration::from_secs(15)).await;
        let write_started_at = Instant::now();
        assert!(
            write_started_at.duration_since(report.enqueued_at) >= Duration::from_secs(15),
            "precondition: the parked carrier's queue age must already exceed the budget, \
             otherwise this pin does not exercise the eviction window"
        );
        assert_eq!(
            queued_write_deadline(
                &report,
                None,
                &rx,
                Duration::from_secs(15),
                write_started_at,
                false,
            ),
            Some(write_started_at + Duration::from_secs(15)),
            "a parked DeliveryReport must expire by write progress, not by the \
             queue age its own parking inflated"
        );
    }

    #[test]
    fn test_message_batcher_new() {
        let batcher = MessageBatcher::new(10, 16);
        assert_eq!(batcher.len(), 0);
        assert!(batcher.is_empty());
        assert!(!batcher.should_flush());
    }

    #[test]
    fn extreme_batch_size_does_not_panic_during_construction() {
        let batcher = std::panic::catch_unwind(|| MessageBatcher::new(usize::MAX, 16));
        assert!(batcher.is_ok());
    }

    #[test]
    fn test_message_batcher_queue() {
        let mut batcher = MessageBatcher::new(10, 16);
        let message = Arc::new(ServerMessage::PlayerLeft {
            player_id: uuid::Uuid::new_v4(),
            epoch: None,
            final_seq: None,
        });

        batcher.queue(message);
        assert_eq!(batcher.len(), 1);
        assert!(!batcher.is_empty());
    }

    #[test]
    fn test_message_batcher_flush_on_size() {
        let mut batcher = MessageBatcher::new(3, 1000); // Large interval, flush on size

        // Add messages up to batch size
        for _ in 0..2 {
            let message = Arc::new(ServerMessage::PlayerLeft {
                player_id: uuid::Uuid::new_v4(),
                epoch: None,
                final_seq: None,
            });
            batcher.queue(message);
        }

        assert_eq!(batcher.len(), 2);
        assert!(!batcher.should_flush()); // Not full yet

        // Add one more to reach batch size
        let message = Arc::new(ServerMessage::PlayerLeft {
            player_id: uuid::Uuid::new_v4(),
            epoch: None,
            final_seq: None,
        });
        batcher.queue(message);

        assert_eq!(batcher.len(), 3);
        assert!(batcher.should_flush()); // Should flush now

        // Test flush
        let messages = batcher.flush();
        assert_eq!(messages.len(), 3);
        assert_eq!(batcher.len(), 0);
        assert!(batcher.is_empty());
    }

    // Deterministic under the paused-clock runtime: the flush timer reads
    // `tokio::time::Instant`, so `advance(..)` drives the interval exactly — no
    // `thread::sleep`, so nothing can overshoot or be descheduled. This removes
    // the FLAKE-002 wall-clock dependence at the root rather than band-aiding it
    // with large intervals; one batcher exercises both the "not yet" and
    // "elapsed" edges of the `>=` boundary.
    #[tokio::test(start_paused = true)]
    async fn test_message_batcher_flush_on_time() {
        let mut batcher = MessageBatcher::new(100, 50); // size 100 (unreachable), 50ms interval
        batcher.queue(Arc::new(ServerMessage::PlayerLeft {
            player_id: uuid::Uuid::new_v4(),
            epoch: None,
            final_seq: None,
        }));
        assert_eq!(batcher.len(), 1);
        assert!(
            !batcher.should_flush(),
            "a fresh batch must not flush before its interval elapses"
        );

        // Just under the interval: still not flushing (boundary is `>=`).
        tokio::time::advance(Duration::from_millis(49)).await;
        assert!(
            !batcher.should_flush(),
            "a batch just under its interval must not flush yet"
        );

        // Crossing the interval: flushes on time.
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            batcher.should_flush(),
            "the batch must flush once its interval has elapsed"
        );
        let messages = batcher.flush();
        assert_eq!(messages.len(), 1);
        assert_eq!(batcher.len(), 0);
    }

    #[test]
    fn test_message_batcher_multiple_flushes() {
        let mut batcher = MessageBatcher::new(2, 1000);

        // First batch
        for _ in 0..2 {
            let message = Arc::new(ServerMessage::PlayerLeft {
                player_id: uuid::Uuid::new_v4(),
                epoch: None,
                final_seq: None,
            });
            batcher.queue(message);
        }

        assert!(batcher.should_flush());
        let messages1 = batcher.flush();
        assert_eq!(messages1.len(), 2);
        assert_eq!(batcher.len(), 0);

        // Second batch
        for _ in 0..2 {
            let message = Arc::new(ServerMessage::PlayerLeft {
                player_id: uuid::Uuid::new_v4(),
                epoch: None,
                final_seq: None,
            });
            batcher.queue(message);
        }

        assert!(batcher.should_flush());
        let messages2 = batcher.flush();
        assert_eq!(messages2.len(), 2);
        assert_eq!(batcher.len(), 0);
    }

    #[test]
    fn test_message_batcher_empty_flush() {
        let mut batcher = MessageBatcher::new(10, 16);

        // Flush empty batcher
        let messages = batcher.flush();
        assert_eq!(messages.len(), 0);
        assert_eq!(batcher.len(), 0);
    }

    // Partial-batch (below `batch_size`) time flush, deterministic under the
    // paused clock — same `>=`-boundary pattern as
    // `test_message_batcher_flush_on_time` (fresh → just-under → crossing).
    #[tokio::test(start_paused = true)]
    async fn test_message_batcher_partial_batch() {
        let mut batcher = MessageBatcher::new(10, 50); // 3 < size 10, 50ms interval
        for _ in 0..3 {
            batcher.queue(Arc::new(ServerMessage::PlayerLeft {
                player_id: uuid::Uuid::new_v4(),
                epoch: None,
                final_seq: None,
            }));
        }
        assert_eq!(batcher.len(), 3);
        assert!(
            !batcher.should_flush(),
            "a partial batch must not flush before its interval elapses"
        );

        // Just under the interval: still not flushing (boundary is `>=`).
        tokio::time::advance(Duration::from_millis(49)).await;
        assert!(
            !batcher.should_flush(),
            "a partial batch just under its interval must not flush yet"
        );

        // Crossing the interval: flushes on time.
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            batcher.should_flush(),
            "a partial batch must flush once its interval has elapsed"
        );
        let messages = batcher.flush();
        assert_eq!(messages.len(), 3);
    }
}
