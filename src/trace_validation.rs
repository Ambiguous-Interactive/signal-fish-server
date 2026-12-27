//! Deterministic event capture for delivery-contract trace refinement.
//!
//! The module exists only with the internal `trace-validation` feature. Merely
//! enabling that feature is inert: a test or diagnostic harness must explicitly
//! attach a
//! [`DeliveryTraceRecorder`](crate::trace_validation::DeliveryTraceRecorder)
//! to one connection. Keeping the recorder per connection avoids global-state
//! contamination when Rust tests run in parallel. The recorder's mutex gives
//! recorded events a total order; if a
//! dequeue overlaps the producer's post-send observation, the trace is marked
//! `Unsupported` instead of pretending that observation order was queue order.
//! The same fail-closed rule applies when a producer outcome overlaps the
//! finalizer's `QueueClose` observation, or when a `SendFull` outcome is
//! observed outside the projected full boundary (the filling enqueue's success
//! unprojected, or a later dequeue projected first). Any divergence label
//! also ends the projection: the recorder can no longer know the physical
//! queue state, so instead of evaluating guards against a provably wrong
//! projection (cascading imprecise labels onto innocent subsequent events),
//! it records later observations verbatim — one precise divergence
//! label followed by an honest raw tail — with correlation retained so
//! physically enqueued items stay attributable. Post-divergence attribution
//! is best-effort: a delivery abandoned without any recorded outcome leaves
//! a stale pointer key that a reused allocation can misattribute, so
//! raw-tail ids are informative context for an already-rejected trace,
//! never proof.

use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const TRACE_SCHEMA: &str = "signal-fish.delivery-contract/v1";

/// One transition understood by `formal/tla/DeliveryContractTrace.tla`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DeliveryTraceAction {
    SendFast,
    SendFull,
    ParkedEnqueue,
    GraceExpired,
    SendChannelClosed,
    ParkedChannelClosed,
    LifecycleClose,
    QueueClose,
    WriterStart,
    /// A coalesced write took one more queued item before its flush (#1928).
    WriterFeed,
    WriterDrain,
    CloseFlushStart,
    CloseFlushDrain,
    CloseFinish,
    /// The running implementation took a branch outside the pilot's declared
    /// reliable, single-FIFO abstraction. The generator rejects this action.
    Unsupported,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum JsonlRecord<'a> {
    Header {
        schema: &'static str,
        trace_id: &'a str,
        queue_kind: &'static str,
        queue_capacity: usize,
    },
    Event {
        schema: &'static str,
        trace_id: &'a str,
        seq: u64,
        action: DeliveryTraceAction,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery_id: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'static str>,
    },
    Footer {
        schema: &'static str,
        trace_id: &'a str,
        event_count: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct DeliveryTraceEvent {
    seq: u64,
    action: DeliveryTraceAction,
    delivery_id: Option<u64>,
    detail: Option<&'static str>,
}

#[derive(Debug, Default)]
struct RecorderState {
    next_delivery_id: u64,
    events: Vec<DeliveryTraceEvent>,
    message_attempts: HashMap<usize, VecDeque<u64>>,
    attempt_messages: HashMap<u64, usize>,
    enqueued_attempts: HashMap<u64, bool>,
    recorded_queue: VecDeque<u64>,
    /// Items the socket write in progress owns, oldest first. A coalesced
    /// write owns more than one (#1928); a close flush owns one.
    in_flight_writes: VecDeque<u64>,
    in_flight_phase: InFlightPhase,
    close_requested: bool,
    slow_consumer_close: bool,
    queue_closed: bool,
    projection_closed: bool,
    projection_stopped: bool,
    projection_diverged: bool,
}

/// The phase of the socket write in progress, as in
/// `formal/tla/DeliveryContractTrace.tla`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum InFlightPhase {
    #[default]
    None,
    /// A live write that can still take items.
    Live,
    /// A live write whose flush finished and whose items are draining.
    LiveDrain,
    CloseFlush,
}

/// How a dequeued item joins a socket write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteJoin {
    /// The first item of a live write.
    Live,
    /// One more item of the live write in progress.
    Feed,
    /// The one item of a close-flush write.
    CloseFlush,
}

