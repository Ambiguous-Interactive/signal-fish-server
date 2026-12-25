//! Run orchestration: spawn-or-connect, join, scheduled sends, receipts,
//! resource sampling, artifact writing.
//!
//! Clock discipline: every send and receipt timestamp is
//! `tokio::time::Instant` (monotonic) micros relative to one shared run
//! epoch, and sender and receiver tasks live in the same process — so every
//! latency pair is a same-clock one-way measurement and no run ever compares
//! unsynchronized host clocks to the 50 ms target.
//!
//! Generator discipline: offered traffic follows the schedule independent of
//! response completion. Sends are bounded only by the generator-lag bound:
//! when a sender falls past its intended time by more than the bound, the
//! run is invalidated as generator-saturated instead of silently stretching
//! the schedule.
//!
//! Fault hooks (`pause_sends`, `stall_senders`, `slow_reader`,
//! `kill_server_after`) exist for the negative controls and are recorded in
//! the manifest config, so a replay sees exactly what the run did.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use signal_fish_server::protocol::compact::{
    decode_compact_server_frame, encode_compact_client_frame, CompactClientFrame,
    CompactCodecSection, CompactDelivery, CompactServerFrame, COMPACT_CLIENT_ENVELOPE_MAX_LEN,
};
use signal_fish_server::protocol::{
    decode_v3_binary_game_data, ClientMessage, GameDataEncoding, PlayerId, PlayerInfo,
    ServerMessage, Topology, Transport, COMPACT_GAME_DATA_CAPABILITY, GAME_DATA_CODECS_CAPABILITY,
};
// The runner's config delivery class and the wire enum share the token set;
// the alias keeps the mapping at the one boundary where they meet.
use signal_fish_server::protocol::DeliveryClass as WireDeliveryClass;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

use crate::artifacts::{
    self, BuildIdentity, ConfigProvenance, IntervalSample, SamplerTiming, ServerIdentity,
    WorkloadShape,
};
use crate::codec::{decode_zstd, StreamDecoder, StreamEncoder, ZstdEncoder};
use crate::config::{
    count_u64, count_usize, default_latest_keys, micros, ChurnSchedule, CodecArm, DeliveryClass,
    Encoding, Experiment, PayloadShape, RunConfig, SendPause,
};
use crate::diagnostics;
use crate::game_model::{decode_model_batch, decode_model_ledger, ModelLedger, ModelPreset};
use crate::oracle::{self, InvalidReason, OutcomeSummary};
use crate::records::{
    payload_digest, ChurnEvent, ChurnPhase, DisconnectEvent, DisconnectObservation, EventLog,
    GapEvent, ReceiptEvent, ReceiptName, RunRecords, SentEvent, UnsupportedNoticeEvent,
};
use crate::schedule::{build_run_shape, ScheduledSend, SenderPlan};
use crate::websocket_test_helpers;
use crate::websocket_test_helpers::server_process::{
    effective_server_config, spawn_server, ServerProcess,
};
use crate::websocket_test_helpers::WsStream;

/// Timeout for one client connect or handshake step (saturation-tolerant
/// ceiling, same rationale as the shared harness `CONNECT_TIMEOUT`).
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// Backstop after the delivery drain and one bounded reconnect. A
/// room-replacement rejoin must not be aborted by the drain deadline while
/// its documented dial, upgrade, authentication, or join steps are still live.
const HARD_DEADLINE_MARGIN: Duration = Duration::from_secs(5);

/// A reconnect can perform the dial, upgrade, authentication, and join steps in
/// sequence, each with its own `STEP_TIMEOUT`. The hard deadline must admit the
/// whole sequence, not one step.
const RECONNECT_STEP_BUDGET: Duration = STEP_TIMEOUT.saturating_mul(4);

/// Leave room to publish the pending reconnect stage before the hard backstop
/// aborts the peer task.
const RECONNECT_DEADLINE_MARGIN: Duration = Duration::from_millis(100);

/// WebSocket read chunk carried by each capacity-runner peer.
const PEER_READ_BUFFER_BYTES: usize = 16 * 1024;

/// A heartbeat wake at least this late is a whole-process pause candidate.
const HOST_PAUSE_MIN_US: u64 = 10_000;

/// Bound the pause rows written to invalid-run evidence.
const HOST_PAUSE_EVIDENCE_MAX_GAPS: usize = 64;

/// Bound each heartbeat thread's retained rows; overflow disables a retry.
const HOST_PAUSE_MAX_ROWS_PER_THREAD: usize = 65_536;

/// Bound pending saturation rows; overflow disables a retry.
const HOST_PAUSE_MAX_SATURATIONS: usize = 4_096;

/// Two independent threads: a single delayed thread is not a process pause.
const HOST_HEARTBEAT_INTERVALS: [Duration; 2] =
    [Duration::from_millis(5), Duration::from_millis(7)];

/// Receive-buffer clamp for the slow-reader control's designated peer (see
/// `websocket_test_helpers::connect_with_small_recv_buffer`).
const SLOW_READER_RECV_BUFFER_BYTES: u32 = 4_096;

const GAME_NAME: &str = "capacity-runner";

pub type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
pub type WsReceiver = futures_util::stream::SplitStream<WsStream>;

/// Sender-identity registry: `PlayerId` -> `(peer name, incarnation)`.
///
/// The server's relay stream stamps are per connection — a fresh rejoin is
/// a new member whose `(epoch, seq)` restarts at `(1, 1)` under a new
/// `PlayerId` — so the stream identity the oracle validates is the runner's
/// own incarnation index. Each peer task registers its id at every join;
/// receiving tasks resolve every inbound frame's `from_player` through
/// here, which classifies deliveries exactly even across a rejoin storm.
/// Keys stay typed on the receive path: UUID formatting allocates and must
/// occur only when the completed registry is written to artifacts.
/// Lookups in different shards can proceed independently. Copy the identity
/// out before taking any capture locks. The final artifact is still ordered.
/// `pub(crate)` for the deterministic inbound-classification controls.
pub(crate) type SenderRegistry = Arc<dashmap::DashMap<PlayerId, (ReceiptName, u32)>>;

#[derive(Debug, Clone)]
struct PeerProgress {
    preparation_started: Instant,
    epoch: Arc<std::sync::OnceLock<Instant>>,
    state: Arc<std::sync::Mutex<PeerStageProgress>>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct PeerStageProgress {
    stage: &'static str,
    clock: &'static str,
    last_completed_clock: Option<&'static str>,
    stage_started_us: u64,
    last_completed_stage: Option<&'static str>,
    last_completed_us: Option<u64>,
    incarnation: u32,
    task_returned: bool,
    polls: PeerPollProgress,
    send: Option<PeerSendProgress>,
    last_completed_send: Option<CompletedSendProgress>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct PeerPollProgress {
    started: u64,
    completed: u64,
    pending_returns: u64,
    last_started_preparation_us: Option<u64>,
    last_finished_preparation_us: Option<u64>,
    longest_poll_us: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct PeerSendProgress {
    seq: u64,
    incarnation: u32,
    intended_us: u64,
    stage: &'static str,
    stage_started_us: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct CompletedSendProgress {
    seq: u64,
    incarnation: u32,
    at_us: u64,
}

impl PeerProgress {
    #[cfg(test)]
    fn new() -> Self {
        Self::planned(Instant::now())
    }

    fn planned(preparation_started: Instant) -> Self {
        Self {
            preparation_started,
            epoch: Arc::new(std::sync::OnceLock::new()),
            state: Arc::new(std::sync::Mutex::new(PeerStageProgress {
                stage: "planned",
                clock: "preparation",
                last_completed_clock: None,
                stage_started_us: 0,
                last_completed_stage: None,
                last_completed_us: None,
                incarnation: 1,
                task_returned: false,
                polls: PeerPollProgress::default(),
                send: None,
                last_completed_send: None,
            })),
        }
    }

    fn start(&self, epoch: Instant) {
        self.epoch.set(epoch).expect("one workload epoch");
        self.enter("active", 1);
    }

    /// Complete the previous lifecycle stage without retaining an event history.
    fn enter(&self, stage: &'static str, incarnation: u32) {
        let (clock, at_us) = self.epoch.get().map_or_else(
            || ("preparation", micros(self.preparation_started.elapsed())),
            |epoch| ("workload", micros(epoch.elapsed())),
        );
        let mut state = self.state.lock().expect("peer progress");
        state.last_completed_stage = Some(state.stage);
        state.last_completed_clock = Some(state.clock);
        state.last_completed_us = Some(if state.clock == clock {
            at_us
        } else {
            micros(self.preparation_started.elapsed())
        });
        state.clock = clock;
        state.stage = stage;
        state.stage_started_us = at_us;
        state.incarnation = incarnation;
    }

    fn connection_stage(&self, stage: &'static str) {
        let incarnation = self.state.lock().expect("peer progress").incarnation;
        self.enter(stage, incarnation);
    }

    fn send_stage(&self, stage: &'static str, seq: u64, incarnation: u32, intended_us: u64) {
        let at_us = micros(self.epoch.get().expect("workload epoch").elapsed());
        self.send_stage_at(stage, seq, incarnation, intended_us, at_us);
    }

    fn send_stage_at(
        &self,
        stage: &'static str,
        seq: u64,
        incarnation: u32,
        intended_us: u64,
        at_us: u64,
    ) {
        self.state.lock().expect("peer progress").send = Some(PeerSendProgress {
            seq,
            incarnation,
            intended_us,
            stage,
            stage_started_us: at_us,
        });
    }

    fn send_completed(&self, seq: u64, incarnation: u32) {
        let at_us = micros(self.epoch.get().expect("workload epoch").elapsed());
        let mut state = self.state.lock().expect("peer progress");
        state.last_completed_send = Some(CompletedSendProgress {
            seq,
            incarnation,
            at_us,
        });
        state.send = None;
    }

    /// Observe task polls on the preparation clock, including the workload and drain.
    async fn observe<F: std::future::Future>(&self, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|context| {
            let started = Instant::now();
            let started_us = micros(started.saturating_duration_since(self.preparation_started));
            {
                let mut state = self.state.lock().expect("peer progress");
                state.polls.started = state.polls.started.saturating_add(1);
                state.polls.last_started_preparation_us = Some(started_us);
            }
            let result = future.as_mut().poll(context);
            let finished = Instant::now();
            let finished_us = micros(finished.saturating_duration_since(self.preparation_started));
            {
                let mut state = self.state.lock().expect("peer progress");
                state.polls.completed = state.polls.completed.saturating_add(1);
                state.polls.pending_returns = state
                    .polls
                    .pending_returns
                    .saturating_add(u64::from(result.is_pending()));
                state.polls.last_finished_preparation_us = Some(finished_us);
                state.polls.longest_poll_us = state
                    .polls
                    .longest_poll_us
                    .max(micros(finished.saturating_duration_since(started)));
            }
            result
        })
        .await
    }

    fn returned(&self) {
        self.state.lock().expect("peer progress").task_returned = true;
    }

    fn snapshot(&self) -> PeerStageProgress {
        self.state.lock().expect("peer progress").clone()
    }
}

/// Capture one bounded row for each planned peer.
fn peer_progress_snapshot(
    progress: &BTreeMap<String, PeerProgress>,
) -> BTreeMap<&str, PeerStageProgress> {
    progress
        .iter()
        .map(|(name, progress)| (name.as_str(), progress.snapshot()))
        .collect()
}

/// Keep initial setup evidence when the owning run future is dropped.
struct PreparationEvidence<'a> {
    output_dir: &'a std::path::Path,
    progress: &'a BTreeMap<String, PeerProgress>,
    log: &'a EventLog,
    finished: bool,
}

impl PreparationEvidence<'_> {
    /// Keep partial preparation evidence until workload epoch publication.
    async fn arm(
        mut self,
        readiness: Vec<tokio::sync::oneshot::Receiver<()>>,
        start: &mut tokio::sync::watch::Sender<Option<Instant>>,
        deadline: Instant,
        peers: &mut Vec<tokio::task::JoinHandle<()>>,
        auxiliaries: &mut Vec<tokio::task::JoinHandle<()>>,
    ) -> Result<Instant, String> {
        let epoch = arm_tasks(readiness, start, deadline, peers, auxiliaries).await?;
        self.finished = true;
        Ok(epoch)
    }
}

impl Drop for PreparationEvidence<'_> {
    /// Persist partial evidence without claiming that spawned producers have stopped.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let progress = peer_progress_snapshot(self.progress);
        let results = [
            artifacts::write_json(self.output_dir.join("peer-progress.json"), &progress),
            artifacts::write_json(
                self.output_dir.join("preparation.json"),
                &json!({
                    "status": "cancelled",
                    "workload_started": false,
                    "capture_contract": "partial_at_owner_exit",
                    "producer_quiescence": "not_guaranteed",
                }),
            ),
            artifacts::write_deliveries(self.output_dir, &self.log.take_records()),
        ];
        for result in results {
            if let Err(error) = result {
                eprintln!("capacity preparation artifacts: {error}");
            }
        }
    }
}

/// One whole-process pause observed by the heartbeat thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct HostPauseGap {
    pub start_us: u64,
    pub end_us: u64,
    pub busy_start_us: u64,
    pub busy_end_us: u64,
}

impl HostPauseGap {
    fn observed(start_us: u64, end_us: u64, busy_start_us: u64, busy_end_us: u64) -> Self {
        Self {
            start_us,
            end_us,
            busy_start_us,
            busy_end_us,
        }
    }

    fn wall(start_us: u64, end_us: u64) -> Self {
        Self::observed(start_us, end_us, 0, 0)
    }

    fn duration_us(self) -> u64 {
        self.end_us.saturating_sub(self.start_us)
    }

    /// Tokio worker busy time inside this pause interval.
    fn busy_us(self) -> u64 {
        self.busy_end_us.saturating_sub(self.busy_start_us)
    }
}

/// One saturated send and the pause that covered its own lag window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) struct HostPauseSaturation {
    pub lag_us: u64,
    pub pause_us: u64,
    pub runtime_busy_us: u64,
}

/// A saturation window retained until both heartbeat threads have joined.
#[derive(Debug, Clone, Copy)]
struct PendingSaturation {
    lag_us: u64,
    start_us: u64,
    end_us: u64,
}

#[derive(Debug, Clone, Default)]
struct PendingGaps {
    rows: Vec<HostPauseGap>,
    truncated: bool,
}

#[derive(Debug, Clone, Default)]
struct PendingSaturations {
    rows: Vec<PendingSaturation>,
    truncated: bool,
}

/// Bounded heartbeat evidence for one run.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct HostPauseEvidence {
    pub max_gap_us: u64,
    pub gaps: Vec<HostPauseGap>,
    pub saturations: Vec<HostPauseSaturation>,
    pub gaps_truncated: bool,
    pub saturations_truncated: bool,
}

/// Cloneable handle used by sender tasks to attribute a late send.
#[derive(Debug, Clone)]
pub(crate) struct HostPauseHandle {
    origin: Instant,
    gaps: [Arc<Mutex<PendingGaps>>; HOST_HEARTBEAT_INTERVALS.len()],
    saturations: Arc<Mutex<PendingSaturations>>,
}

impl Default for HostPauseHandle {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            gaps: std::array::from_fn(|_| Arc::new(Mutex::new(PendingGaps::default()))),
            saturations: Arc::new(Mutex::new(PendingSaturations::default())),
        }
    }
}

impl HostPauseHandle {
    fn record(&self, thread: usize, gap: HostPauseGap) {
        let mut gaps = self.gaps[thread].lock().expect("host pause evidence");
        if gaps.rows.len() < HOST_PAUSE_MAX_ROWS_PER_THREAD {
            gaps.rows.push(gap);
        } else {
            gaps.truncated = true;
        }
    }

    /// Keep the run-epoch window that belongs to one saturated send. The
    /// covering pause is resolved at finish, after both heartbeat threads
    /// have recorded their gaps and joined.
    fn record_saturation_epoch(&self, epoch: Instant, lag_us: u64, start_us: u64, end_us: u64) {
        let offset_us = micros(epoch.saturating_duration_since(self.origin));
        let mut saturations = self.saturations.lock().expect("host pause saturations");
        if saturations.rows.len() >= HOST_PAUSE_MAX_SATURATIONS {
            saturations.truncated = true;
            return;
        }
        saturations.rows.push(PendingSaturation {
            lag_us,
            start_us: start_us.saturating_add(offset_us),
            end_us: end_us.saturating_add(offset_us),
        });
    }

    fn evidence(&self) -> HostPauseEvidence {
        let gaps: Vec<_> = self
            .gaps
            .iter()
            .map(|gaps| gaps.lock().expect("host pause evidence").clone())
            .collect();
        let pending = self
            .saturations
            .lock()
            .expect("host pause saturations")
            .clone();
        let rows: Vec<_> = gaps
            .iter()
            .flat_map(|thread| thread.rows.iter().copied())
            .collect();
        let max_gap_us = rows.iter().map(|gap| gap.duration_us()).max().unwrap_or(0);
        let unions: Vec<_> = gaps.iter().map(|thread| merge_gaps(&thread.rows)).collect();
        let saturations = pending
            .rows
            .iter()
            .map(|saturation| {
                // Both threads must leave one shared pause interval.
                let (pause_us, runtime_busy_us) = shared_pause(
                    &unions[0],
                    &unions[1],
                    saturation.start_us,
                    saturation.end_us,
                );
                HostPauseSaturation {
                    lag_us: saturation.lag_us,
                    pause_us,
                    runtime_busy_us,
                }
            })
            .collect();
        HostPauseEvidence {
            max_gap_us,
            gaps: rows,
            saturations,
            gaps_truncated: gaps.iter().any(|thread| thread.truncated),
            saturations_truncated: pending.truncated,
        }
    }
}

/// Rebase to the run epoch, drop empty rows, keep the largest visible rows,
/// then return them in time order.
fn finalize_gaps(gaps: &mut Vec<HostPauseGap>, offset_us: u64) {
    for gap in gaps.iter_mut() {
        gap.start_us = gap.start_us.saturating_sub(offset_us);
        gap.end_us = gap.end_us.saturating_sub(offset_us);
    }
    gaps.retain(|gap| gap.start_us < gap.end_us && gap.end_us > 0);
    gaps.sort_unstable_by_key(|gap| std::cmp::Reverse(gap.duration_us()));
    gaps.truncate(HOST_PAUSE_EVIDENCE_MAX_GAPS);
    gaps.sort_unstable_by_key(|gap| (gap.start_us, gap.end_us));
}

/// Merge each thread's gaps into non-overlapping sorted intervals.
fn merge_gaps(gaps: &[HostPauseGap]) -> Vec<HostPauseGap> {
    let mut sorted = gaps.to_vec();
    sorted.sort_unstable_by_key(|gap| (gap.start_us, gap.end_us));
    let mut merged: Vec<HostPauseGap> = Vec::new();
    for gap in sorted {
        if let Some(last) = merged.last_mut() {
            if gap.start_us <= last.end_us {
                last.end_us = last.end_us.max(gap.end_us);
                // Busy time is cumulative: keep the first start and extend the
                // end so the merged row covers both gaps and the interval
                // between them.
                last.busy_end_us = gap.busy_end_us;
                continue;
            }
        }
        merged.push(gap);
    }
    merged
}

/// Longest interval inside `[start_us, end_us]` covered by one gap from each
/// sorted, non-overlapping list, and the runtime busy time of that pair.
fn shared_pause(
    first: &[HostPauseGap],
    second: &[HostPauseGap],
    start_us: u64,
    end_us: u64,
) -> (u64, u64) {
    let mut longest = (0, 0);
    let mut first_index = 0;
    let mut second_index = 0;
    while first_index < first.len() && second_index < second.len() {
        let first_gap = first[first_index];
        let second_gap = second[second_index];
        let overlap_start = first_gap.start_us.max(second_gap.start_us).max(start_us);
        let overlap_end = first_gap.end_us.min(second_gap.end_us).min(end_us);
        if overlap_start < overlap_end {
            let duration = overlap_end - overlap_start;
            if duration > longest.0 {
                longest = (duration, first_gap.busy_us().max(second_gap.busy_us()));
            }
        }
        if first_gap.end_us < second_gap.end_us {
            first_index += 1;
        } else {
            second_index += 1;
        }
    }
    longest
}

/// Two heartbeat OS threads independent of the Tokio runtime.
///
/// A Tokio-runtime stall freezes tasks but not these threads. A single
/// descheduled thread is not a process pause; the evidence keeps the minimum
/// overlap across both threads, so both must pause over a send window.
struct HostHeartbeat {
    handle: HostPauseHandle,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl HostHeartbeat {
    fn start(origin: Instant) -> Result<Self, String> {
        let handle = HostPauseHandle {
            origin,
            gaps: std::array::from_fn(|_| Arc::new(Mutex::new(PendingGaps::default()))),
            saturations: Arc::new(Mutex::new(PendingSaturations::default())),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let metrics = tokio::runtime::Handle::current().metrics();
        let mut threads = Vec::new();
        for (thread, interval) in HOST_HEARTBEAT_INTERVALS.iter().copied().enumerate() {
            let thread_handle = handle.clone();
            let thread_stop = Arc::clone(&stop);
            let thread_metrics = metrics.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("capacity-host-heartbeat-{thread}"))
                .spawn(move || {
                    let mut last = Instant::now();
                    let mut last_busy = runtime_busy_us(&thread_metrics);
                    while !thread_stop.load(Ordering::Relaxed) {
                        std::thread::sleep(interval);
                        let now = Instant::now();
                        let busy = runtime_busy_us(&thread_metrics);
                        let gap_us = micros(now.saturating_duration_since(last));
                        if gap_us >= HOST_PAUSE_MIN_US {
                            thread_handle.record(
                                thread,
                                HostPauseGap::observed(
                                    micros(last.saturating_duration_since(origin)),
                                    micros(now.saturating_duration_since(origin)),
                                    last_busy,
                                    busy,
                                ),
                            );
                        }
                        last = now;
                        last_busy = busy;
                    }
                });
            match spawned {
                Ok(thread) => threads.push(thread),
                Err(error) => {
                    stop.store(true, Ordering::Relaxed);
                    for thread in threads {
                        let _ = thread.join();
                    }
                    return Err(format!("spawn host heartbeat: {error}"));
                }
            }
        }
        Ok(Self {
            handle,
            stop,
            threads,
        })
    }

    fn handle(&self) -> HostPauseHandle {
        self.handle.clone()
    }

    /// Stop the heartbeat and rebase retained gaps onto the run epoch.
    fn finish(mut self, epoch: Instant) -> HostPauseEvidence {
        self.stop_and_join();
        let offset_us = micros(epoch.saturating_duration_since(self.handle.origin));
        let mut evidence = self.handle.evidence();
        finalize_gaps(&mut evidence.gaps, offset_us);
        evidence.max_gap_us = evidence
            .gaps
            .iter()
            .map(|gap| gap.duration_us())
            .max()
            .unwrap_or(0);
        evidence
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for HostHeartbeat {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// The result of one completed run.
#[derive(Debug)]
pub struct RunOutcome {
    pub run_id: String,
    pub output_dir: PathBuf,
    /// The most recent successful scrape's server counters, as recorded
    /// evidence (delivery counters, slow-consumer disconnects, active
    /// connections, class outcomes). `None` when no scrape succeeded —
    /// recorded absence, never omission. Failed scrapes stay visible as
    /// explicit samples in `intervals.jsonl`.
    pub final_counters: Option<serde_json::Value>,
    /// Whole-process pauses observed during the measurement.
    pub host_pause: HostPauseEvidence,
    pub summary: OutcomeSummary,
}

/// Run one configured capacity experiment end to end and write its
/// artifacts. Returns the exact outcome summary the run recorded.
pub async fn run(config: RunConfig) -> Result<RunOutcome, String> {
    run_with_capture(config, None).await
}

pub(super) async fn run_with_capture(
    mut config: RunConfig,
    spool_budget: Option<u64>,
) -> Result<RunOutcome, String> {
    if spool_budget.is_some() {
        crate::partition_oracle::validate_profile(&config)?;
    }
    if let Some(evidence) = &config.external_host_evidence {
        evidence.validate(config.endpoint.as_deref())?;
    }
    if config.rooms == 0 {
        return Err("rooms must be at least 1".to_string());
    }
    if config.rooms > RunConfig::MAX_ROOMS {
        return Err(format!(
            "rooms must be at most {} (the six-character room-code space), got {}",
            RunConfig::MAX_ROOMS,
            config.rooms
        ));
    }
    if matches!(config.churn, ChurnSchedule::RoomReplacement { .. })
        && config.rooms >= RunConfig::DECIMAL_ROOMS
    {
        return Err(format!(
            "room-replacement churn supports at most {} rooms: replacement codes share the \
             letter-first code space of rooms from {}",
            RunConfig::DECIMAL_ROOMS - 1,
            RunConfig::DECIMAL_ROOMS
        ));
    }
    if config.prepare_rooms == 0 {
        return Err("prepare_rooms must be at least 1".to_string());
    }
    let endpoint_is_tls = config
        .endpoint
        .as_deref()
        .is_some_and(|endpoint| endpoint.starts_with("wss://"));
    if endpoint_is_tls != config.tls_ca_file.is_some() {
        return Err(
            "tls_ca_file and a wss:// endpoint go together: a wss:// endpoint needs the CA \
             file, and the CA file needs a wss:// endpoint"
                .to_string(),
        );
    }
    if config.players_per_room < 2 {
        return Err(
            "players_per_room must be at least 2 (a solo peer has no recipients)".to_string(),
        );
    }
    // Every run records its rate in the manifest, and JSON has no
    // non-finite number: replay could not read the manifest back. A run with
    // ledger payloads also needs a positive rate.
    if !config.send_rate_per_sender.is_finite() {
        return Err("send_rate_per_sender must be finite".to_string());
    }
    if config.uses_ledger_payloads() && config.send_rate_per_sender <= 0.0 {
        return Err("send_rate_per_sender must be positive".to_string());
    }
    if config.uses_ledger_payloads() && config.payload_bytes == 0 {
        return Err("payload_bytes must be at least 1".to_string());
    }
    if config.duration.is_zero() {
        return Err("duration must be positive".to_string());
    }
    // Hook/class coherence: each fault hook belongs to exactly one delivery
    // contract. A wedged reliable reader exercises the slow-consumer
    // eviction; a paused lossy-class reader exercises supersession/eviction
    // accounting. Mixing them would measure neither.
    match config.delivery_class {
        DeliveryClass::Reliable => {
            if config.pause_reads.is_some() {
                return Err(
                    "pause_reads belongs to the latest/volatile cells; a reliable run has no \
                     policy loss for a paused reader to surface"
                        .to_string(),
                );
            }
            if config.latest_keys_per_sender != default_latest_keys() {
                return Err(
                    "latest_keys_per_sender belongs to class \"latest\"; a reliable run \
                     coalesces nothing"
                        .to_string(),
                );
            }
        }
        DeliveryClass::Latest | DeliveryClass::Volatile => {
            if config.slow_reader {
                return Err(
                    "slow_reader belongs to the reliable cell; latest/volatile never \
                     backpressure a reader, so the wedge would exercise lossy-class \
                     accounting under the wrong declared fault"
                        .to_string(),
                );
            }
        }
    }
    if config.delivery_class == DeliveryClass::Latest && config.latest_keys_per_sender == 0 {
        return Err("latest_keys_per_sender must be at least 1".to_string());
    }
    // Delivery classes are a protocol-v3 feature: on the frozen v2 wire the
    // server rejects every classed frame, so a v2 run with a lossy class
    // could only produce an unexplained deficit.
    if config.encoding == Encoding::V2Json && config.delivery_class != DeliveryClass::Reliable {
        return Err(
            "delivery classes require encoding \"v3-json\"; the server rejects classed frames \
             on the frozen v2 wire"
                .to_string(),
        );
    }
    // The unsupported-format experiment is a single-fault, v3, reliable cell:
    // binary frames carry no delivery class (the opaque lane is the reliable
    // lane), v2 recipients have no DeliveryReports to validate (advisories
    // only, by contract), and the churn storms compose with their own stream
    // contract in a later cell rather than half-measured here. These checks
    // come before the encoding checks: a `v3-msgpack` or `v3-compact` run
    // with the experiment then names the real problem, not a missing switch
    // of the experiment's overlay.
    if config.experiment == Some(Experiment::UnsupportedFormat) {
        if config.encoding != Encoding::V3Json {
            return Err(
                "the unsupported-format experiment requires encoding \"v3-json\": only v3 \
                 recipients receive the exact unsupported_format DeliveryReports the oracle \
                 validates"
                    .to_string(),
            );
        }
        if config.delivery_class != DeliveryClass::Reliable {
            return Err(
                "the unsupported-format experiment requires delivery class \"reliable\": \
                 binary frames carry no class, so the opaque lane is the reliable lane"
                    .to_string(),
            );
        }
        if config.churn != ChurnSchedule::None {
            return Err(
                "the unsupported-format experiment does not compose with churn; run them as \
                 separate cells"
                    .to_string(),
            );
        }
        let rkyv_enabled = config
            .server_overlay
            .get("protocol")
            .and_then(|protocol| protocol.get("enable_rkyv_game_data"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if !rkyv_enabled {
            return Err(
                "the unsupported-format experiment requires the server overlay to enable \
                 protocol.enable_rkyv_game_data (RunConfig::unsupported_format_overlay); \
                 otherwise the opaque negotiation silently downgrades to JSON and the cell \
                 measures nothing"
                    .to_string(),
            );
        }
    }
    // A `v3-msgpack` run sends binary frames, which carry no delivery class:
    // the binary lane is the reliable lane. Its ledger has the padding layout
    // only, and the server must advertise MessagePack, or the negotiation
    // refuses every peer and the cell measures nothing.
    if config.encoding == Encoding::V3MessagePack {
        if config.delivery_class != DeliveryClass::Reliable {
            return Err(
                "encoding \"v3-msgpack\" requires delivery class \"reliable\": binary frames \
                 carry no class, so the binary lane is the reliable lane"
                    .to_string(),
            );
        }
        if config.payload_shape != PayloadShape::Padding {
            return Err(
                "encoding \"v3-msgpack\" requires payload shape \"padding\": the MessagePack \
                 ledger has no float-heavy layout"
                    .to_string(),
            );
        }
        let message_pack_disabled = config
            .server_overlay
            .get("protocol")
            .and_then(|protocol| protocol.get("enable_message_pack_game_data"))
            .and_then(serde_json::Value::as_bool)
            == Some(false);
        if message_pack_disabled {
            return Err(
                "encoding \"v3-msgpack\" requires the server overlay to keep \
                 protocol.enable_message_pack_game_data enabled"
                    .to_string(),
            );
        }
    }
    // A `v3-compact` run (#2049) wraps the same MessagePack ledger in compact
    // frames, which carry the delivery class: every class runs. It needs the
    // padding layout, MessagePack, and the server's compact switch, or every
    // peer's negotiation fails and the cell measures nothing. The runner
    // applies the overlay only to a spawned server, so only a spawned server
    // gets the switch checks. The handshake refuses an external server that
    // does not echo the capability.
    // A payload-model run (#2058) sends model frames in compact frames: it
    // needs `v3-compact`, the default contract, and the padding shape (the
    // model replaces the shape; a float-heavy setting would be ignored).
    // A corpus run (#2058) replays captured frames the same way.
    if config.frame_payloads() {
        let kind = if config.payload_corpus.is_some() {
            "corpus"
        } else {
            "payload-model"
        };
        if config.payload_model.is_some() && config.payload_corpus.is_some() {
            return Err("a run has a payload model or a corpus, not both".to_string());
        }
        if config.encoding != Encoding::V3Compact {
            return Err(format!(
                "a {kind} run requires encoding \"v3-compact\" (got {:?})",
                config.encoding
            ));
        }
        if config.experiment.is_some() {
            return Err(format!("a {kind} run has no contract experiment"));
        }
        if config.payload_shape != PayloadShape::Padding {
            return Err(format!(
                "a {kind} run replaces the payload shape: leave it \"padding\""
            ));
        }
    }
    if config.encoding == Encoding::V3Compact && config.payload_shape != PayloadShape::Padding {
        return Err(
            "encoding \"v3-compact\" requires payload shape \"padding\": the MessagePack ledger \
             has no float-heavy layout"
                .to_string(),
        );
    }
    // A codec run (#2058) sends codec frames: it needs `v3-compact` and the
    // default contract. `zstd_stream` runs only on reliable broadcasts, and
    // a member that joins after a reset gets no frame of that stream, so a
    // churn run would lose frames by design: it needs churn none.
    if let Some(codec) = config.game_data_codec {
        if config.encoding != Encoding::V3Compact {
            return Err(format!(
                "a codec run requires encoding \"v3-compact\" (got {:?})",
                config.encoding
            ));
        }
        if config.experiment.is_some() {
            return Err("a codec run has no contract experiment".to_string());
        }
        if codec == CodecArm::ZstdStream {
            if config.delivery_class != DeliveryClass::Reliable {
                return Err(
                    "a zstd_stream run requires delivery class \"reliable\": the server \
                     refuses a zstd_stream frame of another class"
                        .to_string(),
                );
            }
            if config.churn != ChurnSchedule::None {
                return Err(
                    "a zstd_stream run requires churn none: a member that joins after a \
                     reset gets no frame of that stream"
                        .to_string(),
                );
            }
        }
        let codecs_off = config
            .server_overlay
            .get("protocol")
            .and_then(|protocol| protocol.get("enable_game_data_codecs"))
            .and_then(serde_json::Value::as_bool)
            != Some(true);
        if config.endpoint.is_none() && codecs_off {
            return Err("a codec run requires the server overlay to enable \
                 protocol.enable_game_data_codecs (RunConfig::codec_overlay; an external server \
                 needs SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS=true)"
                .to_string());
        }
    }
    // A batch run (#2050) sends each tick of a corpus track as one batch
    // frame: the batch bit is in the codec section, and the corpus records
    // the ticks. A corpus with ticks belongs to a batch run only.
    let tick_gap_us = config
        .payload_corpus
        .as_ref()
        .and_then(|corpus| corpus.tick_gap_us);
    match (config.game_data_batch, tick_gap_us) {
        (Some(_), _) if config.game_data_codec.is_none() => {
            return Err(
                "a batch run requires a codec arm: the batch bit is in the codec section"
                    .to_string(),
            )
        }
        (Some(_), None) => {
            return Err(
                "a batch run requires a payload corpus with ticks (CAPACITY_RUNNER_PAYLOAD_CORPUS)"
                    .to_string(),
            )
        }
        (None, Some(_)) => {
            return Err("a payload corpus with ticks requires a batch run".to_string())
        }
        _ => {}
    }
    if config.encoding == Encoding::V3Compact && config.endpoint.is_none() {
        let protocol_switch = |name: &str| {
            config
                .server_overlay
                .get("protocol")
                .and_then(|protocol| protocol.get(name))
                .and_then(serde_json::Value::as_bool)
        };
        if protocol_switch("enable_message_pack_game_data") == Some(false) {
            return Err(
                "encoding \"v3-compact\" requires the server overlay to keep \
                 protocol.enable_message_pack_game_data enabled"
                    .to_string(),
            );
        }
        // The server turns compact on by default (#2049), but the overlay
        // must still set it, so that the manifest records the switch.
        if protocol_switch("enable_compact_game_data") != Some(true) {
            return Err(
                "encoding \"v3-compact\" requires the server overlay to enable \
                 protocol.enable_compact_game_data (RunConfig::compact_overlay; an external \
                 server needs SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA=true)"
                    .to_string(),
            );
        }
    }
    // Churn cells run on the v3 wire alone: receipts validate against the
    // server's per-`(sender, epoch)` relay stamps, which the frozen v2 wire
    // does not carry. Each churn run is also a single-fault cell: the other
    // hooks own the designated peer's socket or its schedule, so they cannot
    // compose with the storm.
    if config.churn != ChurnSchedule::None {
        if config.encoding == Encoding::V2Json {
            return Err(
                "churn requires a v3 encoding (\"v3-json\", \"v3-msgpack\", or \"v3-compact\"): \
                 only v3 receipts carry the per-epoch stream stamps the oracle validates across \
                 a rejoin"
                    .to_string(),
            );
        }
        if config.slow_reader {
            return Err(
                "slow_reader and churn both own the designated peer's socket; run them as \
                 separate cells"
                    .to_string(),
            );
        }
        if config.pause_reads.is_some() {
            return Err(
                "pause_reads and churn both own the designated peer's socket; run them as \
                 separate cells"
                    .to_string(),
            );
        }
        if config.pause_sends.is_some() || config.stall_senders.is_some() {
            return Err(
                "the generator-latency hooks (pause_sends, stall_senders) do not compose with \
                 churn; a churn cell's lag must come from its own schedule"
                    .to_string(),
            );
        }
        if config.kill_server_after.is_some() {
            return Err(
                "kill_server_after and churn are both run-level faults; a churn cell's \
                 disconnects must come from its own storm"
                    .to_string(),
            );
        }
        // A send whose wake slips past the churn boundary loses the race to
        // the biased churn arm and fires after the rejoin with the whole
        // offline window as lag — the bound must hold that margin, or a
        // scheduling artifact would be mislabeled a generator fault.
        if let Some(window) = config.churn.window() {
            if micros(window) >= micros(config.generator_lag_bound) {
                return Err(format!(
                    "the churn stagger window ({window:?}) must stay below the generator-lag \
                     bound ({:?}) so a boundary race cannot inflate a send's lag past it",
                    config.generator_lag_bound
                ));
            }
        }
    }

    config.validate_planned_record_budget()?;
    config.validate_sender_payload_budget()?;
    if spool_budget.is_some() {
        config.validate_partitioned_room_budget()?;
    } else {
        config.validate_raw_event_budget()?;
    }
    let run_id = uuid::Uuid::new_v4().to_string();
    // Room codes are scoped to this run so two concurrent runs against one
    // shared external server start from distinct room namespaces (12 bits —
    // a rare prefix collision degrades to loud join refusals, never silent
    // cross-talk).
    config.room_code_prefix = Some(room_code_prefix(&run_id));
    let (plans, churn_plan) = build_run_shape(&config)?;
    if !config.frame_payloads() {
        validate_payload_size(
            &plans,
            config.payload_bytes,
            config.payload_shape,
            config.encoding,
        )?;
    }
    // A corpus run loads its capture once, before any spawn, and refuses a
    // file that changed since the config recorded it.
    let payload_frames = PayloadFrames::for_run(&config)?;
    let roster: Vec<(String, u32)> = plans
        .iter()
        .map(|plan| (plan.name.clone(), plan.room))
        .collect();
    let max_intended_us = plans
        .iter()
        .map(SenderPlan::last_intended_us)
        .max()
        .unwrap_or(0);
    // Config validations that only need the plans run before anything is
    // written or spawned, so a refused config never poisons an output dir.
    // A declared kill must land inside the scheduled sends (a later kill
    // would fire after the verdict is recorded and go unrecorded), and it
    // requires a spawned server: an external endpoint is outside this
    // process's control, and claiming "server terminated" over a live
    // endpoint would write a false fact into the artifacts.
    if config.endpoint.is_none() {
        let effective = effective_server_config(0, &config.server_overlay)?;
        if !effective["security"]["app_auth_path"].is_null()
            || !effective["security"]["connect_token"]["public_key_path"].is_null()
        {
            return Err(
                "capacity provenance does not support file-backed app_auth_path or \
                 connect_token.public_key_path; use inline values"
                    .to_string(),
            );
        }
    }
    if let Some(kill_after) = config.kill_server_after {
        if config.endpoint.is_some() {
            return Err(
                "kill_server_after requires the runner to spawn the server; it cannot \
                 terminate an external endpoint"
                    .to_string(),
            );
        }
        if micros(kill_after) >= max_intended_us {
            return Err(format!(
                "kill_server_after ({kill_after:?}) must fall inside the scheduled sends \
                 (last intended send at {max_intended_us} µs into the run)"
            ));
        }
    }
    // The paused reader must resume while traffic still flows, so the run
    // measures the pressure phase and the drain — not a silence window.
    if let Some(pause_reads) = config.pause_reads {
        if micros(pause_reads) >= max_intended_us {
            return Err(format!(
                "pause_reads ({pause_reads:?}) must end before the last scheduled send \
                 (last intended send at {max_intended_us} µs into the run)"
            ));
        }
    }
    // A directory that already holds a manifest belongs to another run:
    // mixing two runs' artifacts would make the replay a lie. Refuse loudly.
    if config.output_dir.join(artifacts::MANIFEST_FILE).exists() {
        return Err(format!(
            "output dir {} already holds a run manifest; use a fresh output directory per run",
            config.output_dir.display()
        ));
    }
    let log = if let Some(byte_budget) = spool_budget {
        crate::room_spool::preflight(&config, byte_budget)?;
        std::fs::create_dir_all(&config.output_dir).map_err(|error| {
            format!("create output dir {}: {error}", config.output_dir.display())
        })?;
        let spool = crate::room_spool::RoomSpool::create(
            &config.output_dir.join("rooms"),
            config.rooms as usize,
            crate::room_spool::MAX_CAPTURE_QUEUE_FRAMES,
            byte_budget,
        )?;
        EventLog::for_partitioned_plans(&plans, spool)?
    } else {
        let log = EventLog::for_plans(&plans, config.receipt_timings)?;
        std::fs::create_dir_all(&config.output_dir).map_err(|error| {
            format!("create output dir {}: {error}", config.output_dir.display())
        })?;
        log
    };
    let log = Arc::new(log);
    let host_heartbeat = HostHeartbeat::start(Instant::now())?;
    let host_pause_handle = host_heartbeat.handle();

    // Server: spawn the compiled binary or connect to an external endpoint.
    let server_slot: Arc<tokio::sync::Mutex<Option<ServerProcess>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let (_port, endpoint_base) = match &config.endpoint {
        Some(base) => {
            let port = parse_endpoint_port(base)?;
            (port, base.clone())
        }
        None => {
            let server = spawn_server(config.server_overlay.clone()).await;
            let port = server.port;
            *server_slot.lock().await = Some(server);
            (port, format!("ws://127.0.0.1:{port}"))
        }
    };
    let ws_url = format!("{}{}", endpoint_base, config.encoding.ws_path());
    let dialer = Dialer::for_run(ws_url, &config)?;

    // Manifest first (BEFORE the measurement epoch: hashing the server
    // binary and writing the manifest are setup work that must not eat into
    // any scheduled send's budget): a crashed run still leaves its identity
    // and inputs.
    let workload = WorkloadShape {
        senders: count_u64(plans.len()),
        recipients: count_u64(roster.len()),
        scheduled_sends_per_sender: plans.first().map_or(0, |plan| count_u64(plan.sends.len())),
        warmup_sends_per_sender: config.warmup_sends_for(0),
        measured_sends_per_sender: config.measured_sends_for(0),
        // A payload-model run sends each role at its own rate, and a corpus
        // run each track at its own rate.
        per_player: if config.frame_payloads() {
            (0..config.players_per_room)
                .map(|player| crate::artifacts::PlayerSends {
                    player,
                    scheduled_sends: plans
                        .iter()
                        .find(|plan| plan.player == player)
                        .map_or(0, |plan| count_u64(plan.sends.len())),
                    warmup_sends: config.warmup_sends_for(player),
                    measured_sends: config.measured_sends_for(player),
                })
                .collect()
        } else {
            Vec::new()
        },
    };
    let identity = match &config.endpoint {
        Some(base) => ServerIdentity {
            endpoint: base.clone(),
            pid: None,
            binary_sha256: config
                .external_host_evidence
                .as_ref()
                .map(|evidence| evidence.binary_sha256.clone()),
            binary_bytes: config
                .external_host_evidence
                .as_ref()
                .map(|evidence| evidence.binary_bytes),
            config_overlay_sha256: overlay_sha256(&config)?,
            config_provenance: config.external_host_evidence.clone().map_or(
                ConfigProvenance::UnknownExternal,
                |evidence| ConfigProvenance::ExternalHostDeclared {
                    evidence: Box::new(evidence),
                },
            ),
        },
        None => {
            let (pid, binary_sha256, binary_bytes, config_provenance) = {
                let slot = server_slot.lock().await;
                let server = slot.as_ref().expect("spawned server exists during setup");
                let (binary_sha256, binary_bytes) = diagnostics::sha256_file(server.binary_path())?;
                (
                    server.pid(),
                    binary_sha256,
                    binary_bytes,
                    ConfigProvenance::spawned(server.port, server.effective_config().clone())?,
                )
            };
            ServerIdentity {
                endpoint: endpoint_base.clone(),
                pid: Some(pid),
                binary_sha256: Some(binary_sha256),
                binary_bytes: Some(binary_bytes),
                config_overlay_sha256: overlay_sha256(&config)?,
                config_provenance,
            }
        }
    };
    artifacts::write_manifest(
        &config.output_dir,
        &run_id,
        &config,
        workload,
        identity,
        BuildIdentity::current(),
        spool_budget,
    )?;

    let preparation_started = Instant::now();
    let peer_progress: BTreeMap<_, _> = plans
        .iter()
        .map(|plan| {
            (
                plan.name.clone(),
                PeerProgress::planned(preparation_started),
            )
        })
        .collect();
    let preparation = PreparationEvidence {
        output_dir: &config.output_dir,
        progress: &peer_progress,
        log: &log,
        finished: false,
    };
    // Join phase: every peer of a room joins before the next room starts
    // (the first join creates the room; intra-room joins are concurrent).
    // Each join records the room's member roster (`PlayerId` -> peer name)
    // so `DeliveryReport` gap ranges attribute their omissions to a sender.
    let registry: SenderRegistry = Arc::new(dashmap::DashMap::new());
    // One joined peer: its plan identity, the session halves, its PlayerId
    // (the registry key), the join snapshot's `(id, seq tail)` stamps, and
    // (`v3-compact`) its sender-index table.
    struct JoinedPeer {
        plan: SenderPlan,
        sink: WsSink,
        rx: WsReceiver,
        player_id: PlayerId,
        tails: crate::snapshot_tails::SnapshotTails,
        senders: Option<CompactSenderTable>,
    }
    let (release_joins, joined) = tokio::sync::watch::channel(false);
    let mut prepared = tokio::task::JoinSet::new();
    // Group the plans by room once: filtering every plan per room is
    // quadratic in the room count (#2015).
    let mut room_plans: Vec<Vec<&SenderPlan>> = (0..config.rooms).map(|_| Vec::new()).collect();
    for plan in &plans {
        if let Some(room) = usize::try_from(plan.room)
            .ok()
            .and_then(|room| room_plans.get_mut(room))
        {
            room.push(plan);
        }
    }
    // Up to `prepare_rooms` rooms connect and join at once; each room's
    // peers join together, and each room's deadline starts when its own
    // preparation starts. Every joined socket is serviced as soon as it
    // joins, whatever its room's other peers are doing.
    let room_limit = count_usize(config.prepare_rooms);
    let mut unfinished_peers: Vec<usize> = room_plans.iter().map(Vec::len).collect();
    let mut waiting_rooms = room_plans.into_iter().enumerate();
    let mut rooms_in_flight = 0_usize;
    let mut joins = futures_util::stream::FuturesUnordered::new();
    loop {
        while rooms_in_flight < room_limit {
            let Some((room, members)) = waiting_rooms.next() else {
                break;
            };
            if members.is_empty() {
                continue;
            }
            rooms_in_flight += 1;
            let preparation_deadline = Instant::now() + STEP_TIMEOUT * 6;
            joins.extend(members.into_iter().map(|plan| {
                let config = &config;
                let dialer = &dialer;
                let log = &log;
                let progress = peer_progress
                    .get(&plan.name)
                    .expect("planned peer progress");
                let designated = slow_reader_name(config).as_deref()
                    == Some(RunConfig::peer_name(plan.room, plan.player).as_str())
                    || paused_reader_name(config).as_deref()
                        == Some(RunConfig::peer_name(plan.room, plan.player).as_str());
                // The experiment's opaque sender: peer 0 negotiates rkyv (the
                // overlay enables it; the negotiation verifies the server
                // advertised it). A `v3-msgpack` run's peers all negotiate
                // MessagePack.
                let game_data_format = peer_game_data_format(config, plan.player);
                async move {
                    let result = tokio::time::timeout_at(
                        preparation_deadline,
                        connect_and_join(
                            dialer,
                            config.encoding,
                            config.room_code(plan.room),
                            config.players_per_room,
                            plan,
                            designated,
                            game_data_format,
                            Some(progress),
                            false,
                            Some(log.as_ref()),
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| Err("initial preparation deadline exceeded".into()));
                    if result.is_ok() {
                        progress.connection_stage("prepared");
                    } else {
                        progress.returned();
                        if let Err(failure) = &result {
                            log.push_join_failure(format!("{}: {failure}", plan.name));
                        }
                    }
                    (room, plan, progress, result)
                }
            }));
        }
        let Some((room, plan, progress, result)) = joins.next().await else {
            break;
        };
        if let Some(unfinished) = unfinished_peers.get_mut(room) {
            *unfinished = unfinished.saturating_sub(1);
            if *unfinished == 0 {
                rooms_in_flight = rooms_in_flight.saturating_sub(1);
            }
        }
        if let Ok((sink, mut rx, player_id, tails, mut senders)) = result {
            let plan = plan.clone();
            let progress = progress.clone();
            let log = Arc::clone(&log);
            let joined = joined.clone();
            prepared.spawn(async move {
                if let Err(error) = service_prepared_socket(&mut rx, joined, senders.as_mut()).await
                {
                    progress.returned();
                    log.push_join_failure(format!("{}: {error}", plan.name));
                    return None;
                }
                Some(JoinedPeer {
                    plan,
                    sink,
                    rx,
                    player_id,
                    tails,
                    senders,
                })
            });
        }
    }
    drop(joins);

    artifacts::write_json(
        config.output_dir.join("peer-progress.json"),
        &peer_progress_snapshot(&peer_progress),
    )?;
    let max_intended_us = plans
        .iter()
        .map(SenderPlan::last_intended_us)
        .max()
        .unwrap_or(0);
    let hook_extra_us = config.pause_sends.map_or(0, |pause| micros(pause.duration))
        + config.stall_senders.map_or(0, micros)
        + config.pause_reads.map_or(0, micros);
    // Quiescence must cover both a bound-late last send (up to the
    // generator-lag bound past its intended time) AND the quiet delivery
    // drain after that send — never one at the expense of the other.
    let quiescence_us =
        max_intended_us + micros(config.generator_lag_bound) + micros(config.drain_grace);
    let max_reconnects = plans
        .iter()
        .map(|plan| plan.sends.churn_instants().count())
        .max()
        .unwrap_or(0);
    let total_reconnect_delay_us = micros(config.reconnect_delay.unwrap_or_default())
        .saturating_mul(u64::try_from(max_reconnects).unwrap_or(0));
    let (deadline_quiescence_us, reconnect_allowance_us) = if config.legacy_reconnect_deadline {
        (quiescence_us.saturating_sub(total_reconnect_delay_us), 0)
    } else {
        (quiescence_us, reconnect_budget_us(max_reconnects))
    };
    let hard_deadline_us = peer_deadline_us(
        deadline_quiescence_us,
        hook_extra_us,
        reconnect_allowance_us,
    );
    let (mut start_tx, start_rx) = tokio::sync::watch::channel(None);
    let mut readiness = Vec::new();

    // Declared slow-reader hook: the designated peer stops reading after its
    // join; the fault is declared at arm time so a replay sees it.
    let slow_reader_name = config.slow_reader.then(|| RunConfig::peer_name(0, 0));
    if let Some(name) = &slow_reader_name {
        log.push_fault(InvalidReason::SlowConsumerDisconnect {
            recipients: vec![name.clone()],
        });
    }

    // Build the sampler client and collect its process facts before arming.
    let mut sampler_builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    if let Some(path) = &config.tls_ca_file {
        // The scrape of a TLS endpoint trusts only the CA file, as the peers
        // do: no platform or built-in roots.
        let pem = std::fs::read(path)
            .map_err(|error| format!("read TLS CA file {}: {error}", path.display()))?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|error| format!("parse TLS CA file {}: {error}", path.display()))?;
        sampler_builder = sampler_builder.tls_certs_only(certificates);
    }
    let sampler_client = sampler_builder
        .build()
        .map_err(|error| format!("build capacity metrics scrape client: {error}"))?;
    let sampler_pid = server_slot.lock().await.as_ref().map(ServerProcess::pid);
    let sampler_url = metrics_url(&endpoint_base);
    let samples: Arc<std::sync::Mutex<Vec<IntervalSample>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut auxiliary_handles = Vec::new();
    {
        let samples = Arc::clone(&samples);
        let log = Arc::clone(&log);
        let mut start = start_rx.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        readiness.push(ready_rx);
        let interval = config.sample_interval;
        let class = (config.delivery_class != DeliveryClass::Reliable
            || config.experiment.is_some())
        .then_some(config.delivery_class);
        auxiliary_handles.push(tokio::spawn(async move {
            match ready_for_epoch(ready_tx, &mut start).await {
                Ok(epoch) => {
                    sample_loop(
                        sampler_client,
                        epoch,
                        epoch + Duration::from_micros(quiescence_us + hook_extra_us),
                        interval,
                        sampler_url,
                        sampler_pid,
                        class,
                        samples,
                    )
                    .await
                }
                Err(error) => {
                    log.push_fault(InvalidReason::RunnerDeadlineExceeded { detail: error })
                }
            }
        }));
    }

    // Prepare the kill hook before arming; its timer uses the shared epoch.
    if let Some(kill_after) = config.kill_server_after {
        let slot = Arc::clone(&server_slot);
        let log = Arc::clone(&log);
        let mut start = start_rx.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        readiness.push(ready_rx);
        auxiliary_handles.push(tokio::spawn(async move {
            let epoch = match ready_for_epoch(ready_tx, &mut start).await {
                Ok(epoch) => epoch,
                Err(error) => {
                    log.push_fault(InvalidReason::RunnerDeadlineExceeded { detail: error });
                    return;
                }
            };
            tokio::time::sleep_until(epoch + kill_after).await;
            // Declare the fault before socket errors can observe the action.
            log.push_fault(InvalidReason::ServerTerminated);
            let process = slot.lock().await.take();
            if let Some(mut process) = process {
                process.kill_and_wait().await;
            }
        }));
    }

    // Slow-reader hook: the designated peer's receive half joins its task
    // but is never polled, so its socket wedges exactly like a stalled
    // client while its send schedule continues. The paused-reader hook is
    // the lossy-class analog: the designated peer does not read until the
    // resume instant (server-side lossy-class pressure engages once the
    // bounded kernel handoff and outbound queue fill), then drains.
    let paused_reader = paused_reader_name(&config);
    let mut handles = Vec::new();
    release_joins.send_replace(true);
    let mut peers = Vec::new();
    while let Some(result) = prepared.join_next().await {
        if let Some(peer) = result.map_err(|error| format!("capacity preparation task: {error}"))? {
            peers.push(peer);
        }
    }
    peers.sort_unstable_by_key(|peer| (peer.plan.room, peer.plan.player));
    for JoinedPeer {
        plan,
        sink,
        rx,
        player_id,
        tails,
        senders,
    } in peers
    {
        let name = plan.name.clone();
        let room = plan.room;
        let hold_reads_for = paused_reader
            .as_deref()
            .filter(|designated| *designated == name.as_str())
            .map(|_| config.pause_reads.expect("paused reader carries its pause"));
        let churn_cycles: Vec<PeerChurnCycle> = plan
            .sends
            .churn_instants()
            .enumerate()
            .map(|(cycle_index, (disconnect_us, reconnect_us))| {
                // A room replacement's k-th wave (per this peer) rejoins the
                // room's generation k + 1 — a fresh room code, so the
                // replacement creates a genuinely new room. A burst rejoins
                // the same room every cycle.
                let generation = match config.churn {
                    ChurnSchedule::RoomReplacement { .. } => {
                        u32::try_from(cycle_index).map_or(0, |index| index + 1)
                    }
                    _ => 0,
                };
                PeerChurnCycle {
                    disconnect_us,
                    reconnect_us,
                    rejoin_room_code: RunConfig::room_code_for_generation(
                        config.room_code_prefix.as_deref(),
                        room,
                        generation,
                    ),
                }
            })
            .collect();
        let is_slow_reader = slow_reader_name.as_deref() == Some(name.as_str());
        let game_data_format = peer_game_data_format(&config, plan.player);
        let opaque_sender = opaque_sender_format(&config, plan.player).is_some();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        readiness.push(ready_rx);
        let progress = peer_progress
            .get(&name)
            .expect("planned peer progress")
            .clone();
        let completion = progress.clone();
        let task = peer_task(
            name,
            plan,
            PeerFacts {
                dialer: dialer.clone(),
                encoding: config.encoding,
                players_per_room: config.players_per_room,
                payload_bytes: config.payload_bytes,
                payload_shape: config.payload_shape,
                payload_frames: payload_frames.clone(),
                delivery_class: config.delivery_class,
                latest_keys_per_sender: config.latest_keys_per_sender,
                generator_lag_bound_us: micros(config.generator_lag_bound),
                pause_sends: config.pause_sends,
                stall_senders: config.stall_senders,
                experiment: ExperimentContext {
                    active: config.experiment == Some(Experiment::UnsupportedFormat),
                    opaque_sender,
                    // A `v3-compact` peer also negotiates MessagePack, but
                    // its frames are compact frames, not v3 binary maps.
                    message_pack: game_data_format == Some(GameDataEncoding::MessagePack)
                        && config.encoding != Encoding::V3Compact,
                },
                game_data_format,
                progress: Some(progress),
                host_pause: host_pause_handle.clone(),
            },
            churn_cycles,
            start_rx.clone(),
            ready_tx,
            Arc::clone(&registry),
            (sink, rx, player_id, tails, senders),
            Arc::clone(&log),
            quiescence_us,
            hard_deadline_us,
            hold_reads_for,
            is_slow_reader,
        );
        handles.push(tokio::spawn(async move {
            completion.observe(task).await;
            completion.returned();
        }));
    }

    // Only the owned tasks retain epoch receivers during arming.
    drop(start_rx);
    // Every task has finished initial setup before one immutable clock starts.
    let epoch = preparation
        .arm(
            readiness,
            &mut start_tx,
            Instant::now() + STEP_TIMEOUT,
            &mut handles,
            &mut auxiliary_handles,
        )
        .await?;
    log.set_workload_epoch(epoch.into_std());
    // This covers schedule, declared hooks, lag allowance, delivery drain, and
    // one bounded reconnect step.
    let hard_deadline = epoch + Duration::from_micros(hard_deadline_us);

    // Stop every evidence producer before taking final records or propagating errors.
    let mut interrupted = None;
    let peer_result = await_peers_or_stop(
        handles,
        hard_deadline,
        log.wait_record_budget_exhausted(),
        || {
            interrupted = Some((
                micros(epoch.elapsed()),
                peer_progress_snapshot(&peer_progress),
            ));
        },
    )
    .await;
    let auxiliary_result = abort_and_join(auxiliary_handles).await;
    let interruption = interrupted.map(|(at_us, peers)| json!({"at_us": at_us, "peers": peers}));
    let interruption_artifact = interruption.as_ref().map_or(Ok(()), |snapshot| {
        artifacts::write_json(config.output_dir.join("peer-interruption.json"), snapshot)
    });
    if peer_result.is_err() || auxiliary_result.is_err() {
        if let Some(snapshot) = &interruption {
            eprintln!("capacity peer interruption: {snapshot}");
        }
        if let Err(error) = &interruption_artifact {
            eprintln!("capacity peer interruption artifact: {error}");
        }
    }
    if !peer_result? && !log.record_budget_exhausted() {
        log.push_fault(InvalidReason::RunnerDeadlineExceeded {
            detail: "generator or receiver tasks outlived the quiescence margin".to_string(),
        });
    }
    auxiliary_result?;
    let host_pause = host_heartbeat.finish(epoch);
    let interval_samples = take_interval_samples(&samples);

    // The registry is complete only after every peer task is done: record
    // it once, before the snapshot the artifacts write.
    log.set_registry(
        registry
            .iter()
            .map(|entry| {
                let (name, epoch) = entry.value();
                (entry.key().to_string(), (name.to_string(), *epoch))
            })
            .collect(),
    );
    let evidence_finished_us = micros(epoch.elapsed());
    let mut records = log.take_records();
    let lifecycle = peer_progress_snapshot(&peer_progress);
    let bounded = if spool_budget.is_some() {
        let completed_sends = log.completed_room_capture_sends();
        let capture_queue = log.room_capture_queue();
        let scheduled_sends = plans
            .iter()
            .map(|plan| plan.sends.len() as u64)
            .sum::<u64>();
        let finished = log.finish_room_capture();
        let evidence = [
            artifacts::write_json(config.output_dir.join("peer-progress.json"), &lifecycle),
            artifacts::write_intervals(&config.output_dir, &interval_samples),
            artifacts::write_deliveries(&config.output_dir, &records),
        ];
        if let Err(error) = finished {
            let status = json!({
                "status": "generator_invalidated",
                "capture_queue": capture_queue,
                "detail": error,
                "reasons": records.faults,
                "scheduled_sends": scheduled_sends,
                "completed_sends": completed_sends,
                "unsent": scheduled_sends.saturating_sub(completed_sends),
            });
            let status =
                artifacts::write_json(config.output_dir.join("room-capture-status.json"), &status);
            for evidence in evidence.into_iter().chain([status]) {
                if let Err(evidence_error) = evidence {
                    eprintln!("capture invalidation evidence: {evidence_error}");
                }
            }
            return Err(error);
        }
        let evaluation = (|| {
            for result in evidence {
                result?;
            }
            let replay = crate::room_spool::RoomReplay::open(
                &config.output_dir.join("rooms"),
                config.rooms as usize,
            )?;
            let (capture_rows, _) = crate::room_spool::row_limits(&config)?;
            let evaluation =
                crate::partition_oracle::evaluate_rooms(&replay, &config, &plans, &records)?;
            if evaluation.is_none() {
                config.validate_raw_event_budget().map_err(|error| {
                    format!("exact diagnostics require the legacy memory budget: {error}")
                })?;
                replay.restore_hot_records(
                    &mut records,
                    capture_rows,
                    config.raw_event_budget_bytes,
                )?;
            }
            Ok::<_, String>(evaluation)
        })();
        if let Err(error) = &evaluation {
            if let Err(status_error) = artifacts::write_json(
                config.output_dir.join("room-capture-status.json"),
                &json!({
                    "status": "room_evaluation_failed",
                    "detail": error,
                    "scheduled_sends": scheduled_sends,
                    "completed_sends": completed_sends,
                    "unsent": scheduled_sends.saturating_sub(completed_sends),
                }),
            ) {
                eprintln!("capture evaluation evidence: {status_error}");
            }
        }
        evaluation?
    } else {
        None
    };
    let (mut summary, histogram) = match bounded {
        Some(evaluation) => (evaluation.summary, Some(evaluation.histogram)),
        None => (
            oracle::summarize(
                &plans,
                &roster,
                &records,
                micros(config.generator_lag_bound),
                config.payload_rule(),
                config.delivery_class,
                &churn_plan,
                config.experiment,
            ),
            None,
        ),
    };
    summary.room_rates = oracle::room_rates_for(&config, &summary.payload_bytes);

    summary.server_resources = artifacts::server_resources(&interval_samples);
    if spool_budget.is_none() {
        artifacts::write_json(config.output_dir.join("peer-progress.json"), &lifecycle)?;
    }
    if !summary.valid {
        let mut progress = SenderProgress::planned(&plans);
        if histogram.is_some() {
            let replay = crate::room_spool::RoomReplay::open(
                &config.output_dir.join("rooms"),
                config.rooms as usize,
            )?;
            let (capture_rows, _) = crate::room_spool::row_limits(&config)?;
            replay.visit_ordered(capture_rows, |event| {
                if let crate::room_spool::RoomEvent::Sent(sent) = event {
                    SenderProgress::record(&mut progress, &sent, sent.sender.as_str());
                }
            })?;
        } else {
            for sent in &records.sent {
                SenderProgress::record(&mut progress, sent, sent.sender.as_str());
            }
        }
        let mut evidence = invalid_run_diagnostics_from_progress(
            &run_id,
            &config,
            progress,
            &records,
            &interval_samples,
            &summary,
            evidence_finished_us,
            tokio::runtime::Handle::current().metrics().num_workers(),
        );
        evidence["peer_lifecycle"] =
            serde_json::to_value(&lifecycle).expect("peer progress serializes");
        evidence["host_pause"] = serde_json::to_value(&host_pause).expect("host pause serializes");
        if let Some(interruption) = &interruption {
            evidence["peer_interruption"] = interruption.clone();
        }
        eprintln!("capacity invalid run: {evidence}");
    }

    if spool_budget.is_none() {
        artifacts::write_deliveries(&config.output_dir, &records)?;
        artifacts::write_intervals(&config.output_dir, &interval_samples)?;
    }
    if let Some(histogram) = histogram {
        artifacts::write_latency_histogram(&config.output_dir, &histogram)?;
    } else {
        artifacts::write_histogram(&config.output_dir, &records)?;
    }
    artifacts::write_json(config.output_dir.join(artifacts::SUMMARY_FILE), &summary)?;
    interruption_artifact?;
    if config.receipt_timings {
        if let Some(timings) = log.take_receipt_timings() {
            // Every producer has joined. No formatting or diagnostic file writes
            // occur in receipt ingestion or while its mutex is held.
            let evidence = timings.into_evidence(&records)?;
            artifacts::write_json(config.output_dir.join("receipt-timings.json"), &evidence)?;
        }
    }

    let final_counters = interval_samples
        .iter()
        .rev()
        .find(|sample| sample.scrape_error.is_none())
        .map(|sample| sample.counters.clone());
    Ok(RunOutcome {
        run_id,
        output_dir: config.output_dir,
        final_counters,
        host_pause,
        summary,
    })
}

#[derive(Clone, Copy, serde::Serialize)]
struct CompletedSend {
    seq: u64,
    phase: crate::schedule::Phase,
    intended_us: u64,
    sent_us: u64,
    lag_us: u64,
}

#[derive(Default)]
struct SenderProgress {
    completed: u64,
    first: Option<CompletedSend>,
    last: Option<CompletedSend>,
    worst: Option<CompletedSend>,
}

impl SenderProgress {
    fn planned(plans: &[SenderPlan]) -> BTreeMap<String, Self> {
        plans
            .iter()
            .map(|plan| (plan.name.clone(), Self::default()))
            .collect()
    }

    fn record<Name>(progress: &mut BTreeMap<String, Self>, sent: &SentEvent<Name>, sender: &str) {
        let peer = match progress.get_mut(sender) {
            Some(peer) => peer,
            None => progress.entry(sender.to_owned()).or_default(),
        };
        peer.completed += 1;
        let sample = CompletedSend {
            seq: sent.seq,
            phase: sent.phase,
            intended_us: sent.intended_us,
            sent_us: sent.sent_us,
            lag_us: sent.sent_us.saturating_sub(sent.intended_us),
        };
        let key = |sample: CompletedSend| (sample.sent_us, sample.seq);
        if peer.first.is_none_or(|first| key(sample) < key(first)) {
            peer.first = Some(sample);
        }
        if peer.last.is_none_or(|last| key(sample) > key(last)) {
            peer.last = Some(sample);
        }
        if peer.worst.is_none_or(|worst| sample.lag_us > worst.lag_us) {
            peer.worst = Some(sample);
        }
    }
}

/// Transfer stopped sampler evidence into artifact processing.
fn take_interval_samples(samples: &std::sync::Mutex<Vec<IntervalSample>>) -> Vec<IntervalSample> {
    std::mem::take(&mut *samples.lock().expect("interval samples poisoned"))
}

fn interval_evidence(sample: &IntervalSample) -> serde_json::Value {
    json!({"t_us": sample.t_us, "timing": sample.timing, "scrape_failed": sample.scrape_error.is_some(),
        "server_cpu_seconds": sample.server_cpu_seconds,
        "server_user_cpu_seconds": sample.server_user_cpu_seconds,
        "server_system_cpu_seconds": sample.server_system_cpu_seconds,
        "generator_cpu_seconds": sample.generator_cpu_seconds,
        "server_cgroup_cpu": sample.server_cgroup_cpu,
        "generator_cgroup_cpu": sample.generator_cgroup_cpu,
        "generator_scheduling": sample.generator_scheduling,
        "server_scheduling": sample.server_scheduling,
        "server_rss_bytes": sample.server_rss_bytes,
        "generator_rss_bytes": sample.generator_rss_bytes})
}

// Connection and scrape errors can carry endpoint credentials. Keep error
// kinds and numeric context here; the artifacts retain the original details.
fn reason_evidence(reason: &InvalidReason) -> serde_json::Value {
    if let InvalidReason::JoinFailed { failures } = reason {
        return json!({"kind":"join_failed", "failure_count":failures.len(),
            "details_omitted":true});
    }
    fn omit_details(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                if fields.remove("detail").is_some() {
                    fields.insert("detail_omitted".into(), serde_json::Value::Bool(true));
                }
                for child in fields.values_mut() {
                    omit_details(child);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    omit_details(child);
                }
            }
            _ => {}
        }
    }
    let mut evidence = serde_json::to_value(reason).expect("reason evidence serializes");
    omit_details(&mut evidence);
    evidence
}

/// Failure-only context retains three send observations per peer and a
/// constant sampler context. It does not infer a cause from timing gaps.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn invalid_run_diagnostics(
    run_id: &str,
    config: &RunConfig,
    plans: &[SenderPlan],
    records: &RunRecords,
    samples: &[IntervalSample],
    summary: &OutcomeSummary,
    finished_us: u64,
    runtime_workers: usize,
) -> serde_json::Value {
    let mut progress = SenderProgress::planned(plans);
    for sent in &records.sent {
        SenderProgress::record(&mut progress, sent, sent.sender.as_str());
    }
    invalid_run_diagnostics_from_progress(
        run_id,
        config,
        progress,
        records,
        samples,
        summary,
        finished_us,
        runtime_workers,
    )
}

#[allow(clippy::too_many_arguments)]
fn invalid_run_diagnostics_from_progress(
    run_id: &str,
    config: &RunConfig,
    progress: BTreeMap<String, SenderProgress>,
    records: &RunRecords,
    samples: &[IntervalSample],
    summary: &OutcomeSummary,
    finished_us: u64,
    runtime_workers: usize,
) -> serde_json::Value {
    let peers: Vec<_> = progress
        .into_iter()
        .map(|(sender, peer)| {
            json!({
                "sender": sender, "completed": peer.completed,
                "first": peer.first,
                "last": peer.last,
                "worst": peer.worst,
            })
        })
        .collect();
    let mut largest_gap = (0_u64, None, None);
    let mut previous: Option<&IntervalSample> = None;
    for next in samples {
        let gap = next
            .t_us
            .saturating_sub(previous.map_or(0, |sample| sample.t_us));
        if gap > largest_gap.0 {
            largest_gap = (gap, previous, Some(next));
        }
        previous = Some(next);
    }
    let tail_gap = finished_us.saturating_sub(previous.map_or(0, |sample| sample.t_us));
    if tail_gap > largest_gap.0 {
        largest_gap = (tail_gap, previous, None);
    }
    json!({"event":"capacity_invalid_run", "run_id":run_id, "runtime_workers":runtime_workers,
        "workload": {"encoding":config.encoding, "delivery_class":config.delivery_class,
            "seed":config.seed, "churn":config.churn, "experiment":config.experiment,
            "stall_senders_us":config.stall_senders.map(micros),
            "pause_reads_us":config.pause_reads.map(micros),
            "kill_server_after_us":config.kill_server_after.map(micros),
            "pause_sends":config.pause_sends.map(|pause|json!({
                "after_seq":pause.after_seq, "duration_us":micros(pause.duration)})),
            "slow_reader":config.slow_reader, "latest_keys_per_sender":config.latest_keys_per_sender,
            "payload_bytes":config.payload_bytes, "payload_shape":config.payload_shape,
            "send_alignment":config.send_alignment, "rooms":config.rooms,
            "players_per_room":config.players_per_room,
            "send_rate_per_sender":config.send_rate_per_sender,
            "warmup_us":micros(config.warmup), "duration_us":micros(config.duration),
            "lag_bound_us":micros(config.generator_lag_bound),
            "drain_grace_us":micros(config.drain_grace),
            "sample_interval_us":micros(config.sample_interval)},
        "raw_fault_count":records.faults.len(),
        "raw_faults":records.faults.iter().take(16).map(reason_evidence).collect::<Vec<_>>(),
        "summary_reason_count":summary.reasons.len(),
        "summary_reasons":summary.reasons.iter().take(16).map(reason_evidence).collect::<Vec<_>>(),
        "senders":peers,
        "sampler": {"count":samples.len(), "finished_us":finished_us,
            "largest_gap_us":largest_gap.0,
            "gap_start_us":largest_gap.1.map_or(0, |sample| sample.t_us),
            "gap_end_us":largest_gap.2.map_or(finished_us, |sample| sample.t_us),
            "before":largest_gap.1.map(interval_evidence),
            "after":largest_gap.2.map(interval_evidence),
            "recent":samples.iter().rev().take(3).map(interval_evidence).collect::<Vec<_>>()}})
}

/// A failed scheduled send and an over-bound completed send are different
/// observations. These timestamps separate wake, preparation, and write time.
#[derive(serde::Serialize)]
struct SendLagObservation<'a> {
    event: &'static str,
    stage: &'static str,
    sender: &'a str,
    seq: u64,
    phase: crate::schedule::Phase,
    intended_us: u64,
    observed_us: u64,
    lag_us: u64,
    bound_us: u64,
    wake_us: u64,
    write_start_us: Option<u64>,
    sent_us: Option<u64>,
    preparation_us: Option<u64>,
    write_elapsed_us: Option<u64>,
    reporting_worker: Option<diagnostics::ThreadScheduling>,
    /// Run-relative bounds enclose the wall read and worker snapshot.
    report_started_us: u64,
    report_finished_us: u64,
    /// Wall-clock anchor for external observers; clock steps remain possible.
    report_unix_ns: Option<u64>,
}

fn send_lag_observation<'a>(
    epoch: Instant,
    sender: &'a str,
    send: ScheduledSend,
    bound_us: u64,
    wake_us: u64,
    write_times: Option<(u64, u64)>,
) -> SendLagObservation<'a> {
    let observed_us = write_times.map_or(wake_us, |(_, sent_us)| sent_us);
    let report_started_us = micros(epoch.elapsed());
    let report_unix_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok());
    let reporting_worker = diagnostics::current_thread_scheduling();
    let report_finished_us = micros(epoch.elapsed());
    SendLagObservation {
        event: "capacity_generator_lag",
        stage: if write_times.is_some() {
            "completed_write"
        } else {
            "before_write"
        },
        sender,
        seq: send.seq,
        phase: send.phase,
        intended_us: send.intended_us,
        observed_us,
        lag_us: observed_us.saturating_sub(send.intended_us),
        bound_us,
        wake_us,
        write_start_us: write_times.map(|(start, _)| start),
        sent_us: write_times.map(|(_, sent)| sent),
        preparation_us: write_times.map(|(start, _)| start.saturating_sub(wake_us)),
        write_elapsed_us: write_times.map(|(start, sent)| sent.saturating_sub(start)),
        reporting_worker,
        report_started_us,
        report_finished_us,
        report_unix_ns,
    }
}

fn report_send_lag(log: &EventLog, observation: &SendLagObservation<'_>) {
    log.capture_receipt_timings_at_send_lag(
        observation.sender,
        observation.seq,
        observation.stage,
        observation.observed_us,
        observation.bound_us,
    );
    let evidence = serde_json::to_string(observation).expect("send lag evidence serializes");
    eprintln!("capacity generator lag: {evidence}");
}

/// SHA-256 of the server config overlay bytes (the overlay itself is part of
/// the manifest's recorded config). This does not identify an external server.
fn overlay_sha256(config: &RunConfig) -> Result<String, String> {
    let bytes = serde_json::to_vec(&config.server_overlay)
        .map_err(|error| format!("serialize server overlay: {error}"))?;
    Ok(diagnostics::sha256_bytes(&bytes))
}

/// The negotiated game-data format for a peer in an unsupported-format
/// experiment run: peer 0 of every room is the opaque sender, everyone else
/// stays JSON. `None` outside the experiment.
fn opaque_sender_format(config: &RunConfig, player: u32) -> Option<GameDataEncoding> {
    match config.experiment {
        Some(Experiment::UnsupportedFormat) if player == 0 => Some(GameDataEncoding::Rkyv),
        _ => None,
    }
}

/// The game-data format one peer negotiates: MessagePack for every peer of
/// a `v3-msgpack` or `v3-compact` run, the experiment's opaque format for
/// its sender, and `None` (JSON) otherwise.
fn peer_game_data_format(config: &RunConfig, player: u32) -> Option<GameDataEncoding> {
    match config.encoding {
        Encoding::V3MessagePack | Encoding::V3Compact => Some(GameDataEncoding::MessagePack),
        Encoding::V2Json | Encoding::V3Json => opaque_sender_format(config, player),
    }
}

/// One joined socket: the session halves, the peer's own `PlayerId`, the
/// join snapshot's per-member `(id, seq tail)` stamps, and (`v3-compact`)
/// the sender-index table the snapshot starts.
type JoinedSocket = (
    WsSink,
    WsReceiver,
    PlayerId,
    crate::snapshot_tails::SnapshotTails,
    Option<CompactSenderTable>,
);

/// One peer: connect (clamped for the designated reader hooks), negotiate
/// (v3), join. Returns the sink, the receive half, the peer's own
/// `PlayerId`, the snapshot's per-member `(id, seq tail)` stamps for the
/// churn record, and a `v3-compact` session's sender-index table. The
/// incarnation index is the runner's own counter (one join per connection),
/// not the snapshot's server-epoch field: the server's epoch is per
/// connection, so a fresh rejoin is a new member whose relay stream
/// restarts at `(epoch 1, seq 1)` under a new `PlayerId` (and, compact, a
/// new sender index).
#[allow(clippy::too_many_arguments)]
async fn connect_and_join(
    dialer: &Dialer,
    encoding: Encoding,
    room_code: String,
    players_per_room: u32,
    plan: &SenderPlan,
    designated: bool,
    game_data_format: Option<GameDataEncoding>,
    progress: Option<&PeerProgress>,
    retain_tails: bool,
    retries: Option<&EventLog>,
) -> Result<JoinedSocket, String> {
    let name = RunConfig::peer_name(plan.room, plan.player);
    let source = dialer.source_for(plan.room, plan.player, players_per_room);
    let recv_buffer_bytes = designated.then_some(SLOW_READER_RECV_BUFFER_BYTES);
    let stream = dial(dialer, source, recv_buffer_bytes, progress).await?;
    let (mut sink, mut rx) = stream.split();
    let compact = encoding == Encoding::V3Compact;
    if encoding.is_v3() {
        authenticate_v3(
            &mut sink,
            &mut rx,
            game_data_format,
            compact,
            dialer.codec,
            progress,
        )
        .await?;
    }
    let joined = join_room(
        &mut sink,
        &mut rx,
        &room_code,
        &name,
        players_per_room,
        progress,
        retries,
    )
    .await?;
    // A compact session names each sender by the index its snapshot (and
    // the later announcements) carries.
    let senders = compact
        .then(|| CompactSenderTable::from_snapshot(&joined.current_players))
        .transpose()
        .map_err(|detail| format!("join {room_code}: {detail}"))?;
    // Snapshot tails: per member, the id whose registry entry names its
    // incarnation, and the seq tail its stream already reached ("a
    // recipient owes no GameData at or below this sequence").
    let tails = collect_join_tails(joined.current_players, retain_tails);
    Ok((sink, rx, joined.player_id, tails, senders))
}

/// Rejoin inside the run's hard peer deadline. The inner dial, upgrade,
/// authentication, and join steps keep their individual `STEP_TIMEOUT`; this
/// outer bound only prevents the whole rejoin from outliving the run.
#[allow(clippy::too_many_arguments)]
async fn reconnect_and_join(
    deadline: Instant,
    dialer: &Dialer,
    encoding: Encoding,
    room_code: String,
    players_per_room: u32,
    plan: &SenderPlan,
    game_data_format: Option<GameDataEncoding>,
    progress: Option<&PeerProgress>,
    retries: Option<&EventLog>,
) -> Result<JoinedSocket, String> {
    match tokio::time::timeout_at(
        deadline,
        connect_and_join(
            dialer,
            encoding,
            room_code,
            players_per_room,
            plan,
            false,
            game_data_format,
            progress,
            true,
            retries,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(reconnect_deadline_detail(progress)),
    }
}

fn collect_join_tails(
    players: Vec<signal_fish_server::protocol::PlayerInfo>,
    retain: bool,
) -> crate::snapshot_tails::SnapshotTails {
    if !retain {
        return Default::default();
    }
    players
        .into_iter()
        .map(|player| {
            (
                player.name,
                (player.id.to_string(), player.seq.unwrap_or(0)),
            )
        })
        .collect()
}

fn slow_reader_name(config: &RunConfig) -> Option<String> {
    config.slow_reader.then(|| RunConfig::peer_name(0, 0))
}

/// The designated read-pause peer (the lossy-class pressure control).
fn paused_reader_name(config: &RunConfig) -> Option<String> {
    config
        .pause_reads
        .is_some()
        .then(|| RunConfig::peer_name(0, 0))
}

/// Poll the read half so tungstenite flushes automatic Pong replies during setup.
/// A `v3-compact` socket's table takes the announcements of the room's later
/// joiners here, before any of their frames can arrive.
async fn service_prepared_socket(
    rx: &mut WsReceiver,
    mut release: tokio::sync::watch::Receiver<bool>,
    mut senders: Option<&mut CompactSenderTable>,
) -> Result<(), String> {
    loop {
        let frame = tokio::select! {
            biased;
            released = release.wait_for(|released| *released) => {
                return released.map(drop).map_err(|_| "join preparation cancelled".into());
            }
            frame = rx.next() => frame,
        };
        match frame {
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<ServerMessage>(&text) {
                Ok(ServerMessage::GameData { .. } | ServerMessage::DeliveryReport(_)) => {
                    return Err("delivery evidence arrived before workload start".into());
                }
                Ok(ServerMessage::Error {
                    message,
                    error_code,
                }) => {
                    return Err(format!(
                        "server error during preparation: {message} ({error_code:?})"
                    ));
                }
                Ok(message) => {
                    if let Some(senders) = senders.as_deref_mut() {
                        senders.observe(&message)?;
                    }
                }
                Err(error) => {
                    return Err(format!("invalid server frame during preparation: {error}"))
                }
            },
            Some(Ok(Message::Binary(_))) => {
                return Err("binary evidence arrived before workload start".into())
            }
            Some(Ok(Message::Close(frame))) => {
                return Err(format!("server closed during preparation: {frame:?}"))
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("socket failed during preparation: {error}")),
            None => return Err("socket ended during preparation".into()),
        }
    }
}

fn peer_websocket_config() -> WebSocketConfig {
    // Each connection reserves and clears its read chunk before reading.
    WebSocketConfig::default().read_buffer_size(PEER_READ_BUFFER_BYTES)
}

/// How every peer reaches the endpoint (#2015): the WebSocket URL, the TLS
/// client config for a `wss://` endpoint, and the local addresses peers bind
/// before they connect.
#[derive(Clone)]
pub(crate) struct Dialer {
    url: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    sources: Arc<[std::net::IpAddr]>,
    /// The game-data codec that each connection of a codec run (#2058)
    /// negotiates.
    codec: Option<CodecArm>,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Dialer")
            .field("url", &self.url)
            .field("tls", &self.tls.is_some())
            .field("sources", &self.sources)
            .field("codec", &self.codec)
            .finish()
    }
}

impl Dialer {
    /// A dialer for a plain `ws://` URL, with kernel-chosen source addresses.
    pub(crate) fn plain(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            tls: None,
            sources: Arc::from(Vec::new()),
            codec: None,
        }
    }

    /// A dialer for `url` with the run's TLS trust and source addresses.
    fn for_run(url: String, config: &RunConfig) -> Result<Self, String> {
        let tls = if url.starts_with("wss://") {
            let path = config.tls_ca_file.as_ref().ok_or_else(|| {
                "a wss:// endpoint needs CAPACITY_RUNNER_TLS_CA_FILE (the PEM certificates \
                 that the server's chain must lead to)"
                    .to_string()
            })?;
            Some(Arc::new(tls_client_config(path)?))
        } else {
            None
        };
        Ok(Self {
            url,
            tls,
            sources: Arc::from(config.source_addrs.clone()),
            codec: config.game_data_codec,
        })
    }

    /// The source address of peer `player` in `room`: round-robin by peer
    /// index, so each address carries an even share of the connections.
    fn source_for(
        &self,
        room: u32,
        player: u32,
        players_per_room: u32,
    ) -> Option<std::net::IpAddr> {
        if self.sources.is_empty() {
            return None;
        }
        let peer = u64::from(room) * u64::from(players_per_room) + u64::from(player);
        let index = usize::try_from(peer % count_u64(self.sources.len())).ok()?;
        self.sources.get(index).copied()
    }
}

/// A rustls client config that trusts only the certificates in `path`.
fn tls_client_config(path: &std::path::Path) -> Result<rustls::ClientConfig, String> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls::pki_types::CertificateDer::pem_file_iter(path)
        .map_err(|error| format!("read TLS CA file {}: {error}", path.display()))?
    {
        let certificate = certificate
            .map_err(|error| format!("parse TLS CA file {}: {error}", path.display()))?;
        roots
            .add(certificate)
            .map_err(|error| format!("trust TLS CA in {}: {error}", path.display()))?;
    }
    if roots.is_empty() {
        return Err(format!(
            "TLS CA file {} holds no certificate",
            path.display()
        ));
    }
    // Offer the groups and the key share (the first group) of browsers and
    // OpenSSL. The rustls default is a P-384 share.
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    #[allow(deprecated)] // ring is the provider that the server uses.
    let provider = rustls::crypto::CryptoProvider {
        kx_groups: vec![X25519, SECP256R1, SECP384R1],
        ..rustls::crypto::ring::default_provider()
    };
    rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS client protocol versions: {error}"))
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
}

/// Connect a capacity-runner peer's WebSocket. `source` binds the local
/// address; `recv_buffer_bytes` clamps the kernel receive buffer BEFORE the
/// handshake (the slow-reader control's wedge must not depend on autotuned
/// loopback sysctls).
async fn dial(
    dialer: &Dialer,
    source: Option<std::net::IpAddr>,
    recv_buffer_bytes: Option<u32>,
    progress: Option<&PeerProgress>,
) -> Result<WsStream, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = dialer.url.as_str();
    let request = url
        .into_client_request()
        .map_err(|error| format!("connect {url}: {error}"))?;
    let host = request
        .uri()
        .host()
        .ok_or_else(|| format!("connect {url}: missing host"))?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = match request.uri().scheme_str() {
        Some("ws") => request.uri().port_u16().unwrap_or(80),
        Some("wss") => request.uri().port_u16().unwrap_or(443),
        _ => return Err(format!("connect {url}: unsupported URL scheme")),
    };
    // Like `TcpStream::connect`, try each resolved address in order (a
    // name such as `localhost` can resolve to `::1` first while the server
    // listens on IPv4 only).
    let socket = async move {
        let mut last_error = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{host}:{port} has no address of the source address's family"),
        );
        for target in tokio::net::lookup_host((host.as_str(), port))
            .await?
            .filter(|address| source.is_none_or(|source| source.is_ipv4() == address.is_ipv4()))
        {
            let socket = if target.is_ipv4() {
                tokio::net::TcpSocket::new_v4()?
            } else {
                tokio::net::TcpSocket::new_v6()?
            };
            if let Some(bytes) = recv_buffer_bytes {
                socket.set_recv_buffer_size(bytes)?;
            }
            if let Some(source) = source {
                socket.bind(std::net::SocketAddr::new(source, 0))?;
            }
            match socket.connect(target).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    };
    connect_with_socket(url, request, socket, dialer.tls.as_ref(), progress).await
}

/// Finish a dial on `socket`: TCP connect, TLS for `wss://`, and the
/// WebSocket upgrade all share one `STEP_TIMEOUT`.
async fn connect_with_socket(
    url: &str,
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    socket: impl std::future::Future<Output = std::io::Result<tokio::net::TcpStream>>,
    tls: Option<&Arc<rustls::ClientConfig>>,
    progress: Option<&PeerProgress>,
) -> Result<WsStream, String> {
    let connect = async {
        if let Some(progress) = progress {
            progress.connection_stage("socket_connect");
        }
        let socket = socket
            .await
            .map_err(tokio_tungstenite::tungstenite::Error::Io)?;
        socket.set_nodelay(true)?;
        if let Some(progress) = progress {
            progress.connection_stage("websocket_upgrade");
        }
        tokio_tungstenite::client_async_tls_with_config(
            request,
            socket,
            Some(peer_websocket_config()),
            tls.map(|config| tokio_tungstenite::Connector::Rustls(Arc::clone(config))),
        )
        .await
    };
    match tokio::time::timeout(STEP_TIMEOUT, connect).await {
        Ok(Ok((stream, _response))) => Ok(stream),
        Ok(Err(error)) => Err(format!("connect {url}: {error}")),
        Err(_) => Err(format!("connect {url}: timed out after {STEP_TIMEOUT:?}")),
    }
}

/// v3 negotiation: `Authenticate` then await `Authenticated` + `ProtocolInfo`.
/// A requested `game_data_format` must be advertised by the server's
/// `ProtocolInfo` — the negotiation refusing it would silently downgrade the
/// session to JSON and the run would measure a different cell than its
/// manifest claims, so that refusal is loud here. A `compact` session
/// requests `compact_game_data`, and `ProtocolInfo.capabilities` must echo
/// it for the same reason.
async fn authenticate_v3(
    sink: &mut WsSink,
    rx: &mut WsReceiver,
    game_data_format: Option<GameDataEncoding>,
    compact: bool,
    codec: Option<CodecArm>,
    progress: Option<&PeerProgress>,
) -> Result<(), String> {
    // A codec run (#2058) also requests the codecs and lists its one codec.
    let codec = codec.filter(|_| compact).map(CodecArm::wire);
    let requested_capabilities = compact.then(|| {
        let mut capabilities = vec![COMPACT_GAME_DATA_CAPABILITY.to_string()];
        if codec.is_some() {
            capabilities.push(GAME_DATA_CODECS_CAPABILITY.to_string());
        }
        capabilities
    });
    let authenticate = ClientMessage::Authenticate {
        app_id: GAME_NAME.to_string(),
        connect_token: None,
        sdk_version: None,
        platform: Some("capacity-runner".to_string()),
        game_data_format,
        protocol_version: Some(3),
        supported_transports: Some(vec![Transport::Relay]),
        supported_topologies: Some(vec![Topology::Relay]),
        requested_capabilities,
        game_data_codecs: codec.map(|codec| vec![codec.id()]),
    };
    if let Some(progress) = progress {
        progress.connection_stage("authentication_write");
    }
    send_client(sink, &authenticate).await?;
    if let Some(progress) = progress {
        progress.connection_stage("authentication_reply");
    }
    let mut authenticated = false;
    let mut advertised_formats: Option<Vec<GameDataEncoding>> = None;
    let mut echoed_capabilities = Vec::new();
    let mut accepted_codecs = None;
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while !(authenticated && advertised_formats.is_some()) {
        let frame = match tokio::time::timeout_at(deadline, rx.next()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Err("connection closed during v3 authentication".to_string()),
            Err(_) => return Err("v3 authentication timed out".to_string()),
        };
        let message = decode_server_frame(frame)?;
        match message {
            ServerMessage::Authenticated { .. } => authenticated = true,
            ServerMessage::ProtocolInfo(payload) => {
                advertised_formats = Some(payload.game_data_formats);
                echoed_capabilities = payload.capabilities;
                accepted_codecs = payload.game_data_codecs;
            }
            ServerMessage::AuthenticationError { error, .. } => {
                return Err(format!("v3 authentication refused: {error}"))
            }
            _ => {}
        }
    }
    if let Some(requested) = game_data_format {
        let advertised = advertised_formats.unwrap_or_default();
        if !advertised.contains(&requested) {
            return Err(format!(
                "the server did not advertise the requested game-data format {requested:?} \
                 (advertised: {advertised:?}); the run would silently negotiate down to JSON"
            ));
        }
    }
    if compact
        && !echoed_capabilities
            .iter()
            .any(|capability| capability == COMPACT_GAME_DATA_CAPABILITY)
    {
        return Err(format!(
            "the server did not echo the requested {COMPACT_GAME_DATA_CAPABILITY:?} capability \
             (echoed: {echoed_capabilities:?}); enable protocol.enable_compact_game_data on the \
             server (SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA=true) for a v3-compact run"
        ));
    }
    if let Some(codec) = codec {
        let echoed = echoed_capabilities
            .iter()
            .any(|capability| capability == GAME_DATA_CODECS_CAPABILITY);
        if !echoed || !accepted_codecs.is_some_and(|accepted| accepted.contains(codec)) {
            return Err(format!(
                "the server did not accept the requested game-data codec {codec:?} (echoed: \
                 {echoed_capabilities:?}, accepted: {accepted_codecs:?}); enable \
                 protocol.enable_game_data_codecs on the server \
                 (SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS=true) for a codec run"
            ));
        }
    }
    Ok(())
}

/// Join the run's room and fail loudly on any refusal. Returns the join
/// payload (the room's member roster rides in `current_players`).
/// The most times that a peer sends a join again after the server refused
/// it with a busy coordination lock (#2061). Both players of a room join at
/// once, and the first join of each room creates it under the game's
/// room-cap lock. On a loaded host, the server can stop waiting for a lock
/// that another join holds (its waiter backs off for about 7.5 s inside the
/// 10 s lease) and refuse the join: the refusal is transient. Any other
/// refusal, and a busy refusal after the last retry, fails the join.
const MAX_JOIN_LOCK_RETRIES: u32 = 5;

/// The pause before the first resend of a join; each later pause is one
/// step longer.
const JOIN_LOCK_RETRY_STEP: Duration = Duration::from_millis(250);

/// Whether a join refusal names a busy server coordination lock: the
/// room's join lock (`room_join:`) or a room-cap lock (`game_room_cap:`,
/// `server_room_cap:`, `application_room_cap:`).
fn is_busy_lock(reason: &str) -> bool {
    reason.starts_with("lock busy: ")
}

/// Join `room_code`, and send the join again after a busy coordination lock
/// refused it, at most [`MAX_JOIN_LOCK_RETRIES`] times. `retries` records
/// each resend after it is written.
async fn join_room(
    sink: &mut WsSink,
    rx: &mut WsReceiver,
    room_code: &str,
    player_name: &str,
    max_players: u32,
    progress: Option<&PeerProgress>,
    retries: Option<&EventLog>,
) -> Result<signal_fish_server::protocol::RoomJoinedPayload, String> {
    let join = ClientMessage::JoinRoom {
        game_name: GAME_NAME.to_string(),
        room_code: Some(room_code.to_string()),
        player_name: player_name.to_string(),
        max_players: Some(u8::try_from(max_players).map_err(|_| {
            format!("players_per_room {max_players} exceeds the wire limit of 255")
        })?),
        supports_authority: Some(false),
        relay_transport: None,
        password: None,
        join_only: None,
    };
    let mut attempt = 0_u32;
    // A resend counts only once it is written: a deadline or a failed
    // write during the pause must not count a join that never went out.
    let mut pending_retry: Option<String> = None;
    loop {
        if let Some(progress) = progress {
            progress.connection_stage("join_write");
        }
        send_client(sink, &join).await?;
        if let (Some(log), Some(detail)) = (retries, pending_retry.take()) {
            log.push_join_retry(detail);
        }
        if let Some(progress) = progress {
            progress.connection_stage("join_snapshot");
        }
        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        let reason = loop {
            let frame = match tokio::time::timeout_at(deadline, rx.next()).await {
                Ok(Some(frame)) => frame,
                Ok(None) => return Err("connection closed while joining".to_string()),
                Err(_) => return Err(format!("join {room_code} timed out")),
            };
            match decode_server_frame(frame)? {
                ServerMessage::RoomJoined(payload) => return Ok(*payload),
                ServerMessage::RoomJoinFailed { reason, .. } => break reason,
                _ => {}
            }
        };
        if attempt >= MAX_JOIN_LOCK_RETRIES || !is_busy_lock(&reason) {
            return Err(format!("join {room_code} refused: {reason:?}"));
        }
        attempt += 1;
        pending_retry = Some(format!(
            "{player_name}: join {room_code} refused: {reason:?}; retry {attempt}"
        ));
        tokio::time::sleep(JOIN_LOCK_RETRY_STEP * attempt).await;
    }
}

/// Bound one protocol write and preserve serialization and transport errors.
async fn send_client<S>(sink: &mut S, message: &ClientMessage) -> Result<(), String>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let frame = serde_json::to_string(message).map_err(|error| format!("serialize: {error}"))?;
    tokio::time::timeout(STEP_TIMEOUT, sink.send(Message::Text(frame.into())))
        .await
        .map_err(|_| format!("handshake write timed out after {STEP_TIMEOUT:?}"))?
        .map_err(|error| format!("send: {error}"))
}

fn decode_server_frame(
    frame: Result<Message, tokio_tungstenite::tungstenite::Error>,
) -> Result<ServerMessage, String> {
    let Message::Text(text) = frame.map_err(|error| format!("websocket: {error}"))? else {
        return Err("unexpected non-text frame during handshake".to_string());
    };
    serde_json::from_str(&text).map_err(|error| format!("malformed server frame: {error}"))
}

/// Count canonical JSON bytes without retaining a second encoded payload.
/// This uses the same serializer as frames and replay byte validation.
pub(super) fn json_byte_count(
    value: &(impl serde::Serialize + ?Sized),
) -> Result<usize, serde_json::Error> {
    #[derive(Default)]
    struct ByteCount(usize);

    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("JSON byte count overflows"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// One float-heavy entity: three values, each a whole number of
/// ten-thousandths in -1000..=1000. One exact division gives the double
/// nearest that short decimal, so its shortest JSON form is the same decimal.
/// The server's parse and re-serialization then keep every byte.
fn float_entity(index: u32) -> serde_json::Value {
    let value = |axis: u32| {
        let draw = index
            .wrapping_mul(0x9E37_79B9)
            .wrapping_add(axis.wrapping_mul(0x85EB_CA6B))
            % 20_000_001;
        f64::from(i32::try_from(draw).expect("draw is below 2^25") - 10_000_000) / 10_000.0
    };
    json!({"x": value(0), "y": value(1), "z": value(2)})
}

/// The smallest float-heavy payload of one sender: one entity beside the
/// ledger fields of a u64::MAX sequence. A payload of at least this size
/// holds the shape for every sequence. The check builds no entity block.
fn float_heavy_minimum_bytes(sender: &str) -> Result<usize, String> {
    json_byte_count(&json!({
        "entities": [float_entity(0)], "ledger_sender": sender, "padding": "", "seq": u64::MAX,
    }))
    .map_err(|error| format!("serialize ledger metadata: {error}"))
}

/// The float-heavy `entities` block of one sender: as many entities as fit
/// beside the ledger fields of any u64 sequence. The block depends only on
/// the sender and the payload size. The padding string takes the remaining
/// bytes and the sequence's digit growth.
fn float_entities(sender: &str, payload_bytes: u32) -> Result<serde_json::Value, String> {
    let budget = count_usize(payload_bytes);
    let minimum = float_heavy_minimum_bytes(sender)?;
    if budget < minimum {
        return Err(format!(
            "payload_bytes ({payload_bytes}) is below the float-heavy minimum ({minimum} bytes) \
             for {sender}: one float entity and the ledger metadata"
        ));
    }
    let ledger = json!({"entities": [], "ledger_sender": sender, "padding": "", "seq": u64::MAX});
    let mut used =
        json_byte_count(&ledger).map_err(|error| format!("serialize ledger metadata: {error}"))?;
    let mut entities = Vec::new();
    for index in 0..u32::MAX {
        let entity = float_entity(index);
        let bytes = json_byte_count(&entity)
            .map_err(|error| format!("serialize float entity: {error}"))?
            + usize::from(index > 0);
        match used.checked_add(bytes) {
            Some(next) if next <= budget => used = next,
            _ => break,
        }
        entities.push(entity);
    }
    Ok(serde_json::Value::Array(entities))
}

/// The ledger fields of one send with an empty padding string.
fn ledger_metadata(
    shape: PayloadShape,
    sender: &str,
    seq: u64,
    payload_bytes: u32,
) -> Result<serde_json::Value, String> {
    let mut data = json!({"ledger_sender": sender, "seq": seq, "padding": ""});
    if shape == PayloadShape::FloatHeavy {
        data["entities"] = float_entities(sender, payload_bytes)?;
    }
    Ok(data)
}

/// Construct one exact-size application ledger document. ASCII padding does
/// not escape in JSON, so each padding character adds exactly one byte.
pub(crate) fn ledger_application_data(
    shape: PayloadShape,
    sender: &str,
    seq: u64,
    payload_bytes: u32,
) -> Result<serde_json::Value, String> {
    let mut data = ledger_metadata(shape, sender, seq, payload_bytes)?;
    let metadata_bytes =
        json_byte_count(&data).map_err(|error| format!("serialize ledger metadata: {error}"))?;
    let padding_bytes = count_usize(payload_bytes).checked_sub(metadata_bytes).ok_or_else(|| {
        format!("payload_bytes ({payload_bytes}) is below ledger metadata size ({metadata_bytes}) for {sender} seq {seq}")
    })?;
    data["padding"] = serde_json::Value::String("x".repeat(padding_bytes));
    Ok(data)
}

/// Encode the actual frame once. The protocol serializer also supplies the
/// envelope size, so JSON byte accounting does not serialize the body twice.
fn encode_application_frame(
    data: serde_json::Value,
    class: Option<WireDeliveryClass>,
    key: Option<u32>,
    opaque: bool,
) -> Result<(Message, u64), String> {
    if opaque {
        let payload = serde_json::to_vec(&data).map_err(|error| format!("serialize: {error}"))?;
        let application_bytes = count_u64(payload.len());
        return Ok((Message::Binary(payload.into()), application_bytes));
    }
    let envelope_bytes = json_byte_count(&ClientMessage::GameData {
        class,
        key,
        data: serde_json::Value::Null,
    })
    .map_err(|error| format!("serialize envelope: {error}"))?;
    let frame = serde_json::to_string(&ClientMessage::GameData { class, key, data })
        .map_err(|error| format!("serialize: {error}"))?;
    // The null placeholder contributes four bytes to the canonical envelope.
    let application_bytes = frame
        .len()
        .checked_add(4)
        .and_then(|size| size.checked_sub(envelope_bytes))
        .ok_or_else(|| "serialized GameData frame is smaller than its envelope".to_string())?;
    Ok((Message::Text(frame.into()), count_u64(application_bytes)))
}

struct OutgoingLedger {
    message: ClientMessage,
    payload_bytes: u32,
    metadata_bytes_at_zero: usize,
}

impl OutgoingLedger {
    fn new(sender: &str, payload_bytes: u32, shape: PayloadShape) -> Result<Self, String> {
        let data = ledger_application_data(shape, sender, 0, payload_bytes)?;
        let padding_bytes = data["padding"].as_str().expect("ledger padding").len();
        Ok(Self {
            message: ClientMessage::GameData {
                data,
                class: None,
                key: None,
            },
            payload_bytes,
            metadata_bytes_at_zero: count_usize(payload_bytes) - padding_bytes,
        })
    }

    fn encode(
        &mut self,
        seq: u64,
        class: Option<WireDeliveryClass>,
        key: Option<u32>,
        opaque: bool,
    ) -> Result<(Message, u64), String> {
        let metadata_bytes = self.metadata_bytes_at_zero
            + usize::try_from(seq.checked_ilog10().unwrap_or(0))
                .expect("sequence digit count fits");
        let padding_bytes = count_usize(self.payload_bytes)
            .checked_sub(metadata_bytes)
            .ok_or_else(|| {
                format!(
                    "payload_bytes ({}) is below ledger metadata size ({metadata_bytes})",
                    self.payload_bytes
                )
            })?;
        let ClientMessage::GameData {
            data,
            class: message_class,
            key: message_key,
        } = &mut self.message
        else {
            unreachable!("outgoing ledger contains GameData")
        };
        *data.get_mut("seq").expect("ledger sequence") = seq.into();
        let serde_json::Value::String(padding) = data.get_mut("padding").expect("ledger padding")
        else {
            unreachable!("ledger padding is text")
        };
        padding.truncate(padding_bytes);
        padding.extend(std::iter::repeat_n('x', padding_bytes - padding.len()));
        *message_class = class;
        *message_key = key;
        let frame = if opaque {
            Message::Binary(
                serde_json::to_vec(data)
                    .map_err(|error| format!("serialize: {error}"))?
                    .into(),
            )
        } else {
            Message::Text(
                serde_json::to_string(&self.message)
                    .map_err(|error| format!("serialize: {error}"))?
                    .into(),
            )
        };
        let application_bytes = if opaque {
            frame.len()
        } else {
            let envelope_bytes = json_byte_count(&ClientMessage::GameData {
                data: serde_json::Value::Null,
                class,
                key,
            })
            .map_err(|error| format!("serialize envelope: {error}"))?;
            frame
                .len()
                .checked_add(4)
                .and_then(|bytes| bytes.checked_sub(envelope_bytes))
                .ok_or_else(|| {
                    "serialized GameData frame is smaller than its envelope".to_string()
                })?
        };
        Ok((frame, count_u64(application_bytes)))
    }
}

/// A canonical reliable wire frame with gaps for padding and the sequence.
struct ReliableOutgoingLedger {
    template: String,
    padding_at: usize,
    sequence_at: usize,
    initial_padding: usize,
    envelope_bytes: usize,
}

impl ReliableOutgoingLedger {
    fn new(sender: &str, payload_bytes: u32, shape: PayloadShape) -> Result<Self, String> {
        let data = ledger_metadata(shape, sender, 0, payload_bytes)?;
        let metadata_bytes = json_byte_count(&data)
            .map_err(|error| format!("serialize ledger metadata: {error}"))?;
        let initial_padding = count_usize(payload_bytes).checked_sub(metadata_bytes).ok_or_else(|| {
            format!("payload_bytes ({payload_bytes}) is below ledger metadata size ({metadata_bytes}) for {sender} seq 0")
        })?;
        let template = serde_json::to_string(&ClientMessage::GameData {
            data,
            class: None,
            key: None,
        })
        .map_err(|error| format!("serialize: {error}"))?;
        // Locate the unescaped field names in the canonical serialization.
        // Quoted text inside the sender is escaped and cannot match these literals.
        // Float entities hold no strings, so they cannot match them either.
        const PADDING: &str = r#""padding":"""#;
        const SEQUENCE: &str = r#""seq":0"#;
        let padding_at = template
            .find(PADDING)
            .map(|offset| offset + PADDING.len() - 1)
            .ok_or_else(|| "canonical GameData has no empty ledger padding".to_string())?;
        let sequence_at = template
            .find(SEQUENCE)
            .map(|offset| offset + SEQUENCE.len() - 1)
            .ok_or_else(|| "canonical GameData has no zero ledger sequence".to_string())?;
        let envelope_bytes = template
            .len()
            .checked_sub(metadata_bytes)
            .ok_or_else(|| "serialized GameData frame is smaller than its ledger".to_string())?;
        Ok(Self {
            template,
            padding_at,
            sequence_at,
            initial_padding,
            envelope_bytes,
        })
    }

    fn append_padding(frame: &mut String, len: usize) {
        const PADDING: &str = match std::str::from_utf8(&[b'x'; 1024]) {
            Ok(padding) => padding,
            Err(_) => panic!("padding is ASCII"),
        };
        for _ in 0..len / PADDING.len() {
            frame.push_str(PADDING);
        }
        frame.push_str(&PADDING[..len % PADDING.len()]);
    }

    fn encode(&self, seq: u64) -> Result<(Message, u64), String> {
        use std::fmt::Write as _;

        let extra_digits = seq.checked_ilog10().unwrap_or(0) as usize;
        let padding = self
            .initial_padding
            .checked_sub(extra_digits)
            .ok_or_else(|| {
                let metadata_bytes = self.template.len() - self.envelope_bytes;
                let payload_bytes = metadata_bytes + self.initial_padding;
                format!(
                    "payload_bytes ({payload_bytes}) is below ledger metadata size ({})",
                    metadata_bytes + extra_digits
                )
            })?;
        let mut frame = String::with_capacity(self.template.len() + self.initial_padding);
        let padding_at = self.padding_at;
        let sequence_at = self.sequence_at;
        if padding_at < sequence_at {
            frame.push_str(&self.template[..padding_at]);
            Self::append_padding(&mut frame, padding);
            frame.push_str(&self.template[padding_at..sequence_at]);
            write!(frame, "{seq}").map_err(|error| format!("serialize sequence: {error}"))?;
            frame.push_str(&self.template[sequence_at + 1..]);
        } else {
            frame.push_str(&self.template[..sequence_at]);
            write!(frame, "{seq}").map_err(|error| format!("serialize sequence: {error}"))?;
            frame.push_str(&self.template[sequence_at + 1..padding_at]);
            Self::append_padding(&mut frame, padding);
            frame.push_str(&self.template[padding_at..]);
        }
        let application_bytes = count_u64(frame.len() - self.envelope_bytes);
        Ok((Message::Text(frame.into()), application_bytes))
    }
}

/// The MessagePack ledger's sequence slot: a `uint 64` marker and eight
/// big-endian bytes for every sequence, so the slot never changes size.
const MESSAGE_PACK_SEQ_BYTES: usize = 9;

/// Bytes of a MessagePack ledger with an empty padding string: the map
/// header, the three keys, the sender, the one-byte empty-string header, and
/// the sequence slot. This is the smallest `payload_bytes` a sender holds.
fn message_pack_metadata_bytes(sender: &str) -> Result<usize, String> {
    let mut prefix = Vec::new();
    write_message_pack_ledger_prefix(&mut prefix, sender)?;
    Ok(prefix.len() + 1 + message_pack_seq_suffix_bytes())
}

/// The `seq` key and its fixed-width slot.
fn message_pack_seq_suffix_bytes() -> usize {
    1 + "seq".len() + MESSAGE_PACK_SEQ_BYTES
}

/// The map header, the sender entry, and the `padding` key.
fn write_message_pack_ledger_prefix(buffer: &mut Vec<u8>, sender: &str) -> Result<(), String> {
    let error = |error: rmp::encode::ValueWriteError| format!("encode MessagePack ledger: {error}");
    rmp::encode::write_map_len(buffer, 3).map_err(error)?;
    rmp::encode::write_str(buffer, "ledger_sender").map_err(error)?;
    rmp::encode::write_str(buffer, sender).map_err(error)?;
    rmp::encode::write_str(buffer, "padding").map_err(error)?;
    Ok(())
}

/// One sender's MessagePack ledger payloads (#2042): the map
/// `{"ledger_sender", "padding", "seq"}` with the JSON ledger's fields in the
/// same key order. The sequence is always a fixed-width `uint 64` at the end,
/// so only those eight bytes change between sends. The padding string's
/// header and length together fill the rest: every payload is exactly
/// `payload_bytes` long. Where the shortest header cannot reach a size (33
/// bytes is a 32-byte fixstr or a 31-byte str8), the next wider header is
/// used; MessagePack permits any header that holds the length.
struct MessagePackOutgoingLedger {
    template: Vec<u8>,
}

impl MessagePackOutgoingLedger {
    fn new(sender: &str, payload_bytes: u32) -> Result<Self, String> {
        let metadata_bytes = message_pack_metadata_bytes(sender)?;
        let target = count_usize(payload_bytes);
        if target < metadata_bytes {
            return Err(format!(
                "payload_bytes ({payload_bytes}) is below MessagePack ledger metadata size \
                 ({metadata_bytes}) for {sender}"
            ));
        }
        let mut template = Vec::with_capacity(target);
        write_message_pack_ledger_prefix(&mut template, sender)?;
        // Header plus padding characters fill the bytes left by the fixed parts.
        let string_bytes = target - template.len() - message_pack_seq_suffix_bytes();
        let padding = if string_bytes <= 32 {
            template.push(0xa0 | u8::try_from(string_bytes - 1).expect("fixstr length"));
            string_bytes - 1
        } else if let Ok(len) = u8::try_from(string_bytes - 2) {
            template.extend([0xd9, len]);
            string_bytes - 2
        } else if let Ok(len) = u16::try_from(string_bytes - 3) {
            template.push(0xda);
            template.extend(len.to_be_bytes());
            string_bytes - 3
        } else {
            let len = u32::try_from(string_bytes - 5)
                .map_err(|_| format!("payload_bytes ({payload_bytes}) exceeds a str32"))?;
            template.push(0xdb);
            template.extend(len.to_be_bytes());
            string_bytes - 5
        };
        template.resize(template.len() + padding, b'x');
        rmp::encode::write_str(&mut template, "seq")
            .map_err(|error| format!("encode MessagePack ledger: {error}"))?;
        rmp::encode::write_u64(&mut template, 0)
            .map_err(|error| format!("encode MessagePack ledger: {error}"))?;
        if template.len() != target {
            return Err(format!(
                "MessagePack ledger for {sender} is {} bytes, expected {target}",
                template.len()
            ));
        }
        Ok(Self { template })
    }

    /// The MessagePack payload of one sequence.
    fn payload(&self, seq: u64) -> Vec<u8> {
        let mut payload = self.template.clone();
        let slot = payload.len() - 8;
        payload[slot..].copy_from_slice(&seq.to_be_bytes());
        payload
    }

    /// The binary frame for one sequence and its application bytes (the
    /// whole MessagePack payload, which is the whole message body).
    fn encode(&self, seq: u64) -> (Message, u64) {
        let mut payload = self.template.clone();
        let slot = payload.len() - 8;
        payload[slot..].copy_from_slice(&seq.to_be_bytes());
        let application_bytes = count_u64(payload.len());
        (Message::Binary(payload.into()), application_bytes)
    }

    /// The compact client frame for one sequence (#2049) and its application
    /// bytes (the MessagePack payload). The reference codec writes the
    /// header byte (`enc = message_pack` and the delivery class) and the
    /// `latest` key; the payload is the same ledger [`Self::encode`] sends.
    fn encode_compact(
        &self,
        seq: u64,
        delivery: CompactDelivery,
    ) -> Result<(Message, u64), String> {
        let mut frame = Vec::with_capacity(COMPACT_CLIENT_ENVELOPE_MAX_LEN + self.template.len());
        encode_compact_client_frame(
            &CompactClientFrame::Broadcast {
                encoding: GameDataEncoding::MessagePack,
                delivery,
                codec: None,
                payload: &[],
            },
            &mut frame,
        )
        .map_err(|error| format!("encode compact frame: {error}"))?;
        frame.extend_from_slice(&self.template);
        let slot = frame.len() - 8;
        frame[slot..].copy_from_slice(&seq.to_be_bytes());
        Ok((
            Message::Binary(frame.into()),
            count_u64(self.template.len()),
        ))
    }
}

/// The compact client frame (#2049) around one MessagePack payload, and its
/// application bytes (the payload). A payload-model sender (#2058) sends its
/// model payloads this way.
fn encode_compact_payload(
    payload: &[u8],
    delivery: CompactDelivery,
) -> Result<(Message, u64), String> {
    let mut frame = Vec::with_capacity(COMPACT_CLIENT_ENVELOPE_MAX_LEN + payload.len());
    encode_compact_client_frame(
        &CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::MessagePack,
            delivery,
            codec: None,
            payload,
        },
        &mut frame,
    )
    .map_err(|error| format!("encode compact frame: {error}"))?;
    Ok((Message::Binary(frame.into()), count_u64(payload.len())))
}

/// The largest payload that a codec run's receiver decodes (#2058).
const MAX_DECODED_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// The frames that payload-model and corpus senders send (#2058).
#[derive(Debug, Clone)]
enum PayloadFrames {
    /// A payload model and the run seed.
    Model(ModelPreset, u64),
    /// A loaded capture, shared by every sender.
    Corpus(Arc<crate::corpus::Corpus>),
}

impl PayloadFrames {
    fn for_run(config: &RunConfig) -> Result<Option<Self>, String> {
        if let Some(spec) = &config.payload_corpus {
            return Ok(Some(Self::Corpus(Arc::new(crate::corpus::load_spec(
                spec,
            )?))));
        }
        Ok(config
            .payload_model
            .map(|model| Self::Model(model, config.seed)))
    }

    fn ledger(&self, room: u32, player: u32) -> Option<ModelLedger> {
        match self {
            Self::Model(model, seed) => Some(ModelLedger::new(*model, *seed, room, player)),
            Self::Corpus(corpus) if self.batched() => Some(ModelLedger::from_ticks(
                corpus.track_of(player)?,
                corpus.ticks_of(player)?,
            )),
            Self::Corpus(corpus) => corpus.track_of(player).map(ModelLedger::from_track),
        }
    }

    /// Whether each send is one tick in a batch frame (#2050).
    fn batched(&self) -> bool {
        matches!(self, Self::Corpus(corpus) if corpus.spec.tick_gap_us.is_some())
    }
}

/// One sender's codec state in a codec run (#2058).
struct SenderCodec {
    arm: CodecArm,
    /// The `zstd_stream` encoder; `None` for `zstd`.
    stream: Option<StreamEncoder>,
    /// The `zstd` encoder, one context for every send; `None` for
    /// `zstd_stream`.
    zstd: Option<ZstdEncoder>,
    /// The next `zstd_stream` frame must reset: true at the start of each
    /// session (a new incarnation has no stream on the server).
    reset_needed: bool,
    /// Every frame is a batch (#2050): its section sets the batch bit.
    batch: bool,
}

impl SenderCodec {
    fn new(arm: CodecArm, batch: bool) -> Result<Self, String> {
        let (stream, zstd) = match arm {
            CodecArm::Zstd => (None, Some(ZstdEncoder::new()?)),
            CodecArm::ZstdStream => (Some(StreamEncoder::primed()?), None),
        };
        Ok(Self {
            arm,
            stream,
            zstd,
            reset_needed: true,
            batch,
        })
    }
}

/// The compact client frame of one payload, its application bytes, and its
/// digest (0 without a codec). With a codec, the body is the compressed
/// payload. A `zstd_stream` reset names `basis`, the highest room index that
/// the sender knows. In a batch run (#2050), the payload is a batch body and
/// the section sets the batch bit.
fn encode_compact_send(
    payload: &[u8],
    delivery: CompactDelivery,
    codec: Option<&mut SenderCodec>,
    basis: Option<u32>,
) -> Result<(Message, u64, u64), String> {
    let Some(codec) = codec else {
        return encode_compact_payload(payload, delivery).map(|(frame, bytes)| (frame, bytes, 0));
    };
    let (section, body) = match (codec.arm, codec.stream.as_mut()) {
        (CodecArm::ZstdStream, Some(stream)) => {
            let reset = codec.reset_needed;
            let section = if reset {
                let basis = basis.ok_or_else(|| {
                    "a zstd_stream reset needs the room's indexes, and the session has none"
                        .to_string()
                })?;
                CompactCodecSection::reset(codec.arm.wire(), basis)
            } else {
                CompactCodecSection::new(codec.arm.wire())
            };
            let body = stream.encode(payload, reset)?;
            codec.reset_needed = false;
            (section, body)
        }
        (CodecArm::ZstdStream, None) => return Err("the zstd_stream encoder is gone".to_string()),
        (CodecArm::Zstd, _) => (
            CompactCodecSection::new(codec.arm.wire()),
            codec
                .zstd
                .as_mut()
                .ok_or_else(|| "the zstd encoder is gone".to_string())?
                .encode(payload)?,
        ),
    };
    let section = if codec.batch {
        section.batched()
    } else {
        section
    };
    let mut frame = Vec::with_capacity(COMPACT_CLIENT_ENVELOPE_MAX_LEN + 6 + body.len());
    encode_compact_client_frame(
        &CompactClientFrame::Broadcast {
            encoding: GameDataEncoding::MessagePack,
            delivery,
            codec: Some(section),
            payload: &body,
        },
        &mut frame,
    )
    .map_err(|error| format!("encode compact codec frame: {error}"))?;
    Ok((
        Message::Binary(frame.into()),
        count_u64(payload.len()),
        payload_digest(payload),
    ))
}

/// Decode one MessagePack ledger payload back to its borrowed
/// `(sender, seq)`. The payload must be exactly the three-field ledger map,
/// in any key order and with any valid MessagePack headers, and nothing after
/// it. Any other shape is `None`: the receipt then records an unidentified
/// delivery, never a guessed one.
fn decode_message_pack_ledger(payload: &[u8]) -> Option<(&str, u64)> {
    use rmp::decode::{read_int, read_map_len, read_str_from_slice};

    let mut rest = payload;
    if read_map_len(&mut rest).ok()? != 3 {
        return None;
    }
    let (mut sender, mut padding, mut seq) = (None, None, None);
    for _ in 0..3 {
        let (key, tail) = read_str_from_slice(rest).ok()?;
        rest = tail;
        match key {
            "ledger_sender" if sender.is_none() => {
                let (value, tail) = read_str_from_slice(rest).ok()?;
                (sender, rest) = (Some(value), tail);
            }
            "padding" if padding.is_none() => {
                let (value, tail) = read_str_from_slice(rest).ok()?;
                (padding, rest) = (Some(value), tail);
            }
            "seq" if seq.is_none() => seq = Some(read_int::<u64, _>(&mut rest).ok()?),
            _ => return None,
        }
    }
    padding?;
    rest.is_empty().then_some((sender?, seq?))
}

/// Reject an undersized target for any scheduled sequence before run effects.
/// The check is O(1) per sender: replay runs it on manifest input before any
/// host budget applies, so it never builds a float-heavy entity block.
pub(crate) fn validate_payload_size(
    plans: &[SenderPlan],
    payload_bytes: u32,
    shape: PayloadShape,
    encoding: Encoding,
) -> Result<(), String> {
    for plan in plans {
        if let Some(seq) = plan.sends.last().map(|send| send.seq) {
            let metadata_bytes = match (encoding, shape) {
                (Encoding::V3MessagePack | Encoding::V3Compact, _) => {
                    message_pack_metadata_bytes(&plan.name)?
                }
                (_, PayloadShape::Padding) => {
                    json_byte_count(&ledger_metadata(shape, &plan.name, seq, payload_bytes)?)
                        .map_err(|error| format!("serialize ledger metadata: {error}"))?
                }
                (_, PayloadShape::FloatHeavy) => float_heavy_minimum_bytes(&plan.name)?,
            };
            if count_usize(payload_bytes) < metadata_bytes {
                return Err(format!("payload_bytes ({payload_bytes}) is below maximum scheduled ledger metadata size ({metadata_bytes}) for {} seq {seq}", plan.name));
            }
        }
    }
    Ok(())
}

/// The owned config facts one peer task needs (it is spawned, so it cannot
/// borrow the run config). Room codes are not here: the first join happens
/// before the task spawns, and every rejoin carries its cycle's code.
#[derive(Debug, Clone)]
struct PeerFacts {
    dialer: Dialer,
    encoding: Encoding,
    players_per_room: u32,
    payload_bytes: u32,
    payload_shape: PayloadShape,
    /// The frames of a payload-model or corpus run (#2058).
    payload_frames: Option<PayloadFrames>,
    delivery_class: DeliveryClass,
    latest_keys_per_sender: u32,
    generator_lag_bound_us: u64,
    pause_sends: Option<SendPause>,
    stall_senders: Option<Duration>,
    /// The unsupported-format experiment context: peer 0 of every room is
    /// the room's opaque sender (it sends binary frames), every other peer
    /// is a cross-format observer.
    experiment: ExperimentContext,
    game_data_format: Option<GameDataEncoding>,
    progress: Option<PeerProgress>,
    host_pause: HostPauseHandle,
}

/// The unsupported-format experiment context one peer's sends and inbound
/// frames are classified under, plus the peer's game-data format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExperimentContext {
    /// The run executes the unsupported-format contract experiment.
    pub(crate) active: bool,
    /// This peer is the room's opaque sender: its own stream is binary, and
    /// it must never observe an unsupported-format advisory (it converts for
    /// nobody, and text reaches it format-blind).
    pub(crate) opaque_sender: bool,
    /// This peer negotiated MessagePack game data (a `v3-msgpack` run): it
    /// sends binary MessagePack ledgers, and each binary frame it receives
    /// is a v3 binary envelope around one.
    pub(crate) message_pack: bool,
}

/// One churn cycle for one peer: the peer disconnects at `disconnect_us`,
/// rejoins at `reconnect_us` into the room code `rejoin_room_code`. For a
/// reconnect burst the code is the peer's room (a rejoin re-seats the same
/// room); for a room replacement it is the room's next generation — a fresh
/// room — so the schedule knowledge stays in `run` and the task stays
/// mechanical.
struct PeerChurnCycle {
    disconnect_us: u64,
    reconnect_us: u64,
    rejoin_room_code: String,
}

/// Every reconnect a peer can schedule needs its full bounded sequence.
fn reconnect_budget_us(reconnects: usize) -> u64 {
    u64::try_from(reconnects)
        .unwrap_or(u64::MAX)
        .saturating_mul(micros(RECONNECT_STEP_BUDGET))
}

/// The hard peer deadline covers the delivery drain, every declared hook, and
/// every bounded reconnect sequence.
fn peer_deadline_us(quiescence_us: u64, hook_extra_us: u64, reconnect_budget_us: u64) -> u64 {
    quiescence_us + hook_extra_us + reconnect_budget_us + micros(HARD_DEADLINE_MARGIN)
}

/// Describe a reconnect that exhausted its bounded deadline without hiding the
/// pending stage.
fn reconnect_deadline_detail(progress: Option<&PeerProgress>) -> String {
    progress.map(PeerProgress::snapshot).map_or_else(
        || "reconnect deadline exceeded".to_string(),
        |snapshot| {
            format!(
                "reconnect deadline exceeded in stage {} (last completed {})",
                snapshot.stage,
                snapshot.last_completed_stage.unwrap_or("none")
            )
        },
    )
}

/// Sum of all Tokio worker busy time since the runtime was created.
///
/// Tokio measures a poll that spans a process suspension as busy. That can
/// overstate activity and suppress a host-pause retry; the error is
/// conservative because the cell then fails instead of hiding a gap.
fn runtime_busy_us(metrics: &tokio::runtime::RuntimeMetrics) -> u64 {
    (0..metrics.num_workers()).fold(0_u64, |total, worker| {
        total.saturating_add(micros(metrics.worker_total_busy_duration(worker)))
    })
}

/// One peer's whole session lifecycle.
///
/// Sends follow the schedule independent of response completion (generator
/// discipline: sleep to each intended time, honor the fault hooks, push the
/// frame, record the actual send — past the generator-lag bound the run is
/// invalidated as generator-saturated, never silently stretched). Inbound
/// frames are recorded with their same-clock receipt times; `DeliveryReport`
/// gap ranges resolve their sender through the member roster the join
/// snapshot provides and the `PlayerJoined`/`PlayerLeft` broadcasts
/// maintain. At each declared churn instant the socket closes, the peer
/// sleeps out its offline window, rejoins under a fresh incarnation epoch
/// (recorded with the rejoin snapshot's per-member `(epoch, tail)` stamps),
/// and resumes — the offline gap is workload shape because the schedule
/// shifted it, never generator lag.
#[allow(clippy::too_many_arguments)]
async fn peer_task(
    recipient: String,
    plan: SenderPlan,
    facts: PeerFacts,
    churn_instants: Vec<PeerChurnCycle>,
    mut start: tokio::sync::watch::Receiver<Option<Instant>>,
    ready: tokio::sync::oneshot::Sender<()>,
    registry: SenderRegistry,
    initial: JoinedSocket,
    log: Arc<EventLog>,
    quiescence_us: u64,
    peer_deadline_us: u64,
    hold_reads_for: Option<Duration>,
    never_read: bool,
) {
    let receipt_recipient = ReceiptName::from(recipient.as_str());
    let first_measured = plan.sends.first_measured_seq();
    // This peer's incarnation index: 1 on the first connection, +1 on every
    // rejoin. It — not the server's per-connection epoch — is the stream
    // identity the sends are stamped with.
    let mut incarnation: u32 = 1;
    let own_player = initial.2;
    registry.insert(own_player, (receipt_recipient.clone(), incarnation));
    // The first join's snapshot tails are not recorded: every member's
    // stream is empty at the initial join (joins complete before the first
    // scheduled send), which is the oracle's default floor.
    let _ = initial.3;
    // The next session's halves; `None` between a churn disconnect and its
    // rejoin.
    let mut session: Option<(WsSink, WsReceiver)> = Some((initial.0, initial.1));
    // A `v3-compact` session's sender-index table. Each rejoin is a new
    // connection whose snapshot starts a new table.
    let expected_delivery =
        ExpectedCompactDelivery::new(facts.delivery_class, facts.latest_keys_per_sender)
            .with_model_payload(facts.payload_frames.is_some())
            .with_codec(facts.dialer.codec)
            .with_batch(
                facts
                    .payload_frames
                    .as_ref()
                    .is_some_and(PayloadFrames::batched),
            );
    let mut compact_senders = initial.4.map(|table| table.expecting(expected_delivery));
    let mut sends = plan.sends.iter().peekable();
    let mut churn_cursor = 0usize;
    // Generator failure stops sends for every later incarnation. Keep the
    // socket and its inbound evidence alive through the normal lifecycle.
    let mut outbound_stopped = false;
    let message_pack_ledger = (!plan.sends.is_empty() && facts.experiment.message_pack)
        .then(|| MessagePackOutgoingLedger::new(&plan.name, facts.payload_bytes));
    // A `v3-compact` sender wraps the same MessagePack ledger in compact
    // frames.
    let compact = facts.encoding == Encoding::V3Compact;
    // A payload-model or corpus sender (#2058) sends its frames instead.
    let mut model_ledger = facts
        .payload_frames
        .as_ref()
        .filter(|_| !plan.sends.is_empty() && compact)
        .and_then(|frames| frames.ledger(plan.room, plan.player));
    let compact_ledger = (!plan.sends.is_empty() && compact && model_ledger.is_none())
        .then(|| MessagePackOutgoingLedger::new(&plan.name, facts.payload_bytes));
    // A codec run's sender (#2058) compresses each payload.
    let mut sender_codec = facts
        .dialer
        .codec
        .filter(|_| !plan.sends.is_empty() && compact)
        .map(|arm| {
            let batch = facts
                .payload_frames
                .as_ref()
                .is_some_and(PayloadFrames::batched);
            SenderCodec::new(arm, batch)
        });
    let reliable_ledger = (!plan.sends.is_empty()
        && facts.delivery_class == DeliveryClass::Reliable
        && !facts.experiment.opaque_sender
        && !facts.experiment.message_pack
        && !compact)
        .then(|| ReliableOutgoingLedger::new(&plan.name, facts.payload_bytes, facts.payload_shape));
    let mut outgoing_ledger = None;
    if facts.dialer.codec == Some(CodecArm::ZstdStream) && !never_read && hold_reads_for.is_none() {
        if let (Some(senders), Some((_, reader))) = (compact_senders.as_mut(), session.as_mut()) {
            let members = usize::try_from(facts.players_per_room).unwrap_or(usize::MAX);
            let learned = learn_roster(
                reader,
                senders,
                members,
                &receipt_recipient,
                &registry,
                &log,
                facts.experiment,
            )
            .await;
            if !learned {
                return;
            }
            // A decoder that cannot start is a recipient fault, as in
            // `record_compact_delivery`.
            if let Err(detail) = senders.prime_stream_decoders(own_player) {
                log.push_fault(InvalidReason::MalformedServerFrame {
                    recipient: recipient.clone(),
                    detail,
                });
                return;
            }
        }
    }
    let epoch = match ready_for_epoch(ready, &mut start).await {
        Ok(epoch) => epoch,
        Err(error) => {
            log.push_fault(InvalidReason::RunnerDeadlineExceeded { detail: error });
            return;
        }
    };
    if let Some(progress) = &facts.progress {
        progress.start(epoch);
    }
    let until = epoch + Duration::from_micros(quiescence_us);
    let peer_deadline = epoch + Duration::from_micros(peer_deadline_us);
    let hold_reads_until = hold_reads_for.map(|pause| epoch + pause);

    'sessions: loop {
        let (mut sink, mut rx) = match session.take() {
            Some(pair) => pair,
            None => {
                // Offline window: reconnect at the scheduled instant of the
                // cycle that just disconnected this peer, into that cycle's
                // room code.
                let cycle = &churn_instants[churn_cursor - 1];
                tokio::time::sleep_until(epoch + Duration::from_micros(cycle.reconnect_us)).await;
                if let Some(progress) = &facts.progress {
                    progress.enter("reconnecting", incarnation + 1);
                }
                let reconnect_deadline = peer_deadline
                    .checked_sub(RECONNECT_DEADLINE_MARGIN)
                    .unwrap_or(peer_deadline);
                match reconnect_and_join(
                    reconnect_deadline,
                    &facts.dialer,
                    facts.encoding,
                    cycle.rejoin_room_code.clone(),
                    facts.players_per_room,
                    &plan,
                    facts.game_data_format,
                    facts.progress.as_ref(),
                    Some(&*log),
                )
                .await
                {
                    Ok((next_sink, next_rx, player_id, tails, senders)) => {
                        incarnation += 1;
                        compact_senders = senders.map(|table| table.expecting(expected_delivery));
                        if let Some(progress) = &facts.progress {
                            progress.enter("active", incarnation);
                        }
                        registry.insert(player_id, (receipt_recipient.clone(), incarnation));
                        // The snapshot tails are recorded UNRESOLVED
                        // (`PlayerId`, tail): the oracle resolves them
                        // against the registry recorded at end of run, so
                        // the mapping never depends on task scheduling
                        // order.
                        log.push_churn(ChurnEvent {
                            recipient: recipient.clone(),
                            phase: ChurnPhase::Rejoined,
                            at_us: micros(epoch.elapsed()),
                            epoch: Some(incarnation),
                            tails,
                        });
                        (next_sink, next_rx)
                    }
                    Err(failure) => {
                        log.push_fault(InvalidReason::ReconnectFailed {
                            peer: recipient.clone(),
                            detail: failure,
                        });
                        return;
                    }
                }
            }
        };
        // A new session is a new incarnation: the server holds no stream for
        // it, so its first `zstd_stream` frame resets.
        if let Some(Ok(codec)) = sender_codec.as_mut() {
            codec.reset_needed = true;
        }

        let mut prefer_read = true;
        let mut quiescence = std::pin::pin!(tokio::time::sleep_until(until));
        loop {
            // Keep one send future alive while handling any number of inbound
            // frames. Recreating SinkExt::send after a read could resend a frame.
            let event = {
                let next_send = if outbound_stopped {
                    None
                } else {
                    sends.peek().copied()
                };
                // A `zstd_stream` reset names the highest room index that the
                // session knows when the send starts.
                let basis = compact_senders
                    .as_ref()
                    .and_then(CompactSenderTable::highest_index);
                let mut writer = std::pin::pin!(async {
                    let Some(send) = next_send else {
                        return std::future::pending::<SendOutcome>().await;
                    };
                    let mark_send_stage = |stage| {
                        if let Some(progress) = &facts.progress {
                            progress.send_stage(stage, send.seq, incarnation, send.intended_us);
                        }
                    };
                    mark_send_stage("scheduled_wait");
                    tokio::time::sleep_until(epoch + Duration::from_micros(send.intended_us)).await;
                    // Fault hooks: a pause shifts this and every later send
                    // (the pause must show up as scheduled-send lag, never as
                    // reduced offered load); a stall trips the lag bound
                    // deterministically.
                    if let Some(crate::config::SendPause {
                        after_seq,
                        duration,
                    }) = facts.pause_sends
                    {
                        if send.seq == after_seq {
                            mark_send_stage("declared_pause");
                            tokio::time::sleep_until(
                                epoch + Duration::from_micros(send.intended_us) + duration,
                            )
                            .await;
                        }
                    }
                    if let (Some(stall), Some(first)) = (facts.stall_senders, first_measured) {
                        if send.seq == first {
                            mark_send_stage("declared_stall");
                            tokio::time::sleep(stall).await;
                        }
                    }
                    let wake_us = micros(epoch.elapsed());
                    let lag = wake_us.saturating_sub(send.intended_us);
                    if lag > facts.generator_lag_bound_us {
                        facts.host_pause.record_saturation_epoch(
                            epoch,
                            lag,
                            send.intended_us,
                            wake_us,
                        );
                        report_send_lag(
                            &log,
                            &send_lag_observation(
                                epoch,
                                &plan.name,
                                send,
                                facts.generator_lag_bound_us,
                                wake_us,
                                None,
                            ),
                        );
                        log.push_fault(InvalidReason::GeneratorSaturated {
                            max_lag_us: lag,
                            bound_us: facts.generator_lag_bound_us,
                        });
                        mark_send_stage("lag_rejected");
                        return SendOutcome::Stopped;
                    }
                    if let Some(progress) = &facts.progress {
                        progress.send_stage_at(
                            "frame_preparation",
                            send.seq,
                            incarnation,
                            send.intended_us,
                            wake_us,
                        );
                    }
                    let (class, key) = if facts.experiment.opaque_sender {
                        (None, None)
                    } else {
                        match facts.delivery_class {
                            DeliveryClass::Reliable => (None, None),
                            DeliveryClass::Latest => {
                                // The coalescing key is a sender-scoped u32; a
                                // sender round-robins its keys so a run can hold
                                // newest-value semantics (one key) or key
                                // isolation (many keys).
                                let key_index = send.seq % u64::from(facts.latest_keys_per_sender);
                                match u32::try_from(key_index) {
                                    Ok(index) => (Some(WireDeliveryClass::Latest), Some(index)),
                                    Err(error) => {
                                        log.push_fault(InvalidReason::SendFailed {
                                            sender: plan.name.clone(),
                                            detail: error.to_string(),
                                        });
                                        return SendOutcome::Stopped;
                                    }
                                }
                            }
                            DeliveryClass::Volatile => (Some(WireDeliveryClass::Volatile), None),
                        }
                    };

                    // A model sender, and any sender of a codec run (#2058),
                    // builds the payload first; a codec run then compresses
                    // it and records its digest.
                    let shaped = (model_ledger.is_some() || sender_codec.is_some()).then(|| {
                        let codec = match sender_codec.as_mut() {
                            Some(Ok(codec)) => Some(codec),
                            Some(Err(detail)) => return Err(detail.clone()),
                            None => None,
                        };
                        let delivery =
                            CompactDelivery::from_class_and_key(class, key).ok_or_else(|| {
                                format!("class {class:?} and key {key:?} form no compact delivery")
                            })?;
                        let payload = match (model_ledger.as_mut(), &compact_ledger) {
                            (Some(ledger), _) => {
                                std::borrow::Cow::Borrowed(ledger.payload(send.seq)?)
                            }
                            (None, Some(Ok(ledger))) => {
                                std::borrow::Cow::Owned(ledger.payload(send.seq))
                            }
                            (None, Some(Err(detail))) => return Err(detail.clone()),
                            (None, None) => {
                                return Err("the compact sender has no ledger".to_string())
                            }
                        };
                        encode_compact_send(&payload, delivery, codec, basis)
                    });
                    let encoded = match shaped {
                        Some(encoded) => encoded,
                        None => match (&compact_ledger, &message_pack_ledger, &reliable_ledger) {
                            (Some(Ok(ledger)), _, _) => CompactDelivery::from_class_and_key(
                                class, key,
                            )
                            .ok_or_else(|| {
                                format!("class {class:?} and key {key:?} form no compact delivery")
                            })
                            .and_then(|delivery| ledger.encode_compact(send.seq, delivery)),
                            (Some(Err(detail)), _, _) => Err(detail.clone()),
                            (None, Some(Ok(ledger)), _) => Ok(ledger.encode(send.seq)),
                            (None, Some(Err(detail)), _) => Err(detail.clone()),
                            (None, None, Some(Ok(ledger))) => ledger.encode(send.seq),
                            (None, None, Some(Err(detail))) => Err(detail.clone()),
                            (None, None, None) => match outgoing_ledger.get_or_insert_with(|| {
                                OutgoingLedger::new(
                                    &plan.name,
                                    facts.payload_bytes,
                                    facts.payload_shape,
                                )
                            }) {
                                Ok(ledger) => ledger.encode(
                                    send.seq,
                                    class,
                                    key,
                                    facts.experiment.opaque_sender,
                                ),
                                Err(detail) => Err(detail.clone()),
                            },
                        }
                        .map(|(frame, application_bytes)| (frame, application_bytes, 0)),
                    };
                    let (frame, application_bytes, payload_digest) = match encoded {
                        Ok(encoded) => encoded,
                        Err(detail) => {
                            mark_send_stage("preparation_failed");
                            log.push_fault(InvalidReason::SendFailed {
                                sender: plan.name.clone(),
                                detail,
                            });
                            return SendOutcome::Stopped;
                        }
                    };
                    let encoded_frame_body_bytes = count_u64(frame.len());
                    let write_start_us = micros(epoch.elapsed());
                    if let Err(error) = send_gameplay_frame(
                        &mut sink,
                        frame,
                        facts.progress.as_ref(),
                        send.seq,
                        incarnation,
                        send.intended_us,
                        write_start_us,
                    )
                    .await
                    {
                        // After a declared termination, socket errors are the
                        // expected consequence — the peer stops, and its
                        // remainder is unsent work, not an independent fault.
                        return failed_transport_write(&log, &plan.name, error.to_string());
                    }
                    let sent_us = micros(epoch.elapsed());
                    let completed_lag = sent_us.saturating_sub(send.intended_us);
                    if completed_lag > facts.generator_lag_bound_us {
                        facts.host_pause.record_saturation_epoch(
                            epoch,
                            completed_lag,
                            send.intended_us,
                            sent_us,
                        );
                        report_send_lag(
                            &log,
                            &send_lag_observation(
                                epoch,
                                &plan.name,
                                send,
                                facts.generator_lag_bound_us,
                                wake_us,
                                Some((write_start_us, sent_us)),
                            ),
                        );
                    }
                    mark_send_stage("send_record");
                    log.push_sent(SentEvent {
                        sender: receipt_recipient.clone(),
                        room: plan.room,
                        seq: send.seq,
                        epoch: incarnation,
                        intended_us: send.intended_us,
                        sent_us,
                        phase: send.phase,
                        application_bytes,
                        encoded_frame_body_bytes,
                        payload_digest,
                    });
                    if let Some(progress) = &facts.progress {
                        progress.send_completed(send.seq, incarnation);
                    }
                    SendOutcome::Sent
                });
                loop {
                    let event = next_session_event(
                        writer.as_mut(),
                        &mut rx,
                        quiescence.as_mut(),
                        churn_instants
                            .get(churn_cursor)
                            .map(|cycle| epoch + Duration::from_micros(cycle.disconnect_us)),
                        hold_reads_until,
                        never_read,
                        &mut prefer_read,
                    )
                    .await;
                    match event {
                        SessionEvent::Frame(Some(frame)) => {
                            if !handle_session_inbound(
                                &receipt_recipient,
                                frame,
                                compact_senders.as_mut(),
                                &registry,
                                epoch,
                                &log,
                                facts.experiment,
                            )
                            .await
                            {
                                return;
                            }
                        }
                        SessionEvent::Frame(None) => {
                            log.push_disconnect(DisconnectEvent {
                                recipient: recipient.clone(),
                                observation: DisconnectObservation::StreamEnded,
                            });
                            return;
                        }
                        SessionEvent::Resume => {}
                        other => break other,
                    }
                }
            };
            match event {
                SessionEvent::Send(SendOutcome::Sent) => {
                    sends.next();
                }
                SessionEvent::Send(SendOutcome::Stopped) => outbound_stopped = true,
                SessionEvent::Quiescence => return,
                SessionEvent::Send(SendOutcome::TransportFailed) => {
                    drain_after_failed_write(
                        &receipt_recipient,
                        &mut rx,
                        compact_senders.as_mut(),
                        &registry,
                        epoch,
                        quiescence.as_mut(),
                        hold_reads_until,
                        never_read,
                        &log,
                        facts.experiment,
                    )
                    .await;
                    return;
                }
                SessionEvent::Churn => {
                    log.push_churn(ChurnEvent {
                        recipient: recipient.clone(),
                        phase: ChurnPhase::Disconnect,
                        at_us: micros(epoch.elapsed()),
                        epoch: None,
                        tails: Default::default(),
                    });
                    churn_cursor += 1;
                    // The pending writer has dropped before either socket half
                    // or the next incarnation can proceed.
                    if let Some(progress) = &facts.progress {
                        progress.enter("socket_drop", incarnation);
                    }
                    drop(sink);
                    drop(rx);
                    if let Some(progress) = &facts.progress {
                        progress.enter("offline", incarnation);
                    }
                    continue 'sessions;
                }
                SessionEvent::Frame(_) | SessionEvent::Resume => {}
            }
        }
    }
}

async fn send_gameplay_frame<S>(
    sink: &mut S,
    frame: Message,
    progress: Option<&PeerProgress>,
    seq: u64,
    incarnation: u32,
    intended_us: u64,
    write_start_us: u64,
) -> Result<(), S::Error>
where
    S: futures_util::Sink<Message> + Unpin,
{
    if let Some(progress) = progress {
        progress.send_stage_at(
            "socket_write",
            seq,
            incarnation,
            intended_us,
            write_start_us,
        );
    }
    let result = sink.send(frame).await;
    if result.is_err() {
        if let Some(progress) = progress {
            progress.send_stage("socket_write_failed", seq, incarnation, intended_us);
        }
    }
    result
}

fn failed_transport_write(log: &EventLog, sender: &str, detail: String) -> SendOutcome {
    if !log.was_server_terminated() {
        log.push_fault(InvalidReason::SendFailed {
            sender: sender.to_string(),
            detail,
        });
    }
    SendOutcome::TransportFailed
}

// A failed write stops outbound work; inbound evidence still belongs to this run.
#[allow(clippy::too_many_arguments)]
async fn drain_after_failed_write<R>(
    recipient: &ReceiptName,
    reader: &mut R,
    mut compact_senders: Option<&mut CompactSenderTable>,
    registry: &SenderRegistry,
    epoch: Instant,
    mut quiescence: std::pin::Pin<&mut tokio::time::Sleep>,
    hold_reads_until: Option<Instant>,
    never_read: bool,
    log: &Arc<EventLog>,
    experiment: ExperimentContext,
) where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let mut writer = std::pin::pin!(std::future::pending::<SendOutcome>());
    let mut prefer_read = true;
    loop {
        match next_session_event(
            writer.as_mut(),
            reader,
            quiescence.as_mut(),
            None,
            hold_reads_until,
            never_read,
            &mut prefer_read,
        )
        .await
        {
            SessionEvent::Frame(Some(frame)) => {
                if !handle_session_inbound(
                    recipient,
                    frame,
                    compact_senders.as_deref_mut(),
                    registry,
                    epoch,
                    log,
                    experiment,
                )
                .await
                {
                    return;
                }
            }
            SessionEvent::Frame(None) => {
                log.push_disconnect(DisconnectEvent {
                    recipient: recipient.to_string(),
                    observation: DisconnectObservation::StreamEnded,
                });
                return;
            }
            SessionEvent::Quiescence => {
                log.push_fault(InvalidReason::RunnerDeadlineExceeded {
                    detail: format!(
                        "{recipient}: failed write receiver did not terminate before quiescence"
                    ),
                });
                return;
            }
            SessionEvent::Resume => {}
            SessionEvent::Send(_) | SessionEvent::Churn => {
                unreachable!("drain has no writes or churn")
            }
        }
    }
}

fn deserialize_json_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);

    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow, deserialize_with = "deserialize_json_object")]
    data: LedgerGameData<'a>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerGameData<'a> {
    from_player: PlayerId,
    #[serde(borrow, deserialize_with = "deserialize_json_object")]
    data: LedgerFields<'a>,
    seq: Option<u64>,
    #[serde(rename = "epoch")]
    _epoch: Option<u32>,
    #[serde(rename = "class")]
    _class: Option<WireDeliveryClass>,
    #[serde(rename = "key")]
    _key: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerFields<'a> {
    ledger_sender: &'a str,
    padding: &'a str,
    seq: u64,
}

impl LedgerFields<'_> {
    fn application_bytes(&self) -> u64 {
        // Deserializing borrowed strings requires unescaped wire strings.
        const STRUCTURE_BYTES: usize = br#"{"ledger_sender":"","padding":"","seq":0}"#.len() - 1;
        let digits = self.seq.checked_ilog10().unwrap_or(0) as usize + 1;
        count_u64(STRUCTURE_BYTES + self.ledger_sender.len() + self.padding.len() + digits)
    }
}

fn borrow_ledger_frame(text: &str) -> Option<LedgerGameData<'_>> {
    if !text.starts_with('{') {
        return None;
    }
    let envelope: LedgerEnvelope<'_> = serde_json::from_str(text).ok()?;
    (envelope.kind == "GameData").then_some(envelope.data)
}

struct GameDataReceipt<'a> {
    from_player: PlayerId,
    ledger: Option<(&'a str, u64)>,
    server_seq: Option<u64>,
    received_us: u64,
    application_bytes: u64,
    encoded_frame_body_bytes: u64,
    /// The decoded payload's digest in a codec run (#2058), else 0.
    payload_digest: u64,
}

impl GameDataReceipt<'_> {
    fn record(self, recipient: &ReceiptName, registry: &SenderRegistry, log: &EventLog) -> bool {
        let Self {
            from_player,
            ledger,
            server_seq,
            received_us,
            application_bytes,
            encoded_frame_body_bytes,
            payload_digest,
        } = self;
        let resolve = || {
            let (ledger_sender, seq) = ledger
                .ok_or_else(|| "application data has no valid ledger identity".to_string())?;
            // The registry resolves the runner's incarnation index for both wire versions.
            let (sender, epoch) = registry
                .get(&from_player)
                .map(|entry| entry.value().clone())
                .ok_or_else(|| {
                    format!("player {from_player} is absent from the sender registry")
                })?;
            if sender != ledger_sender {
                return Err("ledger sender disagrees with the registered player".to_string());
            }
            let server_seq = server_seq
                .or_else(|| seq.checked_add(1))
                .ok_or_else(|| "ledger sequence cannot produce a v2 stream sequence".to_string())?;
            Ok(ReceiptEvent {
                recipient: recipient.clone(),
                sender,
                seq,
                epoch,
                server_seq,
                received_us,
                application_bytes,
                encoded_frame_body_bytes,
                payload_digest,
            })
        };
        match resolve() {
            Ok(receipt) => log.push_receipt(receipt),
            Err(detail) => {
                log.push_fault(InvalidReason::UnidentifiedGameData {
                    recipient: recipient.to_string(),
                    received_us,
                    application_bytes,
                    encoded_frame_body_bytes,
                    detail,
                });
                !log.record_budget_exhausted()
            }
        }
    }
}

/// Record one binary delivery of a `v3-msgpack` run (#2042): decode the
/// server's v3 binary envelope, then the MessagePack ledger inside it. The
/// envelope's `seq` is the server stamp, and the registry names the sender's
/// incarnation, as for a JSON delivery. The application bytes are the
/// MessagePack payload; the frame body is the whole binary message. A frame
/// that is not a MessagePack envelope breaks the wire contract and ends the
/// session, like a malformed text frame.
fn record_message_pack_delivery(
    recipient: &ReceiptName,
    wire: &[u8],
    registry: &SenderRegistry,
    received_us: u64,
    log: &EventLog,
) -> bool {
    let envelope = match decode_v3_binary_game_data(wire) {
        Ok(envelope) if envelope.encoding == GameDataEncoding::MessagePack => envelope,
        Ok(envelope) => {
            log.push_fault(InvalidReason::MalformedServerFrame {
                recipient: recipient.to_string(),
                detail: format!(
                    "binary GameData carries a {:?} payload; the run negotiated MessagePack",
                    envelope.encoding
                ),
            });
            return false;
        }
        Err(detail) => {
            log.push_fault(InvalidReason::MalformedServerFrame {
                recipient: recipient.to_string(),
                detail,
            });
            return false;
        }
    };
    GameDataReceipt {
        from_player: envelope.from_player,
        ledger: decode_message_pack_ledger(&envelope.payload),
        server_seq: Some(envelope.seq),
        received_us,
        application_bytes: count_u64(envelope.payload.len()),
        encoded_frame_body_bytes: count_u64(wire.len()),
        payload_digest: 0,
    }
    .record(recipient, registry, log)
}

/// One announced sender of a compact session's index table.
#[derive(Debug)]
struct CompactSender {
    player: PlayerId,
    /// The incarnation's server epoch, when the announcement carried it:
    /// `DeliveryReport` gaps and `PlayerLeft` name the stream by epoch.
    epoch: Option<u32>,
    /// Contiguous coverage: the snapshot tail, delivered frames and gaps
    /// cover every relay sequence at or below it.
    covered: u64,
    /// Covered ranges (`start -> end`, inclusive) above a hole in the
    /// coverage. They join `covered` when the hole closes. The ranges are
    /// disjoint and do not touch.
    held: std::collections::BTreeMap<u64, u64>,
    /// `PlayerLeft.final_seq`: the index retires once `covered` reaches it.
    final_seq: Option<u64>,
    /// Older indexes of the same player (a reconnect): they retire at the
    /// first frame with this index.
    predecessors: Vec<u32>,
}

impl CompactSender {
    fn new(player: PlayerId, epoch: Option<u32>, covered: u64, predecessors: Vec<u32>) -> Self {
        Self {
            player,
            epoch,
            covered,
            held: std::collections::BTreeMap::new(),
            final_seq: None,
            predecessors,
        }
    }

    fn names(&self, player: PlayerId, epoch: Option<u32>) -> bool {
        self.player == player
            && match (self.epoch, epoch) {
                (Some(own), Some(named)) => own == named,
                _ => true,
            }
    }

    /// Cover the sequences `from..=to`. Priority control can overtake
    /// queued data, so a gap can arrive before a lower frame: a range above
    /// a hole waits in `held` until the hole closes.
    fn cover(&mut self, from: u64, to: u64) {
        if to < from || to <= self.covered {
            return;
        }
        if from > self.covered.saturating_add(1) {
            let (mut start, mut end) = (from, to);
            // Merge each held range that overlaps or touches `start..=end`.
            while let Some((&held_start, &held_end)) =
                self.held.range(..=end.saturating_add(1)).next_back()
            {
                if held_end.saturating_add(1) < start {
                    break;
                }
                self.held.remove(&held_start);
                start = start.min(held_start);
                end = end.max(held_end);
            }
            self.held.insert(start, end);
            return;
        }
        self.covered = to;
        // The held ranges that now touch the coverage join it.
        while let Some(entry) = self.held.first_entry() {
            if *entry.key() > self.covered.saturating_add(1) {
                break;
            }
            let end = entry.remove();
            self.covered = self.covered.max(end);
        }
    }

    /// The departed sender's terminal, when `seq` passes it.
    fn passes_final_seq(&self, seq: u64) -> Option<u64> {
        self.final_seq.filter(|final_seq| seq > *final_seq)
    }

    fn finished(&self) -> bool {
        self.final_seq
            .is_some_and(|final_seq| self.covered >= final_seq)
    }
}

/// A `v3-compact` session's sender-index table (#2049): each compact server
/// frame names its sender by `sender_index`, and this table maps the index
/// to the sender's `PlayerId`, which the shared registry resolves to the
/// runner's peer and incarnation exactly as for the other encodings. The
/// table follows the client rules of `docs/protocol.md` ("Compact game
/// data"):
///
/// - a snapshot (`RoomJoined`, `Reconnected`) replaces the whole table (the
///   run's expected delivery stays), and `PlayerJoined` and
///   `PlayerReconnected` add to it;
/// - on `PlayerLeft`, an index retires once its frames and gaps cover every
///   sequence through `final_seq` with no hole (priority control can
///   overtake queued data); a frame or gap past `final_seq` is a violation;
/// - after a reconnect, the old index retires at the first frame with the
///   new one;
/// - a room change (`RoomLeft`) clears the table;
/// - an unknown index is a protocol violation.
///
/// Every runner rejoin is a fresh connection, so its snapshot starts a new
/// table, and the rejoined member reaches the seated peers as a
/// `PlayerJoined` with a new index.
#[derive(Debug, Default)]
pub(crate) struct CompactSenderTable {
    senders: std::collections::HashMap<u32, CompactSender>,
    /// The highest index that the session learned: the basis of a
    /// `zstd_stream` reset (#2058).
    highest_index: Option<u32>,
    /// The `zstd_stream` decoder of each sender index in a codec run.
    streams: std::collections::HashMap<u32, StreamDecoder>,
    /// The delivery every frame must carry; `None` until the session sets
    /// it, and a frame before that is a fault.
    expected: Option<ExpectedCompactDelivery>,
}

/// The delivery a `v3-compact` recipient expects on each frame (#2049): the
/// run's class, and for `latest` the key that the sender derives from its
/// ledger seq (the send path's round robin). A frame with any other delivery
/// is a fault, so a run cannot pass while it measures another contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExpectedCompactDelivery {
    class: DeliveryClass,
    latest_keys_per_sender: u32,
    /// The run sends model payloads (#2058), not MessagePack ledger maps.
    model_payload: bool,
    /// The codec of every frame in a codec run (#2058).
    codec: Option<CodecArm>,
    /// Every frame is a batch of model payloads (#2050).
    batch: bool,
}

impl ExpectedCompactDelivery {
    pub(crate) fn new(class: DeliveryClass, latest_keys_per_sender: u32) -> Self {
        Self {
            class,
            latest_keys_per_sender,
            model_payload: false,
            codec: None,
            batch: false,
        }
    }

    /// Expect a batch of model payloads in every frame (#2050).
    pub(crate) fn with_batch(mut self, batch: bool) -> Self {
        self.batch = batch;
        self
    }

    /// Expect a codec section with `codec` on every frame (#2058).
    pub(crate) fn with_codec(mut self, codec: Option<CodecArm>) -> Self {
        self.codec = codec;
        self
    }

    /// Expect model payloads (#2058) when `model_payload` is set.
    pub(crate) fn with_model_payload(mut self, model_payload: bool) -> Self {
        self.model_payload = model_payload;
        self
    }

    /// The delivery of the frame that carries ledger seq `ledger_seq`.
    fn for_ledger_seq(self, ledger_seq: u64) -> Result<CompactDelivery, String> {
        match self.class {
            DeliveryClass::Reliable => Ok(CompactDelivery::Reliable),
            DeliveryClass::Volatile => Ok(CompactDelivery::Volatile),
            DeliveryClass::Latest => {
                let key = ledger_seq
                    .checked_rem(u64::from(self.latest_keys_per_sender))
                    .ok_or_else(|| "latest_keys_per_sender is 0".to_string())?;
                u32::try_from(key)
                    .map(|key| CompactDelivery::Latest { key })
                    .map_err(|error| error.to_string())
            }
        }
    }
}

impl CompactSenderTable {
    /// Set the delivery every later frame must carry.
    pub(crate) fn expecting(mut self, expected: ExpectedCompactDelivery) -> Self {
        self.expected = Some(expected);
        self
    }

    /// The table a join snapshot starts. A compact recipient's snapshot
    /// names every member's index; a missing or repeated index is a
    /// protocol violation.
    pub(crate) fn from_snapshot(players: &[PlayerInfo]) -> Result<Self, String> {
        let mut table = Self::default();
        for player in players {
            let index = player.sender_index.ok_or_else(|| {
                format!(
                    "the compact snapshot names player {} without a sender_index",
                    player.id
                )
            })?;
            if table.senders.contains_key(&index) {
                return Err(format!("the compact snapshot repeats sender_index {index}"));
            }
            // The member's seq tail: the recipient owes no frame at or
            // below it, so it counts as covered.
            table.announce(
                index,
                player.id,
                player.epoch,
                player.seq.unwrap_or(0),
                Vec::new(),
            )?;
        }
        Ok(table)
    }

    /// The announced, not yet retired, indexes.
    #[cfg(test)]
    pub(crate) fn indexes(&self) -> std::collections::BTreeMap<u32, PlayerId> {
        self.senders
            .iter()
            .map(|(index, sender)| (*index, sender.player))
            .collect()
    }

    /// Add `player`'s announced index. The server never reuses an index
    /// while the room lives, so a repeated announcement must name the same
    /// player (a concurrent join can reach a member both in its snapshot and
    /// as a `PlayerJoined`).
    fn announce(
        &mut self,
        index: u32,
        player: PlayerId,
        epoch: Option<u32>,
        covered: u64,
        predecessors: Vec<u32>,
    ) -> Result<(), String> {
        match self.senders.get(&index) {
            Some(sender) if sender.player == player => Ok(()),
            Some(sender) => Err(format!(
                "sender_index {index} names player {player}, but it already names player {}",
                sender.player
            )),
            None => {
                self.senders.insert(
                    index,
                    CompactSender::new(player, epoch, covered, predecessors),
                );
                self.highest_index = self.highest_index.max(Some(index));
                Ok(())
            }
        }
    }

    /// Replace the senders with a snapshot's. The run's expected delivery
    /// stays: it belongs to the session, not to the room.
    fn replace(&mut self, players: &[PlayerInfo]) -> Result<(), String> {
        let table = Self::from_snapshot(players)?;
        self.senders = table.senders;
        self.highest_index = self.highest_index.max(table.highest_index);
        self.streams.clear();
        Ok(())
    }

    /// The highest room index that this session knows, its own included.
    pub(crate) fn highest_index(&self) -> Option<u32> {
        self.highest_index
    }

    /// The members this session knows, itself included.
    pub(crate) fn members(&self) -> usize {
        self.senders.len()
    }

    /// Give every other member a primed `zstd_stream` decoder before the
    /// run (#2051 window 16): see [`StreamDecoder::primed`].
    pub(crate) fn prime_stream_decoders(&mut self, own: PlayerId) -> Result<(), String> {
        for (index, sender) in &self.senders {
            if sender.player != own && !self.streams.contains_key(index) {
                self.streams.insert(*index, StreamDecoder::primed()?);
            }
        }
        Ok(())
    }

    /// Decode one `zstd_stream` body from the sender at `index` (#2058).
    fn decode_stream(&mut self, index: u32, body: &[u8], reset: bool) -> Result<Vec<u8>, String> {
        if !self.senders.contains_key(&index) {
            return Err(format!(
                "zstd_stream frame names sender_index {index}, which no announcement in this \
                 session named or which has retired"
            ));
        }
        let decoder = match self.streams.entry(index) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(StreamDecoder::new()?),
        };
        decoder.decode(body, reset, MAX_DECODED_PAYLOAD_BYTES)
    }

    /// Cover `from..=to` for every index of `player`'s `epoch` and retire the
    /// indexes whose coverage now reaches `final_seq`.
    fn cover(&mut self, player: PlayerId, epoch: Option<u32>, from: u64, to: u64) {
        self.senders.retain(|_, sender| {
            if sender.names(player, epoch) {
                sender.cover(from, to);
            }
            !sender.finished()
        });
    }

    /// Apply one control message to the table. A text `GameData` is a
    /// protocol violation: the server sends every relayed game-data message
    /// to a compact connection as a compact frame.
    pub(crate) fn observe(&mut self, message: &ServerMessage) -> Result<(), String> {
        match message {
            ServerMessage::RoomJoined(payload) => self.replace(&payload.current_players)?,
            ServerMessage::Reconnected(payload) => self.replace(&payload.current_players)?,
            ServerMessage::RoomLeft => self.senders.clear(),
            ServerMessage::PlayerJoined { player } => {
                let index = player.sender_index.ok_or_else(|| {
                    format!(
                        "PlayerJoined names player {} without a sender_index",
                        player.id
                    )
                })?;
                self.announce(
                    index,
                    player.id,
                    player.epoch,
                    player.seq.unwrap_or(0),
                    Vec::new(),
                )?;
            }
            ServerMessage::PlayerReconnected {
                player_id,
                epoch,
                sender_index,
                player,
            } => {
                let index = sender_index
                    .or_else(|| player.as_ref().and_then(|player| player.sender_index))
                    .ok_or_else(|| {
                        format!("PlayerReconnected names player {player_id} without a sender_index")
                    })?;
                let predecessors = self
                    .senders
                    .iter()
                    .filter(|(old, sender)| **old != index && sender.player == *player_id)
                    .map(|(old, _)| *old)
                    .collect();
                // The new incarnation's stream starts empty.
                self.announce(index, *player_id, *epoch, 0, predecessors)?;
            }
            ServerMessage::PlayerLeft {
                player_id,
                epoch,
                final_seq: Some(final_seq),
            } => {
                for sender in self.senders.values_mut() {
                    if sender.names(*player_id, *epoch) {
                        sender.final_seq = Some(*final_seq);
                    }
                }
                self.senders.retain(|_, sender| !sender.finished());
            }
            ServerMessage::DeliveryReport(report) => {
                // A gap past a departed sender's terminal is a violation.
                // Check every gap before any gap changes the table.
                for gap in &report.gaps {
                    let passed = self
                        .senders
                        .values()
                        .filter(|sender| sender.names(gap.from_player, Some(gap.epoch)))
                        .find_map(|sender| sender.passes_final_seq(gap.to_seq));
                    if let Some(final_seq) = passed {
                        return Err(format!(
                            "a DeliveryReport gap ({}..={}) from player {} passes its final_seq \
                             {final_seq}",
                            gap.from_seq, gap.to_seq, gap.from_player
                        ));
                    }
                }
                for gap in &report.gaps {
                    self.cover(gap.from_player, Some(gap.epoch), gap.from_seq, gap.to_seq);
                }
            }
            ServerMessage::GameData { from_player, .. }
            | ServerMessage::GameDataRaw { from_player, .. } => {
                return Err(format!(
                    "a text GameData from player {from_player} reached a compact recipient; \
                     the server must send it as a compact frame"
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// The `PlayerId` behind a frame's `sender_index`, and the frame's
    /// effect on retirement. An unknown (or retired) index, and a frame past
    /// its departed sender's `final_seq`, are protocol violations.
    pub(crate) fn resolve(&mut self, index: u32, seq: u64) -> Result<PlayerId, String> {
        let Some(sender) = self.senders.get_mut(&index) else {
            return Err(format!(
                "compact frame (seq {seq}) names sender_index {index}, which no announcement \
                 in this session named or which has retired"
            ));
        };
        if let Some(final_seq) = sender.passes_final_seq(seq) {
            return Err(format!(
                "compact frame (seq {seq}) from sender_index {index} passes its final_seq \
                 {final_seq}"
            ));
        }
        sender.cover(seq, seq);
        let player = sender.player;
        let predecessors = std::mem::take(&mut sender.predecessors);
        if sender.finished() {
            self.senders.remove(&index);
        }
        for old in predecessors {
            self.senders.remove(&old);
        }
        Ok(player)
    }
}

/// Record one compact delivery of a `v3-compact` run (#2049): decode the
/// compact server frame with the reference codec, check its delivery against
/// the run's, then resolve its `sender_index` through the session's table.
/// The frame's `seq` is the server stamp, and the registry names the
/// sender's incarnation, as for the other encodings. The application bytes
/// are the MessagePack payload; the frame body is the whole binary message.
/// A malformed frame, an addressed or non-MessagePack frame, a wrong
/// delivery, and an unknown index break the wire contract and end the
/// session.
fn record_compact_delivery(
    recipient: &ReceiptName,
    wire: &[u8],
    senders: &mut CompactSenderTable,
    registry: &SenderRegistry,
    received_us: u64,
    log: &EventLog,
) -> bool {
    let fault = |detail: String| {
        log.push_fault(InvalidReason::MalformedServerFrame {
            recipient: recipient.to_string(),
            detail,
        });
        false
    };
    let codec_run = senders.expected.and_then(|expected| expected.codec);
    let batch_run = senders.expected.is_some_and(|expected| expected.batch);
    let (sender_index, seq, delivery, codec, body) = match decode_compact_server_frame(wire) {
        // A run without a codec arm never negotiates game-data codecs
        // (#2057), so a codec frame is a server fault, never plain data.
        Ok(CompactServerFrame::Broadcast {
            codec: Some(section),
            ..
        }) if codec_run.is_none() => {
            return fault(format!(
                "codec frame ({:?}) in a run without game-data codecs",
                section.codec
            ))
        }
        Ok(CompactServerFrame::Broadcast {
            encoding: GameDataEncoding::MessagePack,
            delivery,
            sender_index,
            seq,
            payload,
            codec,
        }) => (sender_index, seq, delivery, codec, payload),
        Ok(CompactServerFrame::Broadcast { encoding, .. }) => {
            return fault(format!(
                "compact frame carries a {encoding:?} payload; the run negotiated MessagePack"
            ))
        }
        Ok(CompactServerFrame::Addressed { .. }) => {
            return fault("addressed compact frame in a broadcast-only run".to_string())
        }
        Err(error) => return fault(format!("compact frame: {error}")),
    };
    let Some(expected) = senders.expected else {
        return fault("the compact session has no expected delivery".to_string());
    };
    // The class needs no ledger: check it first, so a frame of the wrong
    // class is a fault even when its payload is no ledger.
    let class_matches = matches!(
        (expected.class, delivery),
        (DeliveryClass::Reliable, CompactDelivery::Reliable)
            | (DeliveryClass::Latest, CompactDelivery::Latest { .. })
            | (DeliveryClass::Volatile, CompactDelivery::Volatile)
    );
    if !class_matches {
        return fault(format!(
            "compact frame carries delivery {delivery:?}; the run sends class {:?}",
            expected.class
        ));
    }
    // A codec run (#2058) decodes each body; the decoded payload takes the
    // plain path below, and its digest names its exact bytes.
    let decoded = match (codec_run, codec) {
        (None, _) => std::borrow::Cow::Borrowed(body),
        (Some(arm), None) => return fault(format!("plain compact frame in a {arm:?} codec run")),
        (Some(arm), Some(section)) if section.codec != arm.wire() || section.batch != batch_run => {
            return fault(format!(
                "codec section {section:?} in a {arm:?} codec run (batch {batch_run})"
            ))
        }
        (Some(CodecArm::Zstd), Some(section)) => {
            if section.reset_basis.is_some() {
                return fault("a zstd frame carries a reset".to_string());
            }
            match decode_zstd(body, MAX_DECODED_PAYLOAD_BYTES) {
                Ok(decoded) => std::borrow::Cow::Owned(decoded),
                Err(detail) => return fault(detail),
            }
        }
        (Some(CodecArm::ZstdStream), Some(section)) => {
            match senders.decode_stream(sender_index, body, section.reset_basis.is_some()) {
                Ok(decoded) => std::borrow::Cow::Owned(decoded),
                Err(detail) => return fault(detail),
            }
        }
    };
    let payload: &[u8] = &decoded;
    let payload_digest = codec_run.map_or(0, |_| crate::records::payload_digest(payload));
    // A model payload (#2058) carries only the send sequence; the sender
    // index names the sender.
    let message_pack_ledger = (!expected.model_payload)
        .then(|| decode_message_pack_ledger(payload))
        .flatten();
    // A batch body (#2050) holds one tick; all its messages carry the
    // send's seq, so the frame stays one send and one receipt.
    let ledger_seq = if expected.batch {
        decode_model_batch(payload).map(|(seq, _messages)| seq)
    } else if expected.model_payload {
        decode_model_ledger(payload)
    } else {
        message_pack_ledger.map(|(_, ledger_seq)| ledger_seq)
    };
    // A `latest` key follows from the ledger seq. A payload without a
    // ledger keeps its byte evidence as unidentified game data below.
    if let Some(ledger_seq) = ledger_seq {
        match expected.for_ledger_seq(ledger_seq) {
            Ok(wanted) if wanted == delivery => {}
            Ok(wanted) => {
                return fault(format!(
                    "compact frame carries delivery {delivery:?}; the run sends {wanted:?}"
                ))
            }
            Err(detail) => return fault(detail),
        }
    }
    let from_player = match senders.resolve(sender_index, seq) {
        Ok(player) => player,
        Err(detail) => return fault(detail),
    };
    // The model ledger takes the registered name of the indexed sender, so
    // the receipt names the same sender as its send.
    let registered = expected
        .model_payload
        .then(|| {
            registry
                .get(&from_player)
                .map(|entry| entry.value().0.clone())
        })
        .flatten();
    let ledger = match (&registered, ledger_seq) {
        (Some(sender), Some(ledger_seq)) => Some((sender.as_str(), ledger_seq)),
        _ => message_pack_ledger,
    };
    GameDataReceipt {
        from_player,
        ledger,
        server_seq: Some(seq),
        received_us,
        application_bytes: count_u64(payload.len()),
        encoded_frame_body_bytes: count_u64(wire.len()),
        payload_digest,
    }
    .record(recipient, registry, log)
}

/// Handle one inbound frame of a `v3-compact` session (#2049): a binary
/// frame is a compact delivery; a text control message first updates the
/// sender-index table, then takes the shared path ([`handle_inbound`]), so
/// gap reports, errors and closes are accounted exactly as in the other
/// encodings. Returns `false` when the session ended.
pub(crate) async fn handle_compact_inbound(
    recipient: &ReceiptName,
    frame: Result<Message, tokio_tungstenite::tungstenite::Error>,
    senders: &mut CompactSenderTable,
    registry: &SenderRegistry,
    epoch: Instant,
    log: &Arc<EventLog>,
    experiment: ExperimentContext,
) -> bool {
    match &frame {
        Ok(Message::Binary(wire)) => {
            let received_us = micros(epoch.elapsed());
            return record_compact_delivery(recipient, wire, senders, registry, received_us, log);
        }
        Ok(Message::Text(text)) => {
            // A frame that does not parse takes the shared path, which
            // records it as malformed.
            if let Ok(message) = serde_json::from_str::<ServerMessage>(text) {
                if let Err(detail) = senders.observe(&message) {
                    log.push_fault(InvalidReason::MalformedServerFrame {
                        recipient: recipient.to_string(),
                        detail,
                    });
                    return false;
                }
            }
        }
        _ => {}
    }
    handle_inbound(recipient, frame, registry, epoch, log, experiment).await
}

/// One session's inbound dispatch: a `v3-compact` session (with its table)
/// or the shared path.
#[allow(clippy::too_many_arguments)]
async fn handle_session_inbound(
    recipient: &ReceiptName,
    frame: Result<Message, tokio_tungstenite::tungstenite::Error>,
    compact_senders: Option<&mut CompactSenderTable>,
    registry: &SenderRegistry,
    epoch: Instant,
    log: &Arc<EventLog>,
    experiment: ExperimentContext,
) -> bool {
    match compact_senders {
        Some(senders) => {
            handle_compact_inbound(recipient, frame, senders, registry, epoch, log, experiment)
                .await
        }
        None => handle_inbound(recipient, frame, registry, epoch, log, experiment).await,
    }
}

/// Handle one inbound server frame: record the delivery with its same-clock
/// receipt time and the sending incarnation resolved through the registry,
/// resolve gap reports the same way, and account server rejections. Under
/// the unsupported-format experiment, the rate-limited advisories at
/// cross-format observers are permitted evidence (recorded, bounded by the
/// oracle) and any binary frame is the leak class. Returns `false` when the
/// session ended. `pub(crate)` for the deterministic inbound-classification
/// controls in the runner's suite.
pub(crate) async fn handle_inbound(
    recipient: &ReceiptName,
    frame: Result<Message, tokio_tungstenite::tungstenite::Error>,
    registry: &SenderRegistry,
    epoch: Instant,
    log: &Arc<EventLog>,
    experiment: ExperimentContext,
) -> bool {
    let received_us = micros(epoch.elapsed());
    if experiment.message_pack {
        if let Ok(Message::Binary(wire)) = &frame {
            return record_message_pack_delivery(recipient, wire, registry, received_us, log);
        }
    }
    if let Ok(Message::Text(text)) = &frame {
        if let Some(frame) = borrow_ledger_frame(text) {
            return GameDataReceipt {
                from_player: frame.from_player,
                ledger: Some((frame.data.ledger_sender, frame.data.seq)),
                server_seq: frame.seq,
                received_us,
                application_bytes: frame.data.application_bytes(),
                encoded_frame_body_bytes: count_u64(text.len()),
                payload_digest: 0,
            }
            .record(recipient, registry, log);
        }
    }
    match frame {
        Ok(Message::Text(text)) => match serde_json::from_str::<ServerMessage>(&text) {
            Ok(ServerMessage::GameData {
                from_player,
                data,
                seq,
                ..
            }) => {
                return GameDataReceipt {
                    from_player,
                    ledger: websocket_test_helpers::delivery_ledger::extract_borrowed(&data),
                    server_seq: seq,
                    received_us,
                    application_bytes: count_u64(
                        json_byte_count(&data).expect("received JSON value serializes"),
                    ),
                    encoded_frame_body_bytes: count_u64(text.len()),
                    payload_digest: 0,
                }
                .record(recipient, registry, log);
            }
            Ok(ServerMessage::PlayerJoined { .. }) | Ok(ServerMessage::PlayerLeft { .. }) => {}
            Ok(ServerMessage::DeliveryReport(report)) => {
                for gap in &report.gaps {
                    let resolved = registry
                        .get(&gap.from_player)
                        .map(|entry| entry.value().clone());
                    let Some((sender, sender_incarnation)) = resolved else {
                        // Record the violation and keep reading: the
                        // remaining stream is evidence, and the verdict
                        // is already invalid.
                        log.push_fault(InvalidReason::InvalidGapReports {
                            count: 1,
                            first: crate::oracle::GapViolation {
                                recipient: recipient.to_string(),
                                sender: gap.from_player.to_string(),
                                detail: "gap names a player absent from the roster".to_string(),
                            },
                        });
                        continue;
                    };
                    log.push_gap(GapEvent {
                        recipient: recipient.clone(),
                        sender,
                        // The report's epoch is the sender's per-connection
                        // stream; the runner's incarnation index is the
                        // stream identity (one join per connection, so the
                        // connection epoch is always 1 and the index is the
                        // exact discriminator).
                        epoch: sender_incarnation,
                        from_seq: gap.from_seq,
                        to_seq: gap.to_seq,
                        reason: gap.reason,
                    });
                }
            }
            Ok(ServerMessage::Error {
                message,
                error_code,
            }) => {
                // The experiment's rate-limited advisory at a cross-format
                // observer is the permitted prose companion of the exact
                // unsupported_format reports — evidence, not a rejection.
                // Every other error (and any error at the opaque sender,
                // who converts for nobody) stays a fault.
                if experiment.active
                    && !experiment.opaque_sender
                    && error_code
                        == Some(signal_fish_server::protocol::ErrorCode::UnsupportedGameDataFormat)
                {
                    log.push_unsupported_notice(UnsupportedNoticeEvent {
                        recipient: recipient.to_string(),
                        at_us: micros(epoch.elapsed()),
                    });
                    return !log.record_budget_exhausted();
                }
                // A mid-run server rejection (bad class, payload cap, rate
                // limit) must not decay into an unexplained delivery
                // deficit: record it and keep reading.
                log.push_fault(InvalidReason::ServerRejected {
                    recipient: recipient.to_string(),
                    detail: match error_code {
                        Some(code) => format!("{message} ({code:?})"),
                        None => message,
                    },
                });
            }
            Ok(_) => {}
            Err(error) => {
                log.push_fault(InvalidReason::MalformedServerFrame {
                    recipient: recipient.to_string(),
                    detail: error.to_string(),
                });
                return false;
            }
        },
        Ok(Message::Close(frame)) => {
            log.push_disconnect(DisconnectEvent {
                recipient: recipient.to_string(),
                observation: DisconnectObservation::ServerClosed(
                    frame.map(|close| close.code.into()),
                ),
            });
            return false;
        }
        Ok(Message::Binary(_)) if experiment.active => {
            // The experiment permits no binary frame at any peer: the opaque
            // sender is the room's only binary producer, and the server must
            // refuse its payload to every cross-format recipient. A binary
            // frame here is the leak class — the payload crossed formats.
            log.push_fault(InvalidReason::UnsupportedFormatLeak {
                count: 1,
                first: crate::oracle::DeliveryKey {
                    recipient: recipient.to_string(),
                    sender: "<binary frame>".to_string(),
                    epoch: 0,
                    seq: 0,
                },
            });
        }
        Ok(_) => {}
        Err(_) => {
            log.push_disconnect(DisconnectEvent {
                recipient: recipient.to_string(),
                observation: DisconnectObservation::StreamEnded,
            });
            return false;
        }
    }
    !log.record_budget_exhausted()
}

/// Periodic server resource sampling until `until`. A failed scrape is
/// recorded as an explicit sample with `scrape_error` — never skipped. A
/// lossy-class run or an unsupported-format experiment also samples its
/// class's accountable outcomes.
#[allow(clippy::too_many_arguments)]
async fn sample_loop(
    client: reqwest::Client,
    epoch: Instant,
    until: Instant,
    interval: Duration,
    metrics_url: String,
    pid: Option<u32>,
    delivery_class: Option<DeliveryClass>,
    out: Arc<std::sync::Mutex<Vec<IntervalSample>>>,
) {
    let mut slot = epoch + interval;
    loop {
        if Instant::now() >= until {
            return;
        }
        tokio::time::sleep_until(slot.min(until)).await;
        if Instant::now() >= until {
            return;
        }
        let sample =
            collect_interval_sample(&client, epoch, slot, &metrics_url, pid, delivery_class).await;
        slot += interval;
        out.lock().expect("interval samples poisoned").push(sample);
    }
}

async fn collect_interval_sample(
    client: &reqwest::Client,
    epoch: Instant,
    slot: Instant,
    metrics_url: &str,
    pid: Option<u32>,
    delivery_class: Option<DeliveryClass>,
) -> IntervalSample {
    let wake_us = micros(epoch.elapsed());
    let mut headers_received_us = None;
    let mut body_received_us = None;

    let scrape: Result<BTreeMap<String, serde_json::Value>, String> = async {
        let response = client
            .get(metrics_url)
            .send()
            .await
            .map_err(|error| format!("{metrics_url}: {error}"))?;
        headers_received_us = Some(micros(epoch.elapsed()));
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| format!("{metrics_url}: {error}"))?;
        body_received_us = Some(micros(epoch.elapsed()));
        if !status.is_success() {
            return Err(format!("{metrics_url}: {status}"));
        }
        // Every tracked counter is recorded — its value, or null when
        // the exposition no longer carries it.
        let mut counters: BTreeMap<String, serde_json::Value> = diagnostics::TRACKED_COUNTERS
            .iter()
            .map(|name| {
                let value = match diagnostics::parse_counter(&text, name) {
                    Some(value) => serde_json::Value::from(value),
                    None => serde_json::Value::Null,
                };
                ((*name).to_string(), value)
            })
            .collect();
        // A lossy-class run also records its class's seven accountable
        // outcomes, so server-side accounting can be checked against the
        // gap reports the oracle validated.
        if let Some(class) = delivery_class {
            let class_token = match class {
                DeliveryClass::Latest => "latest",
                DeliveryClass::Volatile => "volatile",
                DeliveryClass::Reliable => "reliable",
            };
            for outcome in [
                "attempted",
                "delivered",
                "superseded",
                "dropped_full",
                "dropped",
                "abandoned",
                "unsupported_format",
            ] {
                let value = diagnostics::parse_labeled_counter(
                    &text,
                    "signal_fish_websocket_delivery_class_outcomes_total",
                    &[("class", class_token), ("outcome", outcome)],
                );
                counters.insert(
                    format!("class_outcome_{outcome}"),
                    value
                        .map(serde_json::Value::from)
                        .unwrap_or(serde_json::Value::Null),
                );
            }
        }
        Ok(counters)
    }
    .await;
    let (counters, scrape_error) = match scrape {
        Ok(counters) => (
            serde_json::to_value(counters).unwrap_or(serde_json::Value::Null),
            None,
        ),
        Err(error) => (serde_json::Value::Null, Some(error)),
    };
    let scrape_finished_us = micros(epoch.elapsed());
    let sockets = pid.and_then(diagnostics::socket_memory_pages);
    // One stat read serves the total and both parts.
    let server_cpu = pid.and_then(diagnostics::process_cpu_ticks);
    let sample = IntervalSample {
        t_us: micros(epoch.elapsed()),
        timing: None,
        counters,
        server_rss_bytes: pid.and_then(diagnostics::resident_memory_bytes),
        server_cpu_seconds: server_cpu.map(diagnostics::CpuTicks::total_seconds),
        server_user_cpu_seconds: server_cpu.map(diagnostics::CpuTicks::user_seconds),
        server_system_cpu_seconds: server_cpu.map(diagnostics::CpuTicks::system_seconds),
        cgroup_memory_bytes: pid.and_then(diagnostics::cgroup_memory_bytes),
        generator_rss_bytes: diagnostics::resident_memory_bytes(std::process::id()),
        generator_cpu_seconds: diagnostics::process_cpu_seconds(std::process::id()),
        server_cgroup_cpu: pid.and_then(diagnostics::cgroup_cpu_stats),
        generator_cgroup_cpu: diagnostics::cgroup_cpu_stats(std::process::id()),
        generator_scheduling: diagnostics::process_scheduling(std::process::id()),
        server_scheduling: pid.and_then(diagnostics::process_scheduling),
        // One procfs read serves the whole pair, so both fields always
        // come from the same scrape instant (the parser's contract is
        // all-or-nothing per family).
        server_socket_tcp_mem_pages: sockets.as_ref().map(|pages| pages.tcp),
        server_socket_udp_mem_pages: sockets.as_ref().map(|pages| pages.udp),
        scrape_error,
    };
    let resources_finished_us = micros(epoch.elapsed());
    IntervalSample {
        timing: Some(SamplerTiming {
            scheduled_us: micros(slot.saturating_duration_since(epoch)),
            wake_us,
            headers_received_us,
            body_received_us,
            scrape_finished_us,
            resources_finished_us,
        }),
        ..sample
    }
}

/// Metrics endpoint of a server base (`ws://host:port` ->
/// `http://host:port/metrics/prom`): an external endpoint's counters are
/// scraped on the same authority the clients talk to, never a hardcoded
/// loopback.
fn metrics_url(endpoint_base: &str) -> String {
    let base = endpoint_base
        .trim_end_matches('/')
        .replacen("wss://", "https://", 1)
        .replacen("ws://", "http://", 1);
    format!("{base}/metrics/prom")
}

/// Run-scoped three-hex-character room-code prefix derived from the run ID:
/// concurrent runs against one shared server get distinct room namespaces.
fn room_code_prefix(run_id: &str) -> String {
    let hash = run_id
        .bytes()
        .enumerate()
        .map(|(index, byte)| u64::from(byte).wrapping_mul(1 + index as u64))
        .fold(0x5EED, u64::wrapping_add);
    format!("{:03X}", hash & 0xFFF)
}

/// Port of an external endpoint (`ws://host:port`). The value is a
/// validation: the endpoint must carry an explicit port (no service
/// defaults), which every later URL rewrite (metrics scrape, WebSocket
/// connect) relies on.
fn parse_endpoint_port(endpoint: &str) -> Result<u16, String> {
    let authority = endpoint
        .split("://")
        .nth(1)
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or_default();
    let port = authority
        .rsplit(':')
        .next()
        .and_then(|raw| raw.parse::<u16>().ok())
        .ok_or_else(|| format!("endpoint {endpoint} carries no parseable port"))?;
    Ok(port)
}

#[derive(Debug)]
enum SendOutcome {
    Sent,
    Stopped,
    TransportFailed,
}

#[derive(Debug)]
enum SessionEvent {
    Send(SendOutcome),
    Frame(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
    Resume,
    Churn,
    Quiescence,
}

// Alternate ready reads and writes, while lifecycle deadlines always win.
// The caller keeps the pending write and quiescence timer pinned across receive events.
#[allow(clippy::too_many_arguments)]
async fn next_session_event<W, R>(
    mut writer: std::pin::Pin<&mut W>,
    reader: &mut R,
    quiescence: std::pin::Pin<&mut tokio::time::Sleep>,
    churn_at: Option<Instant>,
    resume_at: Option<Instant>,
    never_read: bool,
    prefer_read: &mut bool,
) -> SessionEvent
where
    W: std::future::Future<Output = SendOutcome>,
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let until = quiescence.deadline();
    let reads_held = resume_at.is_some_and(|at| Instant::now() < at);
    // Select constructs disabled futures too. Defer optional sleeps until polling.
    let event = tokio::select! {
        biased;
        _ = async { tokio::time::sleep_until(churn_at.unwrap_or(until)).await }, if churn_at.is_some() => SessionEvent::Churn,
        _ = quiescence => SessionEvent::Quiescence,
        _ = async { tokio::time::sleep_until(resume_at.unwrap_or(until)).await }, if reads_held => SessionEvent::Resume,
        event = async {
            if *prefer_read {
                tokio::select! {
                    biased;
                    frame = reader.next(), if !never_read && !reads_held => SessionEvent::Frame(frame),
                    sent = writer.as_mut() => SessionEvent::Send(sent),
                }
            } else {
                tokio::select! {
                    biased;
                    sent = writer.as_mut() => SessionEvent::Send(sent),
                    frame = reader.next(), if !never_read && !reads_held => SessionEvent::Frame(frame),
                }
            }
        } => event,
    };
    match &event {
        SessionEvent::Frame(_) => *prefer_read = false,
        SessionEvent::Send(_) => *prefer_read = true,
        _ => {}
    }
    event
}

/// Read a `zstd_stream` session's control frames until its table names all
/// `members` of the room, before the run's epoch (#2051 window 16). A
/// sender's first frame resets with the highest index that it knows, and
/// the server cannot deliver that stream to a member with a higher index.
/// A join that completed before the epoch can still be unread then. Only
/// control frames arrive before the epoch, so no receipt takes its time
/// from the provisional clock. Returns `false` when the session ended.
async fn learn_roster<R>(
    reader: &mut R,
    senders: &mut CompactSenderTable,
    members: usize,
    recipient: &ReceiptName,
    registry: &SenderRegistry,
    log: &Arc<EventLog>,
    experiment: ExperimentContext,
) -> bool
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let provisional = Instant::now();
    while senders.members() < members {
        let Some(frame) = reader.next().await else {
            log.push_disconnect(DisconnectEvent {
                recipient: recipient.to_string(),
                observation: DisconnectObservation::StreamEnded,
            });
            return false;
        };
        let handled = handle_compact_inbound(
            recipient,
            frame,
            senders,
            registry,
            provisional,
            log,
            experiment,
        )
        .await;
        if !handled {
            return false;
        }
    }
    true
}

async fn ready_for_epoch(
    ready: tokio::sync::oneshot::Sender<()>,
    start: &mut tokio::sync::watch::Receiver<Option<Instant>>,
) -> Result<Instant, String> {
    ready
        .send(())
        .map_err(|()| "run readiness receiver closed before arming".to_string())?;
    loop {
        if let Some(epoch) = *start.borrow_and_update() {
            return Ok(epoch);
        }
        start
            .changed()
            .await
            .map_err(|_| "run epoch channel closed before arming".to_string())?;
    }
}

async fn arm_tasks(
    readiness: Vec<tokio::sync::oneshot::Receiver<()>>,
    start: &mut tokio::sync::watch::Sender<Option<Instant>>,
    deadline: Instant,
    peers: &mut Vec<tokio::task::JoinHandle<()>>,
    auxiliaries: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<Instant, String> {
    let result = async {
        if start.borrow().is_some() {
            return Err("run epoch was already armed".to_string());
        }
        tokio::time::timeout_at(deadline, futures_util::future::try_join_all(readiness))
            .await
            .map_err(|_| "run preparation readiness deadline exceeded".to_string())?
            .map_err(|_| "run preparation task ended before readiness".to_string())?;
        let epoch = Instant::now();
        start
            .send(Some(epoch))
            .map_err(|_| "run epoch has no task receivers".to_string())?;
        Ok(epoch)
    }
    .await;
    if result.is_err() {
        // Readiness failures must stop and await every task before returning.
        let peer_cleanup = abort_and_join(std::mem::take(peers)).await;
        let auxiliary_cleanup = abort_and_join(std::mem::take(auxiliaries)).await;
        peer_cleanup?;
        auxiliary_cleanup?;
    }
    result
}

/// Wait for peer tasks without an external stop signal.
#[cfg(test)]
async fn await_peers(
    handles: Vec<tokio::task::JoinHandle<()>>,
    deadline: Instant,
) -> Result<bool, String> {
    await_peers_or_stop(handles, deadline, std::future::pending(), || {}).await
}

/// Observe unfinished peers before aborting them, then join every task.
async fn await_peers_or_stop(
    handles: Vec<tokio::task::JoinHandle<()>>,
    deadline: Instant,
    stop: impl std::future::Future<Output = ()>,
    observe_interruption: impl FnOnce(),
) -> Result<bool, String> {
    // Remove completed handles as they finish; a JoinHandle cannot be polled
    // again after yielding its result, including during deadline cleanup.
    let mut pending: futures_util::stream::FuturesUnordered<_> = handles.into_iter().collect();
    let mut failure = None;
    let completion = tokio::time::timeout_at(deadline, async {
        while let Some(result) = pending.next().await {
            if let Err(error) = result {
                failure = Some(format!("capacity peer task failed: {error}"));
                return false;
            }
        }
        true
    });
    let completed = tokio::select! {
        result = completion => result.unwrap_or(false),
        () = stop => false,
    };
    if !completed {
        // Capture the pending stage before cancellation can run task destructors.
        observe_interruption();
        for handle in pending.iter() {
            handle.abort();
        }
        while let Some(result) = pending.next().await {
            if let Err(error) = result {
                if !error.is_cancelled() && failure.is_none() {
                    failure = Some(format!("capacity peer task failed during cleanup: {error}"));
                }
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(completed),
    }
}

async fn abort_and_join(handles: Vec<tokio::task::JoinHandle<()>>) -> Result<(), String> {
    for handle in &handles {
        handle.abort();
    }
    // Await cancellation before the caller snapshots any records or registry.
    for result in futures_util::future::join_all(handles).await {
        if let Err(error) = result {
            if !error.is_cancelled() {
                return Err(format!("capacity task failed during cleanup: {error}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod session_poll_tests {
    use super::*;

    #[test]
    /// A failed artifact path must not discard other writable cancellation evidence.
    fn cancellation_artifact_failures_do_not_skip_other_outputs() {
        for blocked in [
            "peer-progress.json",
            "preparation.json",
            artifacts::DELIVERIES_FILE,
        ] {
            let output = tempfile::tempdir().unwrap();
            std::fs::create_dir(output.path().join(blocked)).unwrap();
            let context = crate::unit_context();
            let log = EventLog::for_plans(&context.plans, false).unwrap();
            log.push_join_failure("r0p0: retained initial failure".into());
            let progress: BTreeMap<_, _> = context
                .plans
                .iter()
                .map(|plan| (plan.name.clone(), PeerProgress::new()))
                .collect();
            drop(PreparationEvidence {
                output_dir: output.path(),
                progress: &progress,
                log: &log,
                finished: false,
            });
            assert!(output.path().join(blocked).is_dir());
            for file in [
                "peer-progress.json",
                "preparation.json",
                artifacts::DELIVERIES_FILE,
            ] {
                if file != blocked {
                    assert!(
                        output.path().join(file).is_file(),
                        "blocked={blocked}, missing={file}"
                    );
                }
            }
            if blocked != artifacts::DELIVERIES_FILE {
                assert_eq!(
                    artifacts::read_records(output.path())
                        .unwrap()
                        .join_failures,
                    vec!["r0p0: retained initial failure"]
                );
            }
            if blocked != "peer-progress.json" {
                let rows: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(output.path().join("peer-progress.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(rows.as_object().unwrap().len(), context.plans.len());
            }
            if blocked != "preparation.json" {
                let marker: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(output.path().join("preparation.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(marker["status"], "cancelled");
                assert_eq!(marker["workload_started"], false);
            }
            assert!(!output.path().join(artifacts::SUMMARY_FILE).exists());
        }
    }

    /// #775: finalization must retain one exact sample buffer through artifact output.
    #[test]
    fn stopped_sampler_transfers_exact_artifacts_without_copying_retained_samples() {
        for count in [0, 1, 4096] {
            let samples: Vec<IntervalSample> = (0..count)
                .map(|index| {
                    serde_json::from_value(json!({
                    "t_us": index,
                    "counters": {"relayed": index, "tag": "雪\u{0000}".repeat(32)},
                    "generator_cpu_seconds": 1.25,
                    "scrape_error": if index % 2 == 0 { Some("metrics unavailable") } else { None },
                })).unwrap()
                })
                .collect();
            let expected = serde_json::to_value(&samples).unwrap();
            let pointer = samples.as_ptr();
            let retained = std::sync::Mutex::new(samples);
            let output = take_interval_samples(&retained);
            assert_eq!(
                output.as_ptr(),
                pointer,
                "{count} samples must keep their original storage"
            );
            assert!(retained.lock().unwrap().is_empty());
            assert_eq!(serde_json::to_value(&output).unwrap(), expected);
            let directory = tempfile::tempdir().unwrap();
            artifacts::write_intervals(directory.path(), &output).unwrap();
            assert_eq!(
                serde_json::to_value(artifacts::read_intervals(directory.path()).unwrap()).unwrap(),
                expected
            );
            assert!(take_interval_samples(&retained).is_empty());
        }
    }

    /// #2061: a join refused with a busy coordination lock (the room's join
    /// lock or the game's room-cap lock) is sent again and recorded. Any
    /// other refusal, and a busy refusal after the last retry, fails the
    /// join.
    #[tokio::test]
    async fn busy_join_locks_are_sent_again_and_other_refusals_fail() {
        use signal_fish_server::protocol::{LobbyState, RoomJoinedPayload};

        const BUSY: &str = "lock busy: room_join:capacity-runner:JOIN01";
        const BUSY_CAP: &str = "lock busy: game_room_cap:capacity-runner";
        let busy_limit = usize::try_from(MAX_JOIN_LOCK_RETRIES).unwrap();
        // Each script answers the joins in order: a refusal reason, or
        // `None` for the snapshot.
        let mut always_busy = vec![Some(BUSY); busy_limit + 1];
        always_busy.push(None);
        for (script, joined, retries, refused) in [
            (vec![Some(BUSY), Some(BUSY_CAP), None], true, 2, None),
            (
                vec![Some("room is full"), None],
                false,
                0,
                Some("room is full"),
            ),
            (always_busy, false, busy_limit, Some(BUSY)),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let answers = script.len();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                let mut joins = 0_usize;
                for answer in script {
                    let Some(Ok(Message::Text(request))) = socket.next().await else {
                        return joins;
                    };
                    let ClientMessage::JoinRoom { room_code, .. } =
                        serde_json::from_str(&request).unwrap()
                    else {
                        panic!("expected a room join");
                    };
                    assert_eq!(room_code.as_deref(), Some("JOIN01"));
                    joins += 1;
                    let reply = match answer {
                        Some(reason) => ServerMessage::RoomJoinFailed {
                            reason: reason.to_string(),
                            error_code: None,
                        },
                        None => ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                            room_id: PlayerId::new_v4(),
                            room_code: "JOIN01".to_string(),
                            player_id: PlayerId::new_v4(),
                            game_name: GAME_NAME.to_string(),
                            max_players: 2,
                            supports_authority: false,
                            current_players: Vec::new(),
                            is_authority: false,
                            lobby_state: LobbyState::Lobby,
                            ready_players: Vec::new(),
                            relay_type: "WebSocket".to_string(),
                            current_spectators: Vec::new(),
                            ice_servers: Vec::new(),
                            reconnection_token: None,
                        })),
                    };
                    socket
                        .send(Message::Text(serde_json::to_string(&reply).unwrap().into()))
                        .await
                        .unwrap();
                }
                joins
            });
            let stream = dial(&Dialer::plain(url), None, None, None).await.unwrap();
            let (mut sink, mut rx) = stream.split();
            let log = EventLog::new();
            let result = join_room(&mut sink, &mut rx, "JOIN01", "r0p1", 2, None, Some(&log)).await;
            assert_eq!(result.is_ok(), joined, "{result:?}");
            if let Some(reason) = refused {
                let error = result.expect_err("a refused join");
                assert!(error.contains(reason), "{error}");
            }
            drop((sink, rx));
            let joins = server.await.unwrap();
            assert_eq!(joins, retries + 1);
            assert!(joins <= answers);
            let records = log.take_records();
            assert_eq!(records.join_retries.len(), retries);
            for (index, detail) in records.join_retries.iter().enumerate() {
                assert!(detail.starts_with("r0p1: join JOIN01 refused"), "{detail}");
                assert!(
                    detail.ends_with(&format!("retry {}", index + 1)),
                    "{detail}"
                );
            }
        }

        // A deadline that ends the join during the pause before a resend
        // counts no retry: the resend never went out.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (answered_tx, answered_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let Some(Ok(Message::Text(_))) = socket.next().await else {
                panic!("expected a room join");
            };
            let reply = ServerMessage::RoomJoinFailed {
                reason: BUSY.to_string(),
                error_code: None,
            };
            socket
                .send(Message::Text(serde_json::to_string(&reply).unwrap().into()))
                .await
                .unwrap();
            answered_tx.send(()).unwrap();
            // Hold the socket until the client drops it.
            let next = socket.next().await;
            assert!(
                !matches!(next, Some(Ok(Message::Text(_)))),
                "no join resend expected: {next:?}"
            );
        });
        let stream = dial(&Dialer::plain(url), None, None, None).await.unwrap();
        let (mut sink, mut rx) = stream.split();
        let log = EventLog::new();
        let mut join = Box::pin(join_room(
            &mut sink,
            &mut rx,
            "JOIN01",
            "r0p1",
            2,
            None,
            Some(&log),
        ));
        tokio::select! {
            result = &mut join => panic!("the join ended before the deadline: {result:?}"),
            answered = answered_rx => answered.unwrap(),
        }
        // The client is now in, or about to start, the pause before its
        // first resend; end the join well inside that pause.
        let cut = tokio::time::timeout(JOIN_LOCK_RETRY_STEP / 5, &mut join).await;
        assert!(cut.is_err(), "the join ended during the pause: {cut:?}");
        drop(join);
        drop((sink, rx));
        server.await.unwrap();
        assert!(log.take_records().join_retries.is_empty());
    }

    #[tokio::test]
    async fn prepared_peers_answer_pings_while_later_rooms_join() {
        use signal_fish_server::protocol::{LobbyState, RoomJoinedPayload};

        let output = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = crate::scenario_config(Encoding::V2Json);
        config.rooms = 2;
        config.players_per_room = 2;
        config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        config.output_dir = output.path().to_path_buf();
        let run = tokio::spawn(run(config));
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let mut first_room = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                let Message::Text(request) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected room join");
                };
                let ClientMessage::JoinRoom {
                    room_code: Some(room_code),
                    ..
                } = serde_json::from_str(&request).unwrap()
                else {
                    panic!("expected a join with a room code");
                };
                let joined = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                    room_id: PlayerId::new_v4(),
                    room_code,
                    player_id: PlayerId::new_v4(),
                    game_name: GAME_NAME.to_string(),
                    max_players: 2,
                    supports_authority: false,
                    current_players: Vec::new(),
                    is_authority: false,
                    lobby_state: LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "WebSocket".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    reconnection_token: None,
                }));
                socket
                    .send(Message::Text(
                        serde_json::to_string(&joined).unwrap().into(),
                    ))
                    .await
                    .unwrap();
                first_room.push(socket);
            }

            // Let the second room connect without completing its handshake.
            let later_socket = listener.accept().await.unwrap().0;
            for socket in &mut first_room {
                for id in [b"preparation-1", b"preparation-2"] {
                    let payload = bytes::Bytes::from_static(id);
                    socket.send(Message::Ping(payload.clone())).await.unwrap();
                    assert_eq!(
                        socket.next().await.unwrap().unwrap(),
                        Message::Pong(payload)
                    );
                }
            }
            drop(later_socket);
        })
        .await;
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        result.expect("prepared peers must answer without waiting for the workload epoch");
        assert!(!output.path().join(artifacts::SUMMARY_FILE).exists());
    }

    #[tokio::test]
    /// Issue #1355: cancellation retains identity and every planned initial peer.
    async fn preparation_cancellation_preserves_all_planned_peers() {
        for (encoding, upgrade, expected, refuse_first) in [
            (Encoding::V2Json, false, "websocket_upgrade", false),
            (Encoding::V2Json, true, "join_snapshot", false),
            (Encoding::V3Json, true, "authentication_reply", false),
            (Encoding::V3Json, true, "authentication_reply", true),
        ] {
            let output = tempfile::tempdir().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = crate::scenario_config(encoding);
            config.rooms = 2;
            config.players_per_room = 2;
            config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
            config.output_dir = output.path().to_path_buf();
            let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let first = listener.accept().await.unwrap().0;
                let second = listener.accept().await.unwrap().0;
                let mut upgraded = Vec::new();
                let mut raw = Vec::new();
                for (index, socket) in [first, second].into_iter().enumerate() {
                    if upgrade {
                        let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
                        websocket.next().await.unwrap().unwrap();
                        if refuse_first && index == 0 {
                            websocket
                                .send(Message::Text(
                                    serde_json::to_string(&ServerMessage::AuthenticationError {
                                        error: "returned before cancellation".into(),
                                        error_code:
                                            signal_fish_server::protocol::ErrorCode::InvalidAppId,
                                    })
                                    .unwrap()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            let _closed = websocket.next().await;
                        }
                        upgraded.push(websocket);
                    } else {
                        let mut request = [0; 1];
                        assert_eq!(
                            tokio::time::timeout(Duration::from_secs(5), socket.peek(&mut request))
                                .await
                                .unwrap()
                                .unwrap(),
                            1
                        );
                        assert_eq!(request, [b'G']);
                        raw.push(socket);
                    }
                }
                observed_tx.send(()).unwrap();
                std::future::pending::<()>().await;
                drop((raw, upgraded));
            });
            let run = tokio::spawn(run(config));
            tokio::time::timeout(Duration::from_secs(5), observed_rx)
                .await
                .unwrap()
                .unwrap();
            run.abort();
            assert!(run.await.unwrap_err().is_cancelled());
            let manifest: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.path().join(artifacts::MANIFEST_FILE))
                    .expect("initial manifest"),
            )
            .unwrap();
            assert_eq!(manifest["config"]["rooms"], 2);
            let progress: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.path().join("peer-progress.json"))
                    .expect("canceled preparation progress"),
            )
            .unwrap();
            assert_eq!(progress.as_object().unwrap().len(), 4);
            for name in ["r0p0", "r0p1"] {
                assert_eq!(progress[name]["stage"], expected);
                assert_eq!(progress[name]["clock"], "preparation");
                if !refuse_first {
                    assert_eq!(progress[name]["task_returned"], false);
                }
            }
            for name in ["r1p0", "r1p1"] {
                assert_eq!(progress[name]["stage"], "planned");
                assert_eq!(progress[name]["clock"], "preparation");
                assert_eq!(progress[name]["task_returned"], false);
            }
            let records = artifacts::read_records(output.path()).unwrap();
            assert_eq!(records.join_failures.len(), usize::from(refuse_first));
            if refuse_first {
                let failed = records.join_failures[0]
                    .strip_suffix(": v3 authentication refused: returned before cancellation")
                    .expect("exact retained failure");
                assert!(["r0p0", "r0p1"].contains(&failed));
                for name in ["r0p0", "r0p1"] {
                    assert_eq!(progress[name]["task_returned"], name == failed);
                }
            }
            assert!(!output.path().join(artifacts::SUMMARY_FILE).exists());
            let status: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.path().join("preparation.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["status"], "cancelled");
            assert_eq!(status["workload_started"], false);
            abort_and_join(vec![server]).await.unwrap();
        }
    }

    #[tokio::test]
    /// Owner cancellation captures partial evidence before late producer returns (#1358).
    async fn held_readiness_cancellation_labels_partial_capture_and_late_records() {
        let output = tempfile::tempdir().unwrap();
        let context = crate::unit_context();
        let log = Arc::new(EventLog::for_plans(&context.plans, false).unwrap());
        log.push_join_failure("r0p1: initial refusal before arming".into());
        let progress: BTreeMap<_, _> = context
            .plans
            .iter()
            .map(|plan| (plan.name.clone(), PeerProgress::new()))
            .collect();
        let peer_progress = progress["r0p0"].clone();
        peer_progress.connection_stage("prepared");
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut start, receiver) = tokio::sync::watch::channel(None);
        let (peer_ready, peer_readiness) = tokio::sync::oneshot::channel();
        let (auxiliary_ready, auxiliary_readiness) = tokio::sync::oneshot::channel();
        let (peer_entered, observe_peer) = tokio::sync::oneshot::channel();
        let (auxiliary_entered, observe_auxiliary) = tokio::sync::oneshot::channel();
        let (release_auxiliary, hold_auxiliary) = tokio::sync::oneshot::channel();
        let (peer_completed, observe_peer_completion) = tokio::sync::oneshot::channel();
        let (auxiliary_completed, observe_auxiliary_completion) = tokio::sync::oneshot::channel();
        let mut peers = vec![tokio::spawn({
            let mut receiver = receiver.clone();
            let log = Arc::clone(&log);
            let order = Arc::clone(&order);
            async move {
                order.lock().unwrap().push("peer_entered");
                peer_entered.send(()).unwrap();
                let detail = ready_for_epoch(peer_ready, &mut receiver)
                    .await
                    .unwrap_err();
                assert_eq!(detail, "run epoch channel closed before arming");
                log.push_fault(InvalidReason::RunnerDeadlineExceeded { detail });
                peer_progress.returned();
                order.lock().unwrap().push("peer_returned");
                peer_completed.send(()).unwrap();
            }
        })];
        let mut auxiliaries = vec![tokio::spawn({
            let mut receiver = receiver;
            let log = Arc::clone(&log);
            let order = Arc::clone(&order);
            async move {
                order.lock().unwrap().push("auxiliary_entered");
                auxiliary_entered.send(()).unwrap();
                hold_auxiliary.await.unwrap();
                let detail = ready_for_epoch(auxiliary_ready, &mut receiver)
                    .await
                    .unwrap_err();
                assert_eq!(detail, "run readiness receiver closed before arming");
                log.push_fault(InvalidReason::RunnerDeadlineExceeded { detail });
                order.lock().unwrap().push("auxiliary_returned");
                auxiliary_completed.send(()).unwrap();
            }
        })];
        observe_peer.await.unwrap();
        observe_auxiliary.await.unwrap();
        let preparation = PreparationEvidence {
            output_dir: output.path(),
            progress: &progress,
            log: &log,
            finished: false,
        };
        let peer_completion = peers[0].abort_handle();
        let auxiliary_completion = auxiliaries[0].abort_handle();
        let mut owner = Box::pin(async move {
            preparation
                .arm(
                    vec![peer_readiness, auxiliary_readiness],
                    &mut start,
                    Instant::now() + Duration::from_secs(30),
                    &mut peers,
                    &mut auxiliaries,
                )
                .await
        });
        assert!(futures_util::poll!(owner.as_mut()).is_pending());
        order.lock().unwrap().push("owner_cancelled");
        drop(owner);
        let records = artifacts::read_records(output.path()).unwrap();
        assert_eq!(
            records.join_failures,
            vec!["r0p1: initial refusal before arming"]
        );
        assert!(records.faults.is_empty());
        let rows: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.path().join("peer-progress.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rows.as_object().unwrap().len(), context.plans.len());
        assert_eq!(rows["r0p0"]["stage"], "prepared");
        assert_eq!(rows["r0p0"]["task_returned"], false);
        assert!(progress.values().all(|row| row.epoch.get().is_none()));
        assert!(!output.path().join(artifacts::SUMMARY_FILE).exists());
        order.lock().unwrap().push("artifacts_captured");
        release_auxiliary.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            observe_peer_completion.await.unwrap();
            observe_auxiliary_completion.await.unwrap();
        })
        .await
        .expect("detached producers return after cancellation");
        assert!(peer_completion.is_finished());
        assert!(auxiliary_completion.is_finished());
        assert!(progress["r0p0"].snapshot().task_returned);
        let late = log.take_records();
        assert_eq!(
            late.faults.len(),
            2,
            "only derivative cancellation notices arrive late"
        );
        assert!(late.join_failures.is_empty());
        assert_eq!(
            artifacts::read_records(output.path())
                .unwrap()
                .join_failures,
            records.join_failures
        );
        let order = order.lock().unwrap();
        let capture = order
            .iter()
            .position(|event| *event == "artifacts_captured")
            .unwrap();
        for event in ["peer_returned", "auxiliary_returned"] {
            assert!(
                order
                    .iter()
                    .position(|observed| *observed == event)
                    .unwrap()
                    > capture,
                "{order:?}"
            );
        }
        let status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(output.path().join("preparation.json")).unwrap())
                .unwrap();
        assert_eq!(status["status"], "cancelled");
        assert_eq!(status["workload_started"], false);
        assert_eq!(status["capture_contract"], "partial_at_owner_exit");
        assert_eq!(status["producer_quiescence"], "not_guaranteed");
    }

    #[tokio::test]
    /// Keep exact returned join errors and failed peers through verdict and replay.
    async fn preparation_refusals_keep_exact_failures_and_replay() {
        let output = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.rooms = 2;
        config.players_per_room = 2;
        config.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        config.output_dir = output.path().to_path_buf();
        config.warmup = Duration::ZERO;
        config.duration = Duration::from_millis(1);
        config.drain_grace = Duration::ZERO;
        config.generator_lag_bound = Duration::from_millis(1);
        config.sample_interval = Duration::from_millis(1);
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
                websocket.next().await.unwrap().unwrap();
                websocket
                    .send(Message::Text(
                        serde_json::to_string(&ServerMessage::AuthenticationError {
                            error: "initial refusal marker".into(),
                            error_code: signal_fish_server::protocol::ErrorCode::InvalidAppId,
                        })
                        .unwrap()
                        .into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let outcome = tokio::time::timeout(Duration::from_secs(5), run(config))
            .await
            .unwrap()
            .unwrap();
        assert!(!outcome.summary.valid);
        let records = artifacts::read_records(output.path()).unwrap();
        assert_eq!(records.join_failures.len(), 4);
        for name in ["r0p0", "r0p1", "r1p0", "r1p1"] {
            assert!(records.join_failures.contains(&format!(
                "{name}: v3 authentication refused: initial refusal marker"
            )));
        }
        assert_eq!(
            serde_json::to_value(artifacts::replay(output.path()).unwrap()).unwrap(),
            serde_json::to_value(&outcome.summary).unwrap()
        );
        let progress: serde_json::Value = serde_json::from_slice(
            &std::fs::read(output.path().join("peer-progress.json")).unwrap(),
        )
        .unwrap();
        for row in progress.as_object().unwrap().values() {
            assert_eq!(row["stage"], "authentication_reply");
            assert_eq!(row["clock"], "preparation");
            assert_eq!(row["task_returned"], true);
        }
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    /// A pending protocol write expires exactly at its deadline on every platform.
    async fn preparation_write_deadline_stops_a_pending_sink() {
        let message = ClientMessage::GameData {
            data: json!({"held": true}),
            class: None,
            key: None,
        };
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&entered);
        let mut sink = Box::pin(futures_util::sink::unfold(
            (),
            move |(), _frame: Message| {
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<Result<(), std::convert::Infallible>>()
            },
        ));
        let mut write = Box::pin(send_client(&mut sink, &message));
        assert!(futures_util::poll!(write.as_mut()).is_pending());
        assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
        tokio::time::advance(STEP_TIMEOUT - Duration::from_millis(1)).await;
        assert!(futures_util::poll!(write.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            matches!(futures_util::poll!(write.as_mut()), std::task::Poll::Ready(Err(detail))
            if detail == format!("handshake write timed out after {STEP_TIMEOUT:?}"))
        );
        drop(write);

        let mut ready = futures_util::sink::drain::<Message>();
        assert!(send_client(&mut ready, &message).await.is_ok());
        let mut refused = Box::pin(futures_util::sink::unfold((), |(), _frame: Message| {
            std::future::ready(Err::<(), _>("write refused"))
        }));
        assert_eq!(
            send_client(&mut refused, &message).await.unwrap_err(),
            "send: write refused"
        );
    }

    #[tokio::test(start_paused = true)]
    /// #1352: cancellation retains the exact in-flight send and prior completion.
    async fn interrupted_gameplay_write_retains_sequence_incarnation_and_stage() {
        let progress = PeerProgress::new();
        let epoch = Instant::now();
        progress.start(epoch);
        progress.send_completed(14, 2);
        tokio::time::advance(Duration::from_millis(10)).await;
        let mut sink = Box::pin(futures_util::sink::unfold((), |(), _frame: Message| {
            std::future::pending::<Result<(), std::convert::Infallible>>()
        }));
        let mut write = Box::pin(send_gameplay_frame(
            &mut sink,
            Message::Text("held".into()),
            Some(&progress),
            15,
            3,
            5_000,
            micros(epoch.elapsed()),
        ));
        assert!(futures_util::poll!(&mut write).is_pending());
        tokio::time::advance(Duration::from_secs(20)).await;
        let before = serde_json::to_value(progress.snapshot()).unwrap();
        assert_eq!(before["send"]["stage"], "socket_write");
        assert_eq!(before["send"]["seq"], 15);
        assert_eq!(before["send"]["incarnation"], 3);
        assert_eq!(before["send"]["intended_us"], 5_000);
        assert_eq!(before["send"]["stage_started_us"], 10_000);
        assert_eq!(
            before["last_completed_send"],
            json!({"seq": 14, "incarnation": 2, "at_us": 0})
        );
        drop(write);
        assert_eq!(serde_json::to_value(progress.snapshot()).unwrap(), before);
        let mut ready = futures_util::sink::drain::<Message>();
        send_gameplay_frame(
            &mut ready,
            Message::Text("next".into()),
            Some(&progress),
            16,
            4,
            10_000,
            micros(epoch.elapsed()),
        )
        .await
        .unwrap();
        progress.send_completed(16, 4);
        let completed = serde_json::to_value(progress.snapshot()).unwrap();
        assert!(completed["send"].is_null());
        assert_eq!(
            completed["last_completed_send"],
            json!({"seq": 16, "incarnation": 4, "at_us": 20_010_000})
        );
    }

    #[test]
    fn join_tails_move_names_and_keep_exact_sorted_baselines() {
        let players: Vec<_> = ["z-未知", "a", "z-未知"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| signal_fish_server::protocol::PlayerInfo {
                id: PlayerId::from_u128(index as u128 + 1),
                name: name.to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: None,
                connection_info: None,
                epoch: Some(1),
                seq: (index != 1).then_some(u64::MAX - index as u64),
                sender_index: None,
                region_id: String::new(),
                game_data_codecs: None,
                game_data_format: None,
            })
            .collect();
        let expected: BTreeMap<_, _> = players
            .iter()
            .map(|player| {
                (
                    player.name.clone(),
                    (player.id.to_string(), player.seq.unwrap_or(0)),
                )
            })
            .collect();
        assert!(collect_join_tails(players.clone(), false).is_empty());
        let first_name = players[0].name.as_ptr();
        let tails = collect_join_tails(players, true);
        assert_eq!(
            serde_json::to_value(&tails).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(
            (&tails).into_iter().next_back().unwrap().0.as_ptr(),
            first_name,
            "rejoin baselines must move the decoded member name without copying it"
        );
        assert!(collect_join_tails(Vec::new(), false).is_empty());
    }

    /// #1352: record active polls and pending returns without extending peer deadlines.
    #[tokio::test(start_paused = true)]
    async fn peer_poll_evidence_distinguishes_active_pending_and_returned() {
        let progress = PeerProgress::new();
        let mut calls = 0;
        let future = std::future::poll_fn(|_| {
            calls += 1;
            let snapshot = serde_json::to_value(progress.snapshot()).unwrap();
            assert_eq!(snapshot["polls"]["started"], calls);
            assert_eq!(snapshot["polls"]["completed"], calls - 1);
            if calls == 1 {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(7)
            }
        });
        let mut observed = Box::pin(progress.observe(future));
        assert!(futures_util::poll!(&mut observed).is_pending());
        tokio::time::advance(Duration::from_millis(125)).await;
        let waiting = serde_json::to_value(progress.snapshot()).unwrap();
        assert_eq!(waiting["polls"]["started"], 1);
        assert_eq!(waiting["polls"]["completed"], 1);
        assert_eq!(waiting["polls"]["pending_returns"], 1);
        assert_eq!(waiting["polls"]["last_finished_preparation_us"], 0);
        assert_eq!(observed.await, 7);
        let finished = serde_json::to_value(progress.snapshot()).unwrap();
        assert_eq!(finished["polls"]["started"], 2);
        assert_eq!(finished["polls"]["completed"], 2);
        assert_eq!(finished["polls"]["pending_returns"], 1);
        assert_eq!(finished["polls"]["last_started_preparation_us"], 125_000);
        assert_eq!(finished["polls"]["last_finished_preparation_us"], 125_000);
    }

    /// #1352/#636: each dial path must disable Nagle on the actual gameplay socket.
    #[tokio::test]
    async fn runner_sockets_disable_nagle_before_gameplay() {
        for clamped in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/", listener.local_addr().unwrap());
            let accepting = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_async(stream).await.unwrap()
            });
            let recv_buffer_bytes = clamped.then_some(SLOW_READER_RECV_BUFFER_BYTES);
            let mut stream = dial(&Dialer::plain(url), None, recv_buffer_bytes, None)
                .await
                .unwrap();
            let mut peer = accepting.await.unwrap();
            let tokio_tungstenite::MaybeTlsStream::Plain(socket) = stream.get_ref() else {
                panic!("the local fixture uses plain TCP");
            };
            assert!(
                socket.nodelay().unwrap(),
                "clamped={clamped}: the runner must not add Nagle delays"
            );
            assert_eq!(stream.get_config().read_buffer_size, 16 * 1024);
            let frame = Message::Binary(vec![0x37; 64 * 1024].into());
            let (sent, received) = tokio::join!(peer.send(frame.clone()), stream.next());
            sent.unwrap();
            assert_eq!(received.unwrap().unwrap(), frame);
        }
    }

    /// #2015: peers take their source addresses in round-robin order (no dial).
    #[test]
    fn dialer_assigns_source_addresses_in_round_robin_order() {
        let sources: Vec<std::net::IpAddr> =
            vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()];
        let dialer = Dialer {
            sources: Arc::from(sources.clone()),
            ..Dialer::plain("")
        };
        // Peer index = room * players_per_room + player.
        assert_eq!(dialer.source_for(0, 0, 4), sources.first().copied());
        assert_eq!(dialer.source_for(0, 1, 4), sources.get(1).copied());
        assert_eq!(dialer.source_for(1, 0, 4), sources.first().copied());
        assert_eq!(dialer.source_for(1, 3, 4), sources.get(1).copied());
        let unbound = Dialer {
            sources: Arc::from(Vec::new()),
            ..dialer.clone()
        };
        assert_eq!(unbound.source_for(5, 1, 4), None);
    }

    /// #2015: a peer binds its source address before it connects, so several
    /// addresses multiply the ephemeral-port range. macOS gives the loopback
    /// interface only `127.0.0.1` (#2143), so it has no second address to bind.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn dial_binds_the_requested_source_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dialer = Dialer::plain(format!("ws://{}/", listener.local_addr().unwrap()));
        for source in ["127.0.0.2", "127.0.0.3"] {
            let source: std::net::IpAddr = source.parse().unwrap();
            let accepting = async {
                let (stream, peer) = listener.accept().await.map_err(|error| error.to_string())?;
                let socket = tokio_tungstenite::accept_async(stream)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok((socket, peer))
            };
            // A failed dial must end the test: no connection arrives to accept.
            let (_dialed, (_socket, peer)) =
                tokio::try_join!(dial(&dialer, Some(source), None, None), accepting).unwrap();
            assert_eq!(peer.ip(), source);
        }
    }

    /// #2143: a source address that the host does not have fails the dial at
    /// once, on every host.
    #[tokio::test]
    async fn dial_reports_an_unavailable_source_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dialer = Dialer::plain(format!("ws://{}/", listener.local_addr().unwrap()));
        // TEST-NET-1 (RFC 5737) is never a host address.
        let source: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let bind_error = std::net::TcpListener::bind((source, 0)).unwrap_err();
        let failure = dial(&dialer, Some(source), None, None).await.unwrap_err();
        // A dial that did not bind would time out in the upgrade instead.
        assert!(
            failure.ends_with(&format!("IO error: {bind_error}")),
            "{failure}"
        );
    }

    #[tokio::test(start_paused = true)]
    /// Preparation time never becomes workload send time.
    async fn preparation_and_workload_clocks_remain_distinct() {
        let progress = PeerProgress::new();
        tokio::time::advance(Duration::from_secs(10)).await;
        progress.connection_stage("join_snapshot");
        assert_eq!(progress.snapshot().stage_started_us, 10_000_000);
        tokio::time::advance(Duration::from_secs(2)).await;
        progress.connection_stage("prepared");
        progress.start(Instant::now());
        let started = progress.snapshot();
        assert_eq!(started.stage, "active");
        assert_eq!(started.clock, "workload");
        assert_eq!(started.stage_started_us, 0);
        assert_eq!(started.last_completed_stage, Some("prepared"));
        assert_eq!(started.last_completed_clock, Some("preparation"));
        assert_eq!(started.last_completed_us, Some(12_000_000));
        tokio::time::advance(Duration::from_secs(1)).await;
        progress.enter("offline", 1);
        let offline = progress.snapshot();
        assert_eq!(offline.last_completed_clock, Some("workload"));
        assert_eq!(offline.last_completed_us, Some(1_000_000));
    }

    /// #1352: distinguish a TCP wait from an upgrade wait within the original shared deadline.
    #[tokio::test(start_paused = true)]
    async fn connection_progress_separates_socket_and_upgrade_with_one_deadline() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("ws://{address}");
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        progress.enter("reconnecting", 3);
        let started = Instant::now();
        let failure = connect_with_socket(
            &url,
            url.as_str().into_client_request().unwrap(),
            std::future::pending(),
            None,
            Some(&progress),
        )
        .await
        .unwrap_err();
        assert!(failure.contains("timed out"));
        assert_eq!(started.elapsed(), STEP_TIMEOUT);
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.stage, "socket_connect");
        assert_eq!(snapshot.last_completed_stage, Some("reconnecting"));
        assert_eq!(snapshot.incarnation, 3);

        let (socket, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        let socket = socket.unwrap();
        let (_server_socket, _) = accepted.unwrap();
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        progress.enter("reconnecting", 4);
        let started = Instant::now();
        let delayed_socket = async {
            tokio::time::sleep(STEP_TIMEOUT - Duration::from_secs(1)).await;
            Ok(socket)
        };
        let failure = connect_with_socket(
            &url,
            url.as_str().into_client_request().unwrap(),
            delayed_socket,
            None,
            Some(&progress),
        )
        .await
        .unwrap_err();
        assert!(failure.contains("timed out"));
        assert_eq!(
            started.elapsed(),
            STEP_TIMEOUT,
            "the upgrade must not receive a second timeout window"
        );
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.stage, "websocket_upgrade");
        assert_eq!(snapshot.last_completed_stage, Some("socket_connect"));
        assert_eq!(snapshot.incarnation, 4);
        assert_eq!(
            snapshot.stage_started_us,
            micros(STEP_TIMEOUT - Duration::from_secs(1))
        );
    }

    #[tokio::test]
    /// Hold each handshake boundary and preserve its pending stage after cancellation.
    async fn peer_lifecycle_retains_the_exact_pending_stage_after_cancellation() {
        for (encoding, upgrade, expected, completed, designated) in [
            (
                Encoding::V2Json,
                false,
                "websocket_upgrade",
                "socket_connect",
            ),
            (
                Encoding::V3Json,
                true,
                "authentication_reply",
                "authentication_write",
            ),
            (Encoding::V2Json, true, "join_snapshot", "join_write"),
        ]
        .into_iter()
        .flat_map(|(encoding, upgrade, expected, completed)| {
            [false, true]
                .map(move |designated| (encoding, upgrade, expected, completed, designated))
        }) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let progress = PeerProgress::new();
            progress.start(Instant::now());
            progress.enter("reconnecting", 3);
            let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                if upgrade {
                    let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    let frame = websocket.next().await.unwrap().unwrap();
                    let Message::Text(frame) = frame else {
                        panic!("expected handshake text")
                    };
                    let message: ClientMessage = serde_json::from_str(&frame).unwrap();
                    match encoding {
                        Encoding::V3Json | Encoding::V3MessagePack | Encoding::V3Compact => {
                            assert!(matches!(message, ClientMessage::Authenticate { .. }))
                        }
                        Encoding::V2Json => {
                            assert!(matches!(message, ClientMessage::JoinRoom { .. }))
                        }
                    }
                    observed_tx.send(()).unwrap();
                    std::future::pending::<()>().await;
                    drop(websocket);
                } else {
                    observed_tx.send(()).unwrap();
                    std::future::pending::<()>().await;
                    drop(socket);
                }
            });
            let task_progress = progress.clone();
            let peer = tokio::spawn(async move {
                let plan = crate::unit_context().plans.remove(0);
                let _joined = connect_and_join(
                    &Dialer::plain(url.clone()),
                    encoding,
                    "STAGE1".into(),
                    4,
                    &plan,
                    designated,
                    None,
                    Some(&task_progress),
                    true,
                    None,
                )
                .await
                .expect("the held handshake must not finish");
                task_progress.returned();
            });
            tokio::time::timeout(Duration::from_secs(5), observed_rx)
                .await
                .unwrap()
                .unwrap();
            let before = progress.snapshot();
            assert_eq!(before.stage, expected);
            assert_eq!(before.last_completed_stage, Some(completed));
            assert_eq!(before.incarnation, 3);
            assert!(!before.task_returned);
            assert!(before
                .last_completed_us
                .is_some_and(|at| at == before.stage_started_us));
            let mut interrupted = None;
            assert!(!await_peers_or_stop(
                vec![peer],
                Instant::now(),
                std::future::pending(),
                || {
                    interrupted = Some(progress.snapshot());
                }
            )
            .await
            .unwrap());
            let interrupted = interrupted.expect("deadline must capture the interrupted stage");
            assert_eq!(interrupted.stage, expected);
            assert_eq!(interrupted.last_completed_stage, Some(completed));
            assert!(!interrupted.task_returned);
            let after = progress.snapshot();
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            abort_and_join(vec![server]).await.unwrap();
        }
    }

    /// Accept one TCP connection and stall before the WebSocket upgrade.
    async fn stalled_upgrade_fixture() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(socket);
        });
        (format!("ws://{address}"), server)
    }

    /// #1352: a stalled rejoin reports the pending stage at its own deadline
    /// instead of letting the peer task outlive the run's hard backstop.
    #[tokio::test(start_paused = true)]
    async fn reconnect_deadline_reports_the_pending_upgrade_stage() {
        let (url, server) = stalled_upgrade_fixture().await;
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        progress.enter("reconnecting", 2);
        let plan = crate::unit_context().plans.remove(0);
        let deadline = Instant::now() + Duration::from_millis(250);
        let dialer = Dialer::plain(url.clone());
        let reconnect = reconnect_and_join(
            deadline,
            &dialer,
            Encoding::V2Json,
            "STAGE1".into(),
            4,
            &plan,
            None,
            Some(&progress),
            None,
        );
        tokio::pin!(reconnect);
        assert!(
            poll_until_stage(reconnect.as_mut(), &progress, "websocket_upgrade")
                .await
                .is_none(),
            "the stalled upgrade must not complete"
        );
        let started = Instant::now();
        tokio::time::advance(Duration::from_millis(250)).await;
        let failure = reconnect.await.unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_millis(250));
        assert!(failure.contains("websocket_upgrade"), "{failure}");
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.stage, "websocket_upgrade");
        assert_eq!(snapshot.last_completed_stage, Some("socket_connect"));
        assert_eq!(snapshot.incarnation, 2);
        abort_and_join(vec![server]).await.unwrap();
    }

    /// #1352: a slow but successful rejoin that outlives the old five-second
    /// drain margin is admitted by the hard peer deadline.
    #[tokio::test(start_paused = true)]
    async fn slow_successful_rejoin_outlives_the_old_drain_margin() {
        use signal_fish_server::protocol::{LobbyState, RoomJoinedPayload};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(tokio::sync::Notify::new());
        let server_accepted = std::sync::Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let delay = tokio::time::sleep(Duration::from_secs(6));
                server_accepted.notify_one();
                tokio::spawn(async move {
                    delay.await;
                    let Ok(mut socket) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    let Some(Ok(Message::Text(request))) = socket.next().await else {
                        return;
                    };
                    let Ok(ClientMessage::JoinRoom {
                        room_code: Some(room_code),
                        ..
                    }) = serde_json::from_str(&request)
                    else {
                        return;
                    };
                    let joined = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                        room_id: PlayerId::new_v4(),
                        room_code,
                        player_id: PlayerId::new_v4(),
                        game_name: GAME_NAME.to_string(),
                        max_players: 2,
                        supports_authority: false,
                        current_players: Vec::new(),
                        is_authority: false,
                        lobby_state: LobbyState::Lobby,
                        ready_players: Vec::new(),
                        relay_type: "WebSocket".to_string(),
                        current_spectators: Vec::new(),
                        ice_servers: Vec::new(),
                        reconnection_token: None,
                    }));
                    // Reply late from an OS thread. The paused clock does not
                    // see this wait, so a clock that is free to advance jumps
                    // to the step timeout (#2143: macOS loopback did this).
                    let (send_reply, reply) = tokio::sync::oneshot::channel();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(20));
                        let _ = send_reply.send(());
                    });
                    let _ = reply.await;
                    let _ = socket
                        .send(Message::Text(
                            serde_json::to_string(&joined).unwrap().into(),
                        ))
                        .await;
                    while let Some(Ok(_)) = socket.next().await {}
                });
            }
        });
        let url = format!("ws://{address}");
        let plan = crate::unit_context().plans.remove(0);
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        progress.enter("reconnecting", 2);
        let old_deadline = Instant::now() + HARD_DEADLINE_MARGIN;
        let dialer = Dialer::plain(url.clone());
        let reconnect = reconnect_and_join(
            old_deadline,
            &dialer,
            Encoding::V2Json,
            "STAGE1".into(),
            4,
            &plan,
            None,
            Some(&progress),
            None,
        );
        tokio::pin!(reconnect);
        assert!(
            poll_until_stage(reconnect.as_mut(), &progress, "websocket_upgrade")
                .await
                .is_none(),
            "the stalled upgrade must not complete"
        );
        poll_without_clock_advance(accepted.notified()).await;
        tokio::time::advance(HARD_DEADLINE_MARGIN).await;
        let failure = reconnect.await.unwrap_err();
        assert!(failure.contains("websocket_upgrade"), "{failure}");
        let started = Instant::now();
        let dialer = Dialer::plain(url.clone());
        let reconnect = reconnect_and_join(
            Instant::now() + Duration::from_micros(peer_deadline_us(0, 0, reconnect_budget_us(1))),
            &dialer,
            Encoding::V2Json,
            "STAGE1".into(),
            4,
            &plan,
            None,
            Some(&progress),
            None,
        );
        tokio::pin!(reconnect);
        assert!(
            poll_until_stage(reconnect.as_mut(), &progress, "websocket_upgrade")
                .await
                .is_none(),
            "the delayed upgrade must still be pending"
        );
        poll_without_clock_advance(accepted.notified()).await;
        let slow_upgrade = Duration::from_secs(6);
        assert!(slow_upgrade > HARD_DEADLINE_MARGIN);
        tokio::time::advance(slow_upgrade).await;
        let (_sink, _rx, _player, _tails, _senders) = poll_without_clock_advance(reconnect)
            .await
            .expect("the hard deadline admits the full reconnect sequence");
        assert_eq!(started.elapsed(), slow_upgrade);
        abort_and_join(vec![server]).await.unwrap();
    }

    /// #1352: the hard peer deadline admits the full reconnect sequence before
    /// its own backstop fires.
    #[tokio::test(start_paused = true)]
    async fn hard_peer_deadline_admits_the_full_reconnect_sequence() {
        assert_eq!(reconnect_budget_us(0), 0);
        assert_eq!(
            reconnect_budget_us(2),
            2 * micros(RECONNECT_STEP_BUDGET),
            "every scheduled reconnect needs its own bounded sequence"
        );
        assert_eq!(
            peer_deadline_us(4_169_299, 0, reconnect_budget_us(1)),
            4_169_299 + reconnect_budget_us(1) + micros(HARD_DEADLINE_MARGIN),
            "the drain deadline alone must not abort a live reconnect sequence"
        );
        let (url, server) = stalled_upgrade_fixture().await;
        let plan = crate::unit_context().plans.remove(0);
        let deadline =
            Instant::now() + Duration::from_micros(peer_deadline_us(0, 0, reconnect_budget_us(1)));
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        progress.enter("reconnecting", 2);
        let dialer = Dialer::plain(url.clone());
        let reconnect = reconnect_and_join(
            deadline,
            &dialer,
            Encoding::V2Json,
            "STAGE1".into(),
            4,
            &plan,
            None,
            Some(&progress),
            None,
        );
        tokio::pin!(reconnect);
        assert!(
            poll_until_stage(reconnect.as_mut(), &progress, "websocket_upgrade")
                .await
                .is_none(),
            "the stalled upgrade must still be pending"
        );
        let started = Instant::now();
        tokio::time::advance(STEP_TIMEOUT).await;
        let failure = reconnect.await.unwrap_err();
        assert_eq!(
            started.elapsed(),
            STEP_TIMEOUT,
            "the outer hard deadline must not cut the inner step short"
        );
        assert!(failure.contains("timed out after 30s"), "{failure}");
        abort_and_join(vec![server]).await.unwrap();
    }

    #[tokio::test]
    /// Exercise repeated incarnations while retaining one fixed-size progress snapshot.
    async fn peer_lifecycle_storage_stays_constant_across_repeated_churn() {
        let progress = PeerProgress::new();
        progress.start(Instant::now());
        for incarnation in 2..=10_000 {
            progress.enter("offline", incarnation - 1);
            progress.enter("reconnecting", incarnation);
            progress.connection_stage("socket_connect");
            progress.connection_stage("websocket_upgrade");
            progress.connection_stage("join_write");
            progress.connection_stage("join_snapshot");
            progress.enter("active", incarnation);
            progress.send_stage("scheduled_wait", u64::from(incarnation), incarnation, 0);
            progress.send_stage("socket_write", u64::from(incarnation), incarnation, 0);
            progress.send_completed(u64::from(incarnation), incarnation);
        }
        progress.send_stage("socket_write", u64::MAX, 10_000, u64::MAX);
        progress.returned();
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.stage, "active");
        assert_eq!(snapshot.last_completed_stage, Some("join_snapshot"));
        assert_eq!(snapshot.incarnation, 10_000);
        assert!(snapshot.task_returned);
        assert_eq!(snapshot.last_completed_send.as_ref().unwrap().seq, 10_000);
        assert_eq!(snapshot.send.as_ref().unwrap().seq, u64::MAX);
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < 700);
    }

    /// Record-budget interruption observes live peers before joining them.
    #[tokio::test]
    async fn record_budget_stop_cancels_and_joins_peers_before_the_deadline() {
        let context = crate::unit_context_with_class(DeliveryClass::Reliable);
        let log = Arc::new(EventLog::for_plans(&context.plans, false).unwrap());
        let (sender, mut receiver) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let _keep_until_cancelled = sender;
            std::future::pending::<()>().await;
        });
        let stop = log.wait_record_budget_exhausted();
        for index in 0..10_000 {
            log.push_unsupported_notice(UnsupportedNoticeEvent {
                recipient: "r0p1".into(),
                at_us: index,
            });
        }
        assert!(log.record_budget_exhausted());
        let completed = tokio::time::timeout(
            Duration::from_secs(1),
            await_peers_or_stop(
                vec![peer],
                Instant::now() + Duration::from_secs(60),
                stop,
                || match receiver.try_recv() {
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                    result => panic!("peer must still own its sender during capture: {result:?}"),
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!completed);
        assert!(receiver.await.is_err(), "the peer was cancelled and joined");
        assert!(log
            .take_records()
            .faults
            .iter()
            .any(|reason| matches!(reason, InvalidReason::GeneratorRecordBudgetExceeded { .. })));
    }

    #[tokio::test]
    async fn sampler_timing_separates_late_wake_headers_body_and_resource_reads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/metrics/prom", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 44\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            stream
                .write_all(b"signal_fish_websocket_queue_depth 7         ")
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let epoch = Instant::now();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let sample = collect_interval_sample(
            &client,
            epoch,
            epoch,
            &endpoint,
            Some(std::process::id()),
            None,
        )
        .await;
        server.await.unwrap();
        assert!(sample.scrape_error.is_none(), "{:?}", sample.scrape_error);
        assert_eq!(sample.counters["signal_fish_websocket_queue_depth"], 7);
        #[cfg(target_os = "linux")]
        assert!(!sample
            .generator_scheduling
            .as_ref()
            .unwrap()
            .threads
            .is_empty());
        #[cfg(target_os = "linux")]
        if let Some(current) = diagnostics::cgroup_cpu_stats(std::process::id()) {
            for observed in [&sample.server_cgroup_cpu, &sample.generator_cgroup_cpu] {
                let observed = observed.as_ref().expect("readable CPU group is sampled");
                assert_eq!(observed.path, current.path);
                assert!(observed.usage_usec <= current.usage_usec);
            }
        }
        let timing = sample
            .timing
            .as_ref()
            .expect("new samples carry boundaries");
        let headers = timing.headers_received_us.expect("headers reached");
        let body = timing.body_received_us.expect("body reached");
        assert_eq!(timing.scheduled_us, 0);
        assert!(timing.wake_us >= 10_000, "late wake stays distinct");
        assert!(headers >= timing.wake_us + 20_000, "header wait captured");
        assert!(
            body >= timing.wake_us + 50_000,
            "both server waits captured"
        );
        assert!(body >= headers, "observation boundaries are monotonic");
        assert!(timing.scrape_finished_us >= body);
        assert!(sample.t_us >= timing.scrape_finished_us);
        assert!(timing.resources_finished_us >= sample.t_us);
        let evidence = interval_evidence(&sample);
        assert_eq!(evidence["timing"], serde_json::to_value(timing).unwrap());
        assert_eq!(
            evidence["server_cgroup_cpu"],
            serde_json::to_value(&sample.server_cgroup_cpu).unwrap()
        );
        assert_eq!(
            evidence["generator_cgroup_cpu"],
            serde_json::to_value(&sample.generator_cgroup_cpu).unwrap()
        );
        assert_eq!(
            evidence["generator_scheduling"],
            serde_json::to_value(&sample.generator_scheduling).unwrap()
        );
        let output = tempfile::tempdir().unwrap();
        artifacts::write_intervals(output.path(), &[sample]).unwrap();
        let reloaded = artifacts::read_intervals(output.path()).unwrap();
        assert_eq!(interval_evidence(&reloaded[0]), evidence);
    }

    #[tokio::test]
    async fn sampler_timing_retains_reached_phases_on_http_and_body_failures() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (response, expected_headers, expected_body) in [
            (
                "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                true,
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nshort",
                true,
                false,
            ),
            ("invalid HTTP response\r\n\r\n", false, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/metrics/prom", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let epoch = Instant::now();
            let sample = collect_interval_sample(
                &reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
                epoch,
                epoch,
                &endpoint,
                None,
                None,
            )
            .await;
            server.await.unwrap();
            assert!(sample.scrape_error.is_some(), "{response}");
            assert!(sample.counters.is_null());
            #[cfg(target_os = "linux")]
            assert!(
                sample.generator_scheduling.is_some(),
                "HTTP failures retain thread evidence"
            );
            let timing = sample.timing.as_ref().unwrap();
            assert_eq!(
                timing.headers_received_us.is_some(),
                expected_headers,
                "{response}"
            );
            assert_eq!(
                timing.body_received_us.is_some(),
                expected_body,
                "{response}"
            );
            assert!(timing.scrape_finished_us >= timing.wake_us);
            assert!(timing.resources_finished_us >= timing.scrape_finished_us);
        }
        let historical: IntervalSample =
            serde_json::from_value(json!({"t_us": 7, "counters": {}})).unwrap();
        assert!(historical.timing.is_none(), "old artifacts stay readable");
        assert!(serde_json::to_value(historical)
            .unwrap()
            .get("timing")
            .is_none());
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    // #775: byte accounting must not allocate another application-sized buffer.
    #[test]
    fn json_byte_count_matches_canonical_serialization_for_all_payload_shapes() {
        let mut documents = vec![
            serde_json::Value::Null,
            json!([true, false, 0, u64::MAX, i64::MIN, -12.25]),
            json!(""),
            json!("quotes\", slash\\, newline\n, 雪 😀"),
            json!({"escaped\"key": [null, false, 0, "\t\r漢字"]}),
            json!({"control": (0_u8..32).map(char::from).collect::<String>()}),
        ];
        for bytes in [96, 1_024, 16_384, 65_536, 524_288] {
            documents.push(
                ledger_application_data(PayloadShape::Padding, "r0p1", u64::MAX, bytes)
                    .expect("ledger"),
            );
        }
        for document in documents {
            assert_eq!(
                json_byte_count(&document).expect("count canonical bytes"),
                serde_json::to_vec(&document)
                    .expect("canonical bytes")
                    .len()
            );
        }
        // Keep serializer failures visible, including an invalid JSON map key.
        let invalid = BTreeMap::from([((1, 2), "tuple key")]);
        assert!(json_byte_count(&invalid).is_err());
    }

    #[test]
    fn outgoing_frame_bytes_match_canonical_body_and_protocol_serializers() {
        let mut documents = vec![
            serde_json::Value::Null,
            json!(true),
            json!(1234567890),
            json!(-12.25),
            json!("quotes\", slash\\, newline\n, 雪 😀"),
            json!({"escaped\"key": [null, false, 0, "\t\r漢字"]}),
        ];
        for bytes in [96, 1_024, 16_384, 65_536] {
            documents.push(
                ledger_application_data(PayloadShape::Padding, "r0p1", u64::MAX, bytes)
                    .expect("ledger body"),
            );
        }
        for data in documents {
            let reference_body = serde_json::to_vec(&data).expect("canonical body");
            for (class, key) in [
                (None, None),
                (Some(WireDeliveryClass::Reliable), None),
                (Some(WireDeliveryClass::Volatile), None),
                (Some(WireDeliveryClass::Latest), Some(0)),
                (Some(WireDeliveryClass::Latest), Some(9)),
                (Some(WireDeliveryClass::Latest), Some(10)),
                (Some(WireDeliveryClass::Latest), Some(u32::MAX)),
            ] {
                let reference_frame = serde_json::to_string(&ClientMessage::GameData {
                    class,
                    key,
                    data: data.clone(),
                })
                .expect("canonical frame");
                let (frame, bytes) =
                    encode_application_frame(data.clone(), class, key, false).expect("JSON frame");
                assert_eq!(frame, Message::Text(reference_frame.into()));
                assert_eq!(bytes, count_u64(reference_body.len()));
            }
            let (frame, bytes) =
                encode_application_frame(data, None, None, true).expect("opaque frame");
            assert_eq!(bytes, count_u64(reference_body.len()));
            assert_eq!(frame, Message::Binary(reference_body.into()));
        }
    }

    /// Both reused encoders must emit the canonical frame of a fresh ledger.
    fn assert_reused_ledgers_match(shape: PayloadShape, sender: &str, payload_bytes: u32) {
        let mut ledger = OutgoingLedger::new(sender, payload_bytes, shape).unwrap();
        let reliable = ReliableOutgoingLedger::new(sender, payload_bytes, shape).unwrap();
        for seq in [0, 9, 10, 99, 100, 43_201, u64::MAX, 0, u64::MAX] {
            let expected = ledger.encode(seq, None, None, false);
            assert_eq!(reliable.encode(seq), expected);
            for (class, key) in [
                (None, None),
                (Some(WireDeliveryClass::Reliable), None),
                (Some(WireDeliveryClass::Volatile), None),
                (Some(WireDeliveryClass::Latest), Some(0)),
                (Some(WireDeliveryClass::Latest), Some(u32::MAX)),
            ] {
                for opaque in [false, true] {
                    let data = ledger_application_data(shape, sender, seq, payload_bytes).unwrap();
                    let expected = encode_application_frame(data, class, key, opaque).unwrap();
                    let actual = ledger.encode(seq, class, key, opaque).unwrap();
                    assert_eq!(
                        actual, expected,
                        "{shape:?} {sender:?} {payload_bytes} {seq} {class:?} {key:?} {opaque}"
                    );
                }
            }
        }
    }

    /// #1925: a float-heavy payload is exactly `payload_bytes` long for every
    /// sequence, keeps sorted keys and shortest floats, and survives a parse
    /// and re-serialization (the server's relay path) byte for byte.
    #[test]
    fn float_heavy_payload_is_exact_canonical_and_mostly_floats() {
        for sender in ["r0p0", "r998p15"] {
            for payload_bytes in [128_u32, 256, 1024, 4096] {
                let entities = float_entities(sender, payload_bytes).expect("entities fit");
                // The block leaves room for a 20-digit sequence, so a small
                // payload holds few entities. From 256 B, floats fill most of it.
                let entity_bytes = serde_json::to_string(&entities).unwrap().len();
                assert!(
                    payload_bytes < 256 || entity_bytes * 2 > count_usize(payload_bytes),
                    "{sender} {payload_bytes}: entities take {entity_bytes} bytes"
                );
                for entity in entities.as_array().unwrap() {
                    let fields = entity.as_object().unwrap();
                    assert_eq!(fields.keys().collect::<Vec<_>>(), ["x", "y", "z"]);
                    assert!(fields.values().all(serde_json::Value::is_f64), "{entity}");
                }
                for seq in [0, 9, 10, 12_345, u64::MAX] {
                    let data = ledger_application_data(
                        PayloadShape::FloatHeavy,
                        sender,
                        seq,
                        payload_bytes,
                    )
                    .unwrap();
                    assert_eq!(data["entities"], entities, "one fixed block per sender");
                    let text = serde_json::to_string(&data).unwrap();
                    assert_eq!(text.len(), count_usize(payload_bytes), "{text}");
                    assert!(text.starts_with(r#"{"entities":[{"x":"#), "{text}");
                    assert!(text.ends_with(&format!(r#","seq":{seq}}}"#)), "{text}");
                    let reparsed: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(serde_json::to_string(&reparsed).unwrap(), text);
                }
            }
        }
        let error = ledger_application_data(PayloadShape::FloatHeavy, "r0p0", 0, 96).unwrap_err();
        assert!(error.contains("float-heavy minimum"), "{error}");
        // The size check agrees with the block at the exact minimum, and it
        // never builds the block, even for a u32::MAX manifest size.
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.payload_shape = PayloadShape::FloatHeavy;
        let (plans, _) = crate::schedule::build_run_shape(&config).expect("plans");
        let minimum = u32::try_from(float_heavy_minimum_bytes("r0p0").unwrap()).unwrap();
        assert!(validate_payload_size(
            &plans,
            minimum - 1,
            PayloadShape::FloatHeavy,
            Encoding::V3Json
        )
        .is_err());
        assert!(ledger_application_data(PayloadShape::FloatHeavy, "r0p0", 0, minimum - 1).is_err());
        assert!(
            validate_payload_size(&plans, minimum, PayloadShape::FloatHeavy, Encoding::V3Json)
                .is_ok()
        );
        for seq in [0, u64::MAX] {
            let data =
                ledger_application_data(PayloadShape::FloatHeavy, "r0p0", seq, minimum).unwrap();
            assert_eq!(data["entities"].as_array().map(Vec::len), Some(1));
        }
        assert!(validate_payload_size(
            &plans,
            u32::MAX,
            PayloadShape::FloatHeavy,
            Encoding::V3Json
        )
        .is_ok());
    }

    #[test]
    fn reused_ledger_matches_canonical_frames_at_sequence_and_payload_boundaries() {
        for (shape, payload_sizes) in [
            (PayloadShape::Padding, &[96, 1024, 1069, 16_384, 65_536][..]),
            (PayloadShape::FloatHeavy, &[256, 1024, 1069, 16_384][..]),
        ] {
            for sender in [
                "r0p0",
                "r998p15",
                "r\"鱼\\\n",
                r#"r"seq":0"#,
                r#"r"padding":"""#,
            ] {
                for &payload_bytes in payload_sizes {
                    assert_reused_ledgers_match(shape, sender, payload_bytes);
                }
            }
        }
        assert!(ReliableOutgoingLedger::new("r0p0", 96, PayloadShape::FloatHeavy).is_err());
        assert!(OutgoingLedger::new("r0p0", 96, PayloadShape::FloatHeavy).is_err());

        assert!(ReliableOutgoingLedger::new("r0p0", 0, PayloadShape::Padding).is_err());
        let reliable = ReliableOutgoingLedger::new("r0p0", 45, PayloadShape::Padding).unwrap();
        assert!(reliable.encode(10).is_err());
        assert!(reliable.encode(0).is_ok());

        assert!(OutgoingLedger::new("r0p0", 0, PayloadShape::Padding).is_err());
        let mut ledger = OutgoingLedger::new("r0p0", 45, PayloadShape::Padding).unwrap();
        assert!(ledger.encode(10, None, None, false).is_err());
        assert!(ledger.encode(0, None, None, false).is_ok());
    }

    #[test]
    fn reused_ledger_keeps_sender_keys_and_padding_allocations() {
        let mut ledger = OutgoingLedger::new("r0p0", 96, PayloadShape::Padding).unwrap();
        let pointers = |ledger: &OutgoingLedger| {
            let ClientMessage::GameData { data, .. } = &ledger.message else {
                unreachable!()
            };
            let mut pointers: Vec<_> = data
                .as_object()
                .unwrap()
                .keys()
                .map(|key| key.as_ptr())
                .collect();
            pointers.push(data["ledger_sender"].as_str().unwrap().as_ptr());
            pointers.push(data["padding"].as_str().unwrap().as_ptr());
            pointers
        };
        let original = pointers(&ledger);
        for seq in [0, 9, 10, 99, 100, u64::MAX, 0] {
            ledger.encode(seq, None, None, false).unwrap();
            assert_eq!(pointers(&ledger), original);
        }
    }

    #[test]
    fn reused_ledger_records_serialized_bytes_instead_of_the_requested_size() {
        let mut ledger = OutgoingLedger::new("r0p0", 96, PayloadShape::Padding).unwrap();
        let ClientMessage::GameData { data, .. } = &mut ledger.message else {
            unreachable!()
        };
        data["additional"] = json!("雪\\\"\n");
        for opaque in [false, true] {
            let (frame, application_bytes) = ledger
                .encode(10, Some(WireDeliveryClass::Latest), Some(u32::MAX), opaque)
                .unwrap();
            let body = match frame {
                Message::Text(text) => {
                    match serde_json::from_str::<ClientMessage>(&text).unwrap() {
                        ClientMessage::GameData { data, .. } => serde_json::to_vec(&data).unwrap(),
                        _ => unreachable!(),
                    }
                }
                Message::Binary(bytes) => bytes.to_vec(),
                _ => unreachable!(),
            };
            assert_eq!(application_bytes, count_u64(body.len()));
            assert!(
                application_bytes > 96,
                "extra serialized bytes must stay visible"
            );
        }
    }

    #[tokio::test]
    async fn outbound_sends_share_task_and_registry_names_at_source() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("mock address");
        let (client, mut server) = tokio::join!(
            tokio_tungstenite::connect_async(format!("ws://{address}")),
            async {
                let (socket, _) = listener.accept().await.expect("accept mock peer");
                tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("handshake")
            }
        );
        let (sink, reader) = client.expect("client handshake").0.split();
        let plan = crate::unit_context().plans.remove(0);
        let scheduled: Vec<_> = plan.sends.iter().map(|send| send.intended_us).collect();
        let registry = Arc::new(dashmap::DashMap::new());
        let log = Arc::new(EventLog::new());
        tokio::time::pause();
        let epoch = Instant::now();
        let (_start, receiver) = tokio::sync::watch::channel(Some(epoch));
        let (ready, readiness) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(peer_task(
            plan.name.clone(),
            plan,
            PeerFacts {
                dialer: Dialer::plain(format!("ws://{address}")),
                encoding: Encoding::V2Json,
                players_per_room: 4,
                payload_bytes: 96,
                payload_shape: PayloadShape::Padding,
                payload_frames: None,
                delivery_class: DeliveryClass::Reliable,
                latest_keys_per_sender: 1,
                generator_lag_bound_us: 1_000_000,
                pause_sends: None,
                stall_senders: None,
                experiment: ExperimentContext {
                    active: false,
                    opaque_sender: false,
                    message_pack: false,
                },
                game_data_format: None,
                progress: None,
                host_pause: HostPauseHandle::default(),
            },
            Vec::new(),
            receiver,
            ready,
            Arc::clone(&registry),
            (sink, reader, PlayerId::nil(), Default::default(), None),
            Arc::clone(&log),
            1_000_000,
            peer_deadline_us(1_000_000, 0, reconnect_budget_us(1)),
            None,
            false,
        ));
        poll_without_clock_advance(readiness)
            .await
            .expect("peer ready");
        for intended_us in &scheduled {
            tokio::time::advance(
                epoch + Duration::from_micros(intended_us + 2_000) - Instant::now(),
            )
            .await;
            assert!(matches!(
                poll_without_clock_advance(server.next())
                    .await
                    .expect("outbound frame")
                    .expect("frame"),
                Message::Text(_)
            ));
        }
        tokio::time::advance(epoch + Duration::from_millis(1_002) - Instant::now()).await;
        poll_without_clock_advance(peer)
            .await
            .expect("peer completes");
        let records = log.take_records();
        assert!(records.faults.is_empty(), "{:?}", records.faults);
        assert_eq!(records.sent.len(), scheduled.len());
        let identity = registry.get(&PlayerId::nil()).expect("registry identity");
        for event in &records.sent {
            assert_eq!(event.sender.as_ptr(), identity.0.as_ptr());
        }
    }

    #[test]
    fn borrowed_ledger_counts_canonical_bytes_and_defers_unusual_inputs() {
        let encode = |data, seq| {
            serde_json::to_string(&ServerMessage::GameData {
                from_player: PlayerId::nil(),
                data,
                seq,
                epoch: seq.map(|_| 1),
                class: None,
                key: None,
                sender_index: None,
            })
            .unwrap()
        };
        for (sender, padding) in [("r999p15", "xxxx"), ("日本語", "é/💡"), ("", "")] {
            for seq in [0, 9, 10, 99, 100, u64::MAX] {
                let data = json!({"ledger_sender": sender, "padding": padding, "seq": seq});
                let bytes = json_byte_count(&data).unwrap();
                for wire_seq in [None, Some(seq)] {
                    let text = encode(data.clone(), wire_seq);
                    let frame = borrow_ledger_frame(&text).expect("borrow unescaped ledger");
                    assert_eq!(frame.from_player, PlayerId::nil());
                    assert_eq!(frame.seq, wire_seq);
                    assert_eq!(frame.data.ledger_sender, sender);
                    assert_eq!(frame.data.seq, seq);
                    assert_eq!(frame.data.application_bytes(), count_u64(bytes));
                }
            }
        }
        let standard = encode(
            json!({"ledger_sender":"r0p0","padding":"x","seq":1}),
            Some(2),
        );
        for text in [
            standard.replace("\"padding\":\"x\"", "\"padding\":\"x\\n\""),
            standard.replace("\"padding\":\"x\"", "\"padding\":\"x\",\"extra\":0"),
            standard.replace("\"padding\":\"x\"", "\"padding\":\"x\",\"padding\":\"y\""),
            standard.replace("\"epoch\":1", "\"epoch\":-1"),
            standard.replace("\"type\":\"GameData\"", "\"type\":\"RoomLeft\""),
            encode(json!(["r0p0", "x", 1]), Some(2)),
            json!([
                "GameData",
                [PlayerId::nil(), ["r0p0", "x", 1], 2, 1, null, null]
            ])
            .to_string(),
        ] {
            assert!(borrow_ledger_frame(&text).is_none(), "{text}");
        }
    }

    #[tokio::test]
    async fn inbound_receipts_share_task_and_registry_names_at_source() {
        use signal_fish_server::protocol::PlayerId;
        let player = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let sender: ReceiptName = "r0p0".into();
        let registry: SenderRegistry =
            Arc::new(dashmap::DashMap::from_iter([(player, (sender.clone(), 1))]));
        let epoch = Instant::now();
        let log = Arc::new(EventLog::new());
        let mut expected_bytes = Vec::new();
        for seq in 0..3 {
            let mut data =
                ledger_application_data(PayloadShape::Padding, &sender, seq, 96).expect("ledger");
            if seq == 1 {
                data["extra"] = json!({"escaped\"key": [null, "雪\n\t\\"]});
            }
            let application_bytes = serde_json::to_vec(&data).expect("body bytes").len();
            let frame = serde_json::to_string(&ServerMessage::GameData {
                from_player: player,
                data,
                seq: Some(seq + 1),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
            })
            .expect("frame");
            // Wire whitespace changes frame bytes, but not canonical application bytes.
            let frame = format!(" {frame}\n");
            expected_bytes.push((application_bytes, frame.len()));
            assert!(
                handle_inbound(
                    &recipient,
                    Ok(Message::Text(frame.into())),
                    &registry,
                    epoch,
                    &log,
                    ExperimentContext {
                        active: false,
                        opaque_sender: false,
                        message_pack: false
                    }
                )
                .await
            );
        }
        let records = log.take_records();
        assert_eq!(records.receipts.len(), 3);
        assert!(records.faults.is_empty(), "{:?}", records.faults);
        for (receipt, (application_bytes, frame_bytes)) in
            records.receipts.iter().zip(expected_bytes)
        {
            assert_eq!(receipt.application_bytes, count_u64(application_bytes));
            assert_eq!(receipt.encoded_frame_body_bytes, count_u64(frame_bytes));
            assert_eq!(
                receipt.recipient.as_ptr(),
                recipient.as_ptr(),
                "recipient must share task storage"
            );
            assert_eq!(
                receipt.sender.as_ptr(),
                registry.get(&player).unwrap().0.as_ptr(),
                "sender must share registry storage"
            );
        }
    }

    #[tokio::test]
    async fn typed_registry_preserves_receipt_and_gap_incarnations() {
        use signal_fish_server::protocol::{DeliveryGap, DeliveryGapReason, DeliveryReportPayload};
        let players = [PlayerId::nil(), PlayerId::from_u128(u128::MAX)];
        let sender: ReceiptName = "r0p0".into();
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([
            (players[0], (sender.clone(), 1)),
            (players[1], (sender.clone(), 2)),
        ]));
        let epoch = Instant::now();
        let log = Arc::new(EventLog::new());
        for player in players {
            for message in [
                ServerMessage::GameData {
                    from_player: player,
                    data: ledger_application_data(PayloadShape::Padding, &sender, 0, 96)
                        .expect("ledger"),
                    seq: Some(1),
                    epoch: Some(1),
                    class: None,
                    key: None,
                    sender_index: None,
                },
                ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    gaps: vec![DeliveryGap {
                        from_player: player,
                        epoch: 1,
                        from_seq: 2,
                        to_seq: 3,
                        reason: DeliveryGapReason::VolatileDropped,
                    }],
                    ..Default::default()
                })),
            ] {
                let frame = serde_json::to_string(&message).expect("frame");
                assert!(
                    handle_inbound(
                        &recipient,
                        Ok(Message::Text(frame.into())),
                        &registry,
                        epoch,
                        &log,
                        ExperimentContext {
                            active: false,
                            opaque_sender: false,
                            message_pack: false
                        },
                    )
                    .await
                );
            }
        }
        let records = log.take_records();
        assert!(records.faults.is_empty(), "{:?}", records.faults);
        assert_eq!(records.receipts.len(), 2);
        assert_eq!(records.gaps.len(), 2);
        for (index, (receipt, gap)) in records.receipts.iter().zip(&records.gaps).enumerate() {
            let incarnation = u32::try_from(index + 1).expect("incarnation");
            assert_eq!(receipt.epoch, incarnation);
            assert_eq!(gap.epoch, incarnation);
            assert_eq!(receipt.sender, sender);
            assert_eq!(gap.sender, sender);
            assert_eq!(receipt.recipient, recipient);
            assert_eq!(gap.recipient, recipient);
            assert_eq!(receipt.server_seq, 1);
            assert_eq!((gap.from_seq, gap.to_seq), (2, 3));
        }
    }

    #[test]
    fn reporting_send_lag_freezes_receipt_prefix_without_changing_warning_fields() {
        let log = EventLog::with_receipt_timings(true);
        let send = ScheduledSend {
            seq: 17,
            intended_us: 100_000,
            phase: crate::schedule::Phase::Measured,
        };
        let observation =
            send_lag_observation(Instant::now(), "r0p3", send, 250_000, 517_628, None);
        let original = serde_json::to_value(&observation).expect("original warning");
        report_send_lag(&log, &observation);
        assert_eq!(serde_json::to_value(&observation).unwrap(), original);
        let timings = log
            .take_receipt_timings()
            .unwrap()
            .into_evidence(&RunRecords::default())
            .expect("empty prefix evidence");
        let prefix = &timings["first_accepted_lag_prefix"];
        for field in ["sender", "seq", "stage", "observed_us", "bound_us"] {
            assert_eq!(prefix[field], original[field], "trigger field {field}");
        }
        assert_eq!(prefix["receipt_push"]["count"], 0);
    }

    #[test]
    fn host_pause_evidence_keeps_largest_gaps_and_attributes_covering_sends() {
        let handle = HostPauseHandle::default();
        for thread in 0..HOST_HEARTBEAT_INTERVALS.len() {
            handle.record(thread, HostPauseGap::wall(100, 600));
            handle.record(thread, HostPauseGap::wall(1_000, 1_900));
        }
        let evidence = handle.evidence();
        assert_eq!(evidence.max_gap_us, 900);
        assert_eq!(evidence.gaps.len(), 4);
        assert!(evidence.saturations.is_empty());

        let epoch = handle.origin + Duration::from_micros(50);
        handle.record_saturation_epoch(epoch, 400, 100, 500);
        let evidence = handle.evidence();
        assert_eq!(
            evidence.saturations,
            vec![HostPauseSaturation {
                lag_us: 400,
                pause_us: 400,
                runtime_busy_us: 0,
            }]
        );

        let partial = HostPauseHandle::default();
        for thread in 0..HOST_HEARTBEAT_INTERVALS.len() {
            partial.record(thread, HostPauseGap::wall(100, 600));
        }
        let partial_epoch = partial.origin + Duration::from_micros(50);
        partial.record_saturation_epoch(partial_epoch, 600, 100, 700);
        assert_eq!(
            partial.evidence().saturations,
            vec![HostPauseSaturation {
                lag_us: 600,
                pause_us: 450,
                runtime_busy_us: 0,
            }]
        );

        let single = HostPauseHandle::default();
        single.record(0, HostPauseGap::wall(100, 600));
        single.record_saturation_epoch(single.origin + Duration::from_micros(50), 400, 100, 500);
        assert_eq!(single.evidence().saturations[0].pause_us, 0);

        let runtime_work = HostPauseHandle::default();
        for thread in 0..HOST_HEARTBEAT_INTERVALS.len() {
            runtime_work.record(thread, HostPauseGap::observed(100, 600, 0, 600_000));
        }
        runtime_work.record_saturation_epoch(runtime_work.origin, 500, 100, 600);
        assert_eq!(
            runtime_work.evidence().saturations,
            vec![HostPauseSaturation {
                lag_us: 500,
                pause_us: 500,
                runtime_busy_us: 600_000,
            }]
        );

        let split = HostPauseHandle::default();
        split.record(0, HostPauseGap::wall(100, 200));
        split.record(1, HostPauseGap::wall(200, 300));
        split.record_saturation_epoch(split.origin, 200, 100, 300);
        assert_eq!(split.evidence().saturations[0].pause_us, 0);

        let overlap = HostPauseHandle::default();
        overlap.record(0, HostPauseGap::wall(100, 250));
        overlap.record(1, HostPauseGap::wall(150, 300));
        overlap.record_saturation_epoch(overlap.origin, 200, 100, 300);
        assert_eq!(overlap.evidence().saturations[0].pause_us, 100);
    }

    #[test]
    fn host_pause_evidence_retains_only_the_largest_bounded_rows() {
        let handle = HostPauseHandle::default();
        for thread in 0..HOST_HEARTBEAT_INTERVALS.len() {
            for index in 0..(HOST_PAUSE_EVIDENCE_MAX_GAPS + 4) {
                let start_us = u64::try_from(index).unwrap() * 1_000;
                handle.record(
                    thread,
                    HostPauseGap::wall(start_us, start_us + u64::try_from(index).unwrap()),
                );
            }
        }
        let evidence = handle.evidence();
        assert_eq!(evidence.gaps.len(), (HOST_PAUSE_EVIDENCE_MAX_GAPS + 4) * 2);
        assert!(!evidence.gaps_truncated);
        assert_eq!(
            evidence.max_gap_us,
            u64::try_from(HOST_PAUSE_EVIDENCE_MAX_GAPS + 3).unwrap()
        );
        let mut visible = evidence.gaps.clone();
        finalize_gaps(&mut visible, 0);
        assert_eq!(visible.len(), HOST_PAUSE_EVIDENCE_MAX_GAPS);
        assert!(
            visible.iter().all(|gap| gap.start_us >= 4_000),
            "the four smallest rows must be omitted from evidence"
        );

        let mut preparation = Vec::new();
        for index in 0..HOST_PAUSE_EVIDENCE_MAX_GAPS {
            let start_us = u64::try_from(index).unwrap() * 1_000;
            preparation.push(HostPauseGap::wall(start_us, start_us + 100));
        }
        preparation.push(HostPauseGap::wall(100_000, 100_060));
        finalize_gaps(&mut preparation, 100_000);
        assert_eq!(preparation, vec![HostPauseGap::wall(0, 60)]);
    }

    #[test]
    fn send_lag_evidence_distinguishes_before_write_and_completed_write() {
        let send = ScheduledSend {
            seq: 17,
            intended_us: 100_000,
            phase: crate::schedule::Phase::Measured,
        };
        for (write_times, stage, observed, preparation, write) in [
            (None, "before_write", 517_628, None, None),
            (
                Some((120_000, 517_628)),
                "completed_write",
                517_628,
                Some(10_000),
                Some(397_628),
            ),
        ] {
            let wake = if write_times.is_some() {
                110_000
            } else {
                517_628
            };
            let evidence = serde_json::to_value(send_lag_observation(
                Instant::now(),
                "r0p0",
                send,
                250_000,
                wake,
                write_times,
            ))
            .expect("lag JSON");
            assert_eq!(evidence["stage"], stage);
            assert_eq!(evidence["sender"], "r0p0");
            assert_eq!(evidence["seq"], 17);
            assert_eq!(evidence["phase"], "Measured");
            assert_eq!(evidence["intended_us"], 100_000);
            assert_eq!(evidence["observed_us"], observed);
            assert_eq!(evidence["lag_us"], 417_628);
            assert_eq!(evidence["bound_us"], 250_000);
            assert_eq!(evidence["preparation_us"], serde_json::json!(preparation));
            assert_eq!(evidence["write_elapsed_us"], serde_json::json!(write));
            #[cfg(target_os = "linux")]
            {
                let worker = diagnostics::current_thread_scheduling().unwrap();
                assert_eq!(evidence["reporting_worker"]["tid"], worker.tid);
                assert_eq!(
                    evidence["reporting_worker"]["start_time_ticks"],
                    serde_json::json!(worker.start_time_ticks)
                );
            }
            #[cfg(not(target_os = "linux"))]
            assert!(evidence["reporting_worker"].is_null());
        }
    }

    #[test]
    fn send_lag_clock_brackets_wall_and_worker_capture_in_the_run_epoch() {
        let epoch = Instant::now() - Duration::from_secs(2);
        let before = std::time::SystemTime::now();
        let offset_before = micros(epoch.elapsed());
        let observation = send_lag_observation(
            epoch,
            "r0p0",
            ScheduledSend {
                seq: 0,
                intended_us: 0,
                phase: crate::schedule::Phase::Measured,
            },
            250_000,
            517_628,
            None,
        );
        let offset_after = micros(epoch.elapsed());
        let after = std::time::SystemTime::now();
        assert!(offset_before <= observation.report_started_us);
        assert!(observation.report_started_us <= observation.report_finished_us);
        assert!(observation.report_finished_us <= offset_after);
        let nanos = |time: std::time::SystemTime| {
            u64::try_from(
                time.duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            )
            .unwrap()
        };
        let wall = observation
            .report_unix_ns
            .expect("current wall time fits u64");
        assert!((nanos(before)..=nanos(after)).contains(&wall));
        assert_eq!(observation.observed_us, 517_628);
        assert_eq!(observation.lag_us, 517_628);
        let value = serde_json::to_value(&observation).expect("clock evidence");
        assert_eq!(value["report_started_us"], observation.report_started_us);
        assert_eq!(value["report_finished_us"], observation.report_finished_us);
        assert_eq!(value["report_unix_ns"], wall);
    }

    #[test]
    fn invalid_run_evidence_preserves_all_senders_and_fault_origins() {
        let context = crate::unit_context();
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.endpoint = Some("wss://user:private-secret@example.invalid:1234".into());
        config.server_overlay = json!({"secret":"private-secret"});
        for live_fault in [true, false] {
            let mut records = crate::complete_records(&context.plans);
            records.sent.retain(|send| send.sender != "r0p2");
            if live_fault {
                records.faults.push(InvalidReason::GeneratorSaturated {
                    max_lag_us: 417_628,
                    bound_us: 250_000,
                });
            } else {
                let culprit = records
                    .sent
                    .iter_mut()
                    .rev()
                    .find(|send| send.sender == "r0p0")
                    .expect("culprit");
                culprit.sent_us = culprit.intended_us + 417_628;
            }
            let summary = oracle::summarize(
                &context.plans,
                &context.roster,
                &records,
                250_000,
                96,
                context.delivery_class,
                &crate::schedule::ChurnPlan::default(),
                None,
            );
            assert!(!summary.valid);
            let evidence = invalid_run_diagnostics(
                "run-test",
                &config,
                &context.plans,
                &records,
                &[],
                &summary,
                750_000,
                4,
            );
            assert_eq!(evidence["run_id"], "run-test");
            assert_eq!(evidence["runtime_workers"], 4);
            assert_eq!(evidence["workload"]["lag_bound_us"], 250_000);
            assert_eq!(
                evidence["raw_faults"].as_array().expect("raw faults").len(),
                usize::from(live_fault)
            );
            assert_eq!(
                evidence["summary_reasons"],
                serde_json::to_value(&summary.reasons).expect("reasons")
            );
            let senders = evidence["senders"].as_array().expect("senders");
            assert_eq!(senders.len(), 4, "include empty configured peers");
            for plan in &context.plans {
                let peer = senders
                    .iter()
                    .find(|peer| peer["sender"] == plan.name)
                    .expect("each peer");
                let count = records
                    .sent
                    .iter()
                    .filter(|send| send.sender == plan.name)
                    .count();
                assert_eq!(peer["completed"], count);
                if count == 0 {
                    assert!(
                        peer["first"].is_null()
                            && peer["last"].is_null()
                            && peer["worst"].is_null()
                    );
                } else {
                    assert_eq!(peer["first"]["seq"], 0);
                    assert_eq!(peer["last"]["seq"], 3);
                }
            }
            assert_eq!(senders[0]["sender"], "r0p0");
            if !live_fault {
                assert_eq!(senders[0]["worst"]["lag_us"], 417_628);
            }
            assert_eq!(evidence["sampler"]["count"], 0);
            assert_eq!(evidence["sampler"]["largest_gap_us"], 750_000);
            assert!(evidence["sampler"]["before"].is_null());
            assert!(evidence["sampler"]["after"].is_null());
            assert!(!evidence.to_string().contains("private-secret"));
        }
    }

    #[test]
    fn invalid_run_evidence_records_declared_hooks_and_workload_identity() {
        let context = crate::unit_context();
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.seed = 17;
        config.churn = ChurnSchedule::ReconnectBurst {
            fraction_percent: 50,
            start: Duration::from_micros(123_456),
            window: Duration::from_micros(78_901),
        };
        config.experiment = Some(Experiment::UnsupportedFormat);
        config.stall_senders = Some(Duration::from_millis(800));
        config.pause_reads = Some(Duration::from_micros(111_222));
        config.kill_server_after = Some(Duration::from_micros(333_444));
        config.pause_sends = Some(SendPause {
            after_seq: 7,
            duration: Duration::from_micros(555_666),
        });
        config.slow_reader = true;
        config.latest_keys_per_sender = 23;
        let records = RunRecords::default();
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            250_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        for declared in [true, false] {
            if !declared {
                config.churn = ChurnSchedule::None;
                config.experiment = None;
                config.stall_senders = None;
                config.pause_reads = None;
                config.kill_server_after = None;
                config.pause_sends = None;
                config.slow_reader = false;
            }
            let evidence = invalid_run_diagnostics(
                "run-test",
                &config,
                &context.plans,
                &records,
                &[],
                &summary,
                750_000,
                4,
            );
            let workload = &evidence["workload"];
            assert_eq!(workload["seed"], 17);
            assert_eq!(workload["lag_bound_us"], 250_000);
            assert_eq!(workload["drain_grace_us"], 1_500_000);
            assert_eq!(workload["slow_reader"], declared);
            assert_eq!(workload["latest_keys_per_sender"], 23);
            if declared {
                assert_eq!(
                    workload["churn"],
                    json!({"ReconnectBurst":{
                    "fraction_percent":50, "start":123_456, "window":78_901}})
                );
                assert_eq!(workload["experiment"], "UnsupportedFormat");
                assert_eq!(workload["stall_senders_us"], 800_000);
                assert_eq!(workload["pause_reads_us"], 111_222);
                assert_eq!(workload["kill_server_after_us"], 333_444);
                assert_eq!(
                    workload["pause_sends"],
                    json!({"after_seq":7,"duration_us":555_666})
                );
            } else {
                assert_eq!(workload["churn"], "None");
                for field in [
                    "experiment",
                    "stall_senders_us",
                    "pause_reads_us",
                    "kill_server_after_us",
                    "pause_sends",
                ] {
                    assert!(
                        workload[field].is_null(),
                        "absent {field} must remain explicit"
                    );
                }
            }
        }
    }

    #[test]
    fn invalid_run_evidence_omits_endpoint_text_from_error_context() {
        let context = crate::unit_context();
        let config = crate::scenario_config(Encoding::V3Json);
        let private_error = "connect wss://user:private-secret@example.invalid:1234: failed";
        let mut records = crate::complete_records(&context.plans);
        records.join_failures = vec![private_error.into(); 32];
        records.faults = vec![
            InvalidReason::ReconnectFailed {
                peer: "r0p0".into(),
                detail: private_error.into(),
            },
            InvalidReason::InvalidGapReports {
                count: 1,
                first: crate::oracle::GapViolation {
                    recipient: "r0p1".into(),
                    sender: "r0p0".into(),
                    detail: private_error.into(),
                },
            },
        ];
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            250_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        let sample = serde_json::from_value(json!({"t_us": 100, "counters": {},
            "scrape_error": "https://user:private-secret@example.invalid:1234/metrics/prom: failed"}))
            .expect("private scrape failure");
        let evidence = invalid_run_diagnostics(
            "run-test",
            &config,
            &context.plans,
            &records,
            &[sample],
            &summary,
            200,
            4,
        );
        assert!(!evidence.to_string().contains("private-secret"));
        assert!(!evidence.to_string().contains("example.invalid"));
        assert_eq!(evidence["raw_fault_count"], 2);
        let reconnect = &evidence["raw_faults"][0];
        assert_eq!(reconnect["kind"], "reconnect_failed");
        assert_eq!(reconnect["peer"], "r0p0");
        assert_eq!(reconnect["detail_omitted"], true);
        assert!(reconnect.get("detail").is_none());
        assert_eq!(evidence["raw_faults"][1]["first"]["detail_omitted"], true);
        let joined = evidence["summary_reasons"]
            .as_array()
            .expect("reasons")
            .iter()
            .find(|reason| reason["kind"] == "join_failed")
            .expect("join reason");
        assert_eq!(joined["failure_count"], 32);
        assert_eq!(joined["details_omitted"], true);
        assert!(joined.get("failures").is_none());
        assert_eq!(evidence["sampler"]["recent"][0]["scrape_failed"], true);
        assert!(evidence["sampler"]["recent"][0]
            .get("scrape_error")
            .is_none());
        assert_eq!(records.join_failures, vec![private_error.to_string(); 32]);
        assert!(serde_json::to_value(&records.faults)
            .expect("original faults")
            .to_string()
            .contains("private-secret"));
        assert!(serde_json::to_value(&summary.reasons)
            .expect("original reasons")
            .to_string()
            .contains("private-secret"));
    }

    #[test]
    fn invalid_run_evidence_bounds_fault_and_reason_context_without_hiding_counts() {
        let context = crate::unit_context();
        let config = crate::scenario_config(Encoding::V3Json);
        let mut records = crate::complete_records(&context.plans);
        records.faults = (0..64)
            .map(|index| InvalidReason::MalformedServerFrame {
                recipient: format!("r0p{index}"),
                detail: format!("fault-{index}"),
            })
            .collect();
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            250_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        let evidence = invalid_run_diagnostics(
            "run-test",
            &config,
            &context.plans,
            &records,
            &[],
            &summary,
            750_000,
            4,
        );
        assert_eq!(evidence["raw_fault_count"], 64);
        assert_eq!(evidence["summary_reason_count"], summary.reasons.len());
        let expected: Vec<_> = (0..16)
            .map(|index| {
                json!({
                    "kind":"malformed_server_frame", "recipient":format!("r0p{index}"),
                    "detail_omitted":true,
                })
            })
            .collect();
        assert_eq!(evidence["raw_faults"], json!(expected));
        assert_eq!(evidence["summary_reasons"], json!(expected));
        assert_eq!(evidence["raw_faults"].as_array().expect("faults").len(), 16);
        assert_eq!(
            evidence["summary_reasons"]
                .as_array()
                .expect("reasons")
                .len(),
            16
        );
    }

    #[test]
    fn invalid_run_evidence_keeps_sampler_gap_context_and_null_resources() {
        let context = crate::unit_context();
        let config = crate::scenario_config(Encoding::V3Json);
        let records = RunRecords::default();
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            250_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        for (times, finished, gap, start, end, before, after) in [
            (
                vec![600_000, 650_000],
                700_000,
                600_000,
                0,
                600_000,
                None,
                Some(600_000),
            ),
            (
                vec![10, 1000, 1100, 1150],
                1200,
                990,
                10,
                1000,
                Some(10),
                Some(1000),
            ),
            (vec![10, 20], 1000, 980, 20, 1000, Some(20), None),
        ] {
            let samples: Vec<IntervalSample> = times
                .iter()
                .map(|time| {
                    serde_json::from_value(
                        json!({"t_us":time, "counters":{"secret":"private-secret"},
                    "scrape_error":if Some(time) == times.last() { None } else { Some("https://user:private-secret@example.invalid/metrics/prom: failed") }}),
                    )
                    .expect("sample")
                })
                .collect();
            let evidence = invalid_run_diagnostics(
                "run-test",
                &config,
                &context.plans,
                &records,
                &samples,
                &summary,
                finished,
                4,
            );
            assert!(evidence["senders"]
                .as_array()
                .expect("empty peers")
                .iter()
                .all(|peer| peer["completed"] == 0 && peer["first"].is_null()));
            let sampler = &evidence["sampler"];
            assert_eq!(sampler["count"], times.len());
            assert_eq!(sampler["largest_gap_us"], gap);
            assert_eq!(sampler["gap_start_us"], start);
            assert_eq!(sampler["gap_end_us"], end);
            assert_eq!(
                sampler["before"]
                    .get("t_us")
                    .and_then(serde_json::Value::as_u64),
                before
            );
            assert_eq!(
                sampler["after"]
                    .get("t_us")
                    .and_then(serde_json::Value::as_u64),
                after
            );
            let recent = sampler["recent"].as_array().expect("recent");
            assert_eq!(recent.len(), times.len().min(3));
            assert_eq!(recent[0]["t_us"], *times.last().expect("last"));
            for sample in recent {
                assert_eq!(
                    sample["scrape_failed"],
                    sample["t_us"] != *times.last().expect("last")
                );
                assert!(sample.get("scrape_error").is_none());
                for field in [
                    "server_cpu_seconds",
                    "server_user_cpu_seconds",
                    "server_system_cpu_seconds",
                    "server_scheduling",
                    "generator_cpu_seconds",
                    "server_rss_bytes",
                    "generator_rss_bytes",
                ] {
                    assert!(sample[field].is_null(), "{field} remains unavailable");
                }
            }
            assert!(!evidence.to_string().contains("private-secret"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_write_drains_buffered_receipts_before_observing_disconnect() {
        use signal_fish_server::protocol::PlayerId;
        for (terminal, declared_kill) in [
            ("eof", true),
            ("close", true),
            ("error", true),
            ("deadline", true),
            ("eof", false),
            ("error", false),
        ] {
            let player = PlayerId::new_v4();
            let registry = Arc::new(dashmap::DashMap::from_iter([(player, ("r0p1".into(), 1))]));
            let log = Arc::new(EventLog::new());
            if declared_kill {
                log.push_fault(InvalidReason::ServerTerminated);
            }
            let expected_fault = if declared_kill {
                InvalidReason::ServerTerminated
            } else {
                InvalidReason::SendFailed {
                    sender: "r0p0".to_string(),
                    detail: "scripted transport error".to_string(),
                }
            };
            let failure =
                failed_transport_write(&log, "r0p0", "scripted transport error".to_string());
            let frames = (0..3)
                .map(|seq| {
                    Ok(Message::Text(
                        serde_json::to_string(&ServerMessage::GameData {
                            from_player: player,
                            data: ledger_application_data(PayloadShape::Padding, "r0p1", seq, 96)
                                .expect("ledger"),
                            seq: Some(seq + 1),
                            epoch: Some(1),
                            class: None,
                            key: None,
                            sender_index: None,
                        })
                        .expect("frame")
                        .into(),
                    ))
                })
                .collect::<Vec<_>>();
            let tail: std::pin::Pin<
                Box<
                    dyn futures_util::Stream<
                            Item = Result<Message, tokio_tungstenite::tungstenite::Error>,
                        > + Send,
                >,
            > = match terminal {
                "eof" => Box::pin(futures_util::stream::empty()),
                "close" => Box::pin(futures_util::stream::iter([Ok(Message::Close(None))])),
                "error" => Box::pin(futures_util::stream::iter([Err(
                    tokio_tungstenite::tungstenite::Error::ConnectionClosed,
                )])),
                "deadline" => Box::pin(futures_util::stream::pending()),
                _ => unreachable!(),
            };
            let mut reader = futures_util::stream::iter(frames).chain(tail);
            let epoch = Instant::now();
            tokio::time::advance(Duration::from_secs(1)).await;
            let mut quiescence = std::pin::pin!(tokio::time::sleep(Duration::from_secs(1)));
            let mut writer = std::pin::pin!(std::future::ready(failure));
            let mut prefer_read = false;
            assert!(matches!(
                next_session_event(
                    writer.as_mut(),
                    &mut reader,
                    quiescence.as_mut(),
                    None,
                    None,
                    false,
                    &mut prefer_read
                )
                .await,
                SessionEvent::Send(SendOutcome::TransportFailed)
            ));
            drain_after_failed_write(
                &"r0p0".into(),
                &mut reader,
                None,
                &registry,
                epoch,
                quiescence.as_mut(),
                None,
                false,
                &log,
                ExperimentContext {
                    active: false,
                    opaque_sender: false,
                    message_pack: false,
                },
            )
            .await;
            let records = log.take_records();
            assert_eq!(
                records
                    .receipts
                    .iter()
                    .map(|receipt| receipt.seq)
                    .collect::<Vec<_>>(),
                vec![0, 1, 2],
                "{terminal}: preserve queued receipts"
            );
            if terminal == "deadline" {
                assert!(
                    records.disconnects.is_empty(),
                    "deadline is not an observed disconnect"
                );
                assert!(records
                    .faults
                    .iter()
                    .any(|reason| matches!(reason, InvalidReason::RunnerDeadlineExceeded { .. })));
            } else {
                assert_eq!(
                    records.disconnects.len(),
                    1,
                    "{terminal}: observe terminal after receipts"
                );
                assert_eq!(records.disconnects[0].recipient, "r0p0");
                assert_eq!(records.faults, vec![expected_fault]);
                if declared_kill && terminal == "eof" {
                    let context = crate::unit_context();
                    let mut evidence = crate::complete_records(&context.plans);
                    evidence
                        .receipts
                        .retain(|receipt| receipt.recipient != "r0p0" || receipt.sender != "r0p1");
                    evidence.receipts.extend(records.receipts.clone());
                    evidence.disconnects = records.disconnects.clone();
                    evidence.faults = records.faults.clone();
                    let summarize = |evidence: &crate::records::RunRecords| {
                        oracle::summarize(
                            &context.plans,
                            &context.roster,
                            evidence,
                            500_000,
                            96,
                            context.delivery_class,
                            &crate::schedule::ChurnPlan::default(),
                            None,
                        )
                    };
                    let prefix = summarize(&evidence);
                    assert_eq!(prefix.reasons, vec![InvalidReason::ServerTerminated]);
                    let recipient = prefix
                        .per_recipient
                        .iter()
                        .find(|entry| entry.recipient == "r0p0")
                        .expect("recipient");
                    assert!(!recipient.connected_through);
                    assert_eq!(recipient.missing, 0);
                    assert_eq!(recipient.undelivered_at_disconnect, 1);
                    evidence.receipts.retain(|receipt| {
                        !(receipt.recipient == "r0p0"
                            && receipt.sender == "r0p1"
                            && receipt.seq == 1)
                    });
                    let holed = summarize(&evidence);
                    assert!(
                        holed.reasons.contains(&InvalidReason::MissingDeliveries {
                            count: 1,
                            first: crate::oracle::DeliveryKey {
                                recipient: "r0p0".to_string(),
                                sender: "r0p1".to_string(),
                                epoch: 1,
                                seq: 2
                            },
                        }),
                        "an interior hole remains invalid after a transport disconnect: {:?}",
                        holed.reasons
                    );
                    let decoded = serde_json::from_value(
                        serde_json::to_value(&evidence).expect("serialized evidence"),
                    )
                    .expect("decoded evidence");
                    assert_eq!(
                        serde_json::to_value(summarize(&decoded)).expect("decoded verdict"),
                        serde_json::to_value(&holed).expect("original verdict")
                    );
                }
            }
        }
    }

    // Poll socket I/O without letting paused Tokio time jump to quiescence.
    async fn poll_without_clock_advance<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let std::task::Poll::Ready(output) = futures_util::poll!(future.as_mut()) {
                return output;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "socket I/O did not progress"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Poll a reconnect future without letting paused time advance. Return its
    /// output if it completes, or `None` once `stage` is observed.
    async fn poll_until_stage<F: std::future::Future>(
        mut future: std::pin::Pin<&mut F>,
        progress: &PeerProgress,
        stage: &str,
    ) -> Option<F::Output> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let std::task::Poll::Ready(output) = futures_util::poll!(future.as_mut()) {
                return Some(output);
            }
            if progress.snapshot().stage == stage {
                return None;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "socket I/O did not reach {stage}"
            );
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn stopped_generator_preserves_held_and_later_receipts_until_session_end() {
        use signal_fish_server::protocol::{
            DeliveryGap, DeliveryGapReason, DeliveryReportPayload, ErrorCode, PlayerId,
        };
        // The preparation failure and saturation take separate writer branches.
        // The socket must remain open for ordinary quiescence and real close.
        for (saturated, close, churn) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (true, false, true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock server");
            let address = listener.local_addr().expect("mock address");
            let (client, server) = tokio::join!(
                tokio_tungstenite::connect_async(format!("ws://{address}")),
                async {
                    let (socket, _) = listener.accept().await.expect("accept mock peer");
                    tokio_tungstenite::accept_async(socket)
                        .await
                        .expect("mock handshake")
                }
            );
            let (sink, reader) = client.expect("client handshake").0.split();
            let mut server = server;
            let player = PlayerId::new_v4();
            let frame = |seq| {
                Message::Text(
                    serde_json::to_string(&ServerMessage::GameData {
                        from_player: player,
                        data: ledger_application_data(PayloadShape::Padding, "r0p1", seq, 96)
                            .expect("ledger"),
                        seq: Some(seq + 1),
                        epoch: Some(1),
                        class: None,
                        key: None,
                        sender_index: None,
                    })
                    .expect("inbound frame")
                    .into(),
                )
            };
            server.send(frame(0)).await.expect("queue initial inbound");
            let registry = Arc::new(dashmap::DashMap::from_iter([(player, ("r0p1".into(), 1))]));
            let log = Arc::new(EventLog::new());
            let plan = crate::unit_context().plans.remove(0);
            let first_send_us = plan.sends.get(0).expect("scheduled send").intended_us;
            tokio::time::pause();
            let epoch = Instant::now();
            let progress = PeerProgress::new();
            let (start, receiver) = tokio::sync::watch::channel(Some(epoch));
            let (ready, readiness) = tokio::sync::oneshot::channel();
            let peer = tokio::spawn(peer_task(
                plan.name.clone(),
                plan,
                PeerFacts {
                    dialer: Dialer::plain(format!("ws://{address}")),
                    encoding: Encoding::V2Json,
                    players_per_room: 4,
                    payload_bytes: if saturated { 96 } else { 0 },
                    payload_shape: PayloadShape::Padding,
                    payload_frames: None,
                    delivery_class: DeliveryClass::Reliable,
                    latest_keys_per_sender: 1,
                    generator_lag_bound_us: if saturated { 0 } else { 1_000_000 },
                    pause_sends: None,
                    stall_senders: None,
                    experiment: ExperimentContext {
                        active: false,
                        opaque_sender: false,
                        message_pack: false,
                    },
                    game_data_format: None,
                    progress: Some(progress.clone()),
                    host_pause: HostPauseHandle::default(),
                },
                if churn {
                    vec![PeerChurnCycle {
                        disconnect_us: 2_500_000,
                        reconnect_us: 3_000_000,
                        rejoin_room_code: "STOP01".to_string(),
                    }]
                } else {
                    Vec::new()
                },
                receiver,
                ready,
                Arc::clone(&registry),
                (sink, reader, PlayerId::new_v4(), Default::default(), None),
                Arc::clone(&log),
                4_000_000,
                peer_deadline_us(4_000_000, 0, reconnect_budget_us(1)),
                Some(Duration::from_secs(2)),
                false,
            ));
            poll_without_clock_advance(readiness)
                .await
                .expect("peer ready");
            // Advance past timer granularity; any lateness trips the zero lag bound.
            tokio::time::advance(Duration::from_micros(first_send_us + 2_000)).await;
            poll_without_clock_advance(futures_util::future::poll_fn(|_| {
                if log.observation_counts().1 == 0 {
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(())
                }
            }))
            .await;
            assert!(
                !peer.is_finished(),
                "stopping outbound must preserve the session"
            );
            assert!(
                log.observation_counts().0 == 0,
                "the read pause remains active"
            );
            poll_without_clock_advance(server.send(frame(1)))
                .await
                .expect("send after stop");
            for message in [
                ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    gaps: vec![DeliveryGap {
                        from_player: player,
                        epoch: 1,
                        from_seq: 4,
                        to_seq: 4,
                        reason: DeliveryGapReason::VolatileDropped,
                    }],
                    ..Default::default()
                })),
                ServerMessage::Error {
                    message: "scripted rejection".into(),
                    error_code: Some(ErrorCode::RateLimitExceeded),
                },
            ] {
                poll_without_clock_advance(
                    server.send(Message::Text(
                        serde_json::to_string(&message)
                            .expect("evidence frame")
                            .into(),
                    )),
                )
                .await
                .expect("queue evidence after stop");
            }
            tokio::time::advance(epoch + Duration::from_millis(2_002) - Instant::now()).await;
            poll_without_clock_advance(futures_util::future::poll_fn(|_| {
                if log.observation_counts().0 == 2 {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }))
            .await;
            poll_without_clock_advance(server.send(frame(2)))
                .await
                .expect("send after resume");
            poll_without_clock_advance(futures_util::future::poll_fn(|_| {
                if log.observation_counts().0 == 3 {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }))
            .await;
            assert!(
                !peer.is_finished(),
                "reading receipts must preserve the socket"
            );
            assert!(
                futures_util::poll!(server.next()).is_pending(),
                "outbound work stays stopped"
            );
            if churn {
                tokio::time::advance(Duration::from_millis(500)).await;
                let terminal = poll_without_clock_advance(server.next()).await;
                assert!(
                    matches!(terminal, None | Some(Err(_))),
                    "churn drops the old socket"
                );
                assert!(!peer.is_finished(), "churn must retain the observer task");
                tokio::time::advance(Duration::from_millis(500)).await;
                let mut rejoined = poll_without_clock_advance(async {
                    let (socket, _) = listener.accept().await.expect("accept rejoined peer");
                    tokio_tungstenite::accept_async(socket)
                        .await
                        .expect("rejoin handshake")
                })
                .await;
                let join = poll_without_clock_advance(rejoined.next())
                    .await
                    .expect("rejoin frame")
                    .expect("rejoin transport");
                let Message::Text(join) = join else {
                    panic!("expected JSON join");
                };
                assert!(
                    matches!(serde_json::from_str::<ClientMessage>(&join).expect("join message"),
                    ClientMessage::JoinRoom { room_code: Some(code), .. } if code == "STOP01")
                );
                let rejoined_id = PlayerId::new_v4();
                let joined = ServerMessage::RoomJoined(Box::new(
                    signal_fish_server::protocol::RoomJoinedPayload {
                        room_id: PlayerId::new_v4(),
                        room_code: "STOP01".to_string(),
                        player_id: rejoined_id,
                        game_name: GAME_NAME.to_string(),
                        max_players: 4,
                        supports_authority: false,
                        current_players: vec![signal_fish_server::protocol::PlayerInfo {
                            id: player,
                            name: "r0p1".to_string(),
                            is_authority: false,
                            is_ready: false,
                            connected_at: None,
                            connection_info: None,
                            epoch: Some(1),
                            seq: Some(3),
                            sender_index: None,
                            region_id: String::new(),
                            game_data_codecs: None,
                            game_data_format: None,
                        }],
                        is_authority: false,
                        lobby_state: signal_fish_server::protocol::LobbyState::Lobby,
                        ready_players: Vec::new(),
                        relay_type: "WebSocket".to_string(),
                        current_spectators: Vec::new(),
                        ice_servers: Vec::new(),
                        reconnection_token: None,
                    },
                ));
                poll_without_clock_advance(
                    rejoined.send(Message::Text(
                        serde_json::to_string(&joined)
                            .expect("join snapshot")
                            .into(),
                    )),
                )
                .await
                .expect("send rejoin snapshot");
                poll_without_clock_advance(rejoined.send(frame(4)))
                    .await
                    .expect("send after rejoin");
                poll_without_clock_advance(futures_util::future::poll_fn(|_| {
                    if log.observation_counts().0 == 4 {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                }))
                .await;
                assert!(!peer.is_finished(), "new incarnation remains an observer");
                assert!(
                    futures_util::poll!(rejoined.next()).is_pending(),
                    "rejoin must not restart outbound work"
                );
                assert_eq!(log.observation_counts().1, 2, "stop state survives rejoin");
                // Keep the new server half alive through ordinary quiescence.
                // Both server values have the same concrete TCP WebSocket type.
                server = rejoined;
            }

            if close {
                poll_without_clock_advance(server.send(Message::Close(None)))
                    .await
                    .expect("close peer");
            } else {
                tokio::time::advance(epoch + Duration::from_millis(4_002) - Instant::now()).await;
            }
            poll_without_clock_advance(peer)
                .await
                .expect("peer task completes");
            let snapshot = progress.snapshot();
            let send = snapshot.send.expect("the failed attempt stays visible");
            assert_eq!(
                send.stage,
                if saturated {
                    "lag_rejected"
                } else {
                    "preparation_failed"
                }
            );
            assert_eq!(send.seq, 0);
            assert_eq!(send.incarnation, 1);
            assert!(snapshot.last_completed_send.is_none());
            let records = log.take_records();
            assert_eq!(
                records
                    .receipts
                    .iter()
                    .map(|receipt| receipt.seq)
                    .collect::<Vec<_>>(),
                if churn {
                    vec![0, 1, 2, 4]
                } else {
                    vec![0, 1, 2]
                }
            );
            assert!(
                records.sent.is_empty(),
                "the failed send and its remainder are unsent"
            );
            assert_eq!(records.disconnects.len(), usize::from(close));
            assert_eq!(
                records.faults.len(),
                2,
                "ordinary quiescence adds no deadline fault"
            );
            assert!(matches!(
                (&records.faults[0], saturated),
                (InvalidReason::GeneratorSaturated { .. }, true)
                    | (InvalidReason::SendFailed { .. }, false)
            ));
            if saturated {
                assert_eq!(
                    records.faults[0],
                    InvalidReason::GeneratorSaturated {
                        max_lag_us: 2_000,
                        bound_us: 0
                    }
                );
            }
            assert!(matches!(
                &records.faults[1],
                InvalidReason::ServerRejected { .. }
            ));
            assert_eq!(records.gaps.len(), 1);
            assert_eq!((records.gaps[0].from_seq, records.gaps[0].to_seq), (4, 4));
            assert_eq!(records.gaps[0].reason, DeliveryGapReason::VolatileDropped);
            assert_eq!(
                records.gaps[0].sender.as_ptr(),
                records.receipts[0].sender.as_ptr(),
                "live gap sender must share the registry identity"
            );
            assert_eq!(
                records.gaps[0].recipient.as_ptr(),
                records.receipts[0].recipient.as_ptr(),
                "live gap recipient must share the task identity"
            );
            assert!(records.receipts[..3]
                .iter()
                .all(|receipt| receipt.received_us == 2_002_000));
            if churn {
                assert_eq!(records.churn.len(), 2);
                assert_eq!(records.churn[0].phase, ChurnPhase::Disconnect);
                assert_eq!(records.churn[1].phase, ChurnPhase::Rejoined);
                assert_eq!(records.churn[1].epoch, Some(2));
                assert_eq!(
                    records.churn[1].tails.get("r0p1"),
                    Some(&(player.to_string().into(), 3))
                );
                assert!(registry
                    .iter()
                    .any(|identity| identity.value() == &("r0p0".into(), 2)));
                assert_eq!(records.receipts[3].received_us, 3_002_000);
            }
            let output = tempfile::tempdir().expect("event artifacts");
            artifacts::write_deliveries(output.path(), &records).expect("write retained evidence");
            let replayed = artifacts::read_records(output.path()).expect("read retained evidence");
            assert_eq!(
                serde_json::to_value(&replayed).expect("replayed records"),
                serde_json::to_value(&records).expect("records")
            );
            drop(start);
            tokio::time::resume();
        }
    }

    struct DropCount(Arc<AtomicUsize>);
    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct PendingReader(DropCount);
    impl futures_util::Stream for PendingReader {
        type Item = Result<Message, tokio_tungstenite::tungstenite::Error>;
        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            let _ = &self.0;
            std::task::Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_write_does_not_block_ready_inbound() {
        let mut writer = std::pin::pin!(std::future::pending::<SendOutcome>());
        let mut reader = futures_util::stream::iter([Ok(Message::Ping(vec![1].into()))]);
        let quiescence = std::pin::pin!(tokio::time::sleep(Duration::from_secs(1)));
        let event = tokio::time::timeout(
            Duration::from_millis(50),
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence,
                None,
                None,
                false,
                &mut true,
            ),
        )
        .await
        .expect("ready inbound must progress while the write remains pending");
        assert!(matches!(
            event,
            SessionEvent::Frame(Some(Ok(Message::Ping(_))))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_recording_keeps_one_pending_write_until_one_completion() {
        use signal_fish_server::protocol::PlayerId;
        let started = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let mut writer = Box::pin({
            let started = Arc::clone(&started);
            let completed = Arc::clone(&completed);
            let guard = DropCount(Arc::clone(&dropped));
            async move {
                let _guard = guard;
                started.fetch_add(1, Ordering::SeqCst);
                wait.await.expect("release the pending write");
                completed.fetch_add(1, Ordering::SeqCst);
                SendOutcome::Sent
            }
        });
        assert!(futures_util::poll!(writer.as_mut()).is_pending());
        let player = PlayerId::new_v4();
        let registry = Arc::new(dashmap::DashMap::from_iter([(player, ("r0p0".into(), 1))]));
        let log = Arc::new(EventLog::new());
        let epoch = Instant::now();
        let frames = (0..2).map(|seq| {
            Ok(Message::Text(
                serde_json::to_string(&ServerMessage::GameData {
                    from_player: player,
                    data: ledger_application_data(PayloadShape::Padding, "r0p0", seq, 96)
                        .expect("ledger"),
                    seq: Some(seq + 1),
                    epoch: Some(1),
                    class: None,
                    key: None,
                    sender_index: None,
                })
                .expect("inbound frame")
                .into(),
            ))
        });
        let mut reader = futures_util::stream::iter(frames).chain(futures_util::stream::pending());
        let mut quiescence =
            std::pin::pin!(tokio::time::sleep_until(epoch + Duration::from_secs(1)));
        let mut prefer_read = true;
        for _ in 0..2 {
            let event = next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                None,
                false,
                &mut prefer_read,
            )
            .await;
            let SessionEvent::Frame(Some(frame)) = event else {
                panic!("inbound must progress: {event:?}")
            };
            assert!(
                handle_inbound(
                    &"r0p1".into(),
                    frame,
                    &registry,
                    epoch,
                    &log,
                    ExperimentContext {
                        active: false,
                        opaque_sender: false,
                        message_pack: false
                    }
                )
                .await
            );
        }
        assert_eq!(log.take_records().receipts.len(), 2);
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(completed.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        release.send(()).expect("writer remains alive");
        assert!(matches!(
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                None,
                false,
                &mut prefer_read
            )
            .await,
            SessionEvent::Send(SendOutcome::Sent)
        ));
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn overdue_writes_and_continuous_inbound_alternate_without_starvation() {
        let mut reader = futures_util::stream::repeat_with(|| Ok(Message::Ping(vec![1].into())));
        let mut prefer_read = true;
        let mut quiescence = std::pin::pin!(tokio::time::sleep_until(
            Instant::now() + Duration::from_secs(1)
        ));
        for _ in 0..4 {
            let mut writer = std::pin::pin!(std::future::ready(SendOutcome::Sent));
            assert!(matches!(
                next_session_event(
                    writer.as_mut(),
                    &mut reader,
                    quiescence.as_mut(),
                    None,
                    None,
                    false,
                    &mut prefer_read
                )
                .await,
                SessionEvent::Frame(Some(Ok(_)))
            ));
            assert!(matches!(
                next_session_event(
                    writer.as_mut(),
                    &mut reader,
                    quiescence.as_mut(),
                    None,
                    None,
                    false,
                    &mut prefer_read
                )
                .await,
                SessionEvent::Send(SendOutcome::Sent)
            ));
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut writer = std::pin::pin!(std::future::ready(SendOutcome::Sent));
        assert!(matches!(
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                None,
                false,
                &mut prefer_read
            )
            .await,
            SessionEvent::Quiescence
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn read_pause_resumes_with_a_pending_write_and_never_read_stays_held() {
        let epoch = Instant::now();
        let mut quiescence =
            std::pin::pin!(tokio::time::sleep_until(epoch + Duration::from_secs(2)));
        let resume = epoch + Duration::from_millis(600);
        let mut writer = std::pin::pin!(std::future::pending::<SendOutcome>());
        let mut reader = futures_util::stream::repeat_with(|| Ok(Message::Ping(Vec::new().into())));
        let mut prefer_read = true;
        assert!(matches!(
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                Some(resume),
                false,
                &mut prefer_read
            )
            .await,
            SessionEvent::Resume
        ));
        assert_eq!(Instant::now(), resume);
        assert!(matches!(
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                Some(resume),
                false,
                &mut prefer_read
            )
            .await,
            SessionEvent::Frame(Some(Ok(_)))
        ));
        assert!(matches!(
            next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence.as_mut(),
                None,
                Some(resume),
                true,
                &mut prefer_read
            )
            .await,
            SessionEvent::Quiescence
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn lifecycle_deadlines_cancel_pending_resources_before_the_next_incarnation() {
        for churn in [false, true] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let guard = DropCount(Arc::clone(&dropped));
            let mut writer = Box::pin(async move {
                let _guard = guard;
                std::future::pending::<SendOutcome>().await
            });
            let mut reader = PendingReader(DropCount(Arc::clone(&dropped)));
            let now = Instant::now();
            let until = if churn {
                now + Duration::from_secs(1)
            } else {
                now
            };
            let quiescence = std::pin::pin!(tokio::time::sleep_until(until));
            let event = next_session_event(
                writer.as_mut(),
                &mut reader,
                quiescence,
                churn.then_some(now),
                None,
                false,
                &mut true,
            )
            .await;
            assert!(matches!(
                (churn, event),
                (true, SessionEvent::Churn) | (false, SessionEvent::Quiescence)
            ));
            drop(writer);
            drop(reader);
            assert_eq!(
                dropped.load(Ordering::SeqCst),
                2,
                "both halves must drop before rejoin"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hard_deadline_and_auxiliary_cleanup_await_task_cancellation() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let guard = DropCount(Arc::clone(&dropped));
            let (started, ready) = tokio::sync::oneshot::channel();
            handles.push(tokio::spawn(async move {
                let _guard = guard;
                started.send(()).expect("observe task start");
                std::future::pending::<()>().await;
            }));
            ready.await.expect("task owns its resources");
        }
        handles.push(tokio::spawn(async {}));
        assert!(
            !await_peers(handles, Instant::now() + Duration::from_millis(10))
                .await
                .expect("deadline cancels pending tasks")
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        let guard = DropCount(Arc::clone(&dropped));
        let task = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        abort_and_join(vec![task])
            .await
            .expect("owned cancellation is expected");
        assert_eq!(dropped.load(Ordering::SeqCst), 3);
        assert!(await_peers(
            vec![tokio::spawn(async {})],
            Instant::now() + Duration::from_secs(1)
        )
        .await
        .expect("completed peer succeeds"));
    }

    /// Capture live siblings before joining them after unexpected peer termination.
    #[tokio::test(start_paused = true)]
    async fn peer_panics_and_unexpected_cancellation_refuse_success_and_clean_up() {
        for panic_task in [false, true] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let guard = DropCount(Arc::clone(&dropped));
            let blocked = tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
            let failed = tokio::spawn(async move {
                if panic_task {
                    panic!("injected peer panic");
                }
                std::future::pending::<()>().await;
            });
            if !panic_task {
                failed.abort();
            }
            let mut observed = false;
            let error = await_peers_or_stop(
                vec![blocked, failed],
                Instant::now() + Duration::from_secs(1),
                std::future::pending(),
                || {
                    assert_eq!(dropped.load(Ordering::SeqCst), 0);
                    observed = true;
                },
            )
            .await
            .expect_err("unexpected task termination cannot pass");
            assert!(error.contains("capacity peer task failed"), "{error}");
            assert!(
                observed,
                "peer failure must preserve the interruption snapshot"
            );
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn auxiliary_panics_refuse_artifact_capture_after_all_tasks_stop() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let guard = DropCount(Arc::clone(&dropped));
        let blocked = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        let (started, ready) = tokio::sync::oneshot::channel();
        let failed = tokio::spawn(async move {
            started.send(()).expect("observe auxiliary start");
            panic!("injected sampler panic");
        });
        ready.await.expect("auxiliary ran before cleanup");
        let error = abort_and_join(vec![failed, blocked])
            .await
            .expect_err("auxiliary panic refuses capture");
        assert!(
            error.contains("capacity task failed during cleanup"),
            "{error}"
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn arm_waits_for_preparation_and_post_arm_delay_still_invalidates() {
        let before_setup = Instant::now();
        let (mut start, mut receiver) = tokio::sync::watch::channel(None);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        let mut peers = vec![tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let epoch = ready_for_epoch(ready_tx, &mut receiver)
                .await
                .expect("run arms");
            observed_tx.send(epoch).expect("observe epoch");
        })];
        let epoch = arm_tasks(
            vec![ready_rx],
            &mut start,
            before_setup + Duration::from_secs(2),
            &mut peers,
            &mut Vec::new(),
        )
        .await
        .expect("prepared tasks arm");
        assert_eq!(
            epoch.duration_since(before_setup),
            Duration::from_millis(600)
        );
        assert_eq!(
            micros(epoch.elapsed()),
            0,
            "setup must not consume generator lag"
        );
        assert_eq!(observed_rx.await.expect("peer observed epoch"), epoch);
        let context = crate::unit_context();
        let mut records = crate::complete_records(&context.plans);
        let summary = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            500_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        assert!(
            summary.valid,
            "ready generator control must pass: {:?}",
            summary.reasons
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        let measured_delay = micros(epoch.elapsed());
        for sent in &mut records.sent {
            sent.sent_us += measured_delay;
        }
        for receipt in &mut records.receipts {
            receipt.received_us += measured_delay;
        }
        let delayed = oracle::summarize(
            &context.plans,
            &context.roster,
            &records,
            500_000,
            96,
            context.delivery_class,
            &crate::schedule::ChurnPlan::default(),
            None,
        );
        assert!(!delayed.valid);
        assert!(delayed.reasons.iter().any(|reason| matches!(reason, InvalidReason::GeneratorSaturated { max_lag_us, bound_us: 500_000 } if *max_lag_us >= measured_delay)));
        assert!(await_peers(peers, Instant::now() + Duration::from_secs(1))
            .await
            .expect("prepared peer completes"));
    }

    #[tokio::test(start_paused = true)]
    async fn all_prepared_tasks_receive_one_immutable_epoch() {
        let (mut start, receiver) = tokio::sync::watch::channel(None);
        let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut readiness = Vec::new();
        let mut peers = Vec::new();
        for delay in [0, 200, 600] {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            readiness.push(ready_rx);
            let mut receiver = receiver.clone();
            let observed = observed_tx.clone();
            peers.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                observed
                    .send(
                        ready_for_epoch(ready_tx, &mut receiver)
                            .await
                            .expect("all peers arm"),
                    )
                    .expect("observe shared epoch");
            }));
        }
        drop(receiver);
        drop(observed_tx);
        let epoch = arm_tasks(
            readiness,
            &mut start,
            Instant::now() + Duration::from_secs(2),
            &mut peers,
            &mut Vec::new(),
        )
        .await
        .expect("all tasks prepared");
        for _ in 0..3 {
            assert_eq!(observed_rx.recv().await.expect("peer epoch"), epoch);
        }
        assert!(await_peers(peers, Instant::now() + Duration::from_secs(1))
            .await
            .expect("all peers finish"));
        let error = arm_tasks(
            Vec::new(),
            &mut start,
            Instant::now() + Duration::from_secs(1),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await
        .expect_err("epoch cannot be reset");
        assert!(error.contains("already armed"), "{error}");
        assert_eq!(*start.borrow(), Some(epoch));
    }

    #[tokio::test(start_paused = true)]
    /// Preserve exact initial failures after readiness-error and timeout cleanup.
    async fn readiness_failure_and_timeout_cancel_all_preparation_tasks() {
        for timeout in [false, true] {
            let output = tempfile::tempdir().unwrap();
            let context = crate::unit_context();
            let log = EventLog::for_plans(&context.plans, false).unwrap();
            log.push_join_failure("r0p0: returned initial refusal".into());
            let progress: BTreeMap<_, _> = context
                .plans
                .iter()
                .map(|plan| (plan.name.clone(), PeerProgress::new()))
                .collect();
            let preparation = PreparationEvidence {
                output_dir: output.path(),
                progress: &progress,
                log: &log,
                finished: false,
            };
            let dropped = Arc::new(AtomicUsize::new(0));
            let (mut start, _receiver) = tokio::sync::watch::channel(None);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let guard = DropCount(Arc::clone(&dropped));
            let mut peers = vec![tokio::spawn(async move {
                let _guard = guard;
                let _ready = if timeout {
                    Some(ready_tx)
                } else {
                    drop(ready_tx);
                    None
                };
                std::future::pending::<()>().await;
            })];
            let guard = DropCount(Arc::clone(&dropped));
            let mut auxiliaries = vec![tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })];
            let error = preparation
                .arm(
                    vec![ready_rx],
                    &mut start,
                    Instant::now() + Duration::from_secs(1),
                    &mut peers,
                    &mut auxiliaries,
                )
                .await
                .expect_err("incomplete preparation refuses arming");
            assert!(
                error.contains(if timeout {
                    "readiness deadline"
                } else {
                    "before readiness"
                }),
                "{error}"
            );
            assert_eq!(*start.borrow(), None);
            assert!(peers.is_empty() && auxiliaries.is_empty());
            assert_eq!(
                dropped.load(Ordering::SeqCst),
                2,
                "cleanup must complete before returning"
            );
            let records =
                artifacts::read_records(output.path()).expect("persisted initial refusal");
            assert_eq!(
                records.join_failures,
                vec!["r0p0: returned initial refusal"]
            );
            let rows: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.path().join("peer-progress.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(rows.as_object().unwrap().len(), context.plans.len());
            let status: serde_json::Value = serde_json::from_slice(
                &std::fs::read(output.path().join("preparation.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["status"], "cancelled");
            assert_eq!(status["workload_started"], false);
            assert!(!output.path().join(artifacts::SUMMARY_FILE).exists());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_panic_is_loud_and_cleans_auxiliary_tasks() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let (mut start, _receiver) = tokio::sync::watch::channel(None);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let mut peers = vec![tokio::spawn(async move {
            let _ready = ready_tx;
            panic!("injected preparation panic");
        })];
        let guard = DropCount(Arc::clone(&dropped));
        let mut auxiliaries = vec![tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        })];
        let error = arm_tasks(
            vec![ready_rx],
            &mut start,
            Instant::now() + Duration::from_secs(1),
            &mut peers,
            &mut auxiliaries,
        )
        .await
        .expect_err("preparation panic refuses arming");
        assert!(error.contains("injected preparation panic"), "{error}");
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(*start.borrow(), None);
        assert!(peers.is_empty() && auxiliaries.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn closed_start_channel_cannot_supply_a_fallback_epoch() {
        let (start, mut receiver) = tokio::sync::watch::channel(None);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        drop(start);
        let error = ready_for_epoch(ready_tx, &mut receiver)
            .await
            .expect_err("missing epoch is a preparation failure");
        assert!(error.contains("epoch channel closed"), "{error}");
        ready_rx.await.expect("readiness was reported");
    }
}

#[cfg(test)]
mod message_pack_tests {
    use super::*;
    use signal_fish_server::protocol::{
        DeliveryGap, DeliveryGapReason, DeliveryReportPayload, V3BinaryGameDataFrame,
    };

    /// The server's v3 binary envelope around one client payload, encoded
    /// the way the server encodes it (named MessagePack fields).
    fn server_envelope(from_player: PlayerId, payload: &[u8], seq: u64, epoch: u32) -> Vec<u8> {
        rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
            from_player,
            encoding: GameDataEncoding::MessagePack,
            payload: payload.to_vec(),
            seq,
            epoch,
        })
        .expect("server envelope")
    }

    fn binary_body(frame: Message) -> Vec<u8> {
        match frame {
            Message::Binary(bytes) => bytes.to_vec(),
            other => panic!("expected a binary frame, got {other:?}"),
        }
    }

    const MESSAGE_PACK: ExperimentContext = ExperimentContext {
        active: false,
        opaque_sender: false,
        message_pack: true,
    };

    /// #2042: every MessagePack ledger frame is one binary message of exactly
    /// `payload_bytes`, holds one valid MessagePack map with the JSON
    /// ledger's fields, and decodes back to its `(sender, seq)`. The sizes
    /// cover every string-header boundary of the padding.
    #[test]
    fn message_pack_ledger_frames_are_exact_binary_maps_that_round_trip() {
        for sender in ["r0p0", "r998p15", "r\"鱼\\"] {
            let minimum = message_pack_metadata_bytes(sender).expect("metadata");
            let minimum = u32::try_from(minimum).expect("small metadata");
            let mut sizes: Vec<u32> = (minimum..minimum + 70).collect();
            sizes.extend(250..=262);
            sizes.extend(65_530..=65_545);
            sizes.extend([96, 256, 1_024, 16_384]);
            for payload_bytes in sizes {
                let ledger = MessagePackOutgoingLedger::new(sender, payload_bytes).expect("ledger");
                for seq in [0, 1, 127, 128, 255, 256, 65_536, u64::MAX] {
                    let (frame, application_bytes) = ledger.encode(seq);
                    let body = binary_body(frame);
                    assert_eq!(body.len(), count_usize(payload_bytes), "{sender} {seq}");
                    assert_eq!(application_bytes, u64::from(payload_bytes));
                    // One complete MessagePack value with no trailing bytes.
                    let mut cursor = std::io::Cursor::new(&body[..]);
                    let value: serde_json::Value =
                        rmp_serde::decode::from_read(&mut cursor).expect("valid MessagePack");
                    assert_eq!(cursor.position(), count_u64(body.len()), "{sender} {seq}");
                    let fields = value.as_object().expect("a MessagePack map");
                    assert_eq!(
                        fields.keys().collect::<Vec<_>>(),
                        ["ledger_sender", "padding", "seq"]
                    );
                    assert_eq!(fields["ledger_sender"], sender);
                    assert_eq!(fields["seq"], seq);
                    let padding = fields["padding"].as_str().expect("padding text");
                    assert!(padding.bytes().all(|byte| byte == b'x'));
                    assert_eq!(decode_message_pack_ledger(&body), Some((sender, seq)));
                }
            }
            let error = MessagePackOutgoingLedger::new(sender, minimum - 1)
                .err()
                .expect("undersized payload");
            assert!(error.contains("ledger metadata size"), "{error}");
        }
        // A sender that needs a str8 header still sizes exactly.
        let long = "r".repeat(40);
        let minimum = message_pack_metadata_bytes(&long).expect("metadata");
        let ledger = MessagePackOutgoingLedger::new(&long, u32::try_from(minimum).unwrap())
            .expect("exact minimum");
        let body = binary_body(ledger.encode(u64::MAX).0);
        assert_eq!(body.len(), minimum);
        assert_eq!(
            decode_message_pack_ledger(&body),
            Some((long.as_str(), u64::MAX))
        );
        for payload in [
            &[][..],
            &[0xc1],
            &rmp_serde::to_vec_named(&json!({"ledger_sender": "r0p0", "seq": 1})).unwrap(),
            &rmp_serde::to_vec_named(&json!({
                "ledger_sender": "r0p0", "padding": "", "seq": 1, "extra": 0
            }))
            .unwrap(),
            &rmp_serde::to_vec_named(&json!({"ledger_sender": "r0p0", "padding": "", "seq": -1}))
                .unwrap(),
        ] {
            assert_eq!(decode_message_pack_ledger(payload), None, "{payload:?}");
        }
    }

    /// The payload size check before a run uses the MessagePack layout: it
    /// admits the exact minimum and refuses one byte less.
    #[test]
    fn message_pack_payload_size_validation_uses_the_binary_layout() {
        let mut config = crate::scenario_config(Encoding::V3MessagePack);
        config.rooms = 2;
        let (plans, _) = crate::schedule::build_run_shape(&config).expect("plans");
        let minimum = plans
            .iter()
            .map(|plan| message_pack_metadata_bytes(&plan.name).expect("metadata"))
            .max()
            .expect("senders");
        let minimum = u32::try_from(minimum).unwrap();
        let encoding = Encoding::V3MessagePack;
        assert!(validate_payload_size(&plans, minimum, PayloadShape::Padding, encoding).is_ok());
        let error = validate_payload_size(&plans, minimum - 1, PayloadShape::Padding, encoding)
            .expect_err("undersized MessagePack payload");
        assert!(error.contains("ledger metadata size"), "{error}");
        // The JSON layout keeps its own, larger minimum.
        assert!(
            validate_payload_size(&plans, minimum, PayloadShape::Padding, Encoding::V3Json)
                .is_err()
        );
    }

    /// #2042: a server-shaped v3 binary envelope around a ledger frame
    /// records one exact receipt: the registered sender and incarnation, the
    /// ledger sequence, the server's stamp, the MessagePack payload as the
    /// application bytes, and the whole binary message as the frame body.
    #[tokio::test]
    async fn message_pack_envelopes_record_exact_receipts_through_the_registry() {
        let player = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let sender: ReceiptName = "r0p0".into();
        let registry: SenderRegistry =
            Arc::new(dashmap::DashMap::from_iter([(player, (sender.clone(), 2))]));
        let epoch = Instant::now();
        let log = Arc::new(EventLog::new());
        let ledger = MessagePackOutgoingLedger::new(&sender, 96).expect("ledger");
        let mut frame_bytes = Vec::new();
        for seq in 0..3 {
            let payload = binary_body(ledger.encode(seq).0);
            let wire = server_envelope(player, &payload, seq + 1, 1);
            let decoded = decode_v3_binary_game_data(&wire).expect("strict envelope");
            assert_eq!((decoded.from_player, decoded.seq), (player, seq + 1));
            assert_eq!(
                decode_message_pack_ledger(&decoded.payload),
                Some((sender.as_str(), seq))
            );
            frame_bytes.push(count_u64(wire.len()));
            assert!(
                handle_inbound(
                    &recipient,
                    Ok(Message::Binary(wire.into())),
                    &registry,
                    epoch,
                    &log,
                    MESSAGE_PACK,
                )
                .await
            );
        }
        // Control messages stay JSON text in a MessagePack run.
        let report = ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
            gaps: vec![DeliveryGap {
                from_player: player,
                epoch: 1,
                from_seq: 4,
                to_seq: 5,
                reason: DeliveryGapReason::UnsupportedFormat,
            }],
            ..Default::default()
        }));
        assert!(
            handle_inbound(
                &recipient,
                Ok(Message::Text(
                    serde_json::to_string(&report).unwrap().into()
                )),
                &registry,
                epoch,
                &log,
                MESSAGE_PACK,
            )
            .await
        );
        let records = log.take_records();
        assert!(records.faults.is_empty(), "{:?}", records.faults);
        assert_eq!(records.gaps.len(), 1);
        assert_eq!(
            (
                records.gaps[0].epoch,
                records.gaps[0].from_seq,
                records.gaps[0].to_seq
            ),
            (2, 4, 5)
        );
        assert_eq!(records.receipts.len(), 3);
        for ((seq, receipt), frame_bytes) in (0..).zip(&records.receipts).zip(frame_bytes) {
            assert_eq!(receipt.recipient, recipient);
            assert_eq!(receipt.sender, sender);
            assert_eq!(receipt.seq, seq);
            assert_eq!(receipt.server_seq, seq + 1);
            assert_eq!(
                receipt.epoch, 2,
                "the registry incarnation names the stream"
            );
            assert_eq!(receipt.application_bytes, 96);
            assert_eq!(receipt.encoded_frame_body_bytes, frame_bytes);
        }
    }

    /// A binary delivery that is not an exact MessagePack ledger envelope is a
    /// recorded fault, never a silent receipt; outside a MessagePack run a
    /// binary frame keeps its old handling.
    #[tokio::test]
    async fn message_pack_runs_refuse_malformed_binary_deliveries() {
        let player = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry =
            Arc::new(dashmap::DashMap::from_iter([(player, ("r0p0".into(), 1))]));
        let epoch = Instant::now();
        let ledger = binary_body(
            MessagePackOutgoingLedger::new("r0p0", 96)
                .expect("ledger")
                .encode(0)
                .0,
        );
        let mut json_encoded = rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
            from_player: player,
            encoding: GameDataEncoding::Json,
            payload: ledger.clone(),
            seq: 1,
            epoch: 1,
        })
        .unwrap();
        let not_a_ledger = server_envelope(
            player,
            &rmp_serde::to_vec_named(&json!({"x": 1})).unwrap(),
            1,
            1,
        );
        let unknown_sender = server_envelope(PlayerId::new_v4(), &ledger, 1, 1);
        for (wire, survives, expected) in [
            (vec![0xc1], false, "malformed_server_frame"),
            (
                std::mem::take(&mut json_encoded),
                false,
                "malformed_server_frame",
            ),
            (not_a_ledger, true, "unidentified_game_data"),
            (unknown_sender, true, "unidentified_game_data"),
        ] {
            let log = Arc::new(EventLog::new());
            let survived = handle_inbound(
                &recipient,
                Ok(Message::Binary(wire.into())),
                &registry,
                epoch,
                &log,
                MESSAGE_PACK,
            )
            .await;
            assert_eq!(survived, survives, "{expected}");
            let records = log.take_records();
            assert!(records.receipts.is_empty());
            assert_eq!(records.faults.len(), 1, "{:?}", records.faults);
            let fault = serde_json::to_value(&records.faults[0]).unwrap();
            assert_eq!(fault["kind"], expected, "{fault}");
        }
        // A JSON run keeps ignoring a binary frame, as before #2042.
        let log = Arc::new(EventLog::new());
        assert!(
            handle_inbound(
                &recipient,
                Ok(Message::Binary(
                    server_envelope(player, &ledger, 1, 1).into()
                )),
                &registry,
                epoch,
                &log,
                ExperimentContext {
                    active: false,
                    opaque_sender: false,
                    message_pack: false,
                },
            )
            .await
        );
        let records = log.take_records();
        assert!(records.receipts.is_empty() && records.faults.is_empty());
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use signal_fish_server::protocol::compact::{
        decode_compact_client_frame, encode_compact_server_frame, CompactCodecSection,
        GameDataCodec,
    };
    use signal_fish_server::protocol::{
        DeliveryGap, DeliveryGapReason, DeliveryReportPayload, LobbyState, ReconnectedPayload,
        RoomJoinedPayload,
    };

    const NO_EXPERIMENT: ExperimentContext = ExperimentContext {
        active: false,
        opaque_sender: false,
        message_pack: false,
    };

    fn player(id: PlayerId, sender_index: Option<u32>, seq: Option<u64>) -> PlayerInfo {
        PlayerInfo {
            id,
            name: format!("p{id}"),
            is_authority: false,
            is_ready: false,
            connected_at: None,
            connection_info: None,
            epoch: Some(1),
            seq,
            sender_index,
            region_id: String::new(),
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    fn joined(player: PlayerInfo) -> ServerMessage {
        ServerMessage::PlayerJoined { player }
    }

    fn left(player_id: PlayerId, final_seq: u64) -> ServerMessage {
        ServerMessage::PlayerLeft {
            player_id,
            epoch: Some(1),
            final_seq: Some(final_seq),
        }
    }

    fn gap(from_player: PlayerId, from_seq: u64, to_seq: u64) -> ServerMessage {
        ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
            gaps: vec![DeliveryGap {
                from_player,
                epoch: 1,
                from_seq,
                to_seq,
                reason: DeliveryGapReason::VolatileDropped,
            }],
            ..Default::default()
        }))
    }

    fn server_frame(
        delivery: CompactDelivery,
        sender_index: u32,
        seq: u64,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut wire = Vec::new();
        encode_compact_server_frame(
            &CompactServerFrame::Broadcast {
                encoding: GameDataEncoding::MessagePack,
                delivery,
                sender_index,
                seq,
                codec: None,
                payload,
            },
            &mut wire,
        )
        .expect("server frame");
        wire
    }

    fn binary_body(frame: Message) -> Vec<u8> {
        match frame {
            Message::Binary(bytes) => bytes.to_vec(),
            other => panic!("expected a binary frame, got {other:?}"),
        }
    }

    fn text(message: &ServerMessage) -> Result<Message, tokio_tungstenite::tungstenite::Error> {
        Ok(Message::Text(
            serde_json::to_string(message)
                .expect("server message")
                .into(),
        ))
    }

    /// The MessagePack ledger of `sender`'s ledger seq `seq`.
    fn ledger(sender: &str, seq: u64) -> Vec<u8> {
        binary_body(
            MessagePackOutgoingLedger::new(sender, 96)
                .expect("ledger")
                .encode(seq)
                .0,
        )
    }

    fn room_joined(current_players: Vec<PlayerInfo>) -> ServerMessage {
        ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
            room_id: PlayerId::from_u128(100),
            room_code: "AAA000".to_string(),
            player_id: PlayerId::from_u128(101),
            game_name: "capacity".to_string(),
            max_players: 4,
            supports_authority: false,
            current_players,
            is_authority: false,
            lobby_state: LobbyState::Lobby,
            ready_players: Vec::new(),
            relay_type: "websocket".to_string(),
            current_spectators: Vec::new(),
            ice_servers: Vec::new(),
            reconnection_token: None,
        }))
    }

    fn reconnected(current_players: Vec<PlayerInfo>) -> ServerMessage {
        ServerMessage::Reconnected(Box::new(ReconnectedPayload {
            room_id: PlayerId::from_u128(100),
            room_code: "AAA000".to_string(),
            player_id: PlayerId::from_u128(101),
            game_name: "capacity".to_string(),
            max_players: 4,
            supports_authority: false,
            current_players,
            is_authority: false,
            lobby_state: LobbyState::Lobby,
            ready_players: Vec::new(),
            relay_type: "websocket".to_string(),
            current_spectators: Vec::new(),
            ice_servers: Vec::new(),
            missed_events: Vec::new(),
            replay: None,
            sender_watermarks: Vec::new(),
            reconnection_token: None,
        }))
    }

    /// #2049: every compact ledger frame is one compact client frame: the
    /// header names MessagePack and the cell's class, a `latest` frame
    /// carries its key, and the payload is exactly the `v3-msgpack` ledger
    /// of `payload_bytes`. The application bytes are the payload alone.
    #[test]
    fn compact_ledger_frames_wrap_the_message_pack_ledger() {
        for payload_bytes in [42, 96, 255, 1_024, 65_545] {
            let ledger = MessagePackOutgoingLedger::new("r0p0", payload_bytes).expect("ledger");
            for (delivery, header, key_bytes) in [
                (CompactDelivery::Reliable, 0x04, 0),
                (CompactDelivery::Volatile, 0x06, 0),
                (CompactDelivery::Latest { key: 0 }, 0x05, 1),
                (CompactDelivery::Latest { key: 127 }, 0x05, 1),
                (CompactDelivery::Latest { key: 128 }, 0x05, 2),
                (CompactDelivery::Latest { key: u32::MAX }, 0x05, 5),
            ] {
                for seq in [0, 1, 300, u64::MAX] {
                    let (frame, application_bytes) =
                        ledger.encode_compact(seq, delivery).expect("compact frame");
                    assert_eq!(application_bytes, u64::from(payload_bytes));
                    let wire = binary_body(frame);
                    assert_eq!(wire[0], header, "{delivery:?}");
                    assert_eq!(wire.len(), 1 + key_bytes + count_usize(payload_bytes));
                    let decoded = decode_compact_client_frame(&wire).expect("valid client frame");
                    let CompactClientFrame::Broadcast {
                        encoding,
                        delivery: decoded_delivery,
                        codec: None,
                        payload,
                    } = decoded
                    else {
                        panic!("a broadcast frame: {decoded:?}");
                    };
                    assert_eq!(encoding, GameDataEncoding::MessagePack);
                    assert_eq!(decoded_delivery, delivery);
                    assert_eq!(payload, binary_body(ledger.encode(seq).0));
                    assert_eq!(decode_message_pack_ledger(payload), Some(("r0p0", seq)));
                }
            }
        }
        // The documented golden: a `latest` MessagePack frame with key 7.
        let ledger = MessagePackOutgoingLedger::new("r0p0", 42).expect("ledger");
        let wire = binary_body(
            ledger
                .encode_compact(0, CompactDelivery::Latest { key: 7 })
                .expect("compact frame")
                .0,
        );
        assert_eq!(wire[..2], [0x05, 0x07]);
    }

    /// #2051 window 16: before the epoch, a `zstd_stream` session reads its
    /// `PlayerJoined` frames until its table names the whole room, and no
    /// frame past that; then every other member gets a primed decoder, and
    /// a stream that ends first is a disconnect.
    #[tokio::test]
    async fn a_stream_session_learns_its_roster_before_the_epoch() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PlayerId::from_u128);
        let joined = |id, index| {
            let message = ServerMessage::PlayerJoined {
                player: player(id, Some(index), None),
            };
            Ok(Message::Text(
                serde_json::to_string(&message)
                    .expect("PlayerJoined")
                    .into(),
            ))
        };
        let unread = || Ok(Message::Text("unread".into()));
        let mut table = CompactSenderTable::from_snapshot(&[
            player(a, Some(0), None),
            player(b, Some(1), None),
        ])
        .expect("snapshot");
        let mut frames = futures_util::stream::iter(vec![joined(c, 2), joined(d, 3), unread()]);
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::new());
        let log = Arc::new(EventLog::new());
        let experiment = ExperimentContext {
            active: false,
            opaque_sender: false,
            message_pack: false,
        };
        let recipient = ReceiptName::from("r0p0");
        assert!(
            learn_roster(
                &mut frames,
                &mut table,
                4,
                &recipient,
                &registry,
                &log,
                experiment
            )
            .await
        );
        assert_eq!(table.members(), 4);
        assert_eq!(table.highest_index(), Some(3));
        assert_eq!(
            frames.next().await.map(|frame| frame.expect("frame")),
            Some(unread().expect("frame")),
            "the roster read stops at the last join"
        );
        table.prime_stream_decoders(a).expect("prime");
        let mut primed: Vec<_> = table.streams.keys().copied().collect();
        primed.sort_unstable();
        assert_eq!(primed, [1, 2, 3], "no decoder for the session's own index");

        // A stream that ends before the room is complete is a disconnect.
        let mut table =
            CompactSenderTable::from_snapshot(&[player(a, Some(0), None)]).expect("snapshot");
        let mut frames = futures_util::stream::iter(vec![joined(b, 1)]);
        assert!(
            !learn_roster(
                &mut frames,
                &mut table,
                3,
                &recipient,
                &registry,
                &log,
                experiment
            )
            .await
        );
        let records = log.take_records();
        assert_eq!(records.disconnects.len(), 1);
        assert!(records.faults.is_empty(), "{:?}", records.faults);
    }

    /// #2049: the sender-index table follows the documented client rules: a
    /// snapshot names every index, announcements add to it, a departed
    /// index retires once frames, gaps or the snapshot tail cover
    /// `final_seq`, a reconnect retires the old index at the first frame
    /// with the new one, a room change clears it, and an unknown index is a
    /// violation.
    #[test]
    fn the_sender_index_table_follows_the_client_rules() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PlayerId::from_u128);

        // A snapshot needs every index, each once.
        let missing =
            CompactSenderTable::from_snapshot(&[player(a, Some(0), None), player(b, None, None)])
                .expect_err("a member without an index");
        assert!(missing.contains("without a sender_index"), "{missing}");
        let repeated = CompactSenderTable::from_snapshot(&[
            player(a, Some(0), None),
            player(b, Some(0), None),
        ])
        .expect_err("a repeated index");
        assert!(repeated.contains("repeats sender_index 0"), "{repeated}");

        let mut table = CompactSenderTable::from_snapshot(&[
            player(a, Some(0), None),
            player(b, Some(1), Some(5)),
        ])
        .expect("snapshot");
        assert_eq!(table.indexes(), BTreeMap::from([(0, a), (1, b)]));
        assert_eq!(table.resolve(0, 1), Ok(a));
        let unknown = table.resolve(7, 1).expect_err("an unannounced index");
        assert!(unknown.contains("sender_index 7"), "{unknown}");

        // Announcements add; a repeat must name the same player.
        table
            .observe(&joined(player(c, Some(2), None)))
            .expect("PlayerJoined");
        table
            .observe(&joined(player(c, Some(2), None)))
            .expect("repeated PlayerJoined");
        assert_eq!(table.resolve(2, 1), Ok(c));
        let conflict = table
            .observe(&joined(player(d, Some(2), None)))
            .expect_err("a reused index");
        assert!(conflict.contains("sender_index 2"), "{conflict}");
        let bare = table
            .observe(&joined(player(d, None, None)))
            .expect_err("PlayerJoined without an index");
        assert!(bare.contains("without a sender_index"), "{bare}");

        // b's snapshot tail (5) already covers its final_seq: it retires at
        // once. a's frames still owe seq 2..=3.
        table.observe(&left(b, 5)).expect("PlayerLeft b");
        assert!(table.resolve(1, 6).is_err(), "b retired at its tail");
        table.observe(&left(a, 3)).expect("PlayerLeft a");
        assert_eq!(table.resolve(0, 2), Ok(a), "priority control overtook data");
        assert_eq!(table.resolve(0, 3), Ok(a));
        assert!(table.resolve(0, 4).is_err(), "a retired at final_seq");

        // A gap can cover the rest; final_seq 0 retires at once.
        table.observe(&left(c, 9)).expect("PlayerLeft c");
        assert_eq!(table.resolve(2, 2), Ok(c));
        table.observe(&gap(c, 3, 9)).expect("gap report");
        assert!(
            table.resolve(2, 9).is_err(),
            "the gap covered c's final_seq"
        );
        table
            .observe(&joined(player(d, Some(3), None)))
            .expect("PlayerJoined d");
        table.observe(&left(d, 0)).expect("PlayerLeft d");
        assert!(table.indexes().is_empty(), "{:?}", table.indexes());

        // A reconnect keeps the old index for old data, then retires it at
        // the first frame with the new index.
        let mut table =
            CompactSenderTable::from_snapshot(&[player(a, Some(4), None)]).expect("snapshot");
        table
            .observe(&ServerMessage::PlayerReconnected {
                player_id: a,
                epoch: Some(2),
                sender_index: Some(5),
                player: None,
            })
            .expect("PlayerReconnected");
        assert_eq!(
            table.resolve(4, 8),
            Ok(a),
            "old incarnation data keeps its index"
        );
        assert_eq!(table.resolve(5, 1), Ok(a));
        assert!(table.resolve(4, 9).is_err(), "the old index retired");
        let bare = table
            .observe(&ServerMessage::PlayerReconnected {
                player_id: a,
                epoch: Some(3),
                sender_index: None,
                player: None,
            })
            .expect_err("PlayerReconnected without an index");
        assert!(bare.contains("without a sender_index"), "{bare}");

        // A room change clears the table; text game data is a violation.
        table.observe(&ServerMessage::RoomLeft).expect("RoomLeft");
        assert!(table.indexes().is_empty());
        let text = table
            .observe(&ServerMessage::GameData {
                from_player: a,
                data: json!({}),
                seq: Some(1),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
            })
            .expect_err("text game data");
        assert!(text.contains("compact recipient"), "{text}");
    }

    /// #2049: priority control can overtake queued data, so the gap for a
    /// departed sender's `final_seq` and its `PlayerLeft` can arrive before
    /// a lower queued frame. The index stays until frames and gaps cover
    /// every sequence through `final_seq` with no hole; then it retires.
    #[test]
    fn departed_senders_retire_only_after_contiguous_coverage() {
        let [a, b] = [1, 2].map(PlayerId::from_u128);
        let mut table = CompactSenderTable::from_snapshot(&[
            player(a, Some(0), None),
            player(b, Some(1), None),
        ])
        .expect("snapshot");

        // a: frame 1, then the gap for seq 3 and PlayerLeft overtake the
        // queued frame 2.
        assert_eq!(table.resolve(0, 1), Ok(a));
        table.observe(&gap(a, 3, 3)).expect("gap for final_seq");
        table.observe(&left(a, 3)).expect("PlayerLeft a");
        assert_eq!(table.indexes().get(&0), Some(&a), "seq 2 is still owed");
        assert_eq!(table.resolve(0, 2), Ok(a), "the queued frame drains");
        assert_eq!(table.indexes().get(&0), None, "seq 1..=3 are covered");

        // b: held ranges above several holes join the coverage as each
        // hole closes.
        table.observe(&gap(b, 5, 6)).expect("gap 5..=6");
        table.observe(&gap(b, 3, 3)).expect("gap 3");
        table.observe(&left(b, 6)).expect("PlayerLeft b");
        for seq in [1, 2] {
            assert_eq!(table.resolve(1, seq), Ok(b), "seq {seq}");
            assert_eq!(table.indexes().get(&1), Some(&b), "seq 4 is still owed");
        }
        assert_eq!(table.resolve(1, 4), Ok(b));
        assert!(table.indexes().is_empty(), "{:?}", table.indexes());
    }

    /// #2049: a departed sender's `final_seq` bounds its stream. A frame or
    /// a gap past it is a fault before it changes the table or records
    /// evidence. Frames and gaps at or below it stay valid while the index
    /// drains.
    #[tokio::test]
    async fn departed_senders_refuse_frames_and_gaps_past_final_seq() {
        let a = PlayerId::from_u128(1);
        let mut table =
            CompactSenderTable::from_snapshot(&[player(a, Some(0), None)]).expect("snapshot");
        assert_eq!(table.resolve(0, 1), Ok(a));
        table.observe(&left(a, 3)).expect("PlayerLeft a");
        let frame = table.resolve(0, 4).expect_err("a frame past final_seq");
        assert!(frame.contains("final_seq 3"), "{frame}");
        let report = table
            .observe(&gap(a, 2, 4))
            .expect_err("a gap past final_seq");
        assert!(report.contains("final_seq 3"), "{report}");
        // Neither refusal covered seq 2 or 3: the index still drains.
        assert_eq!(table.resolve(0, 2), Ok(a));
        table.observe(&gap(a, 3, 3)).expect("a gap at final_seq");
        assert!(table.indexes().is_empty(), "{:?}", table.indexes());

        // In a session, each refusal is a fault that ends it, with no
        // receipt and no gap evidence.
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry =
            Arc::new(dashmap::DashMap::from_iter([(a, ("r0p0".into(), 1))]));
        let past_frame = Message::Binary(
            server_frame(CompactDelivery::Reliable, 0, 4, &ledger("r0p0", 3)).into(),
        );
        for (frame, detail) in [
            (Ok(past_frame), "compact frame (seq 4)"),
            (text(&gap(a, 2, 4)), "DeliveryReport gap (2..=4)"),
        ] {
            let mut table = CompactSenderTable::from_snapshot(&[player(a, Some(0), None)])
                .expect("snapshot")
                .expecting(ExpectedCompactDelivery::new(DeliveryClass::Reliable, 1));
            table.observe(&left(a, 3)).expect("PlayerLeft a");
            let log = Arc::new(EventLog::new());
            let survived = handle_compact_inbound(
                &recipient,
                frame,
                &mut table,
                &registry,
                Instant::now(),
                &log,
                NO_EXPERIMENT,
            )
            .await;
            assert!(!survived, "{detail}");
            let records = log.take_records();
            assert!(records.receipts.is_empty(), "{detail}");
            assert!(records.gaps.is_empty(), "{detail}");
            assert_eq!(records.faults.len(), 1, "{:?}", records.faults);
            let fault = serde_json::to_value(&records.faults[0]).expect("fault JSON");
            assert_eq!(fault["kind"], "malformed_server_frame", "{fault}");
            assert!(fault.to_string().contains(detail), "{fault}");
        }
    }

    /// #2049: a snapshot in a live session (`RoomJoined`, `Reconnected`)
    /// replaces the senders but keeps the run's expected delivery, so the
    /// next valid frame records a receipt.
    #[tokio::test]
    async fn compact_snapshots_keep_the_runs_expected_delivery() {
        let [a, b] = [1, 2].map(PlayerId::from_u128);
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([
            (a, ("r0p0".into(), 1)),
            (b, ("r0p2".into(), 1)),
        ]));
        let members = vec![player(a, Some(0), None), player(b, Some(1), None)];
        for snapshot in [room_joined(members.clone()), reconnected(members)] {
            let mut table = CompactSenderTable::from_snapshot(&[player(a, Some(0), None)])
                .expect("snapshot")
                .expecting(ExpectedCompactDelivery::new(DeliveryClass::Reliable, 1));
            let log = Arc::new(EventLog::new());
            let epoch = Instant::now();
            for frame in [
                text(&snapshot),
                Ok(Message::Binary(
                    server_frame(CompactDelivery::Reliable, 1, 1, &ledger("r0p2", 0)).into(),
                )),
            ] {
                let survived = handle_compact_inbound(
                    &recipient,
                    frame,
                    &mut table,
                    &registry,
                    epoch,
                    &log,
                    NO_EXPERIMENT,
                )
                .await;
                assert!(survived, "{:?}", log.take_records().faults);
            }
            assert_eq!(table.indexes(), BTreeMap::from([(0, a), (1, b)]));
            let records = log.take_records();
            assert!(records.faults.is_empty(), "{:?}", records.faults);
            assert_eq!(records.receipts.len(), 1);
            assert_eq!(records.receipts[0].sender.as_str(), "r0p2");
        }
    }

    /// #2049: the delivery class needs no ledger. A frame of the wrong class
    /// is a fault before its index resolves, even when its payload is no
    /// ledger. A non-ledger payload of the right class keeps its byte
    /// evidence as unidentified game data; for `latest`, only the class can
    /// be checked without the ledger seq.
    #[tokio::test]
    async fn compact_frames_without_a_ledger_still_carry_the_runs_class() {
        let player_id = PlayerId::from_u128(1);
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([(
            player_id,
            ("r0p0".into(), 1),
        )]));
        let not_a_ledger = rmp_serde::to_vec_named(&json!({"x": 1})).expect("MessagePack");
        for (class, delivery, survives, kind) in [
            (
                DeliveryClass::Reliable,
                CompactDelivery::Volatile,
                false,
                "malformed_server_frame",
            ),
            (
                DeliveryClass::Reliable,
                CompactDelivery::Latest { key: 0 },
                false,
                "malformed_server_frame",
            ),
            (
                DeliveryClass::Latest,
                CompactDelivery::Reliable,
                false,
                "malformed_server_frame",
            ),
            (
                DeliveryClass::Volatile,
                CompactDelivery::Reliable,
                false,
                "malformed_server_frame",
            ),
            (
                DeliveryClass::Reliable,
                CompactDelivery::Reliable,
                true,
                "unidentified_game_data",
            ),
            (
                DeliveryClass::Latest,
                CompactDelivery::Latest { key: 3 },
                true,
                "unidentified_game_data",
            ),
            (
                DeliveryClass::Volatile,
                CompactDelivery::Volatile,
                true,
                "unidentified_game_data",
            ),
        ] {
            // final_seq 1: a frame that resolves the index retires it.
            let mut table = CompactSenderTable::from_snapshot(&[player(player_id, Some(0), None)])
                .expect("snapshot")
                .expecting(ExpectedCompactDelivery::new(class, 4));
            table.observe(&left(player_id, 1)).expect("PlayerLeft");
            let log = Arc::new(EventLog::new());
            let survived = handle_compact_inbound(
                &recipient,
                Ok(Message::Binary(
                    server_frame(delivery, 0, 1, &not_a_ledger).into(),
                )),
                &mut table,
                &registry,
                Instant::now(),
                &log,
                NO_EXPERIMENT,
            )
            .await;
            let context = format!("{class:?}, {delivery:?}");
            assert_eq!(survived, survives, "{context}");
            assert_eq!(
                table.indexes().is_empty(),
                survives,
                "{context}: only a frame of the right class resolves its index"
            );
            let records = log.take_records();
            assert!(records.receipts.is_empty(), "{context}");
            assert_eq!(records.faults.len(), 1, "{context}: {:?}", records.faults);
            let fault = serde_json::to_value(&records.faults[0]).expect("fault JSON");
            assert_eq!(fault["kind"], kind, "{context}: {fault}");
        }
    }

    /// #2049: a compact server frame records one exact receipt through the
    /// session's table and the shared registry: the registered sender and
    /// incarnation, the ledger sequence, the frame's server stamp, the
    /// MessagePack payload as the application bytes, and the whole frame as
    /// the frame body. Announcements and gap reports stay JSON text.
    #[tokio::test]
    async fn compact_frames_record_exact_receipts_through_the_index_table() {
        let first = PlayerId::new_v4();
        let joiner = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([
            (first, ("r0p0".into(), 2)),
            (joiner, ("r0p2".into(), 1)),
        ]));
        let mut table =
            CompactSenderTable::from_snapshot(&[player(first, Some(3), None)]).expect("snapshot");
        let epoch = Instant::now();
        let log = Arc::new(EventLog::new());
        let text = |message: &ServerMessage| {
            Ok(Message::Text(
                serde_json::to_string(message).unwrap().into(),
            ))
        };
        assert!(
            handle_compact_inbound(
                &recipient,
                text(&joined(player(joiner, Some(130), None))),
                &mut table,
                &registry,
                epoch,
                &log,
                NO_EXPERIMENT,
            )
            .await
        );
        let mut expected = Vec::new();
        // A run has one class; each frame here sets the class it was sent
        // with. Latest: ledger seq 7 with 8 keys per sender is key 7.
        for (index, sender, seq, delivery, class, keys) in [
            (
                3,
                "r0p0",
                0,
                CompactDelivery::Reliable,
                DeliveryClass::Reliable,
                1,
            ),
            (
                130,
                "r0p2",
                7,
                CompactDelivery::Latest { key: 7 },
                DeliveryClass::Latest,
                8,
            ),
            (
                3,
                "r0p0",
                1,
                CompactDelivery::Volatile,
                DeliveryClass::Volatile,
                1,
            ),
        ] {
            table.expected = Some(ExpectedCompactDelivery::new(class, keys));
            let ledger = MessagePackOutgoingLedger::new(sender, 96).expect("ledger");
            let payload = binary_body(ledger.encode(seq).0);
            let wire = server_frame(delivery, index, seq + 1, &payload);
            expected.push((sender, seq, count_u64(wire.len())));
            assert!(
                handle_compact_inbound(
                    &recipient,
                    Ok(Message::Binary(wire.into())),
                    &mut table,
                    &registry,
                    epoch,
                    &log,
                    NO_EXPERIMENT,
                )
                .await
            );
        }
        assert!(
            handle_compact_inbound(
                &recipient,
                text(&gap(first, 3, 4)),
                &mut table,
                &registry,
                epoch,
                &log,
                NO_EXPERIMENT,
            )
            .await
        );
        let records = log.take_records();
        assert!(records.faults.is_empty(), "{:?}", records.faults);
        assert_eq!(records.receipts.len(), 3);
        for (receipt, (sender, seq, frame_bytes)) in records.receipts.iter().zip(expected) {
            assert_eq!(receipt.recipient, recipient);
            assert_eq!(receipt.sender.as_str(), sender);
            assert_eq!(receipt.seq, seq);
            assert_eq!(receipt.server_seq, seq + 1);
            assert_eq!(receipt.epoch, if sender == "r0p0" { 2 } else { 1 });
            assert_eq!(receipt.application_bytes, 96);
            assert_eq!(receipt.encoded_frame_body_bytes, frame_bytes);
        }
        // Index 130 is a two-byte varint, and `latest` adds its key.
        assert_eq!(
            records.receipts[1].encoded_frame_body_bytes,
            1 + 2 + 1 + 1 + 96
        );
        assert_eq!(records.gaps.len(), 1);
        assert_eq!(
            (
                records.gaps[0].epoch,
                records.gaps[0].from_seq,
                records.gaps[0].to_seq
            ),
            (2, 3, 4)
        );
    }

    /// #2049: each compact frame must carry the run's delivery: its class,
    /// and for `latest` the key that the sender derives from the ledger seq.
    /// Any other delivery, or a session with no expected delivery, is a
    /// fault that ends the session, never a receipt.
    #[tokio::test]
    async fn compact_frames_must_carry_the_runs_delivery() {
        let player_id = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([(
            player_id,
            ("r0p0".into(), 1),
        )]));
        let epoch = Instant::now();
        let ledger = binary_body(
            MessagePackOutgoingLedger::new("r0p0", 96)
                .expect("ledger")
                .encode(5)
                .0,
        );
        let reliable = Some(ExpectedCompactDelivery::new(DeliveryClass::Reliable, 1));
        // Ledger seq 5 with 4 keys per sender is key 1.
        let latest = Some(ExpectedCompactDelivery::new(DeliveryClass::Latest, 4));
        for (expected, delivery, survives) in [
            (reliable, CompactDelivery::Reliable, true),
            (reliable, CompactDelivery::Volatile, false),
            (reliable, CompactDelivery::Latest { key: 1 }, false),
            (latest, CompactDelivery::Latest { key: 1 }, true),
            (latest, CompactDelivery::Latest { key: 2 }, false),
            (latest, CompactDelivery::Reliable, false),
            (None, CompactDelivery::Reliable, false),
        ] {
            let mut table = CompactSenderTable::from_snapshot(&[player(player_id, Some(0), None)])
                .expect("snapshot");
            table.expected = expected;
            let log = Arc::new(EventLog::new());
            let survived = handle_compact_inbound(
                &recipient,
                Ok(Message::Binary(
                    server_frame(delivery, 0, 6, &ledger).into(),
                )),
                &mut table,
                &registry,
                epoch,
                &log,
                NO_EXPERIMENT,
            )
            .await;
            let records = log.take_records();
            let context = format!("{expected:?}, {delivery:?}");
            assert_eq!(survived, survives, "{context}");
            assert_eq!(
                records.faults.is_empty(),
                survives,
                "{context}: {:?}",
                records.faults
            );
            assert_eq!(records.receipts.len(), usize::from(survives), "{context}");
        }
    }

    /// #2049: an unknown sender index, a malformed or addressed compact
    /// frame, a payload in another encoding, and a text `GameData` each break
    /// the compact wire contract: a recorded fault that ends the session,
    /// never a guessed receipt. A frame whose payload is no ledger keeps its
    /// byte evidence as unidentified game data.
    #[tokio::test]
    async fn compact_sessions_refuse_unknown_indexes_and_malformed_frames() {
        let player_id = PlayerId::new_v4();
        let recipient: ReceiptName = "r0p1".into();
        let registry: SenderRegistry = Arc::new(dashmap::DashMap::from_iter([(
            player_id,
            ("r0p0".into(), 1),
        )]));
        let epoch = Instant::now();
        let ledger = binary_body(
            MessagePackOutgoingLedger::new("r0p0", 96)
                .expect("ledger")
                .encode(0)
                .0,
        );
        let mut json_frame = Vec::new();
        encode_compact_server_frame(
            &CompactServerFrame::Broadcast {
                encoding: GameDataEncoding::Json,
                delivery: CompactDelivery::Reliable,
                sender_index: 0,
                seq: 1,
                codec: None,
                payload: br#"{"x":1}"#,
            },
            &mut json_frame,
        )
        .unwrap();
        let mut codec_frame = Vec::new();
        encode_compact_server_frame(
            &CompactServerFrame::Broadcast {
                encoding: GameDataEncoding::MessagePack,
                delivery: CompactDelivery::Reliable,
                sender_index: 0,
                seq: 1,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: &ledger,
            },
            &mut codec_frame,
        )
        .unwrap();
        let mut addressed = Vec::new();
        encode_compact_server_frame(
            &CompactServerFrame::Addressed {
                encoding: GameDataEncoding::MessagePack,
                sender_index: 0,
                receipt: 1,
                codec: None,
                payload: &ledger,
            },
            &mut addressed,
        )
        .unwrap();
        let text_game_data = serde_json::to_string(&ServerMessage::GameData {
            from_player: player_id,
            data: json!({"ledger_sender": "r0p0", "padding": "", "seq": 0}),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
        })
        .unwrap();
        let not_a_ledger = rmp_serde::to_vec_named(&json!({"x": 1})).unwrap();
        for (frame, survives, expected, detail) in [
            (
                Message::Binary(server_frame(CompactDelivery::Reliable, 9, 1, &ledger).into()),
                false,
                "malformed_server_frame",
                "sender_index 9",
            ),
            (
                Message::Binary(vec![0xff].into()),
                false,
                "malformed_server_frame",
                "is reserved",
            ),
            (
                Message::Binary(json_frame.into()),
                false,
                "malformed_server_frame",
                "Json payload",
            ),
            (
                Message::Binary(addressed.into()),
                false,
                "malformed_server_frame",
                "addressed",
            ),
            (
                Message::Binary(codec_frame.into()),
                false,
                "malformed_server_frame",
                "codec frame",
            ),
            (
                Message::Text(text_game_data.into()),
                false,
                "malformed_server_frame",
                "compact recipient",
            ),
            (
                Message::Binary(
                    server_frame(CompactDelivery::Reliable, 0, 1, &not_a_ledger).into(),
                ),
                true,
                "unidentified_game_data",
                "ledger identity",
            ),
        ] {
            let mut table = CompactSenderTable::from_snapshot(&[player(player_id, Some(0), None)])
                .expect("snapshot")
                .expecting(ExpectedCompactDelivery::new(DeliveryClass::Reliable, 1));
            let log = Arc::new(EventLog::new());
            let survived = handle_compact_inbound(
                &recipient,
                Ok(frame),
                &mut table,
                &registry,
                epoch,
                &log,
                NO_EXPERIMENT,
            )
            .await;
            assert_eq!(survived, survives, "{expected}: {detail}");
            let records = log.take_records();
            assert!(records.receipts.is_empty());
            assert_eq!(records.faults.len(), 1, "{:?}", records.faults);
            let fault = serde_json::to_value(&records.faults[0]).unwrap();
            assert_eq!(fault["kind"], expected, "{fault}");
            assert!(fault.to_string().contains(detail), "{fault}");
        }
    }
}