impl WriteJoin {
    fn action(self) -> DeliveryTraceAction {
        match self {
            Self::Live => DeliveryTraceAction::WriterStart,
            Self::Feed => DeliveryTraceAction::WriterFeed,
            Self::CloseFlush => DeliveryTraceAction::CloseFlushStart,
        }
    }
}

static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);
static TRACE_FILE_LOCK: Mutex<()> = Mutex::new(());

/// Per-connection recorder shared by delivery, writer, and teardown tasks.
#[derive(Debug)]
pub struct DeliveryTraceRecorder {
    trace_id: String,
    queue_capacity: usize,
    state: Mutex<RecorderState>,
}

impl DeliveryTraceRecorder {
    /// Create a recorder for one reliable outbound queue.
    ///
    /// `queue_capacity` must be the physical capacity used by the traced queue;
    /// zero can never represent a live Tokio channel and is rejected.
    pub fn new(trace_id: impl Into<String>, queue_capacity: usize) -> io::Result<Self> {
        if queue_capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "delivery trace queue capacity must be nonzero",
            ));
        }
        let trace_id = trace_id.into();
        if trace_id.is_empty()
            || trace_id.len() > 128
            || !trace_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "delivery trace id must match [A-Za-z0-9._-]{1,128}",
            ));
        }
        Ok(Self {
            trace_id,
            queue_capacity,
            state: Mutex::new(RecorderState::default()),
        })
    }

    /// Allocate a process-unique, generator-safe trace identifier.
    pub fn next_trace_id(prefix: &str) -> String {
        let sequence = NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{sequence}", std::process::id())
    }

    pub(crate) fn begin_delivery(&self, message: &crate::protocol::ServerMessage) -> u64 {
        let key = std::ptr::from_ref(message) as usize;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.next_delivery_id = state.next_delivery_id.saturating_add(1);
        let delivery_id = state.next_delivery_id;
        state
            .message_attempts
            .entry(key)
            .or_default()
            .push_back(delivery_id);
        state.attempt_messages.insert(delivery_id, key);
        delivery_id
    }

    /// Whether this trace observed at least one delivery attempt.
    pub fn has_delivery_attempts(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .events
            .iter()
            .any(|event| event.delivery_id.is_some())
    }

    pub(crate) fn record(
        &self,
        action: DeliveryTraceAction,
        delivery_id: Option<u64>,
        detail: Option<&'static str>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.projection_stopped {
            return;
        }
        // A watch sender can still accept a reason after its queue receiver has
        // disappeared. Once the trace has observed CloseFinish, that late
        // lifecycle request cannot change the terminal delivery projection and
        // is intentionally omitted; disconnect-race delivery attempts remain
        // visible as SendChannelClosed/ParkedChannelClosed.
        if state.projection_closed && action == DeliveryTraceAction::LifecycleClose {
            return;
        }
        // After the first divergence label the projection is provably wrong,
        // so guard decisions would only cascade imprecise labels onto
        // innocent events. Record the raw observation verbatim instead.
        if state.projection_diverged {
            push_event(&mut state, action, delivery_id, detail);
            return;
        }
        // The receiver closes the physical channel before the socket task can
        // record QueueClose. Concurrent producers can therefore observe either
        // side of that boundary in the opposite order from this mutex's event
        // order. Every producer transition has a queueOpen guard in TLA+;
        // reject the overlap instead of turning scheduler timing into a false
        // replay divergence.
        let requires_open_queue = matches!(
            action,
            DeliveryTraceAction::SendFast
                | DeliveryTraceAction::SendFull
                | DeliveryTraceAction::ParkedEnqueue
                | DeliveryTraceAction::GraceExpired
        );
        let requires_closed_queue = matches!(
            action,
            DeliveryTraceAction::SendChannelClosed | DeliveryTraceAction::ParkedChannelClosed
        );
        if (state.queue_closed && requires_open_queue)
            || (!state.queue_closed && requires_closed_queue)
        {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                delivery_id,
                Some("queue-close-observation-order-race"),
            );
            // Retain correlation: the raced attempt's item may still be
            // physically written, and the diverged raw tail attributes it.
            state.projection_diverged = true;
            return;
        }
        // Tokio frees channel capacity in the receiver poll before the socket
        // task can call start_write. If a producer fills that physical slot
        // and records its success first, the projected queue is still full:
        // emitting SendFast/ParkedEnqueue would create a false TLC divergence.
        // Reject this observation-order overlap just like the inverse overlap
        // handled by start_write, rather than pretending either order is the
        // physical FIFO transition order.
        if matches!(
            action,
            DeliveryTraceAction::SendFast | DeliveryTraceAction::ParkedEnqueue
        ) && state.recorded_queue.len() >= self.queue_capacity
        {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                delivery_id,
                Some("enqueue-completed-before-dequeue-observed"),
            );
            // The item is physically in the queue; retain its correlation so
            // the diverged raw tail keeps its write attributed.
            state.projection_diverged = true;
            return;
        }
        // The inverse enqueue overlap: another producer's Full observation (or
        // a subsequent dequeue observation) can land before the physically
        // filling enqueue's success record does, leaving the projected queue
        // below capacity. Emitting SendFull would fail the model's
        // exact-full guard and read as an implementation occupancy bug
        // instead of an observation-order race, so label it like the
        // sibling overlaps above.
        if action == DeliveryTraceAction::SendFull
            && state.recorded_queue.len() < self.queue_capacity
        {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                delivery_id,
                Some("full-observation-order-race"),
            );
            // The parked producer retries with the same delivery id; retaining
            // correlation keeps that retry's write attributed on the diverged
            // raw tail instead of reading as untraced occupancy.
            state.projection_diverged = true;
            return;
        }
        push_event(&mut state, action, delivery_id, detail);
        match action {
            DeliveryTraceAction::SendFast | DeliveryTraceAction::ParkedEnqueue => {
                if let Some(delivery_id) = delivery_id {
                    state.enqueued_attempts.insert(delivery_id, true);
                    state.recorded_queue.push_back(delivery_id);
                }
            }
            DeliveryTraceAction::GraceExpired => {
                state.close_requested = true;
                // Grace expiration always abandons this delivery, but it only
                // makes the connection a slow-consumer close when this timeout
                // won the first-reason race. A prior lifecycle close retains
                // its healthy final-flush behavior in both Rust and TLA+.
                state.slow_consumer_close |= detail != Some("close-already-requested");
                if let Some(delivery_id) = delivery_id {
                    remove_attempt(&mut state, delivery_id);
                }
            }
            DeliveryTraceAction::SendChannelClosed
            | DeliveryTraceAction::ParkedChannelClosed
            | DeliveryTraceAction::Unsupported => {
                if let Some(delivery_id) = delivery_id {
                    remove_attempt(&mut state, delivery_id);
                }
            }
            DeliveryTraceAction::LifecycleClose => state.close_requested = true,
            _ => {}
        }
        if action == DeliveryTraceAction::CloseFinish {
            state.projection_closed = true;
        }
    }

    /// Record the dequeue of a projected delivery and return its correlation
    /// id. Untraced queue occupancy is rejected as hidden
    /// `untraced-v2-queue-item` state; socket-internal traffic that never
    /// enters the queue is simply never observed here.
    pub(crate) fn start_write(
        &self,
        message: &crate::protocol::ServerMessage,
        close_flush: bool,
    ) -> Option<u64> {
        self.join_write(
            message,
            if close_flush {
                WriteJoin::CloseFlush
            } else {
                WriteJoin::Live
            },
        )
    }

    /// Record the dequeue of one more projected delivery into the live write
    /// in progress (a coalesced write, #1928) and return its correlation id.
    pub(crate) fn feed_write(&self, message: &crate::protocol::ServerMessage) -> Option<u64> {
        self.join_write(message, WriteJoin::Feed)
    }

    fn join_write(&self, message: &crate::protocol::ServerMessage, join: WriteJoin) -> Option<u64> {
        let key = std::ptr::from_ref(message) as usize;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.projection_stopped {
            return None;
        }
        if state.projection_diverged {
            // Raw-log tail: attribute the physical write by message identity
            // when the correlation survives, but evaluate no guards and
            // mutate no queue-membership state.
            let delivery_id = state
                .message_attempts
                .get_mut(&key)
                .and_then(VecDeque::pop_front);
            if let Some(delivery_id) = delivery_id {
                if state
                    .message_attempts
                    .get(&key)
                    .is_some_and(VecDeque::is_empty)
                {
                    state.message_attempts.remove(&key);
                }
                state.attempt_messages.remove(&delivery_id);
            }
            push_event(&mut state, join.action(), delivery_id, None);
            return delivery_id;
        }
        let Some(delivery_id) = state
            .message_attempts
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
        else {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                None,
                Some("untraced-v2-queue-item"),
            );
            // A physical queue item the projection never knew: subsequent
            // FIFO and fullness guards would misfire against it.
            state.projection_diverged = true;
            return None;
        };
        if state
            .message_attempts
            .get(&key)
            .is_some_and(VecDeque::is_empty)
        {
            state.message_attempts.remove(&key);
        }
        state.attempt_messages.remove(&delivery_id);
        if !state
            .enqueued_attempts
            .remove(&delivery_id)
            .unwrap_or(false)
        {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("overlapping-enqueue-dequeue"),
            );
            // The item's projected occupancy is now wrong in an unknown
            // direction; stop projecting instead of cascading.
            state.projection_diverged = true;
            return None;
        }
        if state.recorded_queue.front().copied() != Some(delivery_id) {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("enqueue-observation-order-diverged-from-fifo"),
            );
            state.projection_diverged = true;
            return None;
        }
        state.recorded_queue.pop_front();
        let phase_violation = match join {
            WriteJoin::Live => state
                .close_requested
                .then_some("live-write-after-close-request"),
            WriteJoin::Feed => state
                .close_requested
                .then_some("live-feed-after-close-request"),
            WriteJoin::CloseFlush => {
                (!state.close_requested || !state.queue_closed || state.slow_consumer_close)
                    .then_some("invalid-close-flush-phase")
            }
        };
        if let Some(detail) = phase_violation {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some(detail),
            );
            if join == WriteJoin::Feed {
                // The socket write still owns the refused item, but the
                // projection no longer does, so stop projecting.
                state.projection_diverged = true;
            }
            return None;
        }
        if join == WriteJoin::Feed && state.in_flight_phase != InFlightPhase::Live {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("feed-without-feeding-live-write"),
            );
            // The send path fed an item into no feeding write: the in-flight
            // projection is wrong, so stop projecting.
            state.projection_diverged = true;
            return None;
        }
        if join != WriteJoin::Feed && !state.in_flight_writes.is_empty() {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("write-start-with-write-in-flight"),
            );
            // A new write while another still owns items: the in-flight
            // projection is wrong, so stop projecting.
            state.projection_diverged = true;
            return None;
        }
        push_event(&mut state, join.action(), Some(delivery_id), None);
        match join {
            WriteJoin::Live | WriteJoin::CloseFlush => {
                state.in_flight_writes.push_back(delivery_id);
                state.in_flight_phase = if join == WriteJoin::Live {
                    InFlightPhase::Live
                } else {
                    InFlightPhase::CloseFlush
                };
            }
            WriteJoin::Feed => state.in_flight_writes.push_back(delivery_id),
        }
        Some(delivery_id)
    }

    pub(crate) fn finish_write(&self, delivery_id: u64, close_flush: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.projection_stopped {
            return;
        }
        if state.projection_diverged {
            push_event(
                &mut state,
                if close_flush {
                    DeliveryTraceAction::CloseFlushDrain
                } else {
                    DeliveryTraceAction::WriterDrain
                },
                Some(delivery_id),
                None,
            );
            return;
        }
        let phase_matches = if close_flush {
            state.in_flight_phase == InFlightPhase::CloseFlush
        } else {
            matches!(
                state.in_flight_phase,
                InFlightPhase::Live | InFlightPhase::LiveDrain
            )
        };
        // The items of one write drain in the order they joined it.
        if !phase_matches || state.in_flight_writes.front() != Some(&delivery_id) {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("write-finish-without-matching-start"),
            );
            // The in-flight projection no longer matches the writes, so
            // stop projecting instead of labelling each later drain.
            state.projection_diverged = true;
            return;
        }
        state.in_flight_writes.pop_front();
        state.in_flight_phase = if state.in_flight_writes.is_empty() {
            InFlightPhase::None
        } else {
            InFlightPhase::LiveDrain
        };
        push_event(
            &mut state,
            if close_flush {
                DeliveryTraceAction::CloseFlushDrain
            } else {
                DeliveryTraceAction::WriterDrain
            },
            Some(delivery_id),
            None,
        );
    }

    pub(crate) fn queue_closed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.projection_stopped {
            return;
        }
        if state.projection_diverged {
            push_event(&mut state, DeliveryTraceAction::QueueClose, None, None);
            return;
        }
        if !state.close_requested {
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                None,
                Some("queue-close-before-lifecycle-close"),
            );
            return;
        }
        push_event(&mut state, DeliveryTraceAction::QueueClose, None, None);
        state.queue_closed = true;
        let cancelled_live_write = match state.in_flight_phase {
            InFlightPhase::Live | InFlightPhase::LiveDrain => {
                state.in_flight_writes.front().copied()
            }
            InFlightPhase::CloseFlush | InFlightPhase::None => None,
        };
        if let Some(delivery_id) = cancelled_live_write {
            state.in_flight_writes.clear();
            state.in_flight_phase = InFlightPhase::None;
            // The send task's close-select cancelled the live socket-write
            // future after WriterStart. The base model has no transition for
            // a partially written frame, so reject this production schedule
            // before a CloseFlushStart could look like a replay divergence.
            push_event(
                &mut state,
                DeliveryTraceAction::Unsupported,
                Some(delivery_id),
                Some("live-write-cancelled-by-close"),
            );
        }
    }

    /// End a partial producer-only projection before a test harness mutates
    /// the receiver outside the production socket task.
    #[doc(hidden)]
    pub fn stop_projection(&self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .projection_stopped = true;
    }

    /// Serialize one complete, self-describing JSONL trace.
    pub fn write_jsonl(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let file = std::fs::File::create(path)?;
        let mut writer = io::BufWriter::new(file);
        self.write_jsonl_to(&mut writer)?;
        writer.flush()
    }

    /// Append this trace to a multi-case JSONL corpus.
    pub fn append_jsonl(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let _file_guard = TRACE_FILE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let mut writer = io::BufWriter::new(file);
        self.write_jsonl_to(&mut writer)?;
        writer.flush()
    }

    /// Serialize to an arbitrary writer, primarily for focused unit tests.
    pub fn write_jsonl_to(&self, mut writer: impl Write) -> io::Result<()> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        write_record(
            &mut writer,
            &JsonlRecord::Header {
                schema: TRACE_SCHEMA,
                trace_id: &self.trace_id,
                queue_kind: "v2_legacy_reliable_fifo",
                queue_capacity: self.queue_capacity,
            },
        )?;
        for event in &state.events {
            write_record(
                &mut writer,
                &JsonlRecord::Event {
                    schema: TRACE_SCHEMA,
                    trace_id: &self.trace_id,
                    seq: event.seq,
                    action: event.action,
                    delivery_id: event.delivery_id,
                    detail: event.detail,
                },
            )?;
        }
        write_record(
            &mut writer,
            &JsonlRecord::Footer {
                schema: TRACE_SCHEMA,
                trace_id: &self.trace_id,
                event_count: state.events.len() as u64,
            },
        )
    }
}

fn push_event(
    state: &mut RecorderState,
    action: DeliveryTraceAction,
    delivery_id: Option<u64>,
    detail: Option<&'static str>,
) {
    let seq = (state.events.len() as u64).saturating_add(1);
    state.events.push(DeliveryTraceEvent {
        seq,
        action,
        delivery_id,
        detail,
    });
}

fn remove_attempt(state: &mut RecorderState, delivery_id: u64) {
    state.enqueued_attempts.remove(&delivery_id);
    let Some(key) = state.attempt_messages.remove(&delivery_id) else {
        return;
    };
    if let Some(attempts) = state.message_attempts.get_mut(&key) {
        attempts.retain(|candidate| *candidate != delivery_id);
        if attempts.is_empty() {
            state.message_attempts.remove(&key);
        }
    }
}

fn write_record(writer: &mut impl Write, record: &JsonlRecord<'_>) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, record).map_err(io::Error::other)?;
    writer.write_all(b"\n")
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "trace_validation_tests.rs"]
mod tests;
