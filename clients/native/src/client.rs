//! Orchestrator: drives one full protocol-v3 client lifecycle.
//!
//! # Flow (`docs/protocol.md` "Protocol v3 additions")
//!
//! 1. **Connect + Authenticate** — `protocol_version`, `supported_transports`,
//!    `supported_topologies` are advertised only in v3 mode (`--protocol-version 2`
//!    omits all of them, producing a pure-v2 `Authenticate`). The server answers
//!    `Authenticated` then `ProtocolInfo` (with the negotiated version on v3).
//! 2. **Room** — `JoinRoom` with no code creates a room (the creator's
//!    `room_created` stdout event carries the code for sibling processes);
//!    `--join-code` joins by code with `join_only`, so an unresolvable code
//!    is refused `ROOM_NOT_FOUND` instead of silently creating a room
//!    (issue #630).
//! 3. **Ready barrier** — once `--peers N` members are present, send
//!    `PlayerReady`. The lobby no longer auto-starts on a full ready set:
//!    finalization is driven by an explicit `StartGame`. When every current
//!    member is ready — recomputed from the authoritative `ready_players`
//!    snapshots over current membership, since a join invalidates a cached
//!    all-ready (no corrective broadcast) and a departure can restore it
//!    without one — the room creator sends that `StartGame`; joiners just
//!    await the broadcast it produces.
//! 4. **Finalize** — `GameStarting` (note our own `is_authority`), then every
//!    v3 recipient's authoritative `SessionPlan` (including explicit
//!    Relay/Relay plans with no peers).
//! 5. **P2P** — pair per `peers[].initiate` (`NewPeer` remains accepted for
//!    compatible servers), trickling ICE through `Signal`. The overall WebRTC
//!    transport status resolves under the transport-fallback contract when all
//!    expected pairs are connected (a departure that removes the last
//!    unconnected expected pair counts), or at `--p2p-timeout-secs`. Before that
//!    deadline, an incomplete pair can get configured, bounded coordinated
//!    rebuilds so an ICE-connected but stalled SCTP association cannot wedge
//!    forever. At resolution, `connected: true` iff at least one pair is
//!    connected at that moment; a zero-pair resolution also emits
//!    `fallback_engaged`. Membership churn reports later real state changes;
//!    unchanged states remain suppressed.
//! 6. **Relay floor** — `GameData` keeps flowing over the WebSocket before,
//!    during, and after P2P; `--relay-payload` exercises it explicitly.
//!
//! The orchestrator is a single task: WebSocket frames, engine callbacks
//! (via the [`EngineEvent`] channel), and timers are multiplexed with
//! `tokio::select!`, so all bookkeeping is lock-free and every stdout event is
//! emitted in causal order. When its absolute deadline is representable, the
//! binary-wide `--max-runtime-secs` watchdog in `main` bounds every await in
//! this module; larger accepted values remain beyond the process lifetime.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use rtc::peer_connection::transport::RTCSctpAssociationStats;
use serde_json::json;
use signal_fish_server::protocol::{
    ClientMessage, DeliveryReportPayload, DirectEndpoint, ErrorCode, GameDataEncoding, IceServer,
    LobbyState, PlayerId, PlayerInfo, RoomId, RoomOperationId, RoomOperationRequest,
    RoomOperationResult, ServerMessage, SessionGeneration, Topology, Transport,
};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::{PeerConnection, RTCPeerConnectionState};

use crate::accountability::{DeliveryAccountability, GameDataDisposition};
use crate::cli::Cli;
use crate::deadline::Deadline;
use crate::engine::{
    CandidateApplyResult, Engine, EngineEvent, Negotiation, NegotiationCompletion,
    NegotiationReply, SelectedPairProbeResult, RELIABLE_LABEL, UNRELIABLE_LABEL,
};
use crate::events::{emit, Event, PlanPeer, SignalKind};
use crate::wire::{self, WsStream, HANDSHAKE_TIMEOUT};

/// All success criteria met within the run window.
pub const EXIT_SUCCESS: i32 = 0;
/// `--run-for-secs` elapsed with unmet success criteria.
pub const EXIT_CRITERIA_UNMET: i32 = 1;
/// The server broke the expected protocol flow (app-ID/join rejection, bad frame).
/// NOTE: clap also exits 2 on CLI-usage errors, before the event stream
/// starts (no `exiting` event on that path) — documented in the README.
pub const EXIT_PROTOCOL_ERROR: i32 = 2;
/// Transport-level failure (connect failed, socket died mid-session).
pub const EXIT_CONNECTION_ERROR: i32 = 3;
/// `--max-runtime-secs` watchdog fired (set by `main`, documented here).
pub const EXIT_HARD_TIMEOUT: i32 = 4;

/// Delay between the relay-probe trigger and the `--relay-payload` send,
/// letting the `SessionPlan` that immediately follows the trigger settle
/// first. The trigger is `GameStarting` — or, for a late joiner, entry into
/// the already-Finalized room (`GameStarting` pre-dates the join and is never
/// re-sent, so waiting for it would never fire the probe).
const RELAY_SEND_SETTLE: Duration = Duration::from_millis(250);

// A probe only enqueues local data. A stalled driver must release the
// orchestrator promptly so it can process relay traffic and keepalives.
const CHANNEL_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// Bounded retransmission of the unreliable exchange probe. The channel has
/// zero SCTP retransmits, so one allowed loss must not fail a healthy pair.
/// Reliable probes stay one-shot: their loss is a real fault.
const UNRELIABLE_EXCHANGE_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const MAX_UNRELIABLE_EXCHANGE_RETRIES: u8 = 8;
/// Private reliable-channel control message. An inbound unreliable probe is
/// not an acknowledgment of ours; this ack is the delivery signal.
const UNRELIABLE_PROBE_ACK: &str = r#"{"signal_fish_exchange_ack":"unreliable"}"#;

fn checked_deadline(start: Instant, duration: Duration) -> Instant {
    start.checked_add(duration).unwrap_or(start)
}

/// Grace period between meeting all success criteria and exiting, so the last
/// unreliable-channel sends are not torn down mid-flight for slower siblings.
const EXIT_LINGER: Duration = Duration::from_millis(250);

/*
    Exit checks must consume ready signaling without letting a continuous input
    stream postpone the run cutoff forever. An unread authoritative frame could
    invalidate the previous success criteria.
*/
const MAX_EXIT_SERVER_FRAMES: usize = 256;
/// Poll cadence for an optional harness-controlled success release file.
const SUCCESS_RELEASE_POLL: Duration = Duration::from_millis(100);
/// Poll cadence for selected ICE-pair evidence after a physical link opens.
///
/// This is intentionally a cadence, not a separate timeout. A clean exit keeps
/// the evidence as a postcondition until the existing run deadline, while
/// gameplay exchange proceeds as soon as both data channels open.
const SELECTED_PAIR_POLL: Duration = Duration::from_millis(10);

/// Defensive bounds for signals that legitimately race a held/current planned
/// peer's local engine creation. Authoritative plan-before-signal ordering
/// makes buffering rare; bounds keep a malicious same-room endpoint from
/// turning that race seam into unbounded memory growth.
const MAX_PENDING_SIGNALS_PER_PEER: usize = 32;
const MAX_PENDING_SIGNALS_TOTAL: usize = 128;

/// Retry early enough to leave the original P2P window useful, while allowing
/// ordinary ICE/DTLS/SCTP setup to settle first. The 15-second ceiling is also
/// deliberately puts long-window retries beyond the nightly netem harness's
/// 10-second loss window.
fn p2p_retry_delay(p2p_timeout_secs: u64) -> Duration {
    Duration::from_secs((p2p_timeout_secs / 2).clamp(1, 15))
}

#[derive(Default)]
struct SelectedPairEvidence {
    pending: BTreeSet<PlayerId>,
    in_flight: BTreeSet<PlayerId>,
    poll_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedPairProbeDisposition {
    Ignore,
    Retry,
    Observed,
}

impl SelectedPairEvidence {
    fn require(&mut self, peer: PlayerId) {
        self.pending.insert(peer);
    }

    fn begin_probe(&mut self, peer: PlayerId) -> bool {
        self.pending.contains(&peer) && self.in_flight.insert(peer)
    }

    fn clear(&mut self, peer: PlayerId) {
        self.pending.remove(&peer);
        self.in_flight.remove(&peer);
        if self.pending.is_empty() {
            self.poll_at = None;
        }
    }

    fn complete_probe(
        &mut self,
        peer: PlayerId,
        completed_at: Instant,
        evidence_deadline: Option<Instant>,
        selected: bool,
    ) -> SelectedPairProbeDisposition {
        self.in_flight.remove(&peer);
        if !self.pending.contains(&peer)
            || evidence_deadline.is_some_and(|deadline| completed_at >= deadline)
        {
            return SelectedPairProbeDisposition::Ignore;
        }
        if selected {
            self.clear(peer);
            return SelectedPairProbeDisposition::Observed;
        }
        let retry_at = checked_deadline(completed_at, SELECTED_PAIR_POLL);
        self.poll_at = Some(
            self.poll_at
                .map_or(retry_at, |current| current.min(retry_at)),
        );
        SelectedPairProbeDisposition::Retry
    }

    fn probe_unavailable(&mut self, peer: PlayerId, now: Instant) {
        self.in_flight.remove(&peer);
        if self.pending.contains(&peer) {
            let retry_at = checked_deadline(now, SELECTED_PAIR_POLL);
            self.poll_at = Some(
                self.poll_at
                    .map_or(retry_at, |current| current.min(retry_at)),
            );
        }
    }

    fn take_due(&mut self, now: Instant) -> Vec<PlayerId> {
        if self.poll_at.is_none_or(|at| now < at) {
            return Vec::new();
        }
        self.poll_at = None;
        self.pending.difference(&self.in_flight).copied().collect()
    }

    fn append_unmet(&self, unmet: &mut Vec<String>) {
        for peer in &self.pending {
            unmet.push(format!("selected ICE pair evidence pending for {peer}"));
        }
    }
}

fn take_ready_selected_pair_probes(
    receiver: &mut mpsc::UnboundedReceiver<SelectedPairProbeResult>,
) -> Vec<SelectedPairProbeResult> {
    std::iter::from_fn(|| match receiver.try_recv() {
        Ok(result) => Some(result),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            tracing::debug!("selected-pair probe result channel disconnected");
            None
        }
    })
    .collect()
}

fn apply_selected_pair_probes_before_run_deadline(
    ready: Vec<SelectedPairProbeResult>,
    mut apply: impl FnMut(SelectedPairProbeResult),
    now: Instant,
    run_deadline: impl Into<Deadline>,
) -> bool {
    let run_deadline = run_deadline.into();
    for result in ready {
        apply(result);
    }
    run_deadline.is_due(now)
}

fn selected_pair_evidence_deadline(
    run_deadline: impl Into<Deadline>,
    success_criteria_reported: bool,
) -> Option<Instant> {
    let run_deadline = run_deadline.into();
    (!success_criteria_reported)
        .then(|| run_deadline.finite())
        .flatten()
}

fn retryable_missing_peers(
    expected: &BTreeSet<PlayerId>,
    connected: &BTreeSet<PlayerId>,
    attempts: &BTreeMap<PlayerId, u8>,
    retry_count: u8,
) -> Vec<PlayerId> {
    expected
        .difference(connected)
        .copied()
        .filter(|peer| attempts.get(peer).copied().unwrap_or(0) < retry_count)
        .collect()
}

fn automatic_p2p_retry_count(rebuild_configured: bool, retry_count: u8) -> u8 {
    retry_count.saturating_sub(u8::from(rebuild_configured))
}

fn validate_p2p_rebuild_retry_count(
    rebuild_configured: bool,
    retry_count: u8,
) -> Result<(), &'static str> {
    if rebuild_configured && retry_count == 0 {
        Err("--p2p-rebuild-release-file requires a nonzero --p2p-retry-count")
    } else {
        Ok(())
    }
}

fn is_coordinated_p2p_rebuild_attempt(
    rebuild_configured: bool,
    attempt: u8,
    retry_count: u8,
) -> bool {
    rebuild_configured && retry_count > 0 && attempt == retry_count
}

fn signal_for_retry_attempt(signal: serde_json::Value, attempt: u8) -> Option<serde_json::Value> {
    if SignalKind::classify(&signal) == SignalKind::PairRetry {
        return Some(signal);
    }
    if attempt == 0 {
        return signal.get("RetrySignal").is_none().then_some(signal);
    }
    let envelope = signal.as_object()?;
    if envelope.len() != 1 {
        return None;
    }
    let envelope = envelope.get("RetrySignal")?.as_object()?;
    if envelope.len() != 2 || envelope.get("attempt")?.as_u64()? != u64::from(attempt) {
        return None;
    }
    let inner = envelope.get("signal")?;
    matches!(
        SignalKind::classify(inner),
        SignalKind::Offer | SignalKind::Answer | SignalKind::IceCandidate
    )
    .then(|| inner.clone())
}

fn wrap_retry_signal(signal: serde_json::Value, attempt: u8) -> serde_json::Value {
    if attempt == 0 || SignalKind::classify(&signal) == SignalKind::PairRetry {
        signal
    } else {
        json!({ "RetrySignal": { "attempt": attempt, "signal": signal } })
    }
}

fn is_exchange_probe(peer: PlayerId, label: &str, text: &str) -> bool {
    if label != RELIABLE_LABEL && label != UNRELIABLE_LABEL {
        return false;
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    payload.get("from").and_then(serde_json::Value::as_str) == Some(peer.to_string().as_str())
        && payload.get("channel").and_then(serde_json::Value::as_str) == Some(label)
        && payload.get("seq").and_then(serde_json::Value::as_f64) == Some(0.0)
}

fn is_exchange_ack(text: &str) -> bool {
    text == UNRELIABLE_PROBE_ACK
}

/// Replace only an exact new Godot unreliable send retired before selection.
fn expired_untransmitted_probe(
    before: &RTCSctpAssociationStats,
    after: &RTCSctpAssociationStats,
) -> bool {
    let Some(next_id) = before
        .last_enqueued_message
        .map_or(Some(0), |prior| prior.message_id.checked_add(1))
    else {
        return false;
    };
    after.last_abandoned_message.is_some_and(|abandoned| {
        after.last_enqueued_message == Some(abandoned)
            && before.messages_abandoned.checked_add(1) == Some(after.messages_abandoned)
            && abandoned.message_id == next_id
            && abandoned.stream_id == 3
            && abandoned.unordered
            && abandoned.reliability == "lifetime"
            && !abandoned.transmission_selected
    })
}

type ProbeFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const GODOT_PROBE_MAX_ATTEMPTS: usize = 8;
const GODOT_PROBE_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Send a Godot exchange probe. A probe confirmed abandoned before
/// transmission is replaced; any other outcome keeps the ordinary one-shot
/// send. The closure form lets the focused regression drive the exact
/// before/after sequence without a live SCTP stack.
async fn replace_expired_godot_probe<'a, Send, Stats>(
    mut send: Send,
    mut stats: Stats,
    retry_delay: Duration,
) -> webrtc::error::Result<usize>
where
    Send: FnMut() -> ProbeFuture<'a, webrtc::error::Result<()>>,
    Stats: FnMut() -> ProbeFuture<'a, Option<RTCSctpAssociationStats>>,
{
    let mut sends = 0usize;
    for _ in 1..GODOT_PROBE_MAX_ATTEMPTS {
        let before = stats().await;
        send().await?;
        sends = sends.saturating_add(1);
        let Some(before) = before else {
            return Ok(sends);
        };
        // Sample after the one-millisecond lifetime. The transport must
        // record the abandonment itself before a replacement is permitted.
        tokio::time::sleep(retry_delay).await;
        let after = stats().await;
        if !after.is_some_and(|after| expired_untransmitted_probe(&before, &after)) {
            return Ok(sends);
        }
        tracing::info!("Replace a Godot interop probe expired before transmission");
    }
    send().await?;
    Ok(sends.saturating_add(1))
}

/// Run only for the interop probe. The enclosing physical-link send owns the
/// original deadline and aborts on retirement. A sample with uncertain
/// provenance leaves the ordinary one-shot outcome in force.
async fn send_godot_interop_probe(
    pc: &dyn PeerConnection,
    channel: &dyn DataChannel,
    text: &str,
) -> webrtc::error::Result<()> {
    let Some(sctp) = pc.sctp().await else {
        return channel.send_text(text).await;
    };
    let send = || -> ProbeFuture<'_, webrtc::error::Result<()>> {
        Box::pin(async move { channel.send_text(text).await })
    };
    let stats = || -> ProbeFuture<'_, Option<RTCSctpAssociationStats>> {
        let sctp = sctp.clone();
        Box::pin(async move { sctp.association_stats().await.ok().flatten() })
    };
    replace_expired_godot_probe(send, stats, GODOT_PROBE_RETRY_DELAY).await?;
    Ok(())
}

/// Logical exchange obligations survive transport and membership teardown.
/// Ordinary pair retries keep evidence; a room incarnation restore invalidates
/// current members' receipts and requires a new bidirectional exchange.
#[derive(Default)]
struct ExchangeLedger {
    obligations: BTreeSet<PlayerId>,
    sent: BTreeMap<PlayerId, BTreeSet<String>>,
    sent_on_current_link: BTreeMap<PlayerId, BTreeSet<String>>,
    received: BTreeMap<PlayerId, BTreeSet<String>>,
}

impl ExchangeLedger {
    fn note_connected(&mut self, peer: PlayerId) {
        self.obligations.insert(peer);
    }

    /// A restored player has a new room incarnation. Keep logical debt,
    /// but require fresh bidirectional traffic instead of old receipts.
    fn reset_incarnation(&mut self, peer: PlayerId) {
        self.sent.remove(&peer);
        self.sent_on_current_link.remove(&peer);
        self.received.remove(&peer);
    }

    #[cfg(test)]
    fn has_sent(&self, peer: PlayerId, label: &str) -> bool {
        self.sent
            .get(&peer)
            .is_some_and(|labels| labels.contains(label))
    }

    fn note_link_open(&mut self, peer: PlayerId) {
        self.sent_on_current_link.remove(&peer);
    }

    fn has_sent_on_current_link(&self, peer: PlayerId, label: &str) -> bool {
        self.sent_on_current_link
            .get(&peer)
            .is_some_and(|labels| labels.contains(label))
    }

    fn note_sent(&mut self, peer: PlayerId, label: &str) {
        self.sent.entry(peer).or_default().insert(label.to_string());
        self.sent_on_current_link
            .entry(peer)
            .or_default()
            .insert(label.to_string());
    }

    fn note_received(&mut self, peer: PlayerId, label: String) -> bool {
        self.received.entry(peer).or_default().insert(label)
    }

    fn label_complete(&self, expected: &BTreeSet<PlayerId>, label: &str) -> bool {
        !expected.is_empty()
            && expected.iter().all(|peer| {
                [self.sent.get(peer), self.received.get(peer)]
                    .into_iter()
                    .all(|labels| labels.is_some_and(|labels| labels.contains(label)))
            })
    }

    fn missing_labels(labels: Option<&BTreeSet<String>>) -> Vec<&'static str> {
        [RELIABLE_LABEL, UNRELIABLE_LABEL]
            .into_iter()
            .filter(|label| !labels.is_some_and(|labels| labels.contains(*label)))
            .collect()
    }

    fn unmet_criteria(&self) -> Vec<String> {
        let mut unmet = Vec::new();
        for peer in &self.obligations {
            for (direction, labels) in [
                ("sent to", self.sent.get(peer)),
                ("received from", self.received.get(peer)),
            ] {
                let missing = Self::missing_labels(labels);
                if !missing.is_empty() {
                    unmet.push(format!(
                        "exchange incomplete ({direction} {peer}; missing {})",
                        missing.join(", ")
                    ));
                }
            }
        }
        unmet
    }
}

fn note_current_pair_connected(
    connected: &mut BTreeSet<PlayerId>,
    reported: &mut BTreeSet<PlayerId>,
    retrying: &mut BTreeSet<PlayerId>,
    peer: PlayerId,
) -> bool {
    connected.insert(peer);
    retrying.remove(&peer);
    reported.insert(peer)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairGeneration {
    Initial,
    Plan(Instant),
    Retry,
}

impl PairGeneration {
    fn arms_p2p_window(self) -> bool {
        self != Self::Retry
    }
}

fn arm_pair_window(
    deadline: &mut Option<Deadline>,
    retry_at: &mut Option<Instant>,
    generation: PairGeneration,
    retry_count: u8,
    timeout: Duration,
    now: Instant,
) {
    if !generation.arms_p2p_window() {
        return;
    }
    let now = match generation {
        PairGeneration::Plan(started) => started,
        PairGeneration::Initial | PairGeneration::Retry => now,
    };
    let fresh_deadline = Deadline::after(now, timeout);
    *deadline = Some(fresh_deadline);
    *retry_at = (retry_count > 0)
        .then(|| checked_deadline(now, p2p_retry_delay(timeout.as_secs())))
        .filter(|candidate| {
            fresh_deadline
                .finite()
                .is_none_or(|deadline| *candidate < deadline)
        });
}

/// Keepalive cadence. `docs/guides/building-a-client.md` makes a periodic
/// `Ping` mandatory for every client (the server evicts idle connections);
/// this driver models that contract so anyone using it as a template
/// inherits the keepalive rather than the idle-timeout eviction. Short
/// enough that even a default 30-second conformance run exercises several
/// round-trips.
const PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long a sent `Ping` may go unanswered before the run fails loudly. A
/// missing `Pong` inside this generous window means the connection (or the
/// server's control path) is broken — surfacing that is exactly what a
/// conformance driver is for.
const PONG_TIMEOUT: Duration = Duration::from_secs(10);

/// One-shot extension before a final bounded socket poll for server liveness.
const PONG_DRAIN_GRACE: Duration = Duration::from_secs(1);
const MAX_KEEPALIVE_CONTROL_FRAMES: usize = 256;

/// A failure that terminates the run with a specific exit code.
#[derive(Debug)]
struct FatalError {
    code: i32,
    message: String,
}

impl FatalError {
    fn protocol(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_PROTOCOL_ERROR,
            message: message.into(),
        }
    }

    fn connection(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_CONNECTION_ERROR,
            message: message.into(),
        }
    }
}

/// Run the full client lifecycle; emits every stdout event except the final
/// `exiting` (owned by `main`) and returns the exit code.
pub async fn run(cli: &Cli) -> i32 {
    let output = crate::event_output::stdout();
    let result = tokio::select! {
        result = run_inner(cli) => result,
        reason = output.failed() => Err(FatalError::connection(reason)),
    };
    let result = match result {
        Ok(code) => match tokio::time::timeout(Duration::from_secs(1), output.drained()).await {
            Ok(Ok(())) => Ok(code),
            Ok(Err(reason)) => Err(FatalError::connection(reason)),
            Err(_) => Err(FatalError::connection("stdout flush timed out")),
        },
        Err(fatal) => Err(fatal),
    };
    match result {
        Ok(code) => code,
        Err(fatal) => {
            emit(&Event::Error {
                message: fatal.message.clone(),
            });
            tracing::error!(code = fatal.code, message = %fatal.message, "fatal failure");
            fatal.code
        }
    }
}

async fn run_inner(cli: &Cli) -> Result<i32, FatalError> {
    validate_p2p_rebuild_retry_count(cli.p2p_rebuild_release_file.is_some(), cli.p2p_retry_count)
        .map_err(FatalError::protocol)?;
    if !cli.reconnect_release_file.is_empty() && !cli.is_v3() {
        return Err(FatalError::protocol(
            "room restore requires --protocol-version 3",
        ));
    }
    if cli.promote_mesh_on_peer_leave && !cli.is_v3() {
        return Err(FatalError::protocol(
            "mesh promotion requires --protocol-version 3",
        ));
    }
    if !cli.reconnect_resume_file.is_empty()
        && cli.reconnect_resume_file.len() != cli.reconnect_release_file.len()
    {
        return Err(FatalError::protocol(
            "each reconnect release path requires one resume path",
        ));
    }
    // Room-capacity usage errors reject before any network touch (the
    // browser CLI rejects at parse time for the same reason): a doomed run
    // must not cost a server-side room or a connection.
    cli.join_max_players().map_err(FatalError::protocol)?;

    // Resolve an explicitly requested `--ip-family` BEFORE touching the
    // network, so a host that cannot serve it fails the process instead of
    // creating or joining a server-side room it could never have used.
    crate::engine::preflight_ip_family(cli.engine_settings(), crate::engine::local_udp_addrs)
        .map_err(|error| FatalError::protocol(format!("{error:#}")))?;

    // Built before the socket too: `Engine::new` touches no network, and its
    // one failure mode (a webrtc build without an async runtime) should not
    // cost a server-side room either.
    let (engine_tx, engine_rx) = mpsc::unbounded_channel();
    let (selected_pair_tx, selected_pair_rx) = mpsc::unbounded_channel();
    let engine = Engine::new(cli.engine_settings(), engine_tx)
        .map_err(|error| FatalError::protocol(format!("webrtc engine init failed: {error:#}")))?;

    // The soft run window starts at process start, handshake included.
    let run_deadline = Deadline::after(Instant::now(), Duration::from_secs(cli.run_for_secs));

    let mut ws = wire::connect(&cli.server_url)
        .await
        .map_err(|error| FatalError::connection(format!("{error:#}")))?;
    emit(&Event::Connected {
        runtime: cli.runtime.as_str().to_string(),
        tick_stall_ms: cli.tick_stall_ms,
    });

    let (negotiated_version, game_data_encoding) = authenticate(&mut ws, cli).await?;
    if cli.promote_mesh_on_peer_leave && negotiated_version < 3 {
        return Err(FatalError::protocol(
            "mesh promotion requires the server to negotiate protocol version 3 or higher",
        ));
    }
    let (
        my_id,
        mut present,
        lobby_state,
        ready_players,
        accountability,
        room_id,
        reconnection_token,
    ) = join_room(&mut ws, cli, negotiated_version >= 3).await?;

    if !cli.reconnect_release_file.is_empty()
        && reconnection_token
            .as_ref()
            .is_none_or(|token| token.is_empty())
    {
        return Err(FatalError::protocol(
            "server did not issue a room restore token",
        ));
    }

    present.insert(my_id);
    let members_seen = present.clone();
    let mut orchestrator = Orchestrator {
        cli,
        ws,
        engine,
        engine_rx,
        selected_pair_tx,
        selected_pair_rx,
        my_id,
        room_id,
        reconnection_token,
        reconnect_attempts: 0,
        reconnect_poll_at: (!cli.reconnect_release_file.is_empty()).then(Instant::now),
        negotiated_version,
        game_data_encoding,
        accountability,
        present,
        members_seen,
        lobby_state: Some(lobby_state.clone()),
        // Joining an already-Lobby room (seat fill) means readiness is
        // immediately possible; a Finalized room means the session is already
        // running — GameStarting was broadcast before we joined and will
        // never be re-sent, so the criterion is satisfied on entry (the
        // late-join SessionPlan carries everything else we need).
        in_lobby: lobby_state == LobbyState::Lobby,
        ready_sent: false,
        start_game_gate: StartGameGate::new(ready_players),
        game_started: lobby_state == LobbyState::Finalized,
        late_joined: lobby_state == LobbyState::Finalized,
        initial_session_plan_pending: negotiated_version >= 3
            && lobby_state == LobbyState::Finalized,
        pending_membership_plans: BTreeMap::new(),
        webrtc_plan_seen: false,
        current_session_generation: None,
        current_session_topology: None,
        current_session_transport: None,
        promotion_requested: false,
        promotion_operation_id: None,
        promotion_result_seen: false,
        promotion_refused: None,
        expected_peers: BTreeSet::new(),
        pair_roles: BTreeMap::new(),
        pair_retry_attempts: BTreeMap::new(),
        formed_pairs: BTreeSet::new(),
        connected_pairs: BTreeSet::new(),
        pair_connected_reported: BTreeSet::new(),
        selected_pair_evidence: SelectedPairEvidence::default(),
        retrying_pairs: BTreeSet::new(),
        p2p_reconnected_pairs: BTreeSet::new(),
        ice_gathering_complete: BTreeSet::new(),
        last_ice_servers: Vec::new(),
        transport_status: None,
        p2p_deadline: None,
        p2p_retry_at: None,
        p2p_released: cli.p2p_release_file.is_none(),
        p2p_release_poll_at: cli.p2p_release_file.as_ref().map(|_| Instant::now()),
        p2p_rebuild_released: cli.p2p_rebuild_release_file.is_none(),
        p2p_rebuild_release_poll_at: None,
        pending_pair_directives: BTreeMap::new(),
        // Late joiners arm the relay probe on entry (see RELAY_SEND_SETTLE):
        // the GameStarting trigger pre-dates the join and never re-fires.
        relay_send_at: (cli.relay_payload.is_some() && lobby_state == LobbyState::Finalized)
            .then(|| checked_deadline(Instant::now(), RELAY_SEND_SETTLE)),
        relay_sent: false,
        relay_received_from: BTreeSet::new(),
        peer_status_from: BTreeSet::new(),
        exchange_ledger: ExchangeLedger::default(),
        deferred_exchange: VecDeque::new(),
        unreliable_exchange_retry_at: None,
        unreliable_exchange_retries: BTreeMap::new(),
        unreliable_exchange_retry_peers: BTreeSet::new(),
        retry_exchange_sends_in_flight: BTreeSet::new(),
        reported_exchange_receipts: BTreeSet::new(),
        received_exchange_acks: BTreeSet::new(),
        sent_exchange_acks: BTreeSet::new(),
        #[cfg(test)]
        exchange_send_hook: None,
        exchange_released: cli.exchange_release_file.is_none(),
        exchange_ready_reported: false,
        exchange_release_poll_at: None,
        unreliable_exchange_released: cli.unreliable_exchange_release_file.is_none(),
        exchange_reliable_ready_reported: false,
        unreliable_exchange_release_poll_at: None,
        pending_signals: BTreeMap::new(),
        pending_signal_deadlines: BTreeMap::new(),
        drop_ice_from: None,
        run_deadline,
        linger_until: None,
        success_criteria_reported: false,
        success_hold_started_at: None,
        success_release_observed_at: None,
        success_release_poll_at: None,
        next_ping_at: checked_deadline(Instant::now(), PING_INTERVAL),
        pong_deadline: None,
        pong_grace_applied: false,
    };
    orchestrator.maybe_send_ready().await?;
    orchestrator.run_loop().await
}

/// Consume one server frame of the authenticate handshake.
///
/// Returns `true` once `Authenticated` arrived and the handshake may advance
/// to `ProtocolInfo`. The effective game-data encoding travels in `encoding`:
/// the server reports an unsupported `game_data_format` with a budget-charged
/// `Error` BEFORE `Authenticated` (pinned wire order, `tests/e2e_tests.rs`)
/// while downgrading the session to JSON, so the notice adopts JSON in place
/// and the handshake continues instead of failing a viable session. A second
/// notice (or any notice for an already-JSON session) stays fatal.
fn advance_authenticate_handshake(
    message: ServerMessage,
    encoding: &mut GameDataEncoding,
) -> Result<bool, FatalError> {
    match message {
        ServerMessage::Authenticated { .. } => {
            emit(&Event::Authenticated);
            Ok(true)
        }
        ServerMessage::AuthenticationError { error, error_code } => Err(FatalError::protocol(
            format!("app-ID handshake rejected: {error} ({error_code:?})"),
        )),
        ServerMessage::Error {
            message,
            error_code: Some(ErrorCode::UnsupportedGameDataFormat),
        } if *encoding != GameDataEncoding::Json => {
            *encoding = GameDataEncoding::Json;
            emit(&Event::Error {
                message: format!(
                    "server refused the requested game data format and downgraded the session to JSON: {message}"
                ),
            });
            Ok(false)
        }
        ServerMessage::Reconnected(_) => Err(FatalError::protocol(
            "received Reconnected before Authenticated",
        )),
        _ => Err(FatalError::protocol(
            "expected Authenticated, received an unexpected server message",
        )),
    }
}

/// Send `Authenticate` and consume `Authenticated` + `ProtocolInfo`.
///
/// Returns the negotiated protocol version and the effective game-data
/// encoding (JSON after a server downgrade notice).
async fn authenticate(ws: &mut WsStream, cli: &Cli) -> Result<(u16, GameDataEncoding), FatalError> {
    let deadline = Deadline::after(Instant::now(), HANDSHAKE_TIMEOUT);
    let message = ClientMessage::Authenticate {
        app_id: cli.app_id.clone(),
        // The reference client targets public-app_id deployments and never
        // holds control-plane credentials, so the optional tenant
        // `connect_token` (issue #517) stays unset.
        connect_token: None,
        sdk_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        platform: Some(cli.platform.clone()),
        game_data_format: Some(cli.game_data_encoding()),
        // v2 mode omits every v3 field so the wire shape is pure v2.
        protocol_version: cli.is_v3().then_some(cli.protocol_version),
        supported_transports: cli.is_v3().then(|| cli.transports()),
        supported_topologies: cli.is_v3().then(|| cli.topologies()),
        requested_capabilities: cli
            .promote_mesh_on_peer_leave
            .then(|| vec!["room_operation_ids".to_string()]),
        game_data_codecs: None,
    };
    send_handshake_message(ws, &message, deadline).await?;

    let mut encoding = cli.game_data_encoding();
    while !advance_authenticate_handshake(
        next_handshake_message(ws, deadline).await?,
        &mut encoding,
    )? {}

    let negotiated_version = negotiated_version_from(
        next_handshake_message(ws, deadline).await?,
        cli.protocol_version,
        encoding,
    )?;
    emit(&Event::ProtocolInfo { negotiated_version });
    Ok((negotiated_version, encoding))
}

fn negotiated_version_from(
    message: ServerMessage,
    offered_version: u16,
    requested_format: GameDataEncoding,
) -> Result<u16, FatalError> {
    let info = match message {
        ServerMessage::ProtocolInfo(info) => info,
        ServerMessage::Reconnected(_) => {
            return Err(FatalError::protocol(
                "received Reconnected before ProtocolInfo",
            ))
        }
        _ => {
            return Err(FatalError::protocol(
                "expected ProtocolInfo, received an unexpected server message",
            ))
        }
    };
    let version = info.protocol_version.unwrap_or(2);
    if !(2..=3).contains(&version) || version > offered_version {
        return Err(FatalError::protocol(format!(
            "ProtocolInfo.protocol_version {version} is outside 2..=3 or exceeds offered version {offered_version}"
        )));
    }
    if requested_format != GameDataEncoding::Json
        && !info.game_data_formats.contains(&requested_format)
    {
        let knob = match requested_format {
            GameDataEncoding::Rkyv => "protocol.enable_rkyv_game_data",
            GameDataEncoding::Protobuf => "protocol.enable_protobuf_game_data",
            GameDataEncoding::MessagePack => "protocol.enable_message_pack_game_data",
            GameDataEncoding::Json => "",
        };
        return Err(FatalError::protocol(format!(
            "server does not advertise {} game data (ProtocolInfo.game_data_formats = {:?}); the deployment must enable {knob}",
            requested_format.as_wire_str(), info.game_data_formats
        )));
    }
    Ok(version)
}

/// Build the `JoinRoom` message for one run (issue #630): `--join-code` sets
/// `join_only` so an unresolvable code refuses `ROOM_NOT_FOUND` instead of
/// silently creating the room; `--create-room` keeps the legacy
/// create-by-omission contract with no `join_only` key.
fn build_join_room_message(cli: &Cli, max_players: u8) -> ClientMessage {
    ClientMessage::JoinRoom {
        game_name: cli.game_name.clone(),
        room_code: cli.join_code.clone(),
        player_name: cli.player_name.clone(),
        max_players: Some(max_players),
        supports_authority: Some(false),
        relay_transport: None,
        password: None,
        join_only: cli.join_code.as_ref().map(|_| true),
    }
}

/// Create or join the room; returns our player id, the seated member ids, the
/// room's lobby state and readiness baseline at join time.
async fn join_room(
    ws: &mut WsStream,
    cli: &Cli,
    protocol_v3: bool,
) -> Result<
    (
        PlayerId,
        BTreeSet<PlayerId>,
        LobbyState,
        BTreeSet<PlayerId>,
        DeliveryAccountability,
        RoomId,
        Option<String>,
    ),
    FatalError,
> {
    let deadline = Deadline::after(Instant::now(), HANDSHAKE_TIMEOUT);
    // Validated in `run_inner`'s preflight (before any network touch); this
    // recomputation is infallible for any `Cli` that got this far.
    let max_players = cli.join_max_players().map_err(FatalError::protocol)?;
    let message = build_join_room_message(cli, max_players);
    send_handshake_message(ws, &message, deadline).await?;

    // Read until the atomic `RoomJoined` membership baseline. Connection-level
    // accountability frames can legitimately precede it. Membership deltas
    // remain accepted for compatibility and deterministic test channels.
    let mut accountability = DeliveryAccountability::new(protocol_v3);
    let mut early_joined: Vec<PlayerInfo> = Vec::new();
    let mut early_left: Vec<(PlayerId, Option<u32>, Option<u64>)> = Vec::new();
    loop {
        let message = next_handshake_message(ws, deadline).await?;
        if consume_join_accountability_preface(&mut accountability, &message, |report| {
            emit(&Event::DeliveryReport {
                report: report.clone(),
            });
        })
        .map_err(FatalError::protocol)?
        {
            continue;
        }
        match message {
            ServerMessage::RoomJoined(payload) => {
                accountability
                    .rebaseline_snapshot(&payload.current_players)
                    .map_err(FatalError::protocol)?;
                for player in &early_joined {
                    accountability
                        .note_player_joined(player)
                        .map_err(FatalError::protocol)?;
                }
                for &(player_id, epoch, final_seq) in &early_left {
                    accountability
                        .note_player_left(player_id, epoch, final_seq)
                        .map_err(FatalError::protocol)?;
                }
                if cli.create_room {
                    emit(&Event::RoomCreated {
                        room_code: payload.room_code.clone(),
                    });
                }
                emit(&Event::RoomJoined {
                    room_id: payload.room_id,
                    player_id: payload.player_id,
                    lobby_state: payload.lobby_state.clone(),
                });
                let mut present: BTreeSet<PlayerId> = payload
                    .current_players
                    .iter()
                    .map(|player| player.id)
                    .collect();
                let mut ready_players: BTreeSet<PlayerId> =
                    payload.ready_players.iter().copied().collect();
                // Apply the deltas observed ahead of the baseline (set
                // semantics make this order-independent and idempotent).
                for player in early_joined {
                    present.insert(player.id);
                    // A pre-baseline joiner is unready like any other joiner.
                    ready_players.remove(&player.id);
                }
                for (id, _, _) in early_left {
                    present.remove(&id);
                    ready_players.remove(&id);
                }
                return Ok((
                    payload.player_id,
                    present,
                    payload.lobby_state,
                    ready_players,
                    accountability,
                    payload.room_id,
                    payload.reconnection_token,
                ));
            }
            ServerMessage::PlayerJoined { player } => early_joined.push(player),
            ServerMessage::PlayerLeft {
                player_id,
                epoch,
                final_seq,
            } => early_left.push((player_id, epoch, final_seq)),
            ServerMessage::RoomJoinFailed { reason, error_code } => {
                return Err(FatalError::protocol(format!(
                    "room join failed: {reason} ({error_code:?})"
                )))
            }
            ServerMessage::Reconnected(_) => {
                return Err(FatalError::protocol(
                    "received Reconnected before RoomJoined",
                ));
            }
            _ => {
                return Err(FatalError::protocol(
                    "expected RoomJoined, received an unexpected server message",
                ))
            }
        }
    }
}

fn consume_join_accountability_preface(
    accountability: &mut DeliveryAccountability,
    message: &ServerMessage,
    mut observe_report: impl FnMut(&DeliveryReportPayload),
) -> Result<bool, String> {
    let is_unsupported_format_error = matches!(
        message,
        ServerMessage::Error {
            error_code: Some(ErrorCode::UnsupportedGameDataFormat),
            ..
        }
    );
    accountability.observe_server_message(is_unsupported_format_error)?;
    match message {
        ServerMessage::DeliveryReport(report) => {
            validate_and_observe_delivery_report(accountability, report, &mut observe_report)?;
            Ok(true)
        }
        ServerMessage::RelayStats {
            interval_ms,
            sent_to_you,
            dropped_for_you,
            backpressure_events,
        } => {
            accountability.record_relay_stats(
                *interval_ms,
                *sent_to_you,
                *dropped_for_you,
                *backpressure_events,
            )?;
            Ok(true)
        }
        ServerMessage::Error {
            error_code: Some(ErrorCode::UnsupportedGameDataFormat),
            ..
        } => Ok(true),
        _ => Ok(false),
    }
}

fn validate_and_observe_delivery_report(
    accountability: &mut DeliveryAccountability,
    report: &DeliveryReportPayload,
    mut observe: impl FnMut(&DeliveryReportPayload),
) -> Result<(), String> {
    accountability.record_report(report)?;
    observe(report);
    Ok(())
}

fn restore_reconnected_member(
    present: &mut BTreeSet<PlayerId>,
    members_seen: &mut BTreeSet<PlayerId>,
    player_id: PlayerId,
) {
    present.insert(player_id);
    members_seen.insert(player_id);
}

fn changed_transport_status(previous: Option<bool>, connected_pair_count: usize) -> Option<bool> {
    let current = connected_pair_count > 0;
    (previous != Some(current)).then_some(current)
}

fn should_resolve_connected_pair(
    previous: Option<bool>,
    all_expected_pairs_connected: bool,
) -> bool {
    previous.is_some() || all_expected_pairs_connected
}

fn should_report_retry_gap(
    webrtc_plan_seen: bool,
    transport_status: Option<bool>,
    coordinated_rebuild: bool,
) -> bool {
    webrtc_plan_seen && transport_status.is_some() && !coordinated_rebuild
}

fn is_terminal_peer_connection_state(state: &RTCPeerConnectionState) -> bool {
    matches!(
        state,
        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
    )
}

fn should_buffer_signal_for_unpaired_peer(
    expected_peers: &BTreeSet<PlayerId>,
    held_by_p2p_gate: bool,
    peer: PlayerId,
) -> bool {
    held_by_p2p_gate || expected_peers.contains(&peer)
}

fn is_current_session_generation(
    current: Option<SessionGeneration>,
    incoming: SessionGeneration,
) -> bool {
    current == Some(incoming)
}

fn try_buffer_planned_signal(
    pending: &mut BTreeMap<PlayerId, VecDeque<serde_json::Value>>,
    peer: PlayerId,
    signal: serde_json::Value,
) -> bool {
    let total = pending.values().map(VecDeque::len).sum::<usize>();
    if total >= MAX_PENDING_SIGNALS_TOTAL
        || pending
            .get(&peer)
            .is_some_and(|signals| signals.len() >= MAX_PENDING_SIGNALS_PER_PEER)
    {
        return false;
    }
    pending.entry(peer).or_default().push_back(signal);
    true
}

fn requires_authoritative_finalization_plan(negotiated_version: u16) -> bool {
    negotiated_version >= 3
}

#[derive(Debug, PartialEq, Eq)]
struct AuthoritativePeerDelta {
    removed: BTreeSet<PlayerId>,
    added: BTreeSet<PlayerId>,
    retained: BTreeSet<PlayerId>,
}

fn authoritative_peer_delta(
    current: &BTreeSet<PlayerId>,
    planned: &BTreeSet<PlayerId>,
) -> AuthoritativePeerDelta {
    AuthoritativePeerDelta {
        removed: current.difference(planned).copied().collect(),
        added: planned.difference(current).copied().collect(),
        retained: current.intersection(planned).copied().collect(),
    }
}

fn connection_targets_for_generation(
    delta: &AuthoritativePeerDelta,
    rebuild_retained: bool,
) -> BTreeSet<PlayerId> {
    let mut targets = delta.added.clone();
    if rebuild_retained {
        targets.extend(delta.retained.iter().copied());
    }
    targets
}

fn require_finalized_membership_plan(
    pending: &mut BTreeMap<PlayerId, u32>,
    negotiated_version: u16,
    lobby_state: Option<&LobbyState>,
    player_id: PlayerId,
    epoch: Option<u32>,
) -> bool {
    if negotiated_version < 3 || lobby_state != Some(&LobbyState::Finalized) {
        return false;
    }
    let Some(epoch) = epoch.filter(|epoch| *epoch > 0) else {
        return false;
    };
    pending.insert(player_id, epoch);
    true
}

fn clear_departed_membership_plan(
    pending: &mut BTreeMap<PlayerId, u32>,
    player_id: PlayerId,
    epoch: Option<u32>,
) {
    if pending.get(&player_id).copied() == epoch {
        pending.remove(&player_id);
    }
}

/// Send a command or cleanup retry without renewing its response window.
async fn send_handshake_message<S>(
    ws: &mut S,
    message: &ClientMessage,
    deadline: Deadline,
) -> Result<(), FatalError>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    wire::send_client_message_until(ws, message, deadline)
        .await
        .map_err(|error| FatalError::connection(format!("{error:#}")))
}

async fn next_handshake_message<S>(
    ws: &mut S,
    deadline: Deadline,
) -> Result<ServerMessage, FatalError>
where
    S: futures_util::Stream<
            Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    deadline
        .timeout(async {
            loop {
                if deadline.is_due(Instant::now()) {
                    return Err(FatalError::connection(
                        "server handshake response timed out",
                    ));
                }
                let message = wire::next_server_message_until(ws, deadline).await;
                if deadline.is_due(Instant::now()) {
                    return Err(FatalError::connection(
                        "server handshake response timed out",
                    ));
                }
                match message {
                    Ok(ServerMessage::GoingAway { .. }) => {
                        // Drain advice can precede an authenticated admission
                        // refusal. Read the typed result under the same deadline.
                        continue;
                    }
                    Ok(message) => {
                        validate_json_negotiated_server_message(&message)?;
                        return Ok(message);
                    }
                    Err(wire::ServerMessageReadError::Protocol(message)) => {
                        return Err(FatalError::protocol(message));
                    }
                    Err(wire::ServerMessageReadError::Connection(message)) => {
                        return Err(FatalError::connection(message));
                    }
                }
            }
        })
        .await
        .map_err(|_| FatalError::connection("server handshake response timed out"))?
}

/// Input multiplexed by the main loop.
enum LoopInput {
    Server(
        Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        Instant,
    ),
    Engine(Option<EngineEvent>),
    SelectedPair(Option<SelectedPairProbeResult>),
    Negotiation(Option<NegotiationCompletion>),
    Tick,
    DeferredExchange,
}

fn validate_json_negotiated_server_message(message: &ServerMessage) -> Result<(), FatalError> {
    if matches!(message, ServerMessage::GameDataBinary { .. }) {
        // Invalid under every negotiation (issue #627): opaque game data
        // arrives in binary frames, so a text GameDataBinary is a protocol
        // violation — either the negotiation is json (binary required) or
        // opaque (text impossible). Phase-agnostic: this check guards the
        // handshake and the post-join stream alike.
        return Err(FatalError::protocol(
            "received text GameDataBinary; binary game data requires an opaque game_data_format",
        ));
    }
    Ok(())
}

/// Readiness snapshot + explicit-`StartGame` latch for the room creator.
///
/// The creator's send is latched so repeated `LobbyStateChanged` broadcasts
/// cannot duplicate it, but the latch must not survive an invalidation: a
/// later join is always unready and emits only `PlayerJoined` (no corrective
/// broadcast), so a cached `all_ready: true` goes stale and the server's
/// authoritative gate rejects a stale-latch send with `GAME_START_NOT_READY`
/// (`ready_state_tests.rs::join_breaks_cached_all_ready_without_a_corrective_broadcast`).
/// Per the documented client contract
/// (docs/guides/building-a-client.md "StartGame authorization and readiness"),
/// the creator recomputes readiness from the authoritative `ready_players`
/// snapshot over the CURRENT membership and re-issues `StartGame` once every
/// current player is ready again — via the next `all_ready` toggle, or
/// immediately when the unready member leaves (departures emit no readiness
/// broadcast).
#[derive(Debug, Default)]
struct StartGameGate {
    ready_players: BTreeSet<PlayerId>,
    /// `StartGame` went out since the last membership change, readiness loss,
    /// or authoritative `GAME_START_NOT_READY`.
    sent_since_invalidation: bool,
}

impl StartGameGate {
    fn new(ready_players: BTreeSet<PlayerId>) -> Self {
        Self {
            ready_players,
            sent_since_invalidation: false,
        }
    }

    /// Replace the readiness set from an authoritative snapshot (`RoomJoined`
    /// baseline or `LobbyStateChanged`). Readiness loss invalidates a pending
    /// start; unchanged and add-only snapshots preserve the send latch.
    fn snapshot(&mut self, ready_players: impl IntoIterator<Item = PlayerId>) {
        let ready_players = ready_players.into_iter().collect();
        if !self.ready_players.is_subset(&ready_players) {
            self.sent_since_invalidation = false;
        }
        self.ready_players = ready_players;
    }

    /// A member joined. Joiners are always unready and their `PlayerJoined`
    /// arrives with no corrective broadcast, so the cached all-ready snapshot
    /// is stale and the latch re-arms.
    fn member_joined(&mut self, player: PlayerId) {
        self.ready_players.remove(&player);
        self.sent_since_invalidation = false;
    }

    fn member_restored(&mut self, player: PlayerId, ready: bool, already_present: bool) {
        if already_present && self.ready_players.contains(&player) == ready {
            return;
        }
        self.member_joined(player);
        if ready {
            self.ready_players.insert(player);
        }
    }

    /// A member departed. Readiness belongs to the CURRENT membership, so a
    /// departure can restore all-ready with no readiness broadcast at all; the
    /// previous send's premise (that exact membership) is gone either way.
    fn member_left(&mut self, player: PlayerId) {
        self.ready_players.remove(&player);
        self.sent_since_invalidation = false;
    }

    /// The authoritative `StartGame` gate rejected our send
    /// (`GAME_START_NOT_READY`): the cached snapshot is stale and the latch
    /// re-arms.
    fn start_rejected(&mut self) {
        self.sent_since_invalidation = false;
    }

    /// Every current member is ready. Membership, not a raw count, decides —
    /// mirroring the server's gate, which also requires a non-empty room.
    fn all_current_ready(&self, present: &BTreeSet<PlayerId>) -> bool {
        !present.is_empty()
            && present
                .iter()
                .all(|player| self.ready_players.contains(player))
    }

    /// Whether the creator should send (or re-issue) the explicit `StartGame`.
    fn should_send(
        &self,
        create_room: bool,
        game_started: bool,
        present: &BTreeSet<PlayerId>,
    ) -> bool {
        create_room
            && !game_started
            && !self.sent_since_invalidation
            && self.all_current_ready(present)
    }

    /// Record that the `StartGame` went out on the wire.
    fn note_sent(&mut self) {
        self.sent_since_invalidation = true;
    }
}

#[cfg(test)]
type ExchangeSendHook = Box<
    dyn FnMut(
            std::sync::Arc<dyn webrtc::data_channel::DataChannel>,
            String,
        ) -> std::pin::Pin<Box<dyn Future<Output = webrtc::error::Result<()>> + Send>>
        + Send,
>;

/// Share one test send hook with independently pending channel operations.
#[cfg(test)]
fn shared_exchange_send_hook(
    hook: ExchangeSendHook,
) -> std::sync::Arc<std::sync::Mutex<ExchangeSendHook>> {
    std::sync::Arc::new(std::sync::Mutex::new(hook))
}

struct DeferredExchangeSend {
    peer: PlayerId,
    label: &'static str,
    channel: Option<std::sync::Arc<dyn webrtc::data_channel::DataChannel>>,
    /// A transport retry for an unreceived unreliable probe; it must not
    /// re-arm the logical one-shot send evidence.
    retry: bool,
}

/// Single-task state machine driving the session after the room is joined.
struct Orchestrator<'a> {
    cli: &'a Cli,
    ws: WsStream,
    engine: Engine,
    engine_rx: mpsc::UnboundedReceiver<EngineEvent>,
    selected_pair_tx: mpsc::UnboundedSender<SelectedPairProbeResult>,
    selected_pair_rx: mpsc::UnboundedReceiver<SelectedPairProbeResult>,
    my_id: PlayerId,
    room_id: RoomId,
    reconnection_token: Option<String>,
    reconnect_attempts: usize,
    reconnect_poll_at: Option<Instant>,
    negotiated_version: u16,
    /// Game-data encoding negotiated in `Authenticate` (issue #627): drives
    /// the `--relay-payload` send shape and the binary receive interpretation.
    game_data_encoding: GameDataEncoding,
    /// Per-sender delivery sequence, exact-gap, and cumulative-counter state.
    accountability: DeliveryAccountability,
    /// Members currently seated in the room (self included).
    present: BTreeSet<PlayerId>,
    /// Every distinct member EVER observed in the room (self included);
    /// cumulative, never shrinks on departures. Drives the
    /// `--expect-total-peers` exit gate.
    members_seen: BTreeSet<PlayerId>,
    /// Most recent authoritative room lifecycle state; absent outside a room.
    lobby_state: Option<LobbyState>,
    /// The room has entered the Lobby state. `PlayerReady` is gated on this:
    /// the server rejects readiness while the room is still `Waiting`, and the
    /// transition happens slightly AFTER the final `PlayerJoined` broadcast,
    /// so counting members alone would race the transition.
    in_lobby: bool,
    ready_sent: bool,
    /// Readiness snapshot + explicit-`StartGame` latch for the room creator.
    /// Guards against duplicate sends on repeated `LobbyStateChanged`
    /// broadcasts while still re-issuing after a membership invalidation.
    start_game_gate: StartGameGate,
    game_started: bool,
    /// This client entered an already-Finalized room (a late join / seat
    /// fill). Late joiners waive the peer-status wait: siblings' reports may
    /// legitimately pre-date the join and are never replayed by the server.
    late_joined: bool,
    /// A finalized-room entry/finalization is awaiting its full v3 plan.
    initial_session_plan_pending: bool,
    /// Finalized membership epochs awaiting the full plan triggered by them.
    pending_membership_plans: BTreeMap<PlayerId, u32>,
    /// A WebRTC `SessionPlan` was received (gates the transport-status criterion).
    webrtc_plan_seen: bool,
    /// Opaque generation from the latest authoritative `SessionPlan`. Every
    /// inbound/outbound signal must match it.
    current_session_generation: Option<SessionGeneration>,
    /// Topology from the latest authoritative `SessionPlan`. The harness
    /// promotion trigger acts only on a finalized relay-floor plan.
    current_session_topology: Option<Topology>,
    /// Transport from the latest authoritative `SessionPlan`.
    current_session_transport: Option<Transport>,
    /// Whether this run already sent its one mesh-promotion request.
    promotion_requested: bool,
    /// Correlation id of the mesh-promotion request, when sent.
    promotion_operation_id: Option<RoomOperationId>,
    /// Whether the correlated promotion result arrived.
    promotion_result_seen: bool,
    /// Terminal refusal text from the correlated promotion result.
    promotion_refused: Option<String>,
    /// Peers the authoritative plan names (plus compatible `NewPeer` deltas).
    expected_peers: BTreeSet<PlayerId>,
    /// Server-authored glare role for each planned peer; retained so a
    /// coordinated retry reproduces the same initiator/responder assignment.
    pair_roles: BTreeMap<PlayerId, bool>,
    /// Latest coordinated retry attempt applied per peer.
    pair_retry_attempts: BTreeMap<PlayerId, u8>,
    /// Peers that formed in the current authoritative generation, even if
    /// their old channel closes before a remote retry marker arrives.
    formed_pairs: BTreeSet<PlayerId>,
    /// Peers whose current generation has both channels open. Drives the
    /// `--exchange` obligations and transport-fallback resolution.
    connected_pairs: BTreeSet<PlayerId>,
    /// Peers whose logical `p2p_pair_connected` event was emitted for the
    /// current room obligation. A coordinated rebuild clears current
    /// connectivity but retains this set so the fresh generation is not
    /// misreported as a second logical pair.
    pair_connected_reported: BTreeSet<PlayerId>,
    /// Connected physical links whose nominated ICE-pair transport probe
    /// has not delivered evidence to the wrapper yet.
    selected_pair_evidence: SelectedPairEvidence,
    /// Peers whose previous generation was discarded for a coordinated retry
    /// and whose replacement is not connected yet. This blocks success during
    /// the reconnect gap without turning partial-connectivity fallback into an
    /// all-pairs requirement after the original P2P window expires.
    retrying_pairs: BTreeSet<PlayerId>,
    /// Peers whose current physical link recovered a retained logical pair.
    p2p_reconnected_pairs: BTreeSet<PlayerId>,
    /// Peers whose current connection generation emitted the terminal local
    /// ICE gathering callback. Harness-held success uses this as the exact
    /// outbound signal-ledger boundary.
    ice_gathering_complete: BTreeSet<PlayerId>,
    /// ICE servers from the most recent plan (also used for compatible `NewPeer`).
    last_ice_servers: Vec<IceServer>,
    /// Last reported overall WebRTC state, retained to suppress duplicates.
    transport_status: Option<bool>,
    /// When the P2P establishment window expires (set at first pairing).
    p2p_deadline: Option<Deadline>,
    /// When to rebuild any still-incomplete planned pair.
    p2p_retry_at: Option<Instant>,
    /// Harness-only gate that keeps WebSocket traffic live before any peer
    /// connection is created.
    p2p_released: bool,
    /// Next poll for `--p2p-release-file` while pairing is held.
    p2p_release_poll_at: Option<Instant>,
    /// Whether the optional harness gate triggered a clean-path full rebuild.
    p2p_rebuild_released: bool,
    /// Next poll for `--p2p-rebuild-release-file` while held.
    p2p_rebuild_release_poll_at: Option<Instant>,
    /// Planned peers accumulated while the harness pairing gate is held.
    pending_pair_directives: BTreeMap<PlayerId, bool>,
    /// When to send the `--relay-payload` GameData (trigger + settle; the
    /// trigger is GameStarting, or room entry for a Finalized-room late join).
    relay_send_at: Option<Instant>,
    relay_sent: bool,
    /// Peers whose `relay_msg` GameData we observed over the floor.
    relay_received_from: BTreeSet<PlayerId>,
    /// Peers whose `PeerTransportStatus` fan-out we observed (any state).
    peer_status_from: BTreeSet<PlayerId>,
    /// Monotonic logical exchange debt and evidence per connected peer.
    exchange_ledger: ExchangeLedger,
    /// Deferred work owns the channel identity so replacements cannot inherit old sends.
    deferred_exchange: VecDeque<DeferredExchangeSend>,
    /// Next bounded retry of an unreceived unreliable exchange probe.
    unreliable_exchange_retry_at: Option<Instant>,
    /// Retry count per unpaid peer; the cap bounds an unreachable peer.
    unreliable_exchange_retries: BTreeMap<PlayerId, u8>,
    /// Peers with an active unreliable-probe retry budget.
    unreliable_exchange_retry_peers: BTreeSet<PlayerId>,
    /// Deferred retry sends keyed by peer and label, consumed at completion.
    retry_exchange_sends_in_flight: BTreeSet<(PlayerId, String)>,
    /// Physical exchange receipts already surfaced; a same-generation retry
    /// does not emit a second logical message.
    reported_exchange_receipts: BTreeSet<(PlayerId, u64, String)>,
    /// Physical unreliable probes the peer acknowledged on the reliable path.
    /// Inbound reliable-channel acknowledgments for our outbound probe.
    received_exchange_acks: BTreeSet<(PlayerId, u64)>,
    /// Outbound acknowledgments we sent for a peer's unreliable probe.
    sent_exchange_acks: BTreeSet<(PlayerId, u64)>,
    #[cfg(test)]
    exchange_send_hook: Option<std::sync::Arc<std::sync::Mutex<ExchangeSendHook>>>,
    /// Whether an optional harness gate has released the application exchange.
    exchange_released: bool,
    /// Whether the stable all-planned-pairs-open barrier event was emitted.
    exchange_ready_reported: bool,
    /// Next poll for `--exchange-release-file` while application traffic is held.
    exchange_release_poll_at: Option<Instant>,
    /// Whether the optional second gate released the exact unreliable half.
    unreliable_exchange_released: bool,
    /// Whether every peer completed the exact reliable half in both directions.
    exchange_reliable_ready_reported: bool,
    /// Next poll for `--unreliable-exchange-release-file` while held.
    unreliable_exchange_release_poll_at: Option<Instant>,
    /// Bounded signals awaiting peer creation or an earlier live ICE application.
    pending_signals: BTreeMap<PlayerId, VecDeque<serde_json::Value>>,
    /// The first pending ICE deadline also bounds signals queued behind it.
    pending_signal_deadlines: BTreeMap<PlayerId, Deadline>,
    /// Runtime UUID resolved from the harness-only `--drop-ice-from` ordinal
    /// when an authoritative plan supplies its `cNN` peer name.
    drop_ice_from: Option<PlayerId>,
    /// `--run-for-secs` soft cap.
    run_deadline: Deadline,
    /// Set once all criteria are met; exit 0 when it elapses.
    linger_until: Option<Instant>,
    /// Whether the stable machine event announcing complete criteria was sent.
    success_criteria_reported: bool,
    success_hold_started_at: Option<Instant>,
    success_release_observed_at: Option<Instant>,
    /// Next poll for an optional harness-controlled release-file barrier.
    success_release_poll_at: Option<Instant>,
    /// Next keepalive `Ping` send (the mandatory client keepalive contract).
    next_ping_at: Instant,
    /// Deadline for the `Pong` answering the most recent `Ping`; `None` while
    /// no answer is outstanding.
    pong_deadline: Option<Instant>,
    /// Whether the one-shot [`PONG_DRAIN_GRACE`] extension was applied to the
    /// current deadline (the second expiry checks ready input before failure).
    pong_grace_applied: bool,
}

impl Orchestrator<'_> {
    async fn run_loop(&mut self) -> Result<i32, FatalError> {
        let mut normal_input_burst = 0_u8;
        loop {
            if let Some(code) = self.process_timers().await? {
                return Ok(code);
            }
            let exchange_ready = self.dispatchable_exchange_position().is_some();
            if !exchange_ready {
                normal_input_burst = 0;
            }
            let wake_at = self.next_wake();
            /*
             * Drain ready signaling, callbacks and timers before another local send.
             * Limit each burst so continuous relay traffic cannot starve exchange.
             */
            let input = tokio::select! {
                biased;
                input = async {
                    tokio::select! {
                        frame = futures_util::StreamExt::next(&mut self.ws) => LoopInput::Server(frame, Instant::now()),
                        event = self.engine_rx.recv() => LoopInput::Engine(event),
                        result = self.engine.next_negotiation() => LoopInput::Negotiation(result),
                        result = self.selected_pair_rx.recv() => LoopInput::SelectedPair(result),
                        _ = tokio::time::sleep_until(wake_at) => LoopInput::Tick,
                    }
                }, if normal_input_burst < 16 || !exchange_ready => input,
                _ = std::future::ready(()), if exchange_ready => LoopInput::DeferredExchange,
            };
            if matches!(input, LoopInput::DeferredExchange) {
                normal_input_burst = 0;
            } else {
                normal_input_burst = normal_input_burst.saturating_add(1);
            }
            match input {
                LoopInput::Server(frame, observed_at) => {
                    self.handle_server_input(frame, observed_at).await?;
                }
                LoopInput::Engine(Some(event)) => self.handle_engine_event(event).await?,
                LoopInput::Engine(None) => {
                    // Unreachable while the engine (which owns a sender) lives.
                    tracing::warn!("engine event channel closed");
                }
                LoopInput::SelectedPair(Some(result)) => {
                    self.handle_selected_pair_probe(result);
                }
                LoopInput::SelectedPair(None) => {
                    // Unreachable while the orchestrator owns the probe sender.
                    tracing::warn!("selected-pair probe channel closed");
                }
                LoopInput::Negotiation(Some(completion)) => {
                    self.complete_negotiation(completion).await?
                }
                LoopInput::Negotiation(None) => {}
                LoopInput::Tick => {}
                LoopInput::DeferredExchange => self.process_deferred_exchange().await?,
            }

            // FAULT INJECTION (--tick-stall-ms): deliberately BLOCK this
            // executor thread after every processed input — a `std::thread`
            // sleep, never an async one, because the injected fault is a game
            // loop that hogs the runtime instead of continuously driving it
            // (docs/protocol.md, "Delivery reliability and backpressure":
            // clients must continuously poll/drive their connection). On the
            // `--runtime current` flavor this starves the entire client,
            // reproducing the #131 reporter's client-side failure mode; the
            // starved-runtime conformance matrix uses it to pin the server's
            // slow-consumer contract as an executable boundary.
            if self.cli.tick_stall_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.cli.tick_stall_ms));
            }
        }
    }

    async fn handle_server_input(
        &mut self,
        frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        observed_at: Instant,
    ) -> Result<(), FatalError> {
        match frame {
            Some(Ok(Message::Text(text))) => {
                // ANY inbound frame proves the connection and the server
                // are alive, so it satisfies the keepalive liveness check —
                // not just `Pong`. This is cleared BEFORE dispatch, so the
                // very frame that kicks off a long handler (e.g. WebRTC
                // pairing) already refreshes liveness; the loop cannot then
                // declare a still-pending ping dead just because that
                // handler ran past the window.
                self.pong_deadline = None;
                self.pong_grace_applied = false;
                let message = wire::decode_server_text(&text).map_err(FatalError::protocol)?;
                // A text `GameData` under a negotiated opaque format is
                // LEGITIMATE here, so it is applied, not refused: the
                // server's text relay lane is format-blind — a JSON
                // sender's frame is broadcast as text `GameData` to every
                // room member, including opaque-negotiated recipients
                // (pinned by
                // `mixed_encoding_relay_e2e`), and JSON is also the
                // universal cross-format fallback carrier. Only binary
                // game data is encoding-tagged
                // (`GameDataBinary`/v3 envelope), which is why the mirror
                // guard in `validate_json_negotiated_server_message` is
                // sound in that direction and a text-direction guard
                // would kill mixed rooms (#741).
                self.handle_server_message_at(message, observed_at).await?;
            }
            Some(Ok(Message::Close(frame))) => {
                self.accountability.observe_terminal();
                return Err(FatalError::connection(format!(
                    "websocket closed by server before success criteria were met: {frame:?}"
                )));
            }
            Some(Ok(Message::Binary(wire))) => {
                self.pong_deadline = None;
                self.pong_grace_applied = false;
                self.accountability
                    .observe_server_message(false)
                    .map_err(FatalError::protocol)?;
                if self.game_data_encoding == GameDataEncoding::Json {
                    return Err(FatalError::protocol(format!(
                    "received {}-byte binary WebSocket frame while game_data_format=json was negotiated",
                    wire.len()
                )));
                }
                self.handle_binary_game_data(&wire, observed_at).await?;
            }
            Some(Ok(other)) if wire::is_transparent_transport_control(&other) => {
                tracing::debug!("ignoring WebSocket control frame");
            }
            Some(Ok(_)) => {
                self.accountability
                    .observe_server_message(false)
                    .map_err(FatalError::protocol)?;
                tracing::debug!("ignoring non-text application frame");
            }
            Some(Err(error)) => {
                self.accountability.observe_terminal();
                return Err(FatalError::connection(format!(
                    "websocket transport error: {error}"
                )));
            }
            None => {
                self.accountability.observe_terminal();
                return Err(FatalError::connection(
                    "websocket closed by server before success criteria were met",
                ));
            }
        }
        Ok(())
    }

    async fn drain_ready_server_input(&mut self) -> Result<(), FatalError> {
        use futures_util::{FutureExt, StreamExt};

        for _ in 0..MAX_EXIT_SERVER_FRAMES {
            let Some(frame) = self.ws.next().now_or_never() else {
                return Ok(());
            };
            self.handle_server_input(frame, Instant::now()).await?;
        }
        Err(FatalError::connection(
            "server input did not settle before exit",
        ))
    }

    async fn maybe_reconnect(&mut self) -> Result<(), FatalError> {
        let Some(path) = self.cli.reconnect_release_file.get(self.reconnect_attempts) else {
            self.reconnect_poll_at = None;
            return Ok(());
        };
        if Self::release_file_pending(Some(path), "--reconnect-release-file").await? {
            self.reconnect_poll_at = Some(checked_deadline(Instant::now(), SUCCESS_RELEASE_POLL));
            return Ok(());
        }
        let token = self
            .reconnection_token
            .clone()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| FatalError::protocol("server did not issue a room restore token"))?;
        let attempt = self
            .reconnect_attempts
            .checked_add(1)
            .ok_or_else(|| FatalError::protocol("room restore attempt count exceeded its limit"))?;
        // Open an unauthenticated replacement, then drop the old socket without
        // LeaveRoom. The resume gate lets the harness observe PlayerLeft before
        // claiming the token and send traffic while this member is absent.
        let replacement = wire::connect(&self.cli.server_url)
            .await
            .map_err(|error| FatalError::connection(format!("{error:#}")))?;
        drop(std::mem::replace(&mut self.ws, replacement));
        emit(&Event::ReconnectStarted { attempt });
        if let Some(path) = self.cli.reconnect_resume_file.get(self.reconnect_attempts) {
            while Self::release_file_pending(Some(path), "--reconnect-resume-file").await? {
                if self.run_deadline.is_due(Instant::now()) {
                    return Err(FatalError::protocol(
                        "room restore resume gate exceeded run deadline",
                    ));
                }
                tokio::time::sleep(SUCCESS_RELEASE_POLL).await;
            }
        }
        let (version, encoding) = authenticate(&mut self.ws, self.cli).await?;
        if version < 3 {
            return Err(FatalError::protocol(
                "room restore requires a v3 negotiation",
            ));
        }
        self.negotiated_version = version;
        self.game_data_encoding = encoding;
        // Counters belong to a physical connection. Room baselines arrive in
        // Reconnected, after any connection-level accounting prefaces.
        self.accountability = DeliveryAccountability::new(true);
        let reconnect = ClientMessage::Reconnect {
            player_id: self.my_id,
            room_id: self.room_id,
            auth_token: token,
        };
        let payload = self.reconnect_room(&reconnect).await?;
        self.reconnect_attempts = attempt;
        self.restore_snapshot(payload).await?;
        self.reconnect_poll_at = (attempt < self.cli.reconnect_release_file.len())
            .then(|| checked_deadline(Instant::now(), SUCCESS_RELEASE_POLL));
        self.next_ping_at = checked_deadline(Instant::now(), PING_INTERVAL);
        self.pong_deadline = None;
        self.pong_grace_applied = false;
        self.maybe_send_ready().await?;
        self.maybe_send_start_game().await?;
        Ok(())
    }

    /// Consume one restore command, including prefaces and old-socket cleanup retries.
    async fn reconnect_room(
        &mut self,
        reconnect: &ClientMessage,
    ) -> Result<signal_fish_server::protocol::ReconnectedPayload, FatalError> {
        let deadline = Deadline::after(Instant::now(), HANDSHAKE_TIMEOUT);
        let retry_deadline = Deadline::after(Instant::now(), Duration::from_secs(2));
        send_handshake_message(&mut self.ws, reconnect, deadline).await?;
        loop {
            let message = next_handshake_message(&mut self.ws, deadline).await?;
            if consume_join_accountability_preface(&mut self.accountability, &message, |report| {
                emit(&Event::DeliveryReport {
                    report: report.clone(),
                });
            })
            .map_err(FatalError::protocol)?
            {
                continue;
            }
            match message {
                ServerMessage::Reconnected(payload) => return Ok(*payload),
                ServerMessage::ReconnectionFailed {
                    error_code: ErrorCode::PlayerAlreadyConnected,
                    ..
                } if !retry_deadline.is_due(Instant::now()) => {
                    // Old socket cleanup may still own the live player. This
                    // refusal preserves the token; every other refusal is final.
                    tokio::time::sleep(SUCCESS_RELEASE_POLL).await;
                    send_handshake_message(&mut self.ws, reconnect, deadline).await?;
                }
                ServerMessage::ReconnectionFailed { reason, error_code } => {
                    return Err(FatalError::protocol(format!(
                        "room restore refused: {reason} ({error_code:?})"
                    )));
                }
                _ => {
                    return Err(FatalError::protocol(
                        "expected Reconnected during room restore",
                    ))
                }
            }
        }
    }

    async fn restore_snapshot(
        &mut self,
        payload: signal_fish_server::protocol::ReconnectedPayload,
    ) -> Result<(), FatalError> {
        if payload.player_id != self.my_id || payload.room_id != self.room_id {
            return Err(FatalError::protocol(
                "room restore changed the room or player identity",
            ));
        }
        let token_rotated = payload.reconnection_token.as_ref().is_some_and(|token| {
            !token.is_empty() && Some(token) != self.reconnection_token.as_ref()
        });
        if self.negotiated_version >= 3 && (!token_rotated || payload.replay.is_none()) {
            return Err(FatalError::protocol(
                "v3 room restore omitted token rotation or replay status",
            ));
        }
        self.accountability
            .rebaseline_reconnected(&payload.current_players, &payload.sender_watermarks)
            .map_err(FatalError::protocol)?;
        let present: BTreeSet<_> = payload
            .current_players
            .iter()
            .map(|player| player.id)
            .collect();
        if !present.contains(&self.my_id) {
            return Err(FatalError::protocol(
                "room restore snapshot omitted this player",
            ));
        }
        // A snapshot supersedes missed control events. Applying their history
        // on top could resurrect departed members or stale readiness.
        self.present = present;
        self.members_seen.extend(self.present.iter().copied());
        for peer in self.present.clone() {
            if peer != self.my_id {
                self.exchange_ledger.reset_incarnation(peer);
                self.clear_peer_exchange_retry_evidence(peer);
                self.clear_peer_exchange_receipts(peer);
            }
        }
        self.lobby_state = Some(payload.lobby_state.clone());
        self.in_lobby = payload.lobby_state == LobbyState::Lobby;
        self.game_started = payload.lobby_state == LobbyState::Finalized;
        self.late_joined = self.game_started;
        self.ready_sent = payload.ready_players.contains(&self.my_id);
        self.start_game_gate = StartGameGate::new(payload.ready_players.iter().copied().collect());
        self.reconnection_token = payload.reconnection_token;
        self.initial_session_plan_pending = self.negotiated_version >= 3 && self.game_started;
        self.pending_membership_plans.clear();
        for peer in self.expected_peers.clone() {
            self.remove_pair_obligation(peer).await;
        }
        self.reset_peer_engine()?;
        self.current_session_generation = None;
        self.current_session_topology = None;
        self.current_session_transport = None;
        self.promotion_requested = false;
        self.promotion_operation_id = None;
        self.promotion_result_seen = false;
        self.promotion_refused = None;
        self.pending_signals.clear();
        self.pending_signal_deadlines.clear();
        self.pending_pair_directives.clear();
        self.webrtc_plan_seen = false;
        self.last_ice_servers = payload.ice_servers;
        self.transport_status = None;
        self.p2p_deadline = None;
        self.p2p_retry_at = None;
        self.p2p_rebuild_release_poll_at = None;
        self.p2p_rebuild_released = self.cli.p2p_rebuild_release_file.is_none();
        self.deferred_exchange.clear();
        self.exchange_released = self.cli.exchange_release_file.is_none();
        self.unreliable_exchange_released = self.cli.unreliable_exchange_release_file.is_none();
        self.drop_ice_from = None;
        self.exchange_release_poll_at = None;
        self.unreliable_exchange_release_poll_at = None;
        self.peer_status_from.clear();
        self.relay_received_from.clear();
        self.relay_sent = false;
        self.relay_send_at = (self.cli.relay_payload.is_some() && self.game_started)
            .then(|| checked_deadline(Instant::now(), RELAY_SEND_SETTLE));
        self.exchange_ready_reported = false;
        self.exchange_reliable_ready_reported = false;
        self.linger_until = None;
        self.success_criteria_reported = false;
        self.success_hold_started_at = None;
        self.success_release_observed_at = None;
        self.success_release_poll_at = None;
        emit(&Event::Reconnected {
            attempt: self.reconnect_attempts,
            player_id: self.my_id,
            lobby_state: payload.lobby_state,
            current_players: self.present.iter().copied().collect(),
            sender_watermarks: payload.sender_watermarks,
            replay: payload.replay,
            token_rotated,
        });
        Ok(())
    }

    /// Earliest pending timer (the run deadline at the latest), so the select
    /// loop always wakes for due work even on a silent wire.
    fn next_wake(&self) -> Instant {
        // Once a harness-held client has reported success, the soft run
        // deadline no longer applies: the release path or the configured
        // binary-wide watchdog frontier is authoritative. Starting from the
        // release poll or post-release linger avoids a busy loop after
        // `run_deadline` passes.
        let mut wake = keepalive_wake(self.next_ping_at, self.pong_deadline);
        if let Some(base) = harness_aware_base_wake(
            self.run_deadline,
            self.success_release_poll_at,
            self.linger_until,
            self.success_criteria_reported,
        ) {
            wake = wake.min(base);
        }
        if !self.relay_sent {
            if let Some(at) = self.relay_send_at {
                wake = wake.min(at);
            }
        }
        if let Some(at) = self.p2p_deadline.and_then(Deadline::finite) {
            wake = wake.min(at);
        }
        if let Some(at) = self.p2p_retry_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.reconnect_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.p2p_release_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.p2p_rebuild_release_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.linger_until {
            wake = wake.min(at);
        }
        if let Some(at) = self.success_release_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.selected_pair_evidence.poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.exchange_release_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.unreliable_exchange_release_poll_at {
            wake = wake.min(at);
        }
        if let Some(at) = self.unreliable_exchange_retry_at {
            wake = wake.min(at);
        }
        wake
    }

    /// Fire due timers; returns `Some(exit_code)` when the run is over.
    async fn process_timers(&mut self) -> Result<Option<i32>, FatalError> {
        while let Some(completion) = self.engine.take_ready_negotiation() {
            self.complete_negotiation(completion).await?;
        }
        let now = Instant::now();
        if self.reconnect_poll_at.is_some_and(|at| now >= at) {
            let deadline = self.run_deadline;
            deadline
                .timeout(self.maybe_reconnect())
                .await
                .map_err(|_| FatalError::protocol("room restore exceeded run deadline"))??;
        }

        // Mandatory keepalive: send `Ping` on cadence and demand a timely
        // `Pong`. An unanswered ping is a broken connection or control path —
        // fail loudly rather than idle into the server's eviction.
        //
        // AT MOST ONE ping is outstanding at a time: a new `Ping` is sent only
        // once the previous one's `Pong` has cleared the deadline. A single
        // deadline then unambiguously tracks the single in-flight ping — a
        // stale `Pong` can never clear the deadline of a newer, still-pending
        // ping (the answer arrives while nothing is pending and is a no-op).
        //
        if self.pong_deadline.is_some_and(|at| now >= at) && self.pong_grace_applied {
            use futures_util::{FutureExt, StreamExt};

            for _ in 0..MAX_KEEPALIVE_CONTROL_FRAMES {
                let Some(frame) = self.ws.next().now_or_never() else {
                    break;
                };
                self.handle_server_input(frame, Instant::now()).await?;
                if self.pong_deadline.is_none() {
                    break;
                }
            }
        }
        if self.pong_deadline.is_some_and(|at| now >= at) {
            if self.pong_grace_applied {
                return Err(FatalError::connection(format!(
                    "server did not answer Ping within {PONG_TIMEOUT:?} (+{PONG_DRAIN_GRACE:?} drain grace)"
                )));
            }
            self.pong_deadline = Some(checked_deadline(now, PONG_DRAIN_GRACE));
            self.pong_grace_applied = true;
        }
        if now >= self.next_ping_at && self.pong_deadline.is_none() {
            self.send_message(&ClientMessage::Ping).await?;
            let sent_at = Instant::now();
            self.next_ping_at = checked_deadline(sent_at, PING_INTERVAL);
            self.pong_deadline = Some(checked_deadline(sent_at, PONG_TIMEOUT));
            self.pong_grace_applied = false;
        }

        if !self.relay_sent && self.relay_send_at.is_some_and(|at| now >= at) {
            self.send_relay_payload().await?;
        }

        self.process_p2p_gate(now).await?;

        let mut now = Instant::now();
        if self.p2p_retry_at.is_some_and(|at| now >= at)
            || self
                .p2p_deadline
                .is_some_and(|deadline| deadline.is_due(now))
        {
            self.drain_queued_engine_events().await?;
            now = Instant::now();
        }

        if self.p2p_retry_at.is_some_and(|at| now >= at) {
            self.retry_incomplete_pairs(now).await?;
        }

        if self
            .p2p_deadline
            .is_some_and(|deadline| deadline.is_due(now))
        {
            for peer in self.expected_peers.difference(&self.connected_pairs) {
                tracing::warn!(
                    %peer,
                    snapshot = %self.engine.diagnostic_snapshot(*peer),
                    "P2P connection timed out"
                );
            }
            // The current P2P window expired: report any real state change.
            self.resolve_transport_status().await?;
            self.p2p_deadline = None;
            self.p2p_retry_at = None;
            self.retrying_pairs.clear();
        }

        self.process_p2p_rebuild_gate(now).await?;
        self.process_exchange_gate(now).await?;
        self.process_unreliable_exchange_gate(now).await?;
        let exchange_open = self.exchange_window_open_at(now).await?;
        self.process_unreliable_exchange_retry(now, exchange_open);
        self.process_selected_pair_evidence(now);
        let ready_probes = take_ready_selected_pair_probes(&mut self.selected_pair_rx);
        let run_deadline = self.run_deadline;
        apply_selected_pair_probes_before_run_deadline(
            ready_probes,
            |result| self.handle_selected_pair_probe(result),
            now,
            run_deadline,
        );

        let now = Instant::now();
        if self.run_deadline.is_due(now) || self.linger_until.is_some_and(|at| now >= at) {
            self.drain_ready_server_input().await?;
        }
        let now = Instant::now();
        self.arm_success_linger(now).await?;
        if self.linger_until.is_some_and(|at| now >= at) {
            self.drain_queued_engine_events().await?;
            // Criteria can regress during the linger: an authoritative plan or
            // a freshly connected pair adds new obligations (exchange,
            // peer-status). Re-validate at expiry; on regression clear the
            // linger and keep running — it is re-armed when criteria hold
            // again.
            if self.criteria_met() {
                return Ok(Some(EXIT_SUCCESS));
            }
            tracing::debug!(
                unmet = ?self.unmet_criteria(),
                "success criteria regressed during the exit linger; continuing"
            );
            self.linger_until = None;
        }

        if self.run_deadline.is_due(Instant::now()) {
            self.drain_queued_engine_events().await?;
            self.arm_success_linger(Instant::now()).await?;
            let release_pending = self.success_release_pending().await?;
            if should_defer_success_at_run_deadline(
                release_pending,
                self.success_criteria_reported,
                self.linger_until.is_some(),
            ) {
                return Ok(None);
            }
            if self.criteria_met() {
                return Ok(Some(EXIT_SUCCESS));
            }
            if self.cli.exchange {
                self.report_exchange_timeout().await;
            }
            emit(&Event::Error {
                message: format!(
                    "--run-for-secs elapsed with unmet success criteria: {}",
                    self.unmet_criteria().join(", ")
                ),
            });
            return Ok(Some(EXIT_CRITERIA_UNMET));
        }
        Ok(None)
    }

    /// The failed verdict is fixed before concurrent diagnostic queries begin.
    /// Sampling cannot pay exchange debt or extend the gameplay window.
    async fn report_exchange_timeout(&self) {
        let deadline = Deadline::after(Instant::now(), Duration::from_millis(250));
        let snapshots =
            futures_util::future::join_all(self.exchange_ledger.obligations.iter().map(
                |peer| async move {
                    (
                        *peer,
                        self.engine
                            .transport_diagnostic_snapshot_until(*peer, deadline)
                            .await,
                    )
                },
            ))
            .await;
        for (peer, snapshot) in snapshots {
            let missing_sent = ExchangeLedger::missing_labels(self.exchange_ledger.sent.get(&peer));
            let missing_received =
                ExchangeLedger::missing_labels(self.exchange_ledger.received.get(&peer));
            if !missing_sent.is_empty() || !missing_received.is_empty() {
                tracing::warn!(%peer,
                    snapshot = %json!({
                        "missing_sent": missing_sent,
                        "missing_received": missing_received,
                        "connected": self.connected_pairs.contains(&peer),
                        "link": self.engine.diagnostic_snapshot(peer),
                    }),
                    "Exchange timed out");
            }
            crate::engine::report_transport_diagnostic(peer, "failed_cutoff", &snapshot);
        }
    }

    async fn drain_queued_engine_events(&mut self) -> Result<(), FatalError> {
        let queued_events = self.engine_rx.len();
        for _ in 0..queued_events {
            let Ok(event) = self.engine_rx.try_recv() else {
                break;
            };
            self.handle_engine_event(event).await?;
        }
        Ok(())
    }

    async fn arm_success_linger(&mut self, now: Instant) -> Result<(), FatalError> {
        if !self.criteria_met() {
            let release_pending =
                self.success_criteria_reported && self.success_release_pending().await?;
            self.success_release_poll_at =
                release_pending.then_some(checked_deadline(now, SUCCESS_RELEASE_POLL));
            return Ok(());
        }
        if self.cli.success_release_file.is_some() && !self.success_criteria_reported {
            emit(&Event::SuccessCriteriaMet);
            self.success_criteria_reported = true;
            self.success_hold_started_at = Some(now);
        }
        if self.success_release_pending().await? {
            self.linger_until = None;
            self.success_release_poll_at = Some(checked_deadline(now, SUCCESS_RELEASE_POLL));
        } else {
            self.success_release_poll_at = None;
            if self.linger_until.is_none() {
                self.linger_until = Some(checked_deadline(now, EXIT_LINGER));
            }
        }
        Ok(())
    }

    async fn exchange_window_end(&mut self) -> Result<Option<Instant>, FatalError> {
        let run_until = self.run_deadline.finite();
        if !self.success_criteria_reported {
            return Ok(run_until);
        }
        if self.success_release_pending().await? {
            return Ok(None);
        }
        Ok(run_until.map(|run_until| {
            self.linger_until
                .map_or(run_until, |linger_until| run_until.max(linger_until))
        }))
    }

    async fn exchange_window_open_at(&mut self, observed_at: Instant) -> Result<bool, FatalError> {
        if !self.run_deadline.is_due(observed_at) {
            return Ok(true);
        }
        self.success_release_pending().await?;
        let during_hold = self.cli.success_release_file.is_some()
            && self.success_hold_started_at.is_some_and(|started_at| {
                observed_at >= started_at
                    && self
                        .success_release_observed_at
                        .is_none_or(|released_at| observed_at < released_at)
            });
        let during_linger = self.linger_until.is_some_and(|until| {
            until
                .checked_sub(EXIT_LINGER)
                .is_some_and(|started_at| observed_at >= started_at && observed_at < until)
        });
        Ok(during_hold || (self.success_criteria_reported && during_linger))
    }

    async fn success_release_pending(&mut self) -> Result<bool, FatalError> {
        if self.success_release_observed_at.is_some() {
            return Ok(false);
        }
        let pending = Self::release_file_pending(
            self.cli.success_release_file.as_deref(),
            "--success-release-file",
        )
        .await?;
        if self.cli.success_release_file.is_some() && !pending {
            self.success_release_observed_at = Some(Instant::now());
        }
        Ok(pending)
    }

    async fn exchange_release_pending(&self) -> Result<bool, FatalError> {
        Self::release_file_pending(
            self.cli.exchange_release_file.as_deref(),
            "--exchange-release-file",
        )
        .await
    }

    async fn unreliable_exchange_release_pending(&self) -> Result<bool, FatalError> {
        Self::release_file_pending(
            self.cli.unreliable_exchange_release_file.as_deref(),
            "--unreliable-exchange-release-file",
        )
        .await
    }

    async fn p2p_release_pending(&self) -> Result<bool, FatalError> {
        Self::release_file_pending(self.cli.p2p_release_file.as_deref(), "--p2p-release-file").await
    }

    async fn p2p_rebuild_release_pending(&self) -> Result<bool, FatalError> {
        Self::release_file_pending(
            self.cli.p2p_rebuild_release_file.as_deref(),
            "--p2p-rebuild-release-file",
        )
        .await
    }

    async fn process_p2p_rebuild_gate(&mut self, now: Instant) -> Result<(), FatalError> {
        if self.lobby_state.is_none()
            || self.p2p_rebuild_released
            || !self.exchange_ready_reported
            || self
                .p2p_rebuild_release_poll_at
                .is_some_and(|poll_at| now < poll_at)
        {
            return Ok(());
        }
        if self.p2p_rebuild_release_pending().await? {
            self.p2p_rebuild_release_poll_at = Some(checked_deadline(now, SUCCESS_RELEASE_POLL));
            return Ok(());
        }

        self.p2p_rebuild_released = true;
        self.p2p_rebuild_release_poll_at = None;
        // The coordinated generation owns a fresh bounded P2P window even if
        // the lossy formation consumed the original one. Its reserved final
        // attempt is never scheduled by the automatic retry timer.
        self.p2p_deadline = Some(Deadline::after(
            now,
            Duration::from_secs(self.cli.p2p_timeout_secs),
        ));
        self.p2p_retry_at = None;
        let initiator_peers: Vec<PlayerId> = self
            .expected_peers
            .iter()
            .copied()
            .filter(|peer| self.pair_roles.get(peer) == Some(&true))
            .collect();
        for peer in initiator_peers {
            let attempt = self.cli.p2p_retry_count;
            if self
                .pair_retry_attempts
                .get(&peer)
                .is_some_and(|current| *current >= attempt)
            {
                return Err(FatalError::protocol(format!(
                    "--p2p-rebuild-release-file reserved retry generation was already consumed for {peer}"
                )));
            }
            self.request_pair_retry(peer, attempt).await?;
        }
        Ok(())
    }

    async fn process_p2p_gate(&mut self, now: Instant) -> Result<(), FatalError> {
        if self.lobby_state.is_none()
            || self.p2p_released
            || self
                .p2p_release_poll_at
                .is_some_and(|poll_at| now < poll_at)
        {
            return Ok(());
        }
        if self.p2p_release_pending().await? {
            self.p2p_release_poll_at = Some(checked_deadline(now, SUCCESS_RELEASE_POLL));
            return Ok(());
        }

        self.p2p_released = true;
        self.p2p_release_poll_at = None;
        let pending = std::mem::take(&mut self.pending_pair_directives);
        emit(&Event::P2pGateReleased {
            pending_pairs: pending.len(),
        });
        let started = Instant::now();
        for (peer, initiate) in pending {
            self.establish_pair_generation(peer, initiate, PairGeneration::Plan(started))
                .await?;
        }
        Ok(())
    }

    async fn release_file_pending(
        path: Option<&std::path::Path>,
        flag: &'static str,
    ) -> Result<bool, FatalError> {
        let Some(path) = path else {
            return Ok(false);
        };
        let path = path.to_path_buf();
        let display = path.display().to_string();
        tokio::task::spawn_blocking(move || path.try_exists())
            .await
            .map_err(|error| {
                FatalError::connection(format!(
                    "inspect {flag} {display}: metadata task failed: {error}"
                ))
            })?
            .map(|exists| !exists)
            .map_err(|error| FatalError::connection(format!("inspect {flag} {display}: {error}")))
    }

    async fn process_exchange_gate(&mut self, now: Instant) -> Result<(), FatalError> {
        if !self.cli.exchange
            || self.exchange_released
            || !self.exchange_gate_ready()
            || self
                .exchange_release_poll_at
                .is_some_and(|poll_at| now < poll_at)
        {
            return Ok(());
        }
        if !self.exchange_ready_reported {
            emit(&Event::ExchangeReady);
            self.exchange_ready_reported = true;
        }
        if self.reserved_rebuild_pending() {
            return Ok(());
        }
        if self.exchange_release_pending().await? {
            self.exchange_release_poll_at = Some(checked_deadline(now, SUCCESS_RELEASE_POLL));
            return Ok(());
        }

        self.exchange_released = true;
        self.exchange_release_poll_at = None;
        let peers: Vec<PlayerId> = self.connected_pairs.iter().copied().collect();
        let labels = if self.cli.unreliable_exchange_release_file.is_some() {
            &[RELIABLE_LABEL][..]
        } else {
            &[RELIABLE_LABEL, UNRELIABLE_LABEL][..]
        };
        for peer in peers {
            self.queue_exchange(peer, labels);
        }
        Ok(())
    }

    async fn process_unreliable_exchange_gate(&mut self, now: Instant) -> Result<(), FatalError> {
        if self.unreliable_exchange_released
            || !self.exchange_released
            || !self.exchange_reliable_gate_ready()
            || self
                .unreliable_exchange_release_poll_at
                .is_some_and(|poll_at| now < poll_at)
        {
            return Ok(());
        }
        if !self.exchange_reliable_ready_reported {
            emit(&Event::ExchangeReliableReady);
            self.exchange_reliable_ready_reported = true;
        }
        if self.unreliable_exchange_release_pending().await? {
            self.unreliable_exchange_release_poll_at =
                Some(checked_deadline(now, SUCCESS_RELEASE_POLL));
            return Ok(());
        }

        self.unreliable_exchange_released = true;
        self.unreliable_exchange_release_poll_at = None;
        let peers: Vec<PlayerId> = self.connected_pairs.iter().copied().collect();
        for peer in peers {
            self.queue_exchange(peer, &[UNRELIABLE_LABEL]);
        }
        Ok(())
    }

    /// Re-send the zero-retransmit unreliable probe while its bounded retry
    /// budget remains. An inbound probe is not an acknowledgment of ours, so
    /// a receipt never cancels local retries. Reliable receipts stay one-shot.
    fn process_unreliable_exchange_retry(&mut self, now: Instant, exchange_open: bool) {
        if !exchange_open {
            self.unreliable_exchange_retries.clear();
            self.unreliable_exchange_retry_peers.clear();
            self.unreliable_exchange_retry_at = None;
            self.deferred_exchange.retain(|send| !send.retry);
            return;
        }
        if self.unreliable_exchange_retry_at.is_none_or(|at| now < at) {
            return;
        }
        self.unreliable_exchange_retry_at = None;
        // Retire peers that no longer own a current link or a current-link
        // send. Their entries stay removed while another peer keeps the
        // shared timer armed.
        let candidates: Vec<PlayerId> = self
            .unreliable_exchange_retry_peers
            .iter()
            .copied()
            .collect();
        let mut active = BTreeSet::new();
        for peer in candidates {
            if self.connected_pairs.contains(&peer)
                && self
                    .exchange_ledger
                    .has_sent_on_current_link(peer, UNRELIABLE_LABEL)
            {
                active.insert(peer);
            } else {
                self.unreliable_exchange_retries.remove(&peer);
            }
        }
        self.unreliable_exchange_retry_peers = active;
        let peers: Vec<PlayerId> = self
            .unreliable_exchange_retry_peers
            .iter()
            .copied()
            .collect();
        for peer in peers {
            // One retry per peer is in flight at a time so a late completion
            // cannot consume a newer retry's marker.
            if self
                .retry_exchange_sends_in_flight
                .contains(&(peer, UNRELIABLE_LABEL.to_string()))
            {
                continue;
            }
            let attempts = self
                .unreliable_exchange_retries
                .get(&peer)
                .copied()
                .unwrap_or(0);
            if attempts >= MAX_UNRELIABLE_EXCHANGE_RETRIES {
                self.unreliable_exchange_retries.remove(&peer);
                self.unreliable_exchange_retry_peers.remove(&peer);
                continue;
            }
            self.unreliable_exchange_retries
                .insert(peer, attempts.saturating_add(1));
            self.queue_unreliable_exchange_retry(peer);
        }
        if !self.unreliable_exchange_retry_peers.is_empty() {
            self.unreliable_exchange_retry_at =
                Some(checked_deadline(now, UNRELIABLE_EXCHANGE_RETRY_INTERVAL));
        }
    }

    fn clear_unreliable_exchange_retry(&mut self, peer: PlayerId) {
        self.unreliable_exchange_retries.remove(&peer);
        self.unreliable_exchange_retry_peers.remove(&peer);
        self.deferred_exchange
            .retain(|send| send.peer != peer || !send.retry);
        if self.unreliable_exchange_retry_peers.is_empty() {
            self.unreliable_exchange_retry_at = None;
        }
    }

    fn clear_peer_exchange_retry_evidence(&mut self, peer: PlayerId) {
        self.clear_unreliable_exchange_retry(peer);
        self.retry_exchange_sends_in_flight
            .retain(|(pending_peer, _)| *pending_peer != peer);
        self.received_exchange_acks
            .retain(|(acked_peer, _)| *acked_peer != peer);
        self.sent_exchange_acks
            .retain(|(acked_peer, _)| *acked_peer != peer);
    }

    /// Drop receipt deduplication only when the incarnation can no longer
    /// deliver an already-admitted receipt.
    fn clear_peer_exchange_receipts(&mut self, peer: PlayerId) {
        self.reported_exchange_receipts
            .retain(|(receipt_peer, _, _)| *receipt_peer != peer);
    }

    fn exchange_gate_ready(&self) -> bool {
        self.all_expected_pairs_connected()
            && self.expected_peers.iter().all(|peer| {
                !needs_ice_gathering_marker(
                    self.engine.is_paired(*peer),
                    self.ice_gathering_complete.contains(peer),
                )
            })
    }

    fn exchange_reliable_gate_ready(&self) -> bool {
        self.cli.unreliable_exchange_release_file.is_some()
            && self.all_expected_pairs_connected()
            && self
                .exchange_ledger
                .label_complete(&self.expected_peers, RELIABLE_LABEL)
    }

    fn queue_exchange(&mut self, peer: PlayerId, labels: &[&'static str]) {
        for &label in labels {
            self.deferred_exchange.push_back(DeferredExchangeSend {
                peer,
                label,
                channel: self.engine.channel(peer, label),
                retry: false,
            });
        }
    }

    /// Queue only the transport retry; the logical send event stays one-shot.
    fn queue_unreliable_exchange_retry(&mut self, peer: PlayerId) {
        self.deferred_exchange.push_back(DeferredExchangeSend {
            peer,
            label: UNRELIABLE_LABEL,
            channel: self.engine.channel(peer, UNRELIABLE_LABEL),
            retry: true,
        });
    }

    /// Find the first queued probe whose peer state is available.
    fn dispatchable_exchange_position(&self) -> Option<usize> {
        self.deferred_exchange.iter().position(|send| {
            !self.engine.negotiation_pending(send.peer) || self.connected_pairs.contains(&send.peer)
        })
    }

    /// Dispatch one queued probe; pending RTC work belongs to its physical link.
    async fn process_deferred_exchange(&mut self) -> Result<(), FatalError> {
        if let Some(DeferredExchangeSend {
            peer,
            label,
            channel: queued_channel,
            retry,
        }) = self
            .dispatchable_exchange_position()
            .and_then(|position| self.deferred_exchange.remove(position))
        {
            /* A returning member can re-arm gates while sibling sends are queued.
             * Release queues live peers again, so discard held work without
             * recording a send. */
            if !self.exchange_released
                || (label == UNRELIABLE_LABEL && !self.unreliable_exchange_released)
            {
                return Ok(());
            }
            if retry {
                if !self.unreliable_exchange_retry_peers.contains(&peer) {
                    // The acknowledgment or exhaustion already retired this
                    // queued transport retry.
                    return Ok(());
                }
                if !self.exchange_window_open_at(Instant::now()).await? {
                    return Ok(());
                }
                if self
                    .retry_exchange_sends_in_flight
                    .contains(&(peer, label.to_string()))
                {
                    return Ok(());
                }
            }
            let current_channel = self.engine.channel(peer, label);
            let same_channel = match (&queued_channel, &current_channel) {
                (Some(queued), Some(current)) => std::sync::Arc::ptr_eq(queued, current),
                (None, None) => true,
                _ => false,
            };
            if same_channel
                && self.connected_pairs.contains(&peer)
                && if retry {
                    self.exchange_ledger.has_sent_on_current_link(peer, label)
                } else {
                    !self.exchange_ledger.has_sent_on_current_link(peer, label)
                }
            {
                let text = format!(
                    r#"{{"from":"{}","channel":"{}","seq":0}}"#,
                    self.my_id, label
                );
                let deadline = self.exchange_send_deadline(peer).await?;
                let expiry_retry = (self.cli.interop_resend_expired_probe
                    && self.cli.channel_profile.is_godot()
                    && label == UNRELIABLE_LABEL)
                    .then(|| self.engine.exchange_peer_connection(peer))
                    .flatten();
                #[cfg(test)]
                let hook = self.exchange_send_hook.clone();
                let started = self
                    .engine
                    .start_channel_send(
                        peer,
                        label,
                        text.clone(),
                        deadline,
                        move |channel, text| {
                            #[cfg(test)]
                            if let Some(hook) = hook {
                                return hook.lock().unwrap()(channel, text);
                            }
                            Box::pin(async move {
                                if let Some(pc) = expiry_retry {
                                    send_godot_interop_probe(pc.as_ref(), channel.as_ref(), &text)
                                        .await
                                } else {
                                    channel.send_text(&text).await
                                }
                            })
                                as std::pin::Pin<
                                    Box<dyn Future<Output = webrtc::error::Result<()>> + Send>,
                                >
                        },
                    )
                    .await;
                match started {
                    Some(result) => {
                        self.complete_exchange_send(peer, label, text, result, retry)
                            .await?;
                    }
                    None if retry => {
                        self.retry_exchange_sends_in_flight
                            .insert((peer, label.to_string()));
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// Capture the shortest active send, peer-operation, and exchange deadline.
    async fn exchange_send_deadline(&mut self, peer: PlayerId) -> Result<Deadline, FatalError> {
        let window_end = self.exchange_window_end().await?;
        let operation = self.negotiation_deadline(peer);
        let local = Deadline::after(Instant::now(), CHANNEL_SEND_TIMEOUT);
        let deadline = match (operation.finite(), local.finite()) {
            (Some(a), Some(b)) => a.min(b).into(),
            (Some(_), None) => operation,
            _ => local,
        };
        let deadline = match (deadline.finite(), window_end) {
            (Some(local), Some(window)) => local.min(window).into(),
            (None, Some(window)) => window.into(),
            _ => deadline,
        };
        Ok(deadline)
    }

    /// Credit a successful current-link probe or retire its failed transport.
    async fn complete_exchange_send(
        &mut self,
        peer: PlayerId,
        label: &str,
        text: String,
        result: Result<(), String>,
        retry: bool,
    ) -> Result<(), FatalError> {
        if let Err(message) = result {
            emit(&Event::Error { message });
            return self
                .handle_peer_transport_loss(peer, &format!("data-channel send failed on {label}"))
                .await;
        }
        if retry {
            // A retry owns no new logical send evidence.
            return Ok(());
        }
        self.exchange_ledger.note_sent(peer, label);
        if label == UNRELIABLE_LABEL {
            let acked = self.engine.generation_of(peer).is_some_and(|generation| {
                self.received_exchange_acks.contains(&(peer, generation))
            });
            if !acked {
                self.unreliable_exchange_retries.insert(peer, 0);
                self.unreliable_exchange_retry_peers.insert(peer);
                self.unreliable_exchange_retry_at = Some(checked_deadline(
                    Instant::now(),
                    UNRELIABLE_EXCHANGE_RETRY_INTERVAL,
                ));
            }
        }
        if ExchangeLedger::missing_labels(self.exchange_ledger.sent_on_current_link.get(&peer))
            .is_empty()
        {
            self.engine.start_exchange_diagnostic(peer, EXIT_LINGER);
        }
        emit(&Event::ChannelMessageSent {
            peer,
            label: label.to_string(),
            text,
        });
        Ok(())
    }

    /// Await exchange probes through the same operation used by the scheduler.
    #[cfg(test)]
    async fn send_exchange(&mut self, peer: PlayerId, labels: &[&str]) -> Result<(), FatalError> {
        if let Some(hook) = self.exchange_send_hook.clone() {
            return self
                .send_exchange_with(peer, labels, move |channel, text| {
                    hook.lock().unwrap()(channel, text)
                })
                .await;
        }
        self.send_exchange_with(peer, labels, |channel, text| async move {
            channel.send_text(&text).await
        })
        .await
    }

    /// Exercise send outcomes and deadlines with a caller-supplied test sender.
    #[cfg(test)]
    async fn send_exchange_with<Send, SendFuture>(
        &mut self,
        peer: PlayerId,
        labels: &[&str],
        mut send: Send,
    ) -> Result<(), FatalError>
    where
        Send: FnMut(std::sync::Arc<dyn webrtc::data_channel::DataChannel>, String) -> SendFuture
            + std::marker::Send,
        SendFuture: Future<Output = webrtc::error::Result<()>> + std::marker::Send,
    {
        for &label in labels {
            if self.exchange_ledger.has_sent_on_current_link(peer, label) {
                continue;
            }
            let text = format!(
                r#"{{"from":"{}","channel":"{}","seq":0}}"#,
                self.my_id, label
            );
            /* An admitted send keeps its captured deadline across harness release. */
            let deadline = self.exchange_send_deadline(peer).await?;
            let result = self
                .engine
                .channel_send_operation(peer, label, text.clone(), deadline, &mut send)
                .await;
            self.complete_exchange_send(peer, label, text, result, false)
                .await?;
        }
        Ok(())
    }

    #[cfg(test)]
    async fn handle_server_message(&mut self, message: ServerMessage) -> Result<(), FatalError> {
        self.handle_server_message_at(message, Instant::now()).await
    }

    async fn handle_server_message_at(
        &mut self,
        message: ServerMessage,
        observed_at: Instant,
    ) -> Result<(), FatalError> {
        validate_json_negotiated_server_message(&message)?;
        let is_unsupported_format_error = matches!(
            &message,
            ServerMessage::Error {
                error_code: Some(ErrorCode::UnsupportedGameDataFormat),
                ..
            }
        );
        self.accountability
            .observe_server_message(is_unsupported_format_error)
            .map_err(FatalError::protocol)?;
        match message {
            ServerMessage::RoomJoined(payload) => {
                self.accountability
                    .rebaseline_snapshot(&payload.current_players)
                    .map_err(FatalError::protocol)?;
                self.start_game_gate
                    .snapshot(payload.ready_players.iter().copied());
            }
            ServerMessage::RoomLeft => {
                for peer in self.expected_peers.clone() {
                    self.remove_pair_obligation(peer).await;
                }
                self.reset_peer_engine()?;
                self.present.clear();
                self.in_lobby = false;
                self.ready_sent = false;
                self.game_started = false;
                self.webrtc_plan_seen = false;
                self.transport_status = None;
                self.last_ice_servers.clear();
                self.p2p_deadline = None;
                self.p2p_retry_at = None;
                self.p2p_release_poll_at = None;
                self.p2p_rebuild_release_poll_at = None;
                self.deferred_exchange.clear();
                self.exchange_release_poll_at = None;
                self.unreliable_exchange_release_poll_at = None;
                self.relay_send_at = None;
                self.reconnect_poll_at = None;
                self.reconnection_token = None;
                self.peer_status_from.clear();
                self.drop_ice_from = None;
                self.accountability.reset_room();
                self.initial_session_plan_pending = false;
                self.pending_membership_plans.clear();
                self.lobby_state = None;
                self.current_session_generation = None;
                self.current_session_topology = None;
                self.current_session_transport = None;
                self.promotion_requested = false;
                self.promotion_operation_id = None;
                self.promotion_result_seen = false;
                self.promotion_refused = None;
                self.pending_signals.clear();
                self.pending_signal_deadlines.clear();
                self.start_game_gate = StartGameGate::default();
            }
            ServerMessage::PlayerJoined { player } => {
                let fresh_incarnation = self
                    .accountability
                    .note_player_joined_incarnation(&player)
                    .map_err(FatalError::protocol)?;
                // Repeated epoch announcements carry no membership change.
                if self.negotiated_version >= 3 && !fresh_incarnation {
                    return Ok(());
                }
                // V2 has no epoch, so only an observed departure proves rejoin.
                if (self.negotiated_version >= 3 && fresh_incarnation)
                    || (self.members_seen.contains(&player.id)
                        && !self.present.contains(&player.id))
                {
                    self.reset_peer_exchange_incarnation(player.id).await;
                }
                self.present.insert(player.id);
                self.members_seen.insert(player.id);
                // A joiner is always unready and no corrective broadcast
                // fires, so a cached all-ready snapshot just went stale (and
                // any in-flight latch with it). No re-issue is possible yet —
                // the joiner is provably not ready — so this only re-arms the
                // gate for the joiner's future toggle.
                self.start_game_gate.member_joined(player.id);
                if require_finalized_membership_plan(
                    &mut self.pending_membership_plans,
                    self.negotiated_version,
                    self.lobby_state.as_ref(),
                    player.id,
                    player.epoch,
                ) {
                    self.linger_until = None;
                }
                emit(&Event::PeerJoined {
                    player_id: player.id,
                    epoch: player.epoch,
                });
                self.maybe_send_ready().await?;
            }
            ServerMessage::PlayerLeft {
                player_id,
                epoch,
                final_seq,
            } => {
                self.accountability
                    .note_player_left(player_id, epoch, final_seq)
                    .map_err(FatalError::protocol)?;
                self.present.remove(&player_id);
                // Readiness belongs to the current membership: the departure
                // may restore all-ready with no readiness broadcast (an
                // unready late joiner leaving), so re-arm and recompute.
                self.start_game_gate.member_left(player_id);
                clear_departed_membership_plan(
                    &mut self.pending_membership_plans,
                    player_id,
                    epoch,
                );
                // A departed peer can no longer satisfy any pairing-derived
                // criterion: drop it from the expected set (and drop any
                // buffered signals from it). This matters during staggered
                // teardown of host sessions: a sibling's departure can trigger
                // the server's host-failover replan, which transiently names
                // soon-to-exit members as new pairs — without this removal a
                // client could wait on a peer that is already gone.
                self.remove_pair_obligation(player_id).await;
                // Departure can either complete the remaining set or remove
                // the last live P2P path. Report real state transitions while
                // suppressing duplicate snapshots.
                if self.webrtc_plan_seen
                    && (self.transport_status.is_some()
                        || self.expected_peers.is_empty()
                        || self.all_expected_pairs_connected())
                {
                    self.resolve_transport_status().await?;
                }
                emit(&Event::PlayerLeft {
                    player_id,
                    epoch,
                    final_seq,
                });
                // Harness trigger for issue #1889: once a departure leaves only
                // capable seats on a relay floor, send one promotion request.
                self.maybe_promote_mesh().await?;
                // The departure may have made the remaining membership
                // all-ready again with no readiness broadcast; recompute and
                // re-issue if so (post-finalize departures are blocked by the
                // gate's `game_started` guard).
                self.maybe_send_start_game().await?;
            }
            ServerMessage::RoomOperationResult {
                operation_id,
                result,
            } if self.promotion_operation_id == Some(operation_id) => {
                self.promotion_result_seen = true;
                match *result {
                    RoomOperationResult::SessionPromoted { generation } => {
                        emit(&Event::MeshPromotionAccepted { generation });
                    }
                    RoomOperationResult::OperationFailed { reason, error_code } => {
                        self.promotion_refused = Some(reason.clone());
                        emit(&Event::MeshPromotionRefused { reason, error_code });
                    }
                    _ => {}
                }
            }
            ServerMessage::GameStarting { peer_connections } => {
                self.game_started = true;
                self.lobby_state = Some(LobbyState::Finalized);
                if requires_authoritative_finalization_plan(self.negotiated_version) {
                    self.initial_session_plan_pending = true;
                    self.linger_until = None;
                }
                let is_authority = peer_connections
                    .iter()
                    .find(|peer| peer.player_id == self.my_id)
                    .map(|peer| peer.is_authority)
                    .unwrap_or(false);
                emit(&Event::GameStarting { is_authority });
                if self.cli.relay_payload.is_some() && !self.relay_sent {
                    self.relay_send_at = Some(checked_deadline(Instant::now(), RELAY_SEND_SETTLE));
                }
            }
            ServerMessage::SessionPlan(plan) => {
                self.initial_session_plan_pending = false;
                self.pending_membership_plans.clear();
                let generation_changed = self.current_session_generation != Some(plan.generation);
                self.current_session_generation = Some(plan.generation);
                self.current_session_topology = Some(plan.topology);
                self.current_session_transport = Some(plan.transport);
                if generation_changed {
                    self.pending_signals.clear();
                    self.pending_signal_deadlines.clear();
                }
                self.drop_ice_from =
                    resolve_drop_ice_from(self.cli.drop_ice_from, self.my_id, &plan.peers)
                        .map_err(FatalError::protocol)?;
                emit(&Event::SessionPlan {
                    generation: plan.generation,
                    topology: plan.topology,
                    transport: plan.transport,
                    host: plan.host,
                    peers: plan
                        .peers
                        .iter()
                        .map(|peer| PlanPeer {
                            player_id: peer.player_id,
                            initiate: peer.initiate,
                        })
                        .collect(),
                    ice_servers_count: plan.ice_servers.len(),
                    fallback: plan.fallback,
                });
                if self.cli.leave_on_game_start {
                    return Ok(());
                }
                if plan.transport == Transport::Direct {
                    self.reject_unsupported_direct_plan(plan.direct_endpoint.as_ref())
                        .await?;
                }
                if plan.transport == Transport::WebRtc {
                    self.webrtc_plan_seen = true;
                    self.last_ice_servers = plan.ice_servers.clone();
                }
                let planned_peers = session_plan_peer_ids(plan.transport, &plan.peers, self.my_id);
                let delta = authoritative_peer_delta(&self.expected_peers, &planned_peers);
                let rebuild_retained = generation_changed && plan.transport == Transport::WebRtc;
                let mut added = connection_targets_for_generation(&delta, rebuild_retained);
                for peer in delta.removed {
                    self.remove_pair_obligation(peer).await;
                }
                if rebuild_retained {
                    for peer in delta.retained {
                        self.prepare_retained_pair_replacement(peer).await;
                    }
                    if self.webrtc_plan_seen && self.transport_status.is_some() {
                        self.resolve_transport_status().await?;
                    }
                }
                let started = Instant::now();
                for peer in &plan.peers {
                    if plan.transport == Transport::WebRtc && peer.player_id != self.my_id {
                        self.pair_roles.insert(peer.player_id, peer.initiate);
                    }
                    if plan.transport == Transport::WebRtc && added.remove(&peer.player_id) {
                        if self.p2p_released {
                            self.establish_pair_generation(
                                peer.player_id,
                                peer.initiate,
                                PairGeneration::Plan(started),
                            )
                            .await?;
                        } else {
                            self.expected_peers.insert(peer.player_id);
                            self.pending_pair_directives
                                .insert(peer.player_id, peer.initiate);
                        }
                    }
                }
                if self.expected_peers.is_empty() || self.all_expected_pairs_connected() {
                    self.p2p_deadline = None;
                }
                if self.transport_status.is_some()
                    || (plan.transport == Transport::WebRtc
                        && (self.expected_peers.is_empty() || self.all_expected_pairs_connected()))
                {
                    self.resolve_transport_status().await?;
                }
            }
            ServerMessage::NewPeer {
                peer_id,
                you_initiate,
            } => {
                emit(&Event::NewPeer {
                    peer_id,
                    you_initiate,
                });
                // Same pairing path as a plan peer (the late-join offerer rule).
                self.pair_roles.insert(peer_id, you_initiate);
                if self.p2p_released {
                    self.establish_pair(peer_id, you_initiate).await?;
                } else {
                    self.expected_peers.insert(peer_id);
                    self.pending_pair_directives.insert(peer_id, you_initiate);
                }
            }
            ServerMessage::Signal {
                from,
                generation,
                signal,
            } => {
                self.handle_signal(from, generation, signal).await?;
            }
            ServerMessage::GameData {
                from_player,
                data,
                seq,
                epoch,
                class,
                key,
                ..
            } => {
                let disposition = self
                    .accountability
                    .record_game_data(from_player, seq, epoch, class, key)
                    .map_err(FatalError::protocol)?;
                if disposition == GameDataDisposition::Stale {
                    tracing::debug!(%from_player, ?epoch, ?seq, "discarding stale trailing GameData");
                    return Ok(());
                }
                if data.get("relay_msg").is_some()
                    && self.exchange_window_open_at(observed_at).await?
                {
                    self.relay_received_from.insert(from_player);
                }
                emit(&Event::GameDataReceived {
                    from: from_player,
                    payload: data,
                    seq,
                    epoch,
                    class,
                    key,
                });
            }
            ServerMessage::DeliveryReport(report) => {
                validate_and_observe_delivery_report(&mut self.accountability, &report, |report| {
                    emit(&Event::DeliveryReport {
                        report: report.clone(),
                    });
                })
                .map_err(FatalError::protocol)?;
            }
            ServerMessage::RelayStats {
                interval_ms,
                sent_to_you,
                dropped_for_you,
                backpressure_events,
            } => {
                self.accountability
                    .record_relay_stats(
                        interval_ms,
                        sent_to_you,
                        dropped_for_you,
                        backpressure_events,
                    )
                    .map_err(FatalError::protocol)?;
            }
            ServerMessage::Reconnected(_) => {
                return Err(FatalError::protocol(
                    "received Reconnected without a pending room restore",
                ));
            }
            ServerMessage::ReconnectionFailed { reason, error_code } => {
                return Err(FatalError::protocol(format!(
                    "room restore refused: {reason} ({error_code:?})"
                )));
            }
            ServerMessage::PlayerReconnected {
                player_id,
                epoch,
                player,
                ..
            } => {
                let fresh_incarnation = self
                    .accountability
                    .note_player_reconnected_incarnation(player_id, epoch)
                    .map_err(FatalError::protocol)?;
                if self.negotiated_version >= 3 && !fresh_incarnation {
                    return Ok(());
                }
                if let Some(player) = &player {
                    if player.id != player_id
                        || player.epoch != epoch
                        || player.seq != epoch.map(|_| 0)
                    {
                        return Err(FatalError::protocol(
                            "reconnect metadata does not match its lifecycle",
                        ));
                    }
                    self.start_game_gate.member_restored(
                        player_id,
                        player.is_ready,
                        self.present.contains(&player_id),
                    );
                }
                restore_reconnected_member(&mut self.present, &mut self.members_seen, player_id);
                self.reset_peer_exchange_incarnation(player_id).await;
                if require_finalized_membership_plan(
                    &mut self.pending_membership_plans,
                    self.negotiated_version,
                    self.lobby_state.as_ref(),
                    player_id,
                    epoch,
                ) {
                    self.linger_until = None;
                }
                emit(&Event::PeerJoined { player_id, epoch });
                self.maybe_send_ready().await?;
            }
            ServerMessage::SpectatorJoined(payload) => {
                self.accountability
                    .rebaseline_snapshot(&payload.current_players)
                    .map_err(FatalError::protocol)?;
            }
            ServerMessage::SpectatorLeft { .. } => {
                self.accountability.reset_room();
            }
            ServerMessage::PeerTransportStatus {
                peer_id,
                transport,
                connected,
            } => {
                self.peer_status_from.insert(peer_id);
                emit(&Event::PeerTransportStatus {
                    peer: peer_id,
                    transport,
                    connected,
                });
            }
            ServerMessage::Error {
                message,
                error_code: Some(ErrorCode::SlowConsumer),
            } => {
                // The server is closing this connection because it could not
                // drain its outbound queue in time. Surface it distinctly so a
                // run failure is attributable to consumption speed rather than
                // a generic server error; the imminent socket close (not this
                // frame) decides the outcome.
                tracing::warn!(%message, "server disconnected this client as a slow consumer");
                emit(&Event::Error {
                    message: format!("server disconnecting us as a slow consumer: {message}"),
                });
            }
            ServerMessage::Error {
                message,
                error_code: Some(ErrorCode::GameStartNotReady),
            } => {
                // The authoritative StartGame gate rejected our send: the room's
                // current membership is not all ready (e.g. a join slipped in
                // between the all_ready broadcast and our StartGame). Re-arm the
                // latch so the next recomputed all-ready moment re-issues — the
                // documented client contract (docs/guides/building-a-client.md
                // "StartGame authorization and readiness").
                self.start_game_gate.start_rejected();
                emit(&Event::Error {
                    message: format!(
                        "server error: {message} ({:?})",
                        ErrorCode::GameStartNotReady
                    ),
                });
            }
            ServerMessage::Error {
                message,
                error_code,
            } => {
                // Server-reported errors are surfaced but non-fatal: the relay
                // floor (and the run window) decide the outcome.
                emit(&Event::Error {
                    message: format!("server error: {message} ({error_code:?})"),
                });
            }
            ServerMessage::LobbyStateChanged {
                lobby_state,
                ready_players,
                all_ready,
            } => {
                self.lobby_state = Some(lobby_state.clone());
                self.start_game_gate.snapshot(ready_players.iter().copied());
                // Info-level so the harness's stderr capture records the lobby
                // progression (state, ready count, all_ready) for any later
                // "GameStarting not received" diagnosis.
                tracing::info!(
                    ?lobby_state,
                    ready = ready_players.len(),
                    all_ready,
                    "lobby state changed"
                );
                if lobby_state == LobbyState::Lobby {
                    self.in_lobby = true;
                    self.maybe_send_ready().await?;
                    // The lobby no longer auto-starts: the room creator issues
                    // the explicit StartGame that produces GameStarting once
                    // the recomputed readiness gate reports the full ready set.
                    self.maybe_send_start_game().await?;
                }
            }
            ServerMessage::Pong => {
                // Keepalive round-trip complete.
                self.pong_deadline = None;
                self.pong_grace_applied = false;
            }
            _ => {
                tracing::debug!("ignoring server message");
            }
        }
        Ok(())
    }

    /// Apply current-link callbacks and retain only eligible pending receipts.
    async fn handle_engine_event(&mut self, event: EngineEvent) -> Result<(), FatalError> {
        let peer = event.peer_generation().0;
        let event = match self.engine.defer_negotiation_event(event) {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.handle_peer_transport_loss(peer, &error.to_string())
                    .await?;
                return Ok(());
            }
        };
        let (event_peer, generation) = event.peer_generation();
        let pending_receipt = matches!(
            event,
            EngineEvent::ChannelMessage { .. } | EngineEvent::ChannelBinaryMessage { .. }
        ) && self.engine.owns_pending_receipt(event_peer, generation);
        if !pending_receipt && !self.engine.is_current_event(&event) {
            tracing::debug!(%event_peer, generation, "discarding stale peer-link callback");
            return Ok(());
        }
        match event {
            EngineEvent::LocalCandidate {
                peer,
                candidate_json,
                gathered,
                ..
            } => {
                // Crippled mode never reaches here (the engine drops gathered
                // candidates), so this is always a real trickle-ICE relay.
                self.send_signal(
                    peer,
                    SignalKind::IceCandidate,
                    json!({ "IceCandidate": candidate_json }),
                )
                .await?;
                // After the relay, never before: the event means "the peer can
                // see this candidate", which is what a harness asserts on.
                emit(&Event::LocalCandidate {
                    peer,
                    candidate_type: gathered.candidate_type,
                    address: gathered.address,
                    port: gathered.port,
                    protocol: gathered.protocol,
                });
            }
            EngineEvent::IceGatheringComplete { peer, .. } => {
                self.ice_gathering_complete.insert(peer);
            }
            EngineEvent::PcState { peer, state, .. } => {
                emit(&Event::PcState {
                    peer,
                    generation,
                    state: state.to_string(),
                });
                if is_terminal_peer_connection_state(&state) {
                    self.handle_peer_transport_loss(peer, &format!("connection state {state}"))
                        .await?;
                }
            }
            EngineEvent::RemoteChannel {
                peer,
                label,
                channel,
                ..
            } => {
                self.engine.store_remote_channel(peer, label, channel).await;
            }
            EngineEvent::ChannelOpen { peer, label, .. } => {
                emit(&Event::ChannelOpen {
                    peer,
                    generation,
                    label: label.clone(),
                });
                if self.engine.request_channel_open_check(peer, &label).await {
                    self.on_pair_connected(peer).await?;
                }
            }
            EngineEvent::PairReady { peer, generation } => {
                if self.engine.accept_pair_ready(peer, generation) {
                    self.on_pair_connected(peer).await?;
                }
            }
            EngineEvent::ChannelSendComplete {
                peer,
                label,
                text,
                result,
                ..
            } => {
                if self.engine.accept_channel_send(peer, &label) {
                    let retry = self
                        .retry_exchange_sends_in_flight
                        .remove(&(peer, label.clone()));
                    self.complete_exchange_send(peer, &label, text, result, retry)
                        .await?;
                }
            }
            EngineEvent::RemoteCandidateComplete { peer, result, .. } => {
                if self.engine.accept_candidate_result(peer) {
                    self.complete_remote_candidate(peer, result).await?;
                    self.drain_pending_signals(peer).await?;
                } else if self.engine.candidate_link_terminal(peer) {
                    self.handle_peer_transport_loss(peer, "terminal peer ICE completion")
                        .await?;
                }
            }
            EngineEvent::ChannelClosed {
                peer,
                generation,
                label,
                reason: observation,
            } => {
                let reason = format!("required data channel closed: {label}");
                emit(&Event::ChannelClosed {
                    peer,
                    generation,
                    label,
                    observation: Some(observation),
                });
                self.handle_peer_transport_loss(peer, &reason).await?;
            }
            EngineEvent::ChannelMessage {
                peer,
                generation,
                label,
                text,
                queue_permit,
                received_at,
                ..
            } => {
                if self.cli.exchange && label == RELIABLE_LABEL && is_exchange_ack(&text) {
                    // The reliable path proves the peer received our probe.
                    // A queued ack from a retired link must not stop the
                    // replacement link's retries.
                    if self.engine.is_current_generation(peer, generation) {
                        self.received_exchange_acks.insert((peer, generation));
                        self.clear_unreliable_exchange_retry(peer);
                    }
                    return Ok(());
                }
                if self.cli.exchange
                    && is_exchange_probe(peer, &label, &text)
                    && self.exchange_window_open_at(received_at).await?
                {
                    let first_receipt =
                        self.reported_exchange_receipts
                            .insert((peer, generation, label.clone()));
                    if first_receipt {
                        self.exchange_ledger.note_received(peer, label.clone());
                    }
                    if label == UNRELIABLE_LABEL
                        && self.engine.is_current_generation(peer, generation)
                        && !self.sent_exchange_acks.contains(&(peer, generation))
                    {
                        // A duplicate probe still needs an acknowledgment
                        // attempt: the first reliable send may have failed.
                        if let Some(reliable) = self.engine.channel(peer, RELIABLE_LABEL) {
                            let ack = tokio::time::timeout(
                                Duration::from_millis(100),
                                reliable.send_text(UNRELIABLE_PROBE_ACK),
                            )
                            .await;
                            if ack.is_ok_and(|result| result.is_ok()) {
                                self.sent_exchange_acks.insert((peer, generation));
                            }
                        }
                    }
                    if !first_receipt {
                        // A same-generation retry is one logical receipt.
                        return Ok(());
                    }
                }
                crate::event_output::stdout().emit_with_permit(
                    &Event::ChannelMessage {
                        peer,
                        generation,
                        label,
                        text,
                    },
                    queue_permit,
                );
            }
            EngineEvent::ChannelBinaryMessage {
                peer,
                label,
                data,
                queue_permit,
                ..
            } => {
                crate::event_output::stdout().emit_with_permit(
                    &Event::ChannelBinaryMessage {
                        peer,
                        generation,
                        label,
                        data_base64: BASE64_STANDARD.encode(data),
                    },
                    queue_permit,
                );
            }
            EngineEvent::ChannelReceiveRejected {
                peer,
                generation,
                label,
                failure,
            } => {
                emit(&Event::ChannelReceiveRejected {
                    peer,
                    generation,
                    label: label.clone(),
                    failure,
                });
                emit(&Event::Error {
                    message: format!(
                        "peer {peer} channel {label} exceeded receive limit {}",
                        failure.reason.as_str()
                    ),
                });
                let reason = format!("data-channel receive rejected: {label}");
                emit(&Event::ChannelClosed {
                    peer,
                    generation,
                    label,
                    observation: None,
                });
                self.handle_peer_transport_loss(peer, &reason).await?;
            }
        }
        Ok(())
    }

    /// Tear down an unusable P2P link while retaining its planned obligation.
    async fn handle_peer_transport_loss(
        &mut self,
        peer: PlayerId,
        reason: &str,
    ) -> Result<(), FatalError> {
        self.engine.report_peer_loss(peer, reason);
        self.selected_pair_evidence.clear(peer);
        self.connected_pairs.remove(&peer);
        self.clear_peer_exchange_retry_evidence(peer);
        self.p2p_reconnected_pairs.remove(&peer);
        self.ice_gathering_complete.remove(&peer);
        self.pending_signals.remove(&peer);
        self.pending_signal_deadlines.remove(&peer);
        if let Err(error) = self.engine.remove_peer(peer).await {
            let message = format!(
                "failed to close unusable peer connection {peer}; continuing on relay: {error:#}"
            );
            tracing::warn!(%peer, %error, "peer cleanup failed while engaging relay fallback");
            emit(&Event::Error { message });
        }
        if self.webrtc_plan_seen {
            self.resolve_transport_status().await?;
        }
        Ok(())
    }

    /// Retire one retained physical link before applying a newer authoritative
    /// wire generation. Logical pair/exchange observations deliberately stay
    /// intact: the replacement is a transport generation of the same planned
    /// peer obligation, not a second gameplay peer.
    async fn prepare_retained_pair_replacement(&mut self, peer: PlayerId) {
        self.engine.invalidate_pending_receipts(peer);
        self.selected_pair_evidence.clear(peer);
        self.connected_pairs.remove(&peer);
        self.clear_peer_exchange_retry_evidence(peer);
        self.clear_peer_exchange_receipts(peer);
        self.p2p_reconnected_pairs.remove(&peer);
        self.ice_gathering_complete.remove(&peer);
        self.pair_retry_attempts.remove(&peer);
        self.formed_pairs.remove(&peer);
        self.retrying_pairs.insert(peer);
        self.pending_pair_directives.remove(&peer);
        self.pending_signals.remove(&peer);
        self.pending_signal_deadlines.remove(&peer);
        if let Err(error) = self.engine.remove_peer(peer).await {
            let message = format!(
                "failed to close superseded peer connection {peer}; continuing on relay: {error:#}"
            );
            tracing::warn!(%peer, %error, "peer cleanup failed during authoritative replacement");
            emit(&Event::Error { message });
        }
    }

    /// Apply a bounded setup operation while retaining its logical peer obligation.
    async fn negotiate(
        &mut self,
        peer: PlayerId,
        operation: Negotiation,
    ) -> Result<anyhow::Result<Option<String>>, FatalError> {
        let deadline = self.negotiation_deadline(peer);
        let result = self
            .engine
            .start_negotiation(peer, operation, deadline)
            .await;
        if self.engine.negotiation_pending(peer) {
            self.pending_signal_deadlines
                .entry(peer)
                .or_insert(deadline);
        }
        if result.is_err() {
            self.handle_peer_transport_loss(peer, "negotiation failed")
                .await?;
        }
        Ok(result)
    }

    /// Publish current SDP before resuming ordered callbacks and queued signals.
    async fn complete_negotiation(
        &mut self,
        completion: NegotiationCompletion,
    ) -> Result<(), FatalError> {
        let peer = completion.peer;
        if completion.deadline.is_due(Instant::now()) {
            self.handle_peer_transport_loss(peer, "negotiation deadline expired before adoption")
                .await?;
            return Ok(());
        }
        match completion.result {
            Ok(Some(sdp)) => {
                let (kind, signal) = match completion.reply {
                    NegotiationReply::Offer => (SignalKind::Offer, json!({"Offer": sdp})),
                    NegotiationReply::Answer => (SignalKind::Answer, json!({"Answer": sdp})),
                    NegotiationReply::None => return Ok(()),
                };
                self.send_signal(peer, kind, signal).await?;
            }
            Ok(None) => {}
            Err(error) => {
                emit(&Event::Error {
                    message: format!("negotiation with {peer} failed: {error:#}"),
                });
                self.handle_peer_transport_loss(peer, "negotiation failed")
                    .await?;
                return Ok(());
            }
        }
        for event in completion.events {
            self.handle_engine_event(event).await?;
        }
        self.drain_pending_signals(peer).await
    }

    /// Select the shortest setup, queued-signal, and active session deadline.
    fn negotiation_deadline(&self, peer: PlayerId) -> Deadline {
        let now = Instant::now();
        let budget = if self.cli.p2p_timeout_secs == 0 {
            self.cli.run_for_secs
        } else {
            self.cli.p2p_timeout_secs
        };
        let operation = self
            .p2p_deadline
            .filter(|_| !self.connected_pairs.contains(&peer))
            .filter(|deadline| self.cli.p2p_timeout_secs != 0 && !deadline.is_due(now))
            .unwrap_or_else(|| Deadline::after(now, Duration::from_secs(budget)));
        let operation = match (
            operation.finite(),
            self.pending_signal_deadlines
                .get(&peer)
                .and_then(|deadline| deadline.finite()),
        ) {
            (Some(current), Some(queued)) => current.min(queued).into(),
            (None, Some(queued)) => queued.into(),
            _ => operation,
        };
        if self.success_criteria_reported && self.cli.success_release_file.is_some() {
            return operation;
        }
        match (operation.finite(), self.run_deadline.finite()) {
            (Some(a), Some(b)) => a.min(b).into(),
            (None, _) => self.run_deadline,
            (_, None) => operation,
        }
    }

    /// Pair with `peer` per the server's directive: create the connection,
    /// offer when told to, then drain any defensively buffered signals.
    async fn establish_pair(&mut self, peer: PlayerId, initiate: bool) -> Result<(), FatalError> {
        self.establish_pair_generation(peer, initiate, PairGeneration::Initial)
            .await
    }

    async fn establish_pair_generation(
        &mut self,
        peer: PlayerId,
        initiate: bool,
        generation: PairGeneration,
    ) -> Result<(), FatalError> {
        self.establish_pair_link(peer, initiate, generation).await?;
        self.drain_pending_signals(peer).await
    }

    /// Resume queued signals in arrival order without overtaking pending live ICE.
    async fn drain_pending_signals(&mut self, peer: PlayerId) -> Result<(), FatalError> {
        while !self.engine.candidate_pending(peer)
            && !self.engine.negotiation_pending(peer)
            && self.engine.is_paired(peer)
        {
            let Some(signal) = self
                .pending_signals
                .get_mut(&peer)
                .and_then(VecDeque::pop_front)
            else {
                self.pending_signals.remove(&peer);
                self.pending_signal_deadlines.remove(&peer);
                break;
            };
            self.apply_signal(peer, signal).await?;
        }
        Ok(())
    }

    /// Create one link generation without recursively draining signals. Retry
    /// handling calls this after clearing the old generation; normal pairing
    /// uses [`Self::establish_pair`] to add the defensive signal drain.
    async fn establish_pair_link(
        &mut self,
        peer: PlayerId,
        initiate: bool,
        generation: PairGeneration,
    ) -> Result<(), FatalError> {
        if self.pending_membership_plans.contains_key(&peer) {
            return Ok(());
        }
        if peer == self.my_id {
            tracing::warn!(%peer, "server asked us to pair with ourselves; ignoring");
            return Ok(());
        }
        if self.cli.leave_on_game_start {
            // A seat-vacating client logs directives (events were already
            // emitted by the caller) but does not act on them,
            // so it produces zero signaling traffic before departing.
            tracing::debug!(%peer, "leave-on-game-start: skipping pairing directive");
            return Ok(());
        }
        let newly_expected = self.expected_peers.insert(peer);
        let needs_connection = !self.engine.is_paired(peer);
        if needs_connection {
            self.ice_gathering_complete.remove(&peer);
        }
        if generation.arms_p2p_window()
            && (newly_expected || needs_connection)
            && !self.connected_pairs.contains(&peer)
        {
            arm_pair_window(
                &mut self.p2p_deadline,
                &mut self.p2p_retry_at,
                generation,
                automatic_p2p_retry_count(
                    self.cli.p2p_rebuild_release_file.is_some(),
                    self.cli.p2p_retry_count,
                ),
                Duration::from_secs(self.cli.p2p_timeout_secs),
                Instant::now(),
            );
        }
        self.pair_roles.entry(peer).or_insert(initiate);
        if matches!(generation, PairGeneration::Plan(_))
            && self.cli.p2p_timeout_secs != 0
            && self
                .p2p_deadline
                .is_some_and(|deadline| deadline.is_due(Instant::now()))
        {
            return Ok(());
        }
        let operation = Negotiation::Pair {
            initiate,
            ice_servers: self.last_ice_servers.clone(),
        };
        match self.negotiate(peer, operation).await? {
            Ok(Some(offer_sdp)) => {
                self.send_signal(peer, SignalKind::Offer, json!({ "Offer": offer_sdp }))
                    .await?;
            }
            Ok(None) => {}
            Err(error) => {
                // Negotiation failure resolves this peer's fallback status.
                emit(&Event::Error {
                    message: format!("pairing with {peer} failed: {error:#}"),
                });
            }
        }
        Ok(())
    }

    /// Ask the peer to rebuild the same planned link, then rebuild locally.
    /// The marker is sent first; the server preserves per-sender FIFO, so a
    /// responder processes it and installs its fresh peer connection before
    /// the initiator's new Offer arrives.
    async fn request_pair_retry(&mut self, peer: PlayerId, attempt: u8) -> Result<(), FatalError> {
        self.rebuild_pair(peer, attempt, true).await
    }

    /// Apply a local or remote retry exactly once per attempt number.
    async fn rebuild_pair(
        &mut self,
        peer: PlayerId,
        attempt: u8,
        notify_peer: bool,
    ) -> Result<(), FatalError> {
        if self.pending_membership_plans.contains_key(&peer) {
            return Ok(());
        }
        if self
            .pair_retry_attempts
            .get(&peer)
            .is_some_and(|current| *current >= attempt)
        {
            return Ok(());
        }
        let coordinated_rebuild = is_coordinated_p2p_rebuild_attempt(
            self.cli.p2p_rebuild_release_file.is_some(),
            attempt,
            self.cli.p2p_retry_count,
        );
        let initiate = *self.pair_roles.get(&peer).ok_or_else(|| {
            FatalError::protocol(format!("pair retry from unplanned peer {peer}"))
        })?;
        let now = Instant::now();
        let window_open = self
            .p2p_deadline
            .is_some_and(|deadline| !deadline.is_due(now));
        let formed = self.formed_pairs.contains(&peer);
        if !window_open && !formed && !coordinated_rebuild {
            tracing::debug!(%peer, attempt, "ignoring pair retry after the original P2P window");
            return Ok(());
        }
        if !window_open && formed {
            self.p2p_deadline = Some(Deadline::after(
                now,
                Duration::from_secs(self.cli.p2p_timeout_secs),
            ));
        }
        self.pair_retry_attempts.insert(peer, attempt);
        self.retrying_pairs.insert(peer);
        self.selected_pair_evidence.clear(peer);
        self.p2p_reconnected_pairs.remove(&peer);
        self.connected_pairs.remove(&peer);
        self.ice_gathering_complete.remove(&peer);
        // A retry marker belongs to the retired physical link. Its stopped
        // send task will never complete, so do not let it classify a fresh
        // replacement send as a retry.
        self.retry_exchange_sends_in_flight
            .retain(|(pending_peer, _)| *pending_peer != peer);
        // Sent/received labels are logical exchange evidence, not physical
        // generation state. Retrying the transport cannot erase either side
        // of an already observed debt.
        self.pending_signals.remove(&peer);
        self.pending_signal_deadlines.remove(&peer);
        self.pending_pair_directives.remove(&peer);
        // Decide once before the marker write. The window may expire while
        // that write awaits; a published marker still needs a local rebuild.
        if notify_peer {
            self.send_signal(peer, SignalKind::PairRetry, json!({ "PairRetry": attempt }))
                .await?;
        }
        self.engine.remove_peer(peer).await.map_err(|error| {
            FatalError::connection(format!(
                "close incomplete peer connection {peer}: {error:#}"
            ))
        })?;
        if should_report_retry_gap(
            self.webrtc_plan_seen,
            self.transport_status,
            coordinated_rebuild,
        ) {
            self.resolve_transport_status().await?;
        }
        self.establish_pair_link(peer, initiate, PairGeneration::Retry)
            .await
    }

    async fn retry_incomplete_pairs(&mut self, now: Instant) -> Result<(), FatalError> {
        self.p2p_retry_at = None;
        let retryable = retryable_missing_peers(
            &self.expected_peers,
            &self.connected_pairs,
            &self.pair_retry_attempts,
            automatic_p2p_retry_count(
                self.cli.p2p_rebuild_release_file.is_some(),
                self.cli.p2p_retry_count,
            ),
        );
        for peer in retryable {
            let attempt = self
                .pair_retry_attempts
                .get(&peer)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            self.request_pair_retry(peer, attempt).await?;
        }
        let another_retry_possible = !retryable_missing_peers(
            &self.expected_peers,
            &self.connected_pairs,
            &self.pair_retry_attempts,
            automatic_p2p_retry_count(
                self.cli.p2p_rebuild_release_file.is_some(),
                self.cli.p2p_retry_count,
            ),
        )
        .is_empty();
        self.p2p_retry_at = another_retry_possible
            .then(|| checked_deadline(now, p2p_retry_delay(self.cli.p2p_timeout_secs)));
        Ok(())
    }

    fn reset_peer_engine(&mut self) -> Result<(), FatalError> {
        /* Old callbacks must not cross room leave or restore, including retained receipts. */
        let (engine_tx, engine_rx) = mpsc::unbounded_channel();
        self.engine = Engine::new(self.cli.engine_settings(), engine_tx).map_err(|error| {
            FatalError::protocol(format!("webrtc engine init failed: {error:#}"))
        })?;
        self.engine_rx = engine_rx;
        let (selected_pair_tx, selected_pair_rx) = mpsc::unbounded_channel();
        self.selected_pair_tx = selected_pair_tx;
        self.selected_pair_rx = selected_pair_rx;
        self.selected_pair_evidence = SelectedPairEvidence::default();
        Ok(())
    }

    async fn remove_pair_obligation(&mut self, peer: PlayerId) {
        self.engine.invalidate_pending_receipts(peer);
        self.expected_peers.remove(&peer);
        self.pending_pair_directives.remove(&peer);
        self.pair_roles.remove(&peer);
        self.pair_retry_attempts.remove(&peer);
        self.formed_pairs.remove(&peer);
        self.connected_pairs.remove(&peer);
        self.pair_connected_reported.remove(&peer);
        self.selected_pair_evidence.clear(peer);
        self.retrying_pairs.remove(&peer);
        self.p2p_reconnected_pairs.remove(&peer);
        self.ice_gathering_complete.remove(&peer);
        self.peer_status_from.remove(&peer);
        self.clear_peer_exchange_retry_evidence(peer);
        self.clear_peer_exchange_receipts(peer);
        self.pending_signals.remove(&peer);
        self.pending_signal_deadlines.remove(&peer);
        if let Err(error) = self.engine.remove_peer(peer).await {
            tracing::debug!(%peer, %error, "failed to close removed peer connection");
        }
    }

    /// Emit `signal_received` and route an inbound signal (buffering it when
    /// the peer is not paired yet).
    async fn handle_signal(
        &mut self,
        from: PlayerId,
        generation: SessionGeneration,
        signal: serde_json::Value,
    ) -> Result<(), FatalError> {
        if self.pending_membership_plans.contains_key(&from) {
            return Ok(());
        }
        if !is_current_session_generation(self.current_session_generation, generation) {
            tracing::debug!(
                %from,
                %generation,
                current_generation = ?self.current_session_generation,
                "discarding signal outside the current authoritative generation"
            );
            return Ok(());
        }
        let attempt = self.pair_retry_attempts.get(&from).copied().unwrap_or(0);
        let Some(signal) = signal_for_retry_attempt(signal, attempt) else {
            tracing::debug!(%from, attempt, "discarding signal outside current retry attempt");
            return Ok(());
        };
        let kind = SignalKind::classify(&signal);
        emit(&Event::SignalReceived { from, kind });
        if kind == SignalKind::PairRetry {
            return self.apply_signal(from, signal).await;
        }
        if !self.engine.is_paired(from) {
            if should_buffer_signal_for_unpaired_peer(
                &self.expected_peers,
                self.pending_pair_directives.contains_key(&from),
                from,
            ) {
                if !try_buffer_planned_signal(&mut self.pending_signals, from, signal) {
                    tracing::warn!(%from, "dropping planned-peer signal because the defensive buffer is full");
                }
            } else {
                tracing::debug!(%from, "discarding signal from a peer absent from the authoritative plan");
            }
            return Ok(());
        }
        self.apply_signal(from, signal).await
    }

    /// Feed a signal into the engine. Engine-level failures are surfaced as
    /// error events but never abort the run (the relay floor stays live).
    async fn apply_signal(
        &mut self,
        from: PlayerId,
        signal: serde_json::Value,
    ) -> Result<(), FatalError> {
        let kind = SignalKind::classify(&signal);
        if kind != SignalKind::PairRetry
            && (self.engine.candidate_pending(from) || self.engine.negotiation_pending(from))
        {
            if !try_buffer_planned_signal(&mut self.pending_signals, from, signal) {
                self.handle_peer_transport_loss(from, "pending peer signal backlog limit exceeded")
                    .await?;
                emit(&Event::Error {
                    message: format!(
                        "signal from {from} failed: pending peer signal backlog limit exceeded"
                    ),
                });
            }
            return Ok(());
        }
        let result = match kind {
            SignalKind::Offer => match signal.get("Offer").and_then(|sdp| sdp.as_str()) {
                Some(sdp) => match self
                    .negotiate(from, Negotiation::Offer(sdp.to_string()))
                    .await?
                {
                    Ok(Some(answer_sdp)) => {
                        self.send_signal(from, SignalKind::Answer, json!({ "Answer": answer_sdp }))
                            .await?;
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                },
                None => Err(anyhow::anyhow!("Offer payload is not a string")),
            },
            SignalKind::Answer => match signal.get("Answer").and_then(|sdp| sdp.as_str()) {
                Some(sdp) => self
                    .negotiate(from, Negotiation::Answer(sdp.to_string()))
                    .await?
                    .map(|_| ()),
                None => Err(anyhow::anyhow!("Answer payload is not a string")),
            },
            SignalKind::IceCandidate => {
                let pairwise_drop = self.drop_ice_from == Some(from);
                if self.cli.cripple_ice || pairwise_drop {
                    // Belt and braces with the engine's loopback-only cripple
                    // mode: selected inbound candidates are dropped, never
                    // applied.
                    tracing::debug!(%from, "fault injection: dropping inbound ICE candidate");
                    if pairwise_drop {
                        emit(&Event::IceCandidateDropped { from });
                    }
                    Ok(())
                } else {
                    match signal.get("IceCandidate").and_then(|c| c.as_str()) {
                        Some(payload) => {
                            let deadline = self.negotiation_deadline(from);
                            if let Some(result) = self
                                .engine
                                .start_remote_candidate(from, payload, deadline)
                                .await
                            {
                                self.complete_remote_candidate(from, result).await?;
                            } else {
                                self.pending_signal_deadlines
                                    .entry(from)
                                    .or_insert(deadline);
                            }
                            Ok(())
                        }
                        None => Err(anyhow::anyhow!("IceCandidate payload is not a string")),
                    }
                }
            }
            SignalKind::PairRetry => match signal.get("PairRetry").and_then(|value| value.as_u64())
            {
                Some(attempt) if attempt > 0 && attempt <= u64::from(self.cli.p2p_retry_count) => {
                    match self.rebuild_pair(from, attempt as u8, false).await {
                        Err(error) if error.code == EXIT_CONNECTION_ERROR => return Err(error),
                        result => result.map_err(|error| anyhow::anyhow!(error.message)),
                    }
                }
                Some(attempt) => Err(anyhow::anyhow!(
                    "PairRetry attempt {attempt} is outside the configured retry budget"
                )),
                None => Err(anyhow::anyhow!(
                    "PairRetry payload is not a positive integer"
                )),
            },
            SignalKind::Other => Err(anyhow::anyhow!(
                "signal does not match the matchbox PeerSignal convention"
            )),
        };
        if let Err(error) = result {
            emit(&Event::Error {
                message: format!("signal from {from} failed: {error:#}"),
            });
        }
        Ok(())
    }

    /// Handle live ICE rejection separately from expiry of its captured deadline.
    async fn complete_remote_candidate(
        &mut self,
        peer: PlayerId,
        result: CandidateApplyResult,
    ) -> Result<(), FatalError> {
        match result {
            CandidateApplyResult::Applied => {}
            CandidateApplyResult::Terminal => {
                self.handle_peer_transport_loss(peer, "terminal peer ICE application")
                    .await?;
            }
            CandidateApplyResult::Rejected(message) => emit(&Event::Error {
                message: format!("signal from {peer} failed: {message}"),
            }),
            CandidateApplyResult::DeadlineElapsed => {
                self.handle_peer_transport_loss(peer, "negotiation deadline expired")
                    .await?;
                emit(&Event::Error {
                    message: format!(
                        "signal from {peer} failed: WebRTC negotiation deadline elapsed"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Both channels toward `peer` are open: emit the pair event, run the
    /// optional exchange, and check the all-pairs resolution condition.
    async fn on_pair_connected(&mut self, peer: PlayerId) -> Result<(), FatalError> {
        self.selected_pair_evidence.require(peer);
        self.start_selected_pair_probe(peer);
        self.formed_pairs.insert(peer);
        // Logical formation survives authoritative replacements and retry
        // deadlines. The engine reports formation once per physical link.
        if note_current_pair_connected(
            &mut self.connected_pairs,
            &mut self.pair_connected_reported,
            &mut self.retrying_pairs,
            peer,
        ) {
            emit(&Event::P2pPairConnected { peer });
        } else {
            self.p2p_reconnected_pairs.insert(peer);
            emit(&Event::P2pPairReconnected { peer });
        }
        if self.cli.exchange {
            self.exchange_ledger.note_connected(peer);
            self.exchange_ledger.note_link_open(peer);
        }
        if self.cli.exchange && self.exchange_released {
            let labels = if self.unreliable_exchange_released {
                &[RELIABLE_LABEL, UNRELIABLE_LABEL][..]
            } else {
                &[RELIABLE_LABEL][..]
            };
            self.queue_exchange(peer, labels);
        }
        // Initial resolution waits for all pairs; after any prior resolution,
        // one late pair is enough to change the overall any-pair state.
        if should_resolve_connected_pair(self.transport_status, self.all_expected_pairs_connected())
        {
            if self.all_expected_pairs_connected() {
                self.p2p_retry_at = None;
            }
            self.resolve_transport_status().await?;
        }
        Ok(())
    }

    fn start_selected_pair_probe(&mut self, peer: PlayerId) {
        if self.selected_pair_evidence.begin_probe(peer)
            && !self
                .engine
                .start_selected_candidate_pair_probe(peer, self.selected_pair_tx.clone())
        {
            self.selected_pair_evidence
                .probe_unavailable(peer, Instant::now());
        }
    }

    fn handle_selected_pair_probe(&mut self, result: SelectedPairProbeResult) {
        let SelectedPairProbeResult {
            peer,
            generation,
            completed_at,
            selected,
        } = result;
        if !self.engine.is_current_generation(peer, generation) {
            tracing::debug!(%peer, generation, "discarding stale selected-pair probe");
            return;
        }
        let evidence_deadline =
            selected_pair_evidence_deadline(self.run_deadline, self.success_criteria_reported);
        match self.selected_pair_evidence.complete_probe(
            peer,
            completed_at,
            evidence_deadline,
            selected.is_some(),
        ) {
            SelectedPairProbeDisposition::Observed => {
                if let Some(selected) = selected {
                    emit(&Event::SelectedCandidatePair {
                        peer,
                        local_candidate_type: selected.local_candidate_type,
                        remote_candidate_type: selected.remote_candidate_type,
                        local_candidate_address: selected.local_candidate_address,
                        remote_candidate_address: selected.remote_candidate_address,
                    });
                }
            }
            SelectedPairProbeDisposition::Retry => {
                tracing::debug!(%peer, "selected ICE candidate pair evidence is pending");
            }
            SelectedPairProbeDisposition::Ignore => {}
        }
    }

    fn process_selected_pair_evidence(&mut self, now: Instant) {
        let due = self.selected_pair_evidence.take_due(now);
        for peer in due {
            if self.connected_pairs.contains(&peer) {
                self.start_selected_pair_probe(peer);
            } else {
                self.selected_pair_evidence.clear(peer);
            }
        }
    }

    /// Transport-fallback early-resolution condition: at least one expected pair, and
    /// every CURRENTLY expected peer's pair is connected (departed peers were
    /// removed from the expectation by `PlayerLeft`).
    fn all_expected_pairs_connected(&self) -> bool {
        !self.expected_peers.is_empty()
            && self
                .expected_peers
                .iter()
                .all(|peer| self.connected_pairs.contains(peer))
    }

    /// Report a changed overall WebRTC state; suppress duplicate snapshots.
    async fn resolve_transport_status(&mut self) -> Result<(), FatalError> {
        let Some(connected) =
            changed_transport_status(self.transport_status, self.connected_pairs.len())
        else {
            return Ok(());
        };
        self.send_message(&ClientMessage::TransportStatus {
            transport: Transport::WebRtc,
            connected,
        })
        .await?;
        self.transport_status = Some(connected);
        emit(&Event::TransportStatusSent {
            transport: Transport::WebRtc,
            connected,
        });
        if !connected {
            emit(&Event::FallbackEngaged);
        }
        Ok(())
    }

    /// The native reference client demonstrates WebRTC and the relay floor; it
    /// does not implement a game-specific direct socket. Reject Direct loudly
    /// and report the fallback instead of silently treating its peer list as
    /// empty while having advertised support through a custom CLI override.
    async fn reject_unsupported_direct_plan(
        &mut self,
        endpoint: Option<&DirectEndpoint>,
    ) -> Result<(), FatalError> {
        reject_unsupported_direct_plan_with(
            endpoint,
            |message| async move { self.send_message(&message).await },
            |event| emit(&event),
        )
        .await
    }

    /// A returning member must exchange fresh traffic through any harness gates.
    async fn reset_peer_exchange_incarnation(&mut self, player_id: PlayerId) {
        self.engine.invalidate_pending_receipts(player_id);
        self.exchange_ledger.reset_incarnation(player_id);
        self.clear_peer_exchange_retry_evidence(player_id);
        self.clear_peer_exchange_receipts(player_id);
        if self.expected_peers.contains(&player_id) {
            self.prepare_retained_pair_replacement(player_id).await;
        }
        self.exchange_reliable_ready_reported = false;
        self.exchange_ready_reported = false;
        self.exchange_released = self.cli.exchange_release_file.is_none();
        self.unreliable_exchange_released = self.cli.unreliable_exchange_release_file.is_none();
        self.p2p_rebuild_released = self.cli.p2p_rebuild_release_file.is_none();
    }

    /// Send `PlayerReady` once the expected member count is seated AND the
    /// server has moved the room into the Lobby state (readiness is rejected
    /// while the room is `Waiting`; the `LobbyStateChanged{lobby}` broadcast
    /// is the deterministic go signal).
    async fn maybe_send_ready(&mut self) -> Result<(), FatalError> {
        if !self.ready_sent && self.in_lobby && self.present.len() >= self.cli.peers {
            self.send_message(&ClientMessage::PlayerReady).await?;
            self.ready_sent = true;
        }
        Ok(())
    }

    /// Send the explicit `StartGame` that finalizes the lobby when this client
    /// created the room AND every current member is ready per the recomputed
    /// readiness gate.
    ///
    /// The protocol no longer auto-starts a full, all-ready room: finalization
    /// is driven by an explicit `StartGame` from the authority — or, when no
    /// authority is designated (the interop rooms never set one), any member.
    /// The room creator is elected as that member here: it is always a v3
    /// participant that is present through finalization, so the choice is
    /// deterministic and needs no cross-client coordination. Joiners send no
    /// `StartGame`; they simply await the `GameStarting` the creator's call
    /// produces.
    ///
    /// The gate latches the send against duplicate all-ready broadcasts, but a
    /// join, a departure, readiness loss, or an authoritative `GAME_START_NOT_READY`
    /// invalidates that latch (see [`StartGameGate`]), and the next recomputed
    /// all-ready moment re-issues — the documented client contract
    /// (docs/guides/building-a-client.md "StartGame authorization and
    /// readiness"). The server re-checks readiness under its room lock, so a
    /// premature re-issue is rejected non-fatally and simply re-arms the gate.
    async fn maybe_send_start_game(&mut self) -> Result<(), FatalError> {
        if self
            .start_game_gate
            .should_send(self.cli.create_room, self.game_started, &self.present)
        {
            self.send_message(&ClientMessage::StartGame).await?;
            self.start_game_gate.note_sent();
            tracing::info!("all members ready; sent StartGame to finalize the lobby");
        }
        Ok(())
    }

    /// Send the one relay-to-mesh promotion request this harness run allows.
    ///
    /// The trigger is a departure after finalization while the room is still on
    /// the relay floor and at least one peer remains. The server revalidates
    /// the full routed roster and publishes a fresh mesh generation.
    async fn maybe_promote_mesh(&mut self) -> Result<(), FatalError> {
        if !self.cli.promote_mesh_on_peer_leave
            || self.promotion_requested
            || !self.game_started
            || self.current_session_topology != Some(Topology::Relay)
            || self.current_session_transport != Some(Transport::Relay)
            || self.present.len() < 2
        {
            return Ok(());
        }
        let operation_id = PlayerId::new_v4();
        self.send_message(&ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::PromoteToMesh),
        })
        .await?;
        self.promotion_requested = true;
        self.promotion_operation_id = Some(operation_id);
        emit(&Event::MeshPromotionRequested { operation_id });
        Ok(())
    }

    /// Send the `--relay-payload` GameData over the relay floor.
    ///
    /// Opaque probes carry an application sender header inside their raw
    /// binary payload, so v2 passthrough can identify the peer as well.
    async fn send_relay_payload(&mut self) -> Result<(), FatalError> {
        let Some(text) = self.cli.relay_payload.clone() else {
            self.relay_sent = true;
            return Ok(());
        };
        let window_end = self.exchange_window_end().await?;
        let deadline = window_end.map_or_else(
            || Deadline::after(Instant::now(), wire::WRITE_TIMEOUT),
            Deadline::from,
        );
        if deadline.is_due(Instant::now()) {
            return Ok(());
        }
        let frame = match self.game_data_encoding {
            GameDataEncoding::Json => Message::Text(
                serde_json::to_string(&wire::game_data_message(json!({ "relay_msg": text })))
                    .map_err(|error| FatalError::protocol(error.to_string()))?
                    .into(),
            ),
            GameDataEncoding::MessagePack => Message::Binary(
                rmp_serde::to_vec_named(&json!({ "relay_msg": text }))
                    .map_err(|error| FatalError::protocol(error.to_string()))?
                    .into(),
            ),
            GameDataEncoding::Rkyv | GameDataEncoding::Protobuf => {
                Message::Binary(wire::encode_opaque_relay_probe(self.my_id, text.as_bytes()).into())
            }
        };
        // A canceled write can leave a partial frame. End this connection on
        // expiry instead of retrying or counting the relay as sent.
        wire::send_frame_until(&mut self.ws, frame, deadline)
            .await
            .map_err(|error| FatalError::connection(format!("{error:#}")))?;
        self.relay_sent = true;
        self.relay_send_at = None;
        emit(&Event::GameDataSent);
        Ok(())
    }

    /// Decode a version-specific relay envelope and its application probe.
    /// V3 validates delivery stamps; v2 leaves all delivery metadata absent.
    /// Events expose the original probe bytes as base64.
    async fn handle_binary_game_data(
        &mut self,
        wire_bytes: &[u8],
        observed_at: Instant,
    ) -> Result<(), FatalError> {
        if self.game_data_encoding == GameDataEncoding::MessagePack {
            let message = wire::decode_message_pack_game_data(wire_bytes, self.negotiated_version)
                .map_err(|_| FatalError::protocol("invalid MessagePack game data"))?;
            return self.handle_server_message_at(message, observed_at).await;
        }
        let frame = if self.negotiated_version >= 3 {
            Some(wire::decode_v3_binary_game_data(wire_bytes).map_err(|_| {
                FatalError::protocol(format!(
                    "invalid v3 binary game-data envelope ({} bytes)",
                    wire_bytes.len()
                ))
            })?)
        } else {
            None
        };
        let (from, payload) = wire::decode_opaque_relay_probe(
            frame
                .as_ref()
                .map_or(wire_bytes, |frame| frame.payload.as_slice()),
            frame.as_ref().map(|frame| frame.from_player),
        )
        .map_err(|error| FatalError::protocol(error.to_string()))?;
        let seq = frame.as_ref().map(|frame| frame.seq);
        let epoch = frame.as_ref().map(|frame| frame.epoch);
        let encoding = frame
            .as_ref()
            .map_or(self.game_data_encoding, |frame| frame.encoding);
        let disposition = self
            .accountability
            .record_game_data(from, seq, epoch, None, None)
            .map_err(FatalError::protocol)?;
        if disposition == GameDataDisposition::Stale {
            tracing::debug!(%from, ?epoch, ?seq, "discarding stale trailing opaque GameData");
            return Ok(());
        }
        if self.exchange_window_open_at(observed_at).await? {
            self.relay_received_from.insert(from);
        }
        emit(&Event::GameDataReceived {
            from,
            payload: json!({ "encoding": encoding.as_wire_str(), "payload": BASE64_STANDARD.encode(payload) }),
            seq,
            epoch,
            class: None,
            key: None,
        });
        Ok(())
    }

    async fn send_signal(
        &mut self,
        to: PlayerId,
        kind: SignalKind,
        signal: serde_json::Value,
    ) -> Result<(), FatalError> {
        let generation = self.current_session_generation.ok_or_else(|| {
            FatalError::protocol(format!(
                "cannot signal peer {to} before an authoritative SessionPlan"
            ))
        })?;
        let attempt = self.pair_retry_attempts.get(&to).copied().unwrap_or(0);
        let signal = wrap_retry_signal(signal, attempt);
        self.send_message(&ClientMessage::Signal {
            to,
            generation,
            signal,
        })
        .await?;
        emit(&Event::SignalSent { to, kind });
        Ok(())
    }

    async fn send_message(&mut self, message: &ClientMessage) -> Result<(), FatalError> {
        wire::send_client_message(&mut self.ws, message)
            .await
            .map_err(|error| FatalError::connection(format!("{error:#}")))
    }

    fn reserved_rebuild_pending(&self) -> bool {
        self.cli.p2p_rebuild_release_file.is_some()
            && (!self.p2p_rebuild_released
                || !self.expected_peers.is_subset(&self.p2p_reconnected_pairs)
                || !self.expected_peers.iter().all(|peer| {
                    self.pair_retry_attempts.get(peer) == Some(&self.cli.p2p_retry_count)
                }))
    }

    /// The flag-driven minimum this client must observe to exit 0. Deep
    /// correctness assertions live in the interop harness, not here.
    fn criteria_met(&self) -> bool {
        self.unmet_criteria().is_empty()
    }

    /// Human-readable list of unmet criteria (for the failure diagnostics).
    fn unmet_criteria(&self) -> Vec<String> {
        let mut unmet = Vec::new();
        for peer in &self.expected_peers {
            if self.engine.negotiation_pending(*peer) {
                unmet.push(format!("WebRTC negotiation pending for {peer}"));
            }
        }
        if self.reserved_rebuild_pending() {
            unmet.push("awaiting requested P2P rebuild".to_string());
        }
        if self.reconnect_attempts < self.cli.reconnect_release_file.len() {
            unmet.push("awaiting requested room restore".to_string());
        }
        if !self.game_started {
            unmet.push("GameStarting not received".to_string());
        }
        // The `--expect-total-peers` gate: late-join incumbents must not exit
        // before the joiner has arrived. For default runs this equals the
        // ready barrier's member count and is met before finalization.
        if self.members_seen.len() < self.cli.effective_total_peers() {
            unmet.push(format!(
                "observed {} of {} expected distinct members",
                self.members_seen.len(),
                self.cli.effective_total_peers()
            ));
        }
        if self.initial_session_plan_pending || !self.pending_membership_plans.is_empty() {
            unmet.push(format!(
                "awaiting authoritative SessionPlan (session_pending={}, membership_epochs={})",
                self.initial_session_plan_pending,
                self.pending_membership_plans.len()
            ));
        }
        if self.webrtc_session_expected() {
            self.selected_pair_evidence.append_unmet(&mut unmet);
            for peer in &self.retrying_pairs {
                unmet.push(format!("pair retry in progress for {peer}"));
            }
            if self.transport_status.is_none() {
                unmet.push("transport status not resolved".to_string());
            }
            // Wait for each expected pair peer's own status fan-out before
            // exiting. Expected pairs are v3 + webrtc by the session
            // predicate, and a reference peer always resolves its status
            // (all-pairs-connected or its own p2p timeout), so this cannot
            // deadlock — it only prevents this process from disconnecting
            // before slower siblings' reports propagate, which would make
            // multi-process fan-out assertions racy. Waived after a late
            // join: fan-outs fire once, at report time, so reports that
            // pre-date this client's entry are never observable and waiting
            // for them would hang (the server replays nothing).
            if !self.late_joined {
                for peer in &self.expected_peers {
                    if !self.peer_status_from.contains(peer) {
                        unmet.push(format!("no PeerTransportStatus from {peer}"));
                    }
                }
            }
            if self.cli.require_ice_gathering_complete {
                for peer in &self.expected_peers {
                    if needs_ice_gathering_marker(
                        self.engine.is_paired(*peer),
                        self.ice_gathering_complete.contains(peer),
                    ) {
                        unmet.push(format!("ICE gathering incomplete for {peer}"));
                    }
                }
            }
        }
        if self.cli.exchange {
            // A fully opened pair creates a monotonic logical debt. A peer's
            // later departure or transport loss cannot make an incomplete
            // exchange vacuously successful. Never-connected fallback peers
            // create no debt and remain governed by transport status.
            unmet.extend(self.exchange_ledger.unmet_criteria());
            if self.exchange_released {
                for peer in &self.connected_pairs {
                    for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                        if label == UNRELIABLE_LABEL && !self.unreliable_exchange_released {
                            continue;
                        }
                        if !self.exchange_ledger.has_sent_on_current_link(*peer, label) {
                            unmet.push(format!(
                                "exchange probe pending on current {label} channel to {peer}"
                            ));
                        }
                    }
                }
            }
        }
        if self.cli.relay_payload.is_some() {
            if !self.relay_sent {
                unmet.push("relay payload not sent".to_string());
            }
            // Every sibling sends a relay payload in these scenarios; expect
            // one from each of the other `peers - 1` members. Waived after a
            // late join (mirroring the peer-status waiver): GameData fans out
            // at send time and is never replayed, so payloads sent before
            // this client's entry are unobservable and waiting for them
            // would hang. The late joiner's own send stays required.
            if !self.late_joined
                && self.relay_received_from.len().saturating_add(1) < self.cli.peers
            {
                unmet.push(format!(
                    "relay payloads observed from {} of {} peers",
                    self.relay_received_from.len(),
                    self.cli.peers.saturating_sub(1)
                ));
            }
        }
        if self.cli.promote_mesh_on_peer_leave {
            if !self.promotion_requested {
                unmet.push("mesh promotion trigger not observed".to_string());
            } else if !self.promotion_result_seen {
                unmet.push("mesh promotion result not received".to_string());
            }
            if let Some(reason) = &self.promotion_refused {
                unmet.push(format!("mesh promotion refused: {reason}"));
            }
        }
        unmet
    }

    /// A WebRTC plan with at least one pairing was issued, so the transport-fallback
    /// status report is owed before this client may exit successfully.
    fn webrtc_session_expected(&self) -> bool {
        self.webrtc_plan_seen && !self.expected_peers.is_empty()
    }
}

fn direct_plan_rejection_message(endpoint: Option<&DirectEndpoint>) -> String {
    let endpoint = endpoint.map_or_else(
        || "without a validated endpoint".to_string(),
        |endpoint| format!("for {}:{}", endpoint.host, endpoint.port),
    );
    format!(
        "direct SessionPlan {endpoint} is unsupported by the native reference client; using relay fallback"
    )
}

fn session_plan_peer_ids(
    transport: Transport,
    peers: &[signal_fish_server::protocol::SessionPeer],
    my_id: PlayerId,
) -> BTreeSet<PlayerId> {
    if transport == Transport::WebRtc {
        peers
            .iter()
            .map(|peer| peer.player_id)
            .filter(|peer| *peer != my_id)
            .collect()
    } else {
        BTreeSet::new()
    }
}

async fn reject_unsupported_direct_plan_with<Send, SendFuture, Emit>(
    endpoint: Option<&DirectEndpoint>,
    send: Send,
    mut emit_event: Emit,
) -> Result<(), FatalError>
where
    Send: FnOnce(ClientMessage) -> SendFuture,
    SendFuture: Future<Output = Result<(), FatalError>>,
    Emit: FnMut(Event),
{
    emit_event(Event::Error {
        message: direct_plan_rejection_message(endpoint),
    });
    send(ClientMessage::TransportStatus {
        transport: Transport::Direct,
        connected: false,
    })
    .await?;
    emit_event(Event::TransportStatusSent {
        transport: Transport::Direct,
        connected: false,
    });
    emit_event(Event::FallbackEngaged);
    Ok(())
}

/// A harness-held client treats the soft run deadline as advisory after it has
/// reported success. It must wait both for the harness release and for the
/// post-release linger that was armed on the release-observation tick.
fn should_defer_success_at_run_deadline(
    release_pending: bool,
    success_criteria_reported: bool,
    success_linger_pending: bool,
) -> bool {
    success_criteria_reported && (release_pending || success_linger_pending)
}

/// A signal-ledger harness freezes its observations only after every live
/// peer-connection generation reaches the end-of-gathering callback. A
/// terminal generation is removed from the engine and cannot emit another
/// candidate, so it is already settled even though its generation-scoped
/// marker is cleared during cleanup.
fn needs_ice_gathering_marker(is_current_generation: bool, gathering_complete: bool) -> bool {
    is_current_generation && !gathering_complete
}

fn resolve_drop_ice_from(
    ordinal: Option<usize>,
    my_id: PlayerId,
    peers: &[signal_fish_server::protocol::SessionPeer],
) -> Result<Option<PlayerId>, String> {
    let Some(ordinal) = ordinal else {
        return Ok(None);
    };
    let target_name = format!("c{ordinal:02}");
    let mut matches = peers
        .iter()
        .filter(|peer| peer.player_name == target_name)
        .map(|peer| peer.player_id);
    let target = matches.next().ok_or_else(|| {
        format!("--drop-ice-from {ordinal} did not resolve to planned peer {target_name:?}")
    })?;
    if matches.next().is_some() {
        return Err(format!(
            "--drop-ice-from {ordinal} ambiguously matched multiple planned peers named {target_name:?}"
        ));
    }
    if target == my_id {
        return Err(format!(
            "--drop-ice-from {ordinal} resolved to this client instead of a peer"
        ));
    }
    Ok(Some(target))
}

fn harness_aware_base_wake(
    run_deadline: impl Into<Deadline>,
    success_release_poll_at: Option<Instant>,
    linger_until: Option<Instant>,
    success_criteria_reported: bool,
) -> Option<Instant> {
    let run_deadline = run_deadline.into().finite();
    if success_criteria_reported {
        success_release_poll_at.or(linger_until).or(run_deadline)
    } else {
        run_deadline
    }
}

fn keepalive_wake(next_ping_at: Instant, pong_deadline: Option<Instant>) -> Instant {
    pong_deadline.unwrap_or(next_ping_at)
}

#[cfg(test)]
#[path = "client_retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
#[path = "client_receive_tests.rs"]
mod receive_tests;

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    use clap::Parser;
    use rtc::peer_connection::transport::{RTCSctpAssociationStats, RTCSctpOutboundMessageInfo};
    use tokio::time::{Duration, Instant};

    use serde_json::json;
    use signal_fish_server::protocol::{
        ClientMessage, DeliveryCountersByClass, DeliveryReportPayload, DirectEndpoint, ErrorCode,
        GameDataEncoding, LobbyState, PlayerId, RoomId, ServerMessage,
    };

    use crate::accountability::DeliveryAccountability;
    use crate::cli::Cli;
    use crate::deadline::Deadline;
    use crate::wire;

    #[test]
    fn expired_godot_probe_requires_exact_unsent_abandonment() {
        let probe = RTCSctpOutboundMessageInfo {
            message_id: 2,
            stream_id: 3,
            stream_generation: 8,
            sequence_number: 0,
            unordered: true,
            reliability: "lifetime",
            transmission_selected: false,
        };
        let before = RTCSctpAssociationStats {
            flow_control: None,
            data_chunks_received: 0,
            data_chunks_emitted: 1,
            data_chunks_retransmitted: 0,
            messages_abandoned: 1,
            last_enqueued_message: Some(RTCSctpOutboundMessageInfo {
                message_id: 1,
                ..probe
            }),
            first_abandoned_message: None,
            last_abandoned_message: None,
            data_chunks_accepted: 0,
            data_chunks_refused: 0,
            data_chunks_redundant: 0,
            sack_chunks_received: 0,
            retransmission_timeouts: 0,
            acknowledgement_timeouts: 0,
            fast_retransmissions: 0,
        };
        let after = |message| RTCSctpAssociationStats {
            messages_abandoned: 2,
            last_enqueued_message: Some(message),
            last_abandoned_message: Some(message),
            ..before
        };
        assert!(super::expired_untransmitted_probe(&before, &after(probe)));
        for message in [
            RTCSctpOutboundMessageInfo {
                transmission_selected: true,
                ..probe
            },
            RTCSctpOutboundMessageInfo {
                stream_id: 2,
                ..probe
            },
            RTCSctpOutboundMessageInfo {
                reliability: "retransmits",
                ..probe
            },
            RTCSctpOutboundMessageInfo {
                message_id: 1,
                ..probe
            },
        ] {
            assert!(!super::expired_untransmitted_probe(
                &before,
                &after(message)
            ));
        }
        let intervening_send = RTCSctpAssociationStats {
            last_enqueued_message: Some(RTCSctpOutboundMessageInfo {
                message_id: 3,
                ..probe
            }),
            ..after(probe)
        };
        assert!(!super::expired_untransmitted_probe(
            &before,
            &intervening_send
        ));
        assert!(!super::expired_untransmitted_probe(&before, &before));
    }

    #[tokio::test]
    async fn godot_probe_loop_replaces_only_a_confirmed_pre_transmission_expiry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let probe = RTCSctpOutboundMessageInfo {
            message_id: 2,
            stream_id: 3,
            stream_generation: 8,
            sequence_number: 0,
            unordered: true,
            reliability: "lifetime",
            transmission_selected: false,
        };
        let before = RTCSctpAssociationStats {
            flow_control: None,
            data_chunks_received: 0,
            data_chunks_emitted: 1,
            data_chunks_retransmitted: 0,
            messages_abandoned: 1,
            last_enqueued_message: Some(RTCSctpOutboundMessageInfo {
                message_id: 1,
                ..probe
            }),
            first_abandoned_message: None,
            last_abandoned_message: None,
            data_chunks_accepted: 0,
            data_chunks_refused: 0,
            data_chunks_redundant: 0,
            sack_chunks_received: 0,
            retransmission_timeouts: 0,
            acknowledgement_timeouts: 0,
            fast_retransmissions: 0,
        };
        let expired = RTCSctpAssociationStats {
            messages_abandoned: 2,
            last_enqueued_message: Some(probe),
            last_abandoned_message: Some(probe),
            ..before
        };

        let sends = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(Mutex::new(VecDeque::from([
            before, expired, expired, expired,
        ])));
        let send = {
            let sends = sends.clone();
            move || -> super::ProbeFuture<'static, webrtc::error::Result<()>> {
                sends.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        };
        let stats = {
            let queue = queue.clone();
            move || -> super::ProbeFuture<'static, Option<RTCSctpAssociationStats>> {
                let next = queue.lock().unwrap().pop_front();
                Box::pin(async move { next })
            }
        };
        let count = super::replace_expired_godot_probe(send, stats, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(count, 2, "one confirmed expiry requires one replacement");
        assert_eq!(sends.load(Ordering::SeqCst), 2);

        let sends = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(Mutex::new(VecDeque::from([before, before])));
        let send = {
            let sends = sends.clone();
            move || -> super::ProbeFuture<'static, webrtc::error::Result<()>> {
                sends.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        };
        let stats = {
            let queue = queue.clone();
            move || -> super::ProbeFuture<'static, Option<RTCSctpAssociationStats>> {
                let next = queue.lock().unwrap().pop_front();
                Box::pin(async move { next })
            }
        };
        let count = super::replace_expired_godot_probe(send, stats, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(count, 1, "no confirmed expiry keeps the one-shot send");
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    use super::{
        advance_authenticate_handshake, apply_selected_pair_probes_before_run_deadline,
        arm_pair_window, authoritative_peer_delta, automatic_p2p_retry_count,
        changed_transport_status, checked_deadline, clear_departed_membership_plan,
        connection_targets_for_generation, consume_join_accountability_preface,
        direct_plan_rejection_message, harness_aware_base_wake, is_coordinated_p2p_rebuild_attempt,
        is_current_session_generation, is_terminal_peer_connection_state,
        needs_ice_gathering_marker, negotiated_version_from, next_handshake_message,
        note_current_pair_connected, p2p_retry_delay, reject_unsupported_direct_plan_with,
        require_finalized_membership_plan, requires_authoritative_finalization_plan,
        resolve_drop_ice_from, restore_reconnected_member, retryable_missing_peers,
        selected_pair_evidence_deadline, session_plan_peer_ids,
        should_buffer_signal_for_unpaired_peer, should_defer_success_at_run_deadline,
        should_report_retry_gap, should_resolve_connected_pair, take_ready_selected_pair_probes,
        try_buffer_planned_signal, validate_json_negotiated_server_message,
        validate_p2p_rebuild_retry_count, ExchangeLedger, Orchestrator, PairGeneration,
        SelectedPairEvidence, SelectedPairProbeDisposition, StartGameGate, EXIT_PROTOCOL_ERROR,
        MAX_PENDING_SIGNALS_PER_PEER, MAX_PENDING_SIGNALS_TOTAL, PING_INTERVAL, SELECTED_PAIR_POLL,
    };
    use crate::engine::{
        SelectedCandidatePair, SelectedPairProbeResult, RELIABLE_LABEL, UNRELIABLE_LABEL,
    };
    use tokio_tungstenite::tungstenite::{Bytes, Message};
    use webrtc::peer_connection::RTCPeerConnectionState;

    #[tokio::test(start_paused = true)]
    async fn selected_pair_evidence_retries_past_old_budget_then_completes() {
        let peer = PlayerId::from_u128(0x05E1_EC7E_D001);
        let mut evidence = SelectedPairEvidence::default();
        let started_at = tokio::time::Instant::now();
        let run_deadline = started_at + Duration::from_secs(3);
        evidence.require(peer);
        assert!(evidence.begin_probe(peer));

        // Session 110 used a one-second evidence deadline. The PR #332 macOS
        // recurrence proved that boundary can expire while the live transport
        // is healthy, so missing evidence must remain a success postcondition
        // and continue polling under the existing whole-run deadline.
        for attempt in 0..=100 {
            let completed_at = tokio::time::Instant::now();
            assert_eq!(
                evidence.complete_probe(peer, completed_at, Some(run_deadline), false),
                SelectedPairProbeDisposition::Retry
            );
            tokio::time::advance(SELECTED_PAIR_POLL).await;
            let now = tokio::time::Instant::now();
            assert_eq!(
                evidence.take_due(now),
                vec![peer],
                "attempt {attempt} must retry the still-connected physical link"
            );
            assert!(evidence.begin_probe(peer));
        }

        let completed_at = tokio::time::Instant::now();
        assert!(completed_at > started_at + Duration::from_secs(1));
        assert_eq!(
            evidence.complete_probe(peer, completed_at, Some(run_deadline), true),
            SelectedPairProbeDisposition::Observed
        );
        let mut resolved = Vec::new();
        evidence.append_unmet(&mut resolved);
        assert!(resolved.is_empty());
        assert_eq!(evidence.poll_at, None);
    }

    #[tokio::test(start_paused = true)]
    async fn selected_pair_evidence_deadline_fails_closed_without_busy_retry() {
        let peer = PlayerId::from_u128(0x05E1_EC7E_D002);
        let mut evidence = SelectedPairEvidence::default();
        let run_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        evidence.require(peer);
        assert!(evidence.begin_probe(peer));

        tokio::time::advance(Duration::from_secs(1)).await;
        let deadline_due = apply_selected_pair_probes_before_run_deadline(
            Vec::new(),
            |_result| unreachable!("the deliberately hanging probe has no completion"),
            tokio::time::Instant::now(),
            run_deadline,
        );
        assert!(deadline_due, "the hanging probe cannot postpone run expiry");
        assert_eq!(
            evidence.complete_probe(peer, tokio::time::Instant::now(), Some(run_deadline), true),
            SelectedPairProbeDisposition::Ignore,
            "evidence completing at the absolute run deadline is too late"
        );
        assert_eq!(evidence.poll_at, None, "late work must not busy-retry");
        let mut unmet = Vec::new();
        evidence.append_unmet(&mut unmet);
        assert_eq!(
            unmet,
            [format!("selected ICE pair evidence pending for {peer}")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn selected_pair_evidence_drains_predeadline_completion_at_boundary() {
        let peer = PlayerId::from_u128(0x05E1_EC7E_D004);
        let mut evidence = SelectedPairEvidence::default();
        let started_at = tokio::time::Instant::now();
        let run_deadline = started_at + Duration::from_secs(1);
        evidence.require(peer);
        assert!(evidence.begin_probe(peer));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(SelectedPairProbeResult {
            peer,
            generation: 7,
            completed_at: run_deadline - Duration::from_millis(1),
            selected: Some(SelectedCandidatePair {
                local_candidate_type: "host".to_string(),
                remote_candidate_type: "host".to_string(),
                local_candidate_address: Some("127.0.0.1".to_string()),
                remote_candidate_address: Some("127.0.0.1".to_string()),
            }),
        })
        .expect("probe result receiver remains open");
        tokio::time::advance(Duration::from_secs(1)).await;

        let ready = take_ready_selected_pair_probes(&mut rx);
        let mut disposition = SelectedPairProbeDisposition::Ignore;
        let deadline_due = apply_selected_pair_probes_before_run_deadline(
            ready,
            |result| {
                disposition = evidence.complete_probe(
                    result.peer,
                    result.completed_at,
                    selected_pair_evidence_deadline(run_deadline, false),
                    result.selected.is_some(),
                );
            },
            tokio::time::Instant::now(),
            run_deadline,
        );
        assert!(deadline_due);
        assert_eq!(disposition, SelectedPairProbeDisposition::Observed);
        assert!(evidence.pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn selected_pair_evidence_held_success_accepts_replacement_after_soft_deadline() {
        let peer = PlayerId::from_u128(0x05E1_EC7E_D005);
        let mut evidence = SelectedPairEvidence::default();
        let run_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        evidence.require(peer);
        assert!(evidence.begin_probe(peer));
        tokio::time::advance(Duration::from_secs(2)).await;

        let evidence_deadline = selected_pair_evidence_deadline(run_deadline, true);
        assert_eq!(evidence_deadline, None);
        assert_eq!(
            evidence.complete_probe(peer, tokio::time::Instant::now(), evidence_deadline, true),
            SelectedPairProbeDisposition::Observed,
            "a harness-held replacement generation suspends the advisory soft cutoff"
        );
        assert!(tokio::time::Instant::now() > run_deadline);
        assert!(evidence.pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn selected_pair_evidence_teardown_and_duplicates_are_generation_safe() {
        let first = PlayerId::from_u128(0x05E1_EC7E_D002);
        let second = PlayerId::from_u128(0x05E1_EC7E_D003);
        let mut evidence = SelectedPairEvidence::default();
        let now = tokio::time::Instant::now();
        let run_deadline = now + Duration::from_secs(2);
        evidence.require(first);
        evidence.require(second);
        assert!(evidence.begin_probe(first));
        assert!(evidence.begin_probe(second));

        evidence.clear(first);
        assert_eq!(
            evidence.complete_probe(first, now, Some(run_deadline), true),
            SelectedPairProbeDisposition::Ignore,
            "a result from a torn-down physical generation must be discarded"
        );
        assert_eq!(
            evidence.complete_probe(second, now, Some(run_deadline), false),
            SelectedPairProbeDisposition::Retry
        );
        tokio::time::advance(SELECTED_PAIR_POLL).await;
        assert_eq!(
            evidence.take_due(tokio::time::Instant::now()),
            vec![second],
            "tearing down or replacing one pair must retain another pair's evidence obligation"
        );

        assert!(evidence.begin_probe(second));
        assert_eq!(
            evidence.complete_probe(
                second,
                tokio::time::Instant::now(),
                Some(run_deadline),
                true
            ),
            SelectedPairProbeDisposition::Observed
        );
        assert_eq!(
            evidence.complete_probe(
                second,
                tokio::time::Instant::now(),
                Some(run_deadline),
                true
            ),
            SelectedPairProbeDisposition::Ignore,
            "one physical generation emits evidence at most once"
        );
        assert!(evidence.pending.is_empty());
        assert_eq!(evidence.poll_at, None);
    }

    #[test]
    fn direct_plan_rejection_is_explicit_with_or_without_endpoint() {
        let endpoint = DirectEndpoint {
            host: "192.0.2.10".to_string(),
            port: 7777,
        };
        assert_eq!(
            direct_plan_rejection_message(Some(&endpoint)),
            "direct SessionPlan for 192.0.2.10:7777 is unsupported by the native reference client; using relay fallback"
        );
        assert_eq!(
            direct_plan_rejection_message(None),
            "direct SessionPlan without a validated endpoint is unsupported by the native reference client; using relay fallback"
        );
    }

    #[test]
    fn join_code_mode_sends_join_only_and_create_mode_keeps_omission() {
        // Issue #630: `--join-code` adopts the collision-safe admission
        // shape — `join_only: true` makes an unresolvable code refuse
        // `ROOM_NOT_FOUND` instead of silently creating the room.
        // `--create-room` keeps the legacy create-by-omission contract:
        // no `join_only` key, byte-identical wire form.
        let cases: [(&[&str], Option<&str>, Option<bool>); 2] = [
            (&["--join-code", "ABC123"], Some("ABC123"), Some(true)),
            (&["--create-room"], None, None),
        ];
        for (flags, room_code, join_only) in cases {
            let cli = Cli::try_parse_from(
                std::iter::once("signal-fish-reference-native")
                    .chain(flags.iter().copied())
                    .chain(["--server-url", "ws://127.0.0.1:3536/v2/ws", "--peers", "3"]),
            )
            .expect("cli parses");
            let message = super::build_join_room_message(&cli, 3);
            let ClientMessage::JoinRoom {
                room_code: sent_code,
                join_only: sent_only,
                max_players,
                ..
            } = &message
            else {
                panic!("expected JoinRoom, got {message:?}");
            };
            assert_eq!(sent_code.as_deref(), room_code, "room_code for {flags:?}");
            assert_eq!(*sent_only, join_only, "join_only for {flags:?}");
            assert_eq!(*max_players, Some(3), "max_players for {flags:?}");
        }
    }

    #[tokio::test]
    async fn direct_plan_dispatch_reports_failure_clears_p2p_and_keeps_relay_available() {
        use std::cell::RefCell;

        use signal_fish_server::protocol::{SessionPeer, Transport};

        let endpoint = DirectEndpoint {
            host: "192.0.2.10".to_string(),
            port: 7777,
        };
        let sent = RefCell::new(Vec::new());
        let events = RefCell::new(Vec::new());
        reject_unsupported_direct_plan_with(
            Some(&endpoint),
            |message| {
                sent.borrow_mut()
                    .push(serde_json::to_value(message).expect("serialize client message"));
                std::future::ready(Ok(()))
            },
            |event| {
                events
                    .borrow_mut()
                    .push(serde_json::to_value(event).expect("serialize event"));
            },
        )
        .await
        .expect("Direct rejection action succeeds");

        let me = PlayerId::new_v4();
        let prior_peer = PlayerId::new_v4();
        let peers = vec![SessionPeer {
            player_id: prior_peer,
            player_name: "prior".to_string(),
            is_authority: false,
            initiate: true,
        }];
        let planned = session_plan_peer_ids(Transport::Direct, &peers, me);
        let delta = authoritative_peer_delta(&BTreeSet::from([prior_peer]), &planned);

        assert!(
            planned.is_empty(),
            "Direct must clear WebRTC peer obligations"
        );
        assert_eq!(delta.removed, BTreeSet::from([prior_peer]));
        assert_eq!(
            sent.borrow().as_slice(),
            &[json!({
                "type": "TransportStatus",
                "data": { "transport": "direct", "connected": false }
            })]
        );
        assert_eq!(
            events
                .borrow()
                .iter()
                .map(|event| event["event"].as_str().expect("event name"))
                .collect::<Vec<_>>(),
            ["error", "transport_status_sent", "fallback_engaged"]
        );

        let relay = wire::game_data_message(json!({ "relay_msg": "still-live" }));
        assert_eq!(
            serde_json::to_value(relay).expect("serialize relay GameData")["type"],
            "GameData",
            "relay GameData remains available after the Direct rejection"
        );
    }

    #[test]
    fn only_websocket_ping_pong_are_transparent_to_application_ordering() {
        assert!(wire::is_transparent_transport_control(&Message::Ping(
            Bytes::new()
        )));
        assert!(wire::is_transparent_transport_control(&Message::Pong(
            Bytes::new()
        )));
        assert!(!wire::is_transparent_transport_control(&Message::Binary(
            Bytes::new()
        )));
    }

    #[test]
    fn harness_release_after_soft_deadline_still_honors_exit_linger() {
        assert!(should_defer_success_at_run_deadline(true, true, false));
        assert!(should_defer_success_at_run_deadline(false, true, true));
        assert!(!should_defer_success_at_run_deadline(false, true, false));
        assert!(!should_defer_success_at_run_deadline(true, false, false));
        assert!(!should_defer_success_at_run_deadline(false, false, true));
    }

    #[test]
    fn per_peer_ice_fault_resolves_harness_ordinal_and_rejects_missing_target() {
        let me = PlayerId::new_v4();
        let target = PlayerId::new_v4();
        let peers = vec![signal_fish_server::protocol::SessionPeer {
            player_id: target,
            player_name: "c01".to_string(),
            is_authority: false,
            initiate: true,
        }];

        assert_eq!(resolve_drop_ice_from(None, me, &peers), Ok(None));
        assert_eq!(resolve_drop_ice_from(Some(1), me, &peers), Ok(Some(target)));
        assert!(resolve_drop_ice_from(Some(2), me, &peers)
            .expect_err("an absent target must fail loud")
            .contains("did not resolve"));

        let duplicate = signal_fish_server::protocol::SessionPeer {
            player_id: PlayerId::new_v4(),
            ..peers[0].clone()
        };
        assert!(
            resolve_drop_ice_from(Some(1), me, &[peers[0].clone(), duplicate])
                .expect_err("duplicate harness names must fail loud")
                .contains("ambiguously matched")
        );

        let self_target = signal_fish_server::protocol::SessionPeer {
            player_id: me,
            ..peers[0].clone()
        };
        assert!(resolve_drop_ice_from(Some(1), me, &[self_target])
            .expect_err("self-targeting must fail loud")
            .contains("this client"));
    }

    #[test]
    fn signal_ledger_waits_only_for_current_generation_ice_gathering() {
        let cases = [
            ("current and gathering", true, false, true),
            ("current and complete", true, true, false),
            ("terminal before marker", false, false, false),
            ("terminal after marker", false, true, false),
        ];
        for (scenario, is_current, complete, expected) in cases {
            assert_eq!(
                needs_ice_gathering_marker(is_current, complete),
                expected,
                "{scenario}"
            );
        }
    }

    #[test]
    fn reported_success_keeps_soft_deadline_deferred_during_regression() {
        assert!(should_defer_success_at_run_deadline(true, true, false));
        assert!(
            !should_defer_success_at_run_deadline(false, true, false),
            "release ends the hold so regressed criteria can fail normally"
        );
    }

    #[test]
    fn harness_linger_replaces_elapsed_soft_deadline_as_next_wake() {
        let now = tokio::time::Instant::now();
        let elapsed_run_deadline = now - std::time::Duration::from_secs(1);
        let linger_until = now + super::EXIT_LINGER;
        assert_eq!(
            harness_aware_base_wake(elapsed_run_deadline, None, Some(linger_until), true),
            Some(linger_until)
        );
        assert_eq!(
            harness_aware_base_wake(elapsed_run_deadline, None, Some(linger_until), false),
            Some(elapsed_run_deadline),
            "ordinary clients retain the soft-deadline behavior"
        );
    }

    #[test]
    fn pending_pong_deadline_owns_keepalive_wake() {
        let now = tokio::time::Instant::now();
        let overdue_ping = now - std::time::Duration::from_secs(1);
        let pong_grace = now + super::PONG_DRAIN_GRACE;
        assert_eq!(
            super::keepalive_wake(overdue_ping, Some(pong_grace)),
            pong_grace
        );
        assert_eq!(super::keepalive_wake(overdue_ping, None), overdue_ping);
    }

    #[test]
    fn player_reconnected_restores_lobby_and_active_session_membership() {
        let self_id = PlayerId::from_u128(1);
        let peer = PlayerId::from_u128(2);
        for in_lobby in [true, false] {
            let mut present = BTreeSet::from([self_id, peer]);
            let mut members_seen = present.clone();
            present.remove(&peer);

            restore_reconnected_member(&mut present, &mut members_seen, peer);

            assert!(present.contains(&peer));
            assert!(members_seen.contains(&peer));
            assert_eq!(in_lobby && present.len() >= 2, in_lobby);

            let delta = authoritative_peer_delta(&BTreeSet::new(), &BTreeSet::from([peer]));
            assert_eq!(delta.added, BTreeSet::from([peer]));
            assert!(delta.removed.is_empty());
        }
        assert_eq!(changed_transport_status(Some(true), 0), Some(false));
        assert_eq!(changed_transport_status(Some(false), 0), None);
        assert_eq!(changed_transport_status(Some(false), 1), Some(true));
        assert!(should_resolve_connected_pair(Some(false), false));
        assert_eq!(changed_transport_status(Some(true), 2), None);
        for _scenario in ["solo finalization", "incapable late join"] {
            assert_eq!(changed_transport_status(None, 0), Some(false));
        }
    }

    /// Pins the room creator's explicit-`StartGame` gate against the
    /// documented `all_ready` semantics (issue #447 F1 / issue #449): the send
    /// is latched against duplicate all-ready broadcasts, but a join (always
    /// unready, no corrective broadcast), a departure (no readiness broadcast
    /// at all), or an authoritative `GAME_START_NOT_READY` re-arms the latch so
    /// the recomputed all-ready membership re-issues. A one-shot latch would
    /// stall the lobby exactly when the server's readiness re-check matters.
    #[test]
    fn start_game_gate_reissues_after_membership_invalidation() {
        let creator = PlayerId::from_u128(1);
        let joiner = PlayerId::from_u128(2);
        let present = |players: &[PlayerId]| players.iter().copied().collect::<BTreeSet<_>>();
        let sends = |gate: &StartGameGate, members: &BTreeSet<PlayerId>, label: &str| {
            assert!(
                gate.should_send(true, false, members),
                "{label}: the all-ready creator must (re-)issue StartGame"
            );
        };
        let silent = |gate: &StartGameGate, members: &BTreeSet<PlayerId>, label: &str| {
            assert!(
                !gate.should_send(true, false, members),
                "{label}: the gate must not send"
            );
        };

        let mut gate = StartGameGate::new(BTreeSet::new());
        silent(&gate, &present(&[creator]), "an empty readiness baseline");

        // Happy path: the all-ready toggle drives exactly one send, and a
        // repeated broadcast without an invalidation must not duplicate it.
        gate.snapshot([creator]);
        sends(&gate, &present(&[creator]), "first all-ready snapshot");
        gate.note_sent();
        silent(
            &gate,
            &present(&[creator]),
            "a repeated all-ready broadcast",
        );
        assert!(
            !gate.should_send(false, false, &present(&[creator])),
            "non-creators never send"
        );
        assert!(
            !gate.should_send(true, true, &present(&[creator])),
            "a finalized room never sends"
        );

        // Join invalidation: the latecomer is unready with no corrective
        // broadcast; the latch re-arms but the room is provably not all-ready.
        gate.member_joined(joiner);
        silent(&gate, &present(&[creator, joiner]), "right after the join");
        // The joiner's toggle restores an authoritative all-ready snapshot and
        // the creator re-issues.
        gate.snapshot([creator, joiner]);
        sends(
            &gate,
            &present(&[creator, joiner]),
            "after the joiner's toggle",
        );
        gate.note_sent();

        // Authoritative rejection re-arms: a NotReady between snapshot and
        // send means the cached snapshot was stale. Production only queries
        // the gate on the NEXT authoritative frame (toggle or membership
        // change), which carries the refreshed snapshot.
        gate.start_rejected();
        gate.snapshot([creator, joiner]);
        sends(
            &gate,
            &present(&[creator, joiner]),
            "recovery after a rejection",
        );
        gate.note_sent();

        // Departure restoration: the unready member leaves with NO readiness
        // broadcast; membership recomputation alone must re-issue.
        gate.member_left(joiner);
        sends(
            &gate,
            &present(&[creator]),
            "departure restores all-ready without a broadcast",
        );
    }

    /// Build an isolated session owner over an established test WebSocket.
    pub(super) fn fixture_orchestrator<'a>(
        cli: &'a Cli,
        ws: crate::wire::WsStream,
        my_id: PlayerId,
    ) -> Orchestrator<'a> {
        let (engine_tx, engine_rx) = tokio::sync::mpsc::unbounded_channel();
        let (selected_pair_tx, selected_pair_rx) = tokio::sync::mpsc::unbounded_channel();
        let engine = crate::engine::Engine::new(cli.engine_settings(), engine_tx).unwrap();
        Orchestrator {
            cli,
            ws,
            engine,
            engine_rx,
            selected_pair_tx,
            selected_pair_rx,
            my_id,
            room_id: RoomId::nil(),
            reconnection_token: None,
            reconnect_attempts: 0,
            reconnect_poll_at: None,
            negotiated_version: 2,
            game_data_encoding: GameDataEncoding::Json,
            accountability: DeliveryAccountability::new(false),
            present: BTreeSet::from([my_id]),
            members_seen: BTreeSet::from([my_id]),
            lobby_state: Some(LobbyState::Waiting),
            in_lobby: false,
            ready_sent: false,
            start_game_gate: StartGameGate::new(BTreeSet::new()),
            game_started: false,
            late_joined: false,
            initial_session_plan_pending: false,
            pending_membership_plans: BTreeMap::new(),
            webrtc_plan_seen: false,
            current_session_generation: None,
            current_session_topology: None,
            current_session_transport: None,
            promotion_requested: false,
            promotion_operation_id: None,
            promotion_result_seen: false,
            promotion_refused: None,
            expected_peers: BTreeSet::new(),
            pair_roles: BTreeMap::new(),
            pair_retry_attempts: BTreeMap::new(),
            formed_pairs: BTreeSet::new(),
            connected_pairs: BTreeSet::new(),
            pair_connected_reported: BTreeSet::new(),
            selected_pair_evidence: SelectedPairEvidence::default(),
            retrying_pairs: BTreeSet::new(),
            p2p_reconnected_pairs: BTreeSet::new(),
            ice_gathering_complete: BTreeSet::new(),
            last_ice_servers: Vec::new(),
            transport_status: None,
            p2p_deadline: None,
            p2p_retry_at: None,
            p2p_released: cli.p2p_release_file.is_none(),
            p2p_release_poll_at: None,
            p2p_rebuild_released: cli.p2p_rebuild_release_file.is_none(),
            p2p_rebuild_release_poll_at: None,
            pending_pair_directives: BTreeMap::new(),
            relay_send_at: None,
            relay_sent: false,
            relay_received_from: BTreeSet::new(),
            peer_status_from: BTreeSet::new(),
            exchange_ledger: ExchangeLedger::default(),
            deferred_exchange: VecDeque::new(),
            unreliable_exchange_retry_at: None,
            unreliable_exchange_retries: BTreeMap::new(),
            unreliable_exchange_retry_peers: BTreeSet::new(),
            retry_exchange_sends_in_flight: BTreeSet::new(),
            reported_exchange_receipts: BTreeSet::new(),
            received_exchange_acks: BTreeSet::new(),
            sent_exchange_acks: BTreeSet::new(),
            #[cfg(test)]
            exchange_send_hook: None,
            exchange_released: cli.exchange_release_file.is_none(),
            exchange_ready_reported: false,
            exchange_release_poll_at: None,
            unreliable_exchange_released: cli.unreliable_exchange_release_file.is_none(),
            exchange_reliable_ready_reported: false,
            unreliable_exchange_release_poll_at: None,
            pending_signals: BTreeMap::new(),
            pending_signal_deadlines: BTreeMap::new(),
            drop_ice_from: None,
            run_deadline: Deadline::after(
                tokio::time::Instant::now(),
                Duration::from_secs(cli.run_for_secs),
            ),
            linger_until: None,
            success_criteria_reported: false,
            success_hold_started_at: None,
            success_release_observed_at: None,
            success_release_poll_at: None,
            next_ping_at: checked_deadline(tokio::time::Instant::now(), PING_INTERVAL),
            pong_deadline: None,
            pong_grace_applied: false,
        }
    }

    // Regression #889: distinguish unreliable loss from reliable or send debt.
    #[test]
    fn exchange_debt_names_each_missing_channel() {
        let peer = PlayerId::from_u128(2);
        for direction in ["sent to", "received from"] {
            for missing in [
                &[RELIABLE_LABEL][..],
                &[UNRELIABLE_LABEL][..],
                &[RELIABLE_LABEL, UNRELIABLE_LABEL][..],
            ] {
                let mut ledger = ExchangeLedger::default();
                ledger.note_connected(peer);
                for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                    if direction != "sent to" || !missing.contains(&label) {
                        ledger.note_sent(peer, label);
                    }
                    if direction != "received from" || !missing.contains(&label) {
                        ledger.note_received(peer, label.to_string());
                    }
                }
                assert_eq!(
                    ledger.unmet_criteria(),
                    [format!(
                        "exchange incomplete ({direction} {peer}; missing {})",
                        missing.join(", ")
                    )],
                    "{direction}: name exactly the missing channels"
                );
            }
        }
    }

    #[tokio::test]
    async fn promotion_flag_holds_success_until_trigger_and_result() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _server_ws = server.await.unwrap();
        let cli = Cli::parse_from([
            "reference-native",
            "--server-url",
            &url,
            "--create-room",
            "--protocol-version",
            "3",
            "--promote-mesh-on-peer-leave",
        ]);
        let me = PlayerId::from_u128(1);
        let peer = PlayerId::from_u128(2);
        let mut state = fixture_orchestrator(&cli, ws, me);
        state.game_started = true;
        state.present.insert(peer);
        state.members_seen.insert(peer);

        let unmet = state.unmet_criteria();
        assert!(
            unmet
                .iter()
                .any(|criterion| criterion.contains("promotion trigger")),
            "promotion-enabled runs must wait for the trigger: {unmet:?}"
        );

        state.promotion_requested = true;
        let unmet = state.unmet_criteria();
        assert!(
            unmet
                .iter()
                .any(|criterion| criterion.contains("promotion result")),
            "promotion-enabled runs must wait for the correlated result: {unmet:?}"
        );

        state.promotion_result_seen = true;
        let unmet = state.unmet_criteria();
        assert!(
            !unmet
                .iter()
                .any(|criterion| criterion.contains("promotion")),
            "a completed promotion must not leave a promotion criterion: {unmet:?}"
        );

        state.promotion_refused = Some("seat lost mesh support".to_string());
        let unmet = state.unmet_criteria();
        assert!(
            unmet
                .iter()
                .any(|criterion| criterion.contains("mesh promotion refused")),
            "a refusal must stay terminal: {unmet:?}"
        );
    }

    #[tokio::test]
    async fn exchange_receipts_require_the_peer_channel_and_zero_sequence() {
        use crate::engine::EngineEvent;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _server_ws = server.await.unwrap();
        let cli = Cli::parse_from([
            "reference-native",
            "--server-url",
            &url,
            "--create-room",
            "--exchange",
        ]);
        let me = PlayerId::from_u128(1);
        let peer = PlayerId::from_u128(2);
        let mut state = fixture_orchestrator(&cli, ws, me);
        state.engine.pair_with(peer, false, &[]).await.unwrap();
        state.exchange_ledger.note_connected(peer);
        for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
            state.exchange_ledger.note_sent(peer, label);
            for text in [
                "not-json".to_string(),
                "null".to_string(),
                "[]".to_string(),
                json!({"from": me, "channel": label, "seq": 0}).to_string(),
                json!({"from": peer, "channel": "other", "seq": 0}).to_string(),
                json!({"from": peer, "channel": label, "seq": 1}).to_string(),
                json!({"from": peer, "channel": label, "seq": "0"}).to_string(),
                json!({"from": peer, "channel": label, "seq": false}).to_string(),
                json!({"from": peer, "channel": label}).to_string(),
            ] {
                state
                    .handle_engine_event(EngineEvent::ChannelMessage {
                        peer,
                        generation: 1,
                        label: label.to_string(),
                        text: text.clone(),
                        queue_permit: crate::engine::MessageQueuePermit::for_test(),
                        received_at: tokio::time::Instant::now(),
                    })
                    .await
                    .unwrap();
                assert!(
                    !state
                        .exchange_ledger
                        .received
                        .get(&peer)
                        .is_some_and(|labels| labels.contains(label)),
                    "invalid receipt: {text}"
                );
            }
            let text = format!(
                r#"{{ "seq": -0.0, "channel": "{label}", "from": "{peer}", "extra": true }}"#
            );
            state
                .handle_engine_event(EngineEvent::ChannelMessage {
                    peer,
                    generation: 0,
                    label: label.to_string(),
                    text: text.clone(),
                    queue_permit: crate::engine::MessageQueuePermit::for_test(),
                    received_at: tokio::time::Instant::now(),
                })
                .await
                .unwrap();
            assert!(
                !state
                    .exchange_ledger
                    .received
                    .get(&peer)
                    .is_some_and(|labels| labels.contains(label)),
                "stale generation receipt"
            );
            state
                .handle_engine_event(EngineEvent::ChannelMessage {
                    peer,
                    generation: 1,
                    label: label.to_string(),
                    text,
                    queue_permit: crate::engine::MessageQueuePermit::for_test(),
                    received_at: tokio::time::Instant::now(),
                })
                .await
                .unwrap();
        }
        assert!(state.exchange_ledger.unmet_criteria().is_empty());
        state.engine.remove_peer(peer).await.unwrap();
    }

    // Regression #889: retry only the zero-retransmit unreliable probe, and
    // keep retrying after an inbound probe that does not acknowledge ours.
    #[tokio::test]
    async fn unreliable_exchange_retry_is_bounded_and_ignores_inbound_receipt() {
        use crate::engine::EngineEvent;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _server_ws = server.await.unwrap();
        let cli = Cli::parse_from([
            "reference-native",
            "--server-url",
            &url,
            "--create-room",
            "--exchange",
        ]);
        let me = PlayerId::from_u128(1);
        let peer = PlayerId::from_u128(2);
        let mut state = fixture_orchestrator(&cli, ws, me);
        state.engine.pair_with(peer, false, &[]).await.unwrap();
        state.connected_pairs.insert(peer);
        state.exchange_ledger.note_connected(peer);
        state.exchange_ledger.note_sent(peer, RELIABLE_LABEL);
        state.exchange_ledger.note_sent(peer, UNRELIABLE_LABEL);

        let now = Instant::now();
        state.unreliable_exchange_retry_at = Some(now);
        state.unreliable_exchange_retries.insert(peer, 0);
        state.unreliable_exchange_retry_peers.insert(peer);
        state.process_unreliable_exchange_retry(now, true);
        let retry = state
            .deferred_exchange
            .pop_front()
            .expect("one retry is queued");
        assert_eq!(retry.peer, peer);
        assert_eq!(retry.label, UNRELIABLE_LABEL);
        assert!(retry.retry);

        // An inbound probe is not an acknowledgment of ours. The asymmetric
        // loss keeps its retry budget until the cap.
        state
            .exchange_ledger
            .note_received(peer, UNRELIABLE_LABEL.to_string());
        state.unreliable_exchange_retry_at = Some(checked_deadline(
            now,
            super::UNRELIABLE_EXCHANGE_RETRY_INTERVAL,
        ));
        state.process_unreliable_exchange_retry(
            checked_deadline(now, super::UNRELIABLE_EXCHANGE_RETRY_INTERVAL),
            true,
        );
        assert!(
            state.deferred_exchange.pop_front().is_some(),
            "an inbound receipt does not cancel our retries"
        );

        // The reliable-path acknowledgment is the delivery signal.
        state
            .handle_engine_event(EngineEvent::ChannelMessage {
                peer,
                generation: 1,
                label: RELIABLE_LABEL.to_string(),
                text: super::UNRELIABLE_PROBE_ACK.to_string(),
                queue_permit: crate::engine::MessageQueuePermit::for_test(),
                received_at: Instant::now(),
            })
            .await
            .unwrap();
        assert!(
            !state.unreliable_exchange_retry_peers.contains(&peer),
            "the reliable ack stops retries"
        );
        assert!(
            state.received_exchange_acks.contains(&(peer, 1)),
            "the inbound ack is recorded for the current generation"
        );

        // An acknowledgment removes a retry that was queued before it.
        state.unreliable_exchange_retries.insert(peer, 0);
        state.unreliable_exchange_retry_peers.insert(peer);
        state.queue_unreliable_exchange_retry(peer);
        assert!(state.deferred_exchange.iter().any(|send| send.retry));
        state
            .handle_engine_event(EngineEvent::ChannelMessage {
                peer,
                generation: 1,
                label: RELIABLE_LABEL.to_string(),
                text: super::UNRELIABLE_PROBE_ACK.to_string(),
                queue_permit: crate::engine::MessageQueuePermit::for_test(),
                received_at: Instant::now(),
            })
            .await
            .unwrap();
        assert!(
            state.deferred_exchange.is_empty(),
            "the reliable ack removes a queued retry"
        );
        assert!(!state.unreliable_exchange_retry_peers.contains(&peer));

        // A queued retry without active state cannot dispatch later.
        state.queue_unreliable_exchange_retry(peer);
        state.process_deferred_exchange().await.unwrap();
        assert!(
            state.deferred_exchange.is_empty(),
            "an inactive queued retry is dropped at dispatch"
        );

        // An ack that races ahead of the first send completion still stops
        // retries; the completion must not re-arm them.
        state.received_exchange_acks.insert((peer, 1));
        state.unreliable_exchange_retries.clear();
        state.unreliable_exchange_retry_peers.clear();
        state.unreliable_exchange_retry_at = None;
        state
            .complete_exchange_send(
                peer,
                UNRELIABLE_LABEL,
                "late-completion".to_string(),
                Ok(()),
                false,
            )
            .await
            .unwrap();
        assert!(
            !state.unreliable_exchange_retry_peers.contains(&peer),
            "an early ack prevents retry re-arming"
        );
        assert!(state.unreliable_exchange_retry_at.is_none());
        state.received_exchange_acks.remove(&(peer, 1));

        state
            .unreliable_exchange_retries
            .insert(peer, super::MAX_UNRELIABLE_EXCHANGE_RETRIES);
        state.unreliable_exchange_retry_peers.insert(peer);
        state.unreliable_exchange_retry_at = Some(now);
        state.process_unreliable_exchange_retry(now, true);
        assert!(
            state.deferred_exchange.is_empty(),
            "the retry budget is finite"
        );
        assert!(!state.unreliable_exchange_retries.contains_key(&peer));
        assert!(!state.unreliable_exchange_retry_peers.contains(&peer));

        // A disconnected peer must not keep the shared timer armed forever.
        state.unreliable_exchange_retries.insert(peer, 1);
        state.unreliable_exchange_retry_peers.insert(peer);
        state.connected_pairs.remove(&peer);
        state.unreliable_exchange_retry_at = Some(now);
        state.process_unreliable_exchange_retry(now, true);
        assert!(state.unreliable_exchange_retry_peers.is_empty());
        assert!(state.unreliable_exchange_retry_at.is_none());
        assert!(state.deferred_exchange.is_empty());

        // One in-flight retry blocks a second while the timer stays armed.
        state.connected_pairs.insert(peer);
        state.exchange_ledger.note_sent(peer, UNRELIABLE_LABEL);
        state.unreliable_exchange_retries.insert(peer, 0);
        state.unreliable_exchange_retry_peers.insert(peer);
        state
            .retry_exchange_sends_in_flight
            .insert((peer, UNRELIABLE_LABEL.to_string()));
        state.unreliable_exchange_retry_at = Some(now);
        state.process_unreliable_exchange_retry(now, true);
        assert!(
            state.deferred_exchange.is_empty(),
            "an in-flight retry cannot overlap another"
        );
        assert_eq!(state.unreliable_exchange_retries.get(&peer), Some(&0));
        assert!(state.unreliable_exchange_retry_at.is_some());
        state.retry_exchange_sends_in_flight.clear();

        // A closed exchange window discards a queued transport retry.
        state.queue_unreliable_exchange_retry(peer);
        assert!(state.deferred_exchange.iter().any(|send| send.retry));
        state.process_unreliable_exchange_retry(now, false);
        assert!(state.deferred_exchange.iter().all(|send| !send.retry));
        assert!(state.unreliable_exchange_retry_peers.is_empty());
        assert!(state.unreliable_exchange_retry_at.is_none());

        state.engine.remove_peer(peer).await.unwrap();
    }

    // Regression #819: runtime decoding has the same token privacy contract.
    #[tokio::test]
    async fn malformed_runtime_snapshot_never_exposes_room_token() {
        use futures_util::SinkExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::Text(
                json!({"type":"Reconnected", "data": {
                    "reconnection_token": "private-runtime-room-token", "lobby_state": "invalid"
                }})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _server_ws = server.await.unwrap();
        let cli = Cli::parse_from(["reference-native", "--server-url", &url, "--create-room"]);
        let mut state = fixture_orchestrator(&cli, ws, PlayerId::from_u128(1));
        let error = state.run_loop().await.unwrap_err();
        assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
        assert!(
            !error.message.contains("private-runtime-room-token"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("bytes, Data error at line"),
            "{}",
            error.message
        );
    }

    // Regression #819: binary metadata is untrusted diagnostic text too.
    #[tokio::test]
    async fn malformed_runtime_binary_metadata_never_exposes_tokens() {
        use futures_util::SinkExt;
        let mut failures = Vec::new();
        for (extra_key, encoding) in [
            (Some("private-binary-key-token"), "rkyv"),
            (None, "private-binary-encoding-token"),
        ] {
            let mut bytes = Vec::new();
            rmp::encode::write_map_len(&mut bytes, if extra_key.is_some() { 6 } else { 5 })
                .unwrap();
            rmp::encode::write_str(&mut bytes, "from_player").unwrap();
            rmp::encode::write_bin(&mut bytes, PlayerId::from_u128(2).as_bytes()).unwrap();
            rmp::encode::write_str(&mut bytes, "encoding").unwrap();
            rmp::encode::write_str(&mut bytes, encoding).unwrap();
            rmp::encode::write_str(&mut bytes, "payload").unwrap();
            rmp::encode::write_bin(&mut bytes, &[1, 2]).unwrap();
            rmp::encode::write_str(&mut bytes, "seq").unwrap();
            rmp::encode::write_uint(&mut bytes, 1).unwrap();
            rmp::encode::write_str(&mut bytes, "epoch").unwrap();
            rmp::encode::write_uint(&mut bytes, 1).unwrap();
            if let Some(key) = extra_key {
                rmp::encode::write_str(&mut bytes, key).unwrap();
                rmp::encode::write_nil(&mut bytes).unwrap();
            }
            let byte_count = bytes.len();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
                ws
            });
            let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let _server_ws = server.await.unwrap();
            let cli = Cli::parse_from(["reference-native", "--server-url", &url, "--create-room"]);
            let mut state = fixture_orchestrator(&cli, ws, PlayerId::from_u128(1));
            state.negotiated_version = 3;
            state.game_data_encoding = GameDataEncoding::Rkyv;
            state.accountability = DeliveryAccountability::new(true);
            let error = state.run_loop().await.unwrap_err();
            assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
            failures.push((byte_count, error.message));
        }
        assert!(
            failures
                .iter()
                .all(|(_, message)| !message.contains("private-binary")),
            "binary metadata leaked: {failures:?}"
        );
        for (byte_count, message) in failures {
            assert_eq!(
                message,
                format!("invalid v3 binary game-data envelope ({byte_count} bytes)")
            );
        }
    }

    #[tokio::test]
    async fn room_restore_invalid_options_fail_before_connecting() {
        for (extra, expected) in [
            (
                vec![
                    "--protocol-version",
                    "2",
                    "--reconnect-release-file",
                    "release",
                ],
                "protocol-version 3",
            ),
            (
                vec![
                    "--reconnect-release-file",
                    "one",
                    "--reconnect-release-file",
                    "two",
                    "--reconnect-resume-file",
                    "resume",
                ],
                "one resume path",
            ),
        ] {
            let mut args = vec![
                "reference-native",
                "--server-url",
                "ws://127.0.0.1:1/v3/ws",
                "--create-room",
            ];
            args.extend(extra);
            let cli = Cli::parse_from(args);
            let error = super::run_inner(&cli).await.unwrap_err();
            assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
            assert!(error.message.contains(expected), "{}", error.message);
        }
    }

    // Regression #851: a stable ID can return with a new membership incarnation.
    #[tokio::test]
    async fn returning_player_join_requires_fresh_exchange_without_resetting_other_peers() {
        for version in [2, 3] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_async(tcp).await.unwrap()
            });
            let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let _server_ws = server.await.unwrap();
            let cli = Cli::parse_from([
                "reference-native",
                "--server-url",
                &url,
                "--create-room",
                "--exchange",
                "--exchange-release-file",
                "/held-exchange",
                "--unreliable-exchange-release-file",
                "/held-unreliable",
                "--p2p-rebuild-release-file",
                "/held-rebuild",
                "--p2p-retry-count",
                "1",
            ]);
            let me = PlayerId::from_u128(1);
            let returning = PlayerId::from_u128(2);
            let sibling = PlayerId::from_u128(3);
            let mut state = fixture_orchestrator(&cli, ws, me);
            state.negotiated_version = version;
            state.accountability = DeliveryAccountability::new(version == 3);
            let joined = |epoch: Option<u32>| ServerMessage::PlayerJoined {
                player: serde_json::from_value(json!({
                    "id": returning, "name": "returning", "is_authority": false,
                    "is_ready": false, "connected_at": "2026-10-10T00:00:00Z",
                    "connection_info": null, "epoch": epoch, "seq": epoch.map(|_| 0),
                }))
                .unwrap(),
            };
            state
                .handle_server_message(joined((version == 3).then_some(1u32)))
                .await
                .unwrap();
            for peer in [returning, sibling] {
                state.exchange_ledger.note_connected(peer);
                for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                    state.exchange_ledger.note_sent(peer, label);
                    state.exchange_ledger.note_received(peer, label.to_string());
                }
            }
            state.exchange_ready_reported = true;
            state.exchange_reliable_ready_reported = true;
            state.exchange_released = true;
            state.unreliable_exchange_released = true;
            state.p2p_rebuild_released = true;
            state
                .handle_server_message(joined((version == 3).then_some(1u32)))
                .await
                .unwrap();
            if version == 3 {
                state
                    .handle_server_message(ServerMessage::PlayerReconnected {
                        player_id: returning,
                        epoch: Some(1),
                        player: None,
                        sender_index: None,
                    })
                    .await
                    .unwrap();
            }
            assert!(
                state.exchange_ledger.unmet_criteria().is_empty(),
                "duplicate live join keeps evidence"
            );
            assert!(state.exchange_ready_reported && state.exchange_reliable_ready_reported);
            assert!(
                state.exchange_released
                    && state.unreliable_exchange_released
                    && state.p2p_rebuild_released
            );
            state
                .handle_server_message(ServerMessage::PlayerLeft {
                    player_id: returning,
                    epoch: (version == 3).then_some(1),
                    final_seq: (version == 3).then_some(0),
                })
                .await
                .unwrap();
            assert!(
                state.exchange_ledger.unmet_criteria().is_empty(),
                "departure preserves completed logical debt"
            );
            state
                .handle_server_message(joined((version == 3).then_some(2u32)))
                .await
                .unwrap();
            assert!(
                !state.exchange_ledger.has_sent(returning, RELIABLE_LABEL),
                "v{version}: returning peer needs a fresh send"
            );
            assert!(
                !state.exchange_ledger.received.contains_key(&returning),
                "v{version}: returning peer needs fresh receipts"
            );
            assert!(state.exchange_ledger.obligations.contains(&returning));
            assert!(!state.exchange_ready_reported && !state.exchange_reliable_ready_reported);
            assert!(
                !state.exchange_released
                    && !state.unreliable_exchange_released
                    && !state.p2p_rebuild_released
            );
            let expected = BTreeSet::from([returning, sibling]);
            assert!(!state
                .exchange_ledger
                .label_complete(&expected, RELIABLE_LABEL));
            for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                assert!(state.exchange_ledger.has_sent(sibling, label));
                assert!(state.exchange_ledger.received[&sibling].contains(label));
                state.exchange_ledger.note_sent(returning, label);
                state
                    .exchange_ledger
                    .note_received(returning, label.to_string());
            }
            assert!(
                state.exchange_ledger.unmet_criteria().is_empty(),
                "fresh exchange settles the new incarnation"
            );
            if version == 3 {
                state.lobby_state = Some(LobbyState::Finalized);
                state.start_game_gate.snapshot([me, returning]);
                state.start_game_gate.note_sent();
                state
                    .handle_server_message(ServerMessage::PlayerReconnected {
                        player_id: returning,
                        epoch: Some(2),
                        player: None,
                        sender_index: None,
                    })
                    .await
                    .unwrap();
                assert!(
                    state.exchange_ledger.unmet_criteria().is_empty(),
                    "v{version}: duplicate reconnect must keep fresh exchange evidence"
                );
                assert!(
                    state.pending_membership_plans.is_empty(),
                    "duplicate reconnect must not await another plan"
                );
                // A reconnect can announce a new epoch without a PlayerLeft.
                state.handle_server_message(joined(Some(3))).await.unwrap();
                assert!(
                    !state.exchange_ledger.has_sent(returning, RELIABLE_LABEL),
                    "new epoch join must reset evidence while the member is present"
                );
                for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                    state.exchange_ledger.note_sent(returning, label);
                    state
                        .exchange_ledger
                        .note_received(returning, label.to_string());
                }
                // The new incarnation's plan has completed before a duplicate arrives.
                state.pending_membership_plans.clear();
                state.start_game_gate.snapshot([me, returning]);
                state.start_game_gate.note_sent();
                state.handle_server_message(joined(Some(3))).await.unwrap();
                state
                    .handle_server_message(ServerMessage::PlayerReconnected {
                        player_id: returning,
                        epoch: Some(3),
                        player: None,
                        sender_index: None,
                    })
                    .await
                    .unwrap();
                assert!(
                    state.exchange_ledger.unmet_criteria().is_empty(),
                    "repeated announced epoch must keep fresh evidence"
                );
                assert!(
                    state.pending_membership_plans.is_empty(),
                    "duplicate announcements must not await another plan"
                );
                assert!(state.start_game_gate.ready_players.contains(&returning));
                assert!(state.start_game_gate.sent_since_invalidation);
                state
                    .handle_server_message(ServerMessage::PlayerReconnected {
                        player_id: returning,
                        epoch: Some(4),
                        player: None,
                        sender_index: None,
                    })
                    .await
                    .unwrap();
                assert!(
                    !state.exchange_ledger.has_sent(returning, RELIABLE_LABEL),
                    "new reconnect epoch must reset evidence while the member is present"
                );
                for label in [RELIABLE_LABEL, UNRELIABLE_LABEL] {
                    assert!(state.exchange_ledger.has_sent(sibling, label));
                    assert!(state.exchange_ledger.received[&sibling].contains(label));
                }
            }
        }
    }

    #[tokio::test]
    async fn reconnect_metadata_restores_ready_members_before_observation() {
        for version in [2, 3] {
            for ready in [false, true] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("ws://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    tokio_tungstenite::accept_async(tcp).await.unwrap()
                });
                let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
                let _server_ws = server.await.unwrap();
                let cli =
                    Cli::parse_from(["reference-native", "--server-url", &url, "--create-room"]);
                let me = PlayerId::from_u128(1);
                let returning = PlayerId::from_u128(2);
                let mut state = fixture_orchestrator(&cli, ws, me);
                state.negotiated_version = version;
                state.accountability = DeliveryAccountability::new(version == 3);
                let epoch = (version == 3).then_some(2);
                let player = serde_json::from_value(json!({
                    "id": returning, "name": "current name", "is_authority": true,
                    "is_ready": ready, "epoch": epoch, "seq": epoch.map(|_| 0),
                }))
                .unwrap();
                let notification = ServerMessage::PlayerReconnected {
                    player_id: returning,
                    epoch,
                    player: Some(Box::new(player)),
                    sender_index: None,
                };
                state
                    .handle_server_message(notification.clone())
                    .await
                    .unwrap();
                state.start_game_gate.note_sent();
                state.handle_server_message(notification).await.unwrap();
                assert!(
                    state.start_game_gate.sent_since_invalidation,
                    "duplicate lifecycle metadata preserves an admitted StartGame"
                );
                assert!(state.present.contains(&returning));
                assert_eq!(
                    state.start_game_gate.ready_players.contains(&returning),
                    ready
                );
                state
                    .handle_server_message(ServerMessage::PlayerLeft {
                        player_id: returning,
                        epoch,
                        final_seq: epoch.map(|_| 0),
                    })
                    .await
                    .unwrap();
                assert!(!state.present.contains(&returning));
                assert!(!state.start_game_gate.ready_players.contains(&returning));
                state
                    .handle_server_message(ServerMessage::RoomLeft)
                    .await
                    .unwrap();
                assert!(state.start_game_gate.ready_players.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn restore_snapshot_replaces_stale_membership_latches_and_pair_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _server_ws = server.await.unwrap();
        let release_dir = tempfile::tempdir().unwrap();
        let success_release = release_dir.path().join("success-release");
        let cli = Cli::parse_from([
            "reference-native",
            "--server-url",
            &url,
            "--create-room",
            "--exchange",
            "--success-release-file",
            success_release.to_str().unwrap(),
            "--exchange-release-file",
            "/held-exchange",
            "--unreliable-exchange-release-file",
            "/held-unreliable",
            "--p2p-rebuild-release-file",
            "/held-rebuild",
            "--p2p-retry-count",
            "1",
        ]);
        let me = PlayerId::from_u128(1);
        let departed = PlayerId::from_u128(2);
        let joined = PlayerId::from_u128(3);
        let mut state = fixture_orchestrator(&cli, ws, me);
        state.negotiated_version = 3;
        state.accountability = DeliveryAccountability::new(true);
        state.reconnection_token = Some("old-private-token".to_string());
        state.present.insert(departed);
        state.members_seen.insert(departed);
        state.expected_peers.insert(departed);
        state.connected_pairs.insert(departed);
        state.pair_roles.insert(departed, true);
        state.pending_pair_directives.insert(departed, true);
        state.transport_status = Some(true);
        state.webrtc_plan_seen = true;
        state.p2p_rebuild_released = true;
        state.exchange_released = true;
        state.unreliable_exchange_released = true;
        state.ready_sent = true;
        state.start_game_gate.note_sent();
        state.game_started = true;
        state.relay_sent = true;
        state.peer_status_from.insert(departed);
        state.relay_received_from.insert(departed);
        state.exchange_ledger.note_connected(joined);
        state.exchange_ledger.note_sent(joined, RELIABLE_LABEL);
        state
            .exchange_ledger
            .note_received(joined, RELIABLE_LABEL.to_string());
        let clock_guard = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        tokio::time::pause();
        let hold_started_at = Instant::now();
        state.run_deadline = Deadline::after(hold_started_at, Duration::ZERO);
        state.success_criteria_reported = true;
        state.success_hold_started_at = Some(hold_started_at);
        tokio::time::advance(Duration::from_millis(25)).await;
        let held_receipt_at = Instant::now();
        tokio::time::advance(Duration::from_millis(25)).await;
        std::fs::write(&success_release, "release").unwrap();
        assert!(!state.success_release_pending().await.unwrap());
        std::fs::remove_file(&success_release).unwrap();
        assert!(
            !state.success_release_pending().await.unwrap(),
            "release is one-way within one room phase"
        );
        assert!(state
            .exchange_window_open_at(held_receipt_at)
            .await
            .unwrap());
        state.linger_until = Some(Instant::now());
        let snapshot = serde_json::from_value::<ServerMessage>(json!({
            "type": "Reconnected", "data": {
                "room_id": state.room_id, "room_code": "ABC123", "player_id": me,
                "game_name": "restore", "max_players": 2, "supports_authority": false,
                "is_authority": false, "lobby_state": "lobby", "ready_players": [joined],
                "relay_type": "none", "missed_events": [], "replay": "complete",
                "reconnection_token": "new-private-token",
                "current_players": [
                    {"id": me, "name": "self", "is_authority": false, "is_ready": false, "epoch": 2, "seq": 0},
                    {"id": joined, "name": "new", "is_authority": false, "is_ready": true, "epoch": 1, "seq": 7}
                ],
                "sender_watermarks": [
                    {"player_id": me, "epoch": 2, "seq": 0},
                    {"player_id": joined, "epoch": 1, "seq": 7}
                ]
            }
        })).unwrap();
        let ServerMessage::Reconnected(snapshot) = snapshot else {
            unreachable!()
        };
        let mut encoding = GameDataEncoding::Json;
        for error in [
            advance_authenticate_handshake(
                ServerMessage::Reconnected(snapshot.clone()),
                &mut encoding,
            )
            .unwrap_err(),
            negotiated_version_from(
                ServerMessage::Reconnected(snapshot.clone()),
                3,
                GameDataEncoding::Json,
            )
            .unwrap_err(),
        ] {
            assert!(!error.message.contains("private-token"));
        }
        for case in [
            "changed player",
            "changed room",
            "missing token",
            "reused token",
            "missing replay",
            "missing self",
        ] {
            let mut invalid = (*snapshot).clone();
            match case {
                "changed player" => invalid.player_id = departed,
                "changed room" => invalid.room_id = RoomId::from_u128(4),
                "missing token" => invalid.reconnection_token = None,
                "reused token" => {
                    invalid.reconnection_token = Some("old-private-token".to_string())
                }
                "missing replay" => invalid.replay = None,
                "missing self" => {
                    invalid.current_players.retain(|player| player.id != me);
                    invalid
                        .sender_watermarks
                        .retain(|watermark| watermark.player_id != me);
                }
                _ => unreachable!(),
            }
            let error = state.restore_snapshot(invalid).await.expect_err(case);
            assert_eq!(error.code, EXIT_PROTOCOL_ERROR, "{case}");
            assert!(
                !error.message.contains("private-token"),
                "{case} leaked token"
            );
            assert!(
                state.present.contains(&departed),
                "{case} mutated membership"
            );
            assert!(
                state
                    .exchange_window_open_at(held_receipt_at)
                    .await
                    .unwrap(),
                "{case} discarded the previous hold history"
            );
            assert!(
                !state.success_release_pending().await.unwrap(),
                "{case} reopened the previous release"
            );
        }
        state.restore_snapshot(*snapshot).await.unwrap();
        assert_eq!(state.present, BTreeSet::from([me, joined]));
        assert_eq!(state.members_seen, BTreeSet::from([me, departed, joined]));
        assert!(state.in_lobby && !state.game_started && !state.ready_sent);
        assert!(!state.start_game_gate.sent_since_invalidation);
        assert_eq!(
            state.start_game_gate.ready_players,
            BTreeSet::from([joined])
        );
        assert!(state.expected_peers.is_empty() && state.connected_pairs.is_empty());
        assert!(state.pair_roles.is_empty() && state.pending_pair_directives.is_empty());
        assert!(state.current_session_generation.is_none() && !state.webrtc_plan_seen);
        assert!(state.transport_status.is_none() && state.linger_until.is_none());
        assert!(!state.success_criteria_reported && !state.relay_sent);
        assert!(
            !state
                .exchange_window_open_at(held_receipt_at)
                .await
                .unwrap(),
            "a restored room cannot credit receipts from the prior hold"
        );
        assert!(
            state.success_release_pending().await.unwrap(),
            "a restored room must observe its own release marker"
        );
        assert!(
            !state.p2p_rebuild_released
                && !state.exchange_released
                && !state.unreliable_exchange_released
        );
        assert!(state.peer_status_from.is_empty() && state.relay_received_from.is_empty());
        assert!(!state.exchange_ledger.has_sent(joined, RELIABLE_LABEL));
        assert!(!state
            .exchange_ledger
            .label_complete(&BTreeSet::from([joined]), RELIABLE_LABEL));
        assert!(state.exchange_ledger.obligations.contains(&joined));
        assert_eq!(
            state.reconnection_token.as_deref(),
            Some("new-private-token")
        );
        assert_eq!(
            state
                .accountability
                .record_game_data(joined, Some(8), Some(1), None, None)
                .unwrap(),
            crate::accountability::GameDataDisposition::Apply
        );
        let unsolicited = serde_json::from_value::<ServerMessage>(json!({"type":"Reconnected", "data":{
            "room_id":state.room_id,"room_code":"ABC123","player_id":me,"game_name":"restore",
            "max_players":2,"supports_authority":false,"is_authority":false,"lobby_state":"lobby",
            "ready_players":[],"relay_type":"none","missed_events":[],"current_players":[]
        }})).unwrap();
        let error = state.handle_server_message(unsolicited).await.unwrap_err();
        assert!(error.message.contains("without a pending room restore"));
        clock_guard.abort();
        tokio::time::resume();
    }

    /// Pins the orchestrator WIRING behind the [`StartGameGate`] (issue #449):
    /// the pure-gate test above cannot observe whether the server-message arms
    /// still call `maybe_send_start_game`. Driving `handle_server_message`
    /// through the exact #449 sequence against a loopback fake server must put
    /// the matching `ClientMessage` frames on the wire — one `StartGame` on
    /// the first all-ready broadcast, none on a duplicate broadcast, and
    /// exactly one re-issue when the unready latecomer departs. The
    /// `PlayerLeft` arm is the one recovery path with no readiness broadcast
    /// to fall back on, so dropping that call site would silently reintroduce
    /// the departure stall while every gate-level test stays green.
    #[tokio::test]
    async fn player_left_arm_reissues_start_game_on_the_wire_after_invalidation() {
        // Loopback fake server: accepts the reference client and forwards
        // every client frame to the test as its serialized wire value.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback fake-server listener");
        let server_url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (client_frames_tx, mut client_frames) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("reference client connects");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("loopback websocket handshake");
            while let Some(Ok(Message::Text(text))) = futures_util::StreamExt::next(&mut ws).await {
                let frame: ClientMessage =
                    serde_json::from_str(&text).expect("valid ClientMessage frame");
                if client_frames_tx
                    .send(serde_json::to_value(frame).expect("serialize ClientMessage"))
                    .is_err()
                {
                    break;
                }
            }
        });

        // Creator with `--peers 1`: alone in the room, so the first all-ready
        // broadcast also fires `maybe_send_ready`.
        let cli = Cli::parse_from([
            "signal-fish-reference-native",
            "--server-url",
            server_url.as_str(),
            "--create-room",
            "--peers",
            "1",
        ]);
        let creator = PlayerId::from_u128(0x00C7_EA7E_00C1);
        let latecomer = PlayerId::from_u128(0x00B0_B1A7_E0C1);

        let (ws, _handshake) = tokio_tungstenite::connect_async(server_url.as_str())
            .await
            .expect("connect loopback fake server");
        let mut orchestrator = fixture_orchestrator(&cli, ws, creator);

        // Every expectation is bounded by a real-clock wait far above loopback
        // latency: expected frames resolve in microseconds, and an absent
        // frame is a fast, clean failure rather than a hang.
        async fn expect_frame(
            frames: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        ) -> serde_json::Value {
            tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("expected a client frame on the wire")
                .expect("the loopback fake server stays connected")
        }
        async fn expect_silence(
            frames: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        ) {
            let drained = tokio::time::timeout(Duration::from_millis(200), frames.recv()).await;
            assert!(drained.is_err(), "no client frame was expected on the wire");
        }

        // (a) First all-ready broadcast: readiness fires, then exactly one
        // StartGame.
        orchestrator
            .handle_server_message(ServerMessage::LobbyStateChanged {
                lobby_state: LobbyState::Lobby,
                ready_players: vec![creator],
                all_ready: true,
            })
            .await
            .expect("all-ready broadcast is protocol-clean");
        assert_eq!(
            expect_frame(&mut client_frames).await,
            json!({ "type": "PlayerReady" })
        );
        assert_eq!(
            expect_frame(&mut client_frames).await,
            json!({ "type": "StartGame" }),
            "the all-ready creator must send StartGame"
        );
        expect_silence(&mut client_frames).await;

        // (b) A repeated all-ready broadcast must not duplicate the send.
        orchestrator
            .handle_server_message(ServerMessage::LobbyStateChanged {
                lobby_state: LobbyState::Lobby,
                ready_players: vec![creator],
                all_ready: true,
            })
            .await
            .expect("repeated all-ready broadcast is protocol-clean");
        expect_silence(&mut client_frames).await;

        // (c) The #449 invalidation: a latecomer joins (always unready, no
        // corrective broadcast), the authoritative gate rejects a stale send,
        // and the latecomer's departure restores all-ready with NO readiness
        // broadcast — only the PlayerLeft arm can re-issue here.
        orchestrator
            .handle_server_message(ServerMessage::PlayerJoined {
                player: serde_json::from_value(json!({
                    "id": latecomer,
                    "name": "latecomer",
                    "is_authority": false,
                    "is_ready": false,
                    "connected_at": "2026-08-27T00:00:00Z",
                    "connection_info": null,
                }))
                .expect("v2 PlayerJoined snapshot shape"),
            })
            .await
            .expect("latecomer join is protocol-clean");
        expect_silence(&mut client_frames).await;

        orchestrator
            .handle_server_message(ServerMessage::Error {
                message: "room is not all ready".to_string(),
                error_code: Some(ErrorCode::GameStartNotReady),
            })
            .await
            .expect("authoritative rejection is protocol-clean");
        expect_silence(&mut client_frames).await;

        orchestrator
            .handle_server_message(ServerMessage::PlayerLeft {
                player_id: latecomer,
                epoch: None,
                final_seq: None,
            })
            .await
            .expect("latecomer departure is protocol-clean");
        assert_eq!(
            expect_frame(&mut client_frames).await,
            json!({ "type": "StartGame" }),
            "the departure must restore all-ready and re-issue StartGame"
        );
        expect_silence(&mut client_frames).await;
    }

    #[test]
    fn authoritative_plan_replaces_topology_and_supports_empty_no_pair_plan() {
        let old = PlayerId::from_u128(2);
        let retained = PlayerId::from_u128(3);
        let added = PlayerId::from_u128(4);
        let current = BTreeSet::from([old, retained]);
        let replacement = BTreeSet::from([retained, added]);

        let delta = authoritative_peer_delta(&current, &replacement);
        assert_eq!(delta.removed, BTreeSet::from([old]));
        assert_eq!(delta.retained, BTreeSet::from([retained]));
        assert_eq!(delta.added, BTreeSet::from([added]));

        let empty = authoritative_peer_delta(&replacement, &BTreeSet::new());
        assert_eq!(empty.removed, replacement);
        assert!(empty.retained.is_empty());
        assert!(empty.added.is_empty());
    }

    #[test]
    fn changed_generation_rebuilds_both_asymmetric_pair_endpoints() {
        let peer = PlayerId::from_u128(2);
        let peers = BTreeSet::from([peer]);
        let delta = authoritative_peer_delta(&peers, &peers);

        for (scenario, initiator_paired, responder_paired) in [
            ("initiator retains, responder missing", true, false),
            ("initiator missing, responder retains", false, true),
        ] {
            for (role, paired) in [
                ("initiator", initiator_paired),
                ("responder", responder_paired),
            ] {
                assert_eq!(
                    connection_targets_for_generation(&delta, true),
                    peers,
                    "{scenario}: {role} must install the new physical generation"
                );
                assert!(
                    connection_targets_for_generation(&delta, false).is_empty(),
                    "{scenario}: duplicate generation must not let {role} rebuild unilaterally (paired={paired})"
                );
            }
        }
    }

    #[test]
    fn only_failed_and_closed_peer_connection_states_are_terminal() {
        let cases = [
            (RTCPeerConnectionState::New, false),
            (RTCPeerConnectionState::Connecting, false),
            (RTCPeerConnectionState::Connected, false),
            (RTCPeerConnectionState::Disconnected, false),
            (RTCPeerConnectionState::Failed, true),
            (RTCPeerConnectionState::Closed, true),
        ];
        for (state, expected) in cases {
            assert_eq!(is_terminal_peer_connection_state(&state), expected);
        }
        assert_eq!(changed_transport_status(Some(true), 0), Some(false));
        let peer = PlayerId::from_u128(2);
        assert!(!should_buffer_signal_for_unpaired_peer(
            &BTreeSet::new(),
            false,
            peer
        ));
        assert!(should_buffer_signal_for_unpaired_peer(
            &BTreeSet::from([peer]),
            false,
            peer
        ));
        assert!(should_buffer_signal_for_unpaired_peer(
            &BTreeSet::from([peer]),
            true,
            peer
        ));
    }

    #[test]
    fn planned_signal_buffer_has_per_peer_and_aggregate_bounds() {
        let mut pending = BTreeMap::new();
        let first = PlayerId::from_u128(1);
        for index in 0..MAX_PENDING_SIGNALS_PER_PEER {
            assert!(try_buffer_planned_signal(
                &mut pending,
                first,
                json!({ "IceCandidate": index })
            ));
        }
        assert!(!try_buffer_planned_signal(
            &mut pending,
            first,
            json!({ "IceCandidate": "per-peer overflow" })
        ));

        for peer_index in 2_u128..=4 {
            let peer = PlayerId::from_u128(peer_index);
            for signal_index in 0..MAX_PENDING_SIGNALS_PER_PEER {
                assert!(try_buffer_planned_signal(
                    &mut pending,
                    peer,
                    json!({ "IceCandidate": signal_index })
                ));
            }
        }
        assert_eq!(
            pending.values().map(VecDeque::len).sum::<usize>(),
            MAX_PENDING_SIGNALS_TOTAL
        );
        assert!(!try_buffer_planned_signal(
            &mut pending,
            PlayerId::from_u128(5),
            json!({ "Offer": "aggregate overflow" })
        ));
    }

    #[test]
    fn wire_session_generation_rejects_stale_and_pre_plan_signals() {
        let current = uuid::Uuid::from_u128(1);
        let stale = uuid::Uuid::from_u128(2);
        assert!(is_current_session_generation(Some(current), current));
        assert!(!is_current_session_generation(Some(current), stale));
        assert!(!is_current_session_generation(None, current));
    }

    #[test]
    fn pair_retry_delay_is_early_and_bounded() {
        assert_eq!(p2p_retry_delay(1), Duration::from_secs(1));
        assert_eq!(p2p_retry_delay(15), Duration::from_secs(7));
        assert_eq!(p2p_retry_delay(180), Duration::from_secs(15));
    }

    #[test]
    fn pair_retry_targets_only_missing_peers_with_budget() {
        let connected = PlayerId::from_u128(2);
        let exhausted = PlayerId::from_u128(3);
        let retryable = PlayerId::from_u128(4);
        let expected = BTreeSet::from([connected, exhausted, retryable]);
        let connected_pairs = BTreeSet::from([connected]);
        let attempts = BTreeMap::from([(exhausted, 1)]);
        assert_eq!(
            retryable_missing_peers(&expected, &connected_pairs, &attempts, 1),
            vec![retryable]
        );
        assert!(retryable_missing_peers(&expected, &connected_pairs, &attempts, 0).is_empty());
    }

    #[test]
    fn reliable_exchange_barrier_requires_both_directions_for_every_peer() {
        let left = PlayerId::from_u128(2);
        let right = PlayerId::from_u128(3);
        let expected = BTreeSet::from([left, right]);
        let mut ledger = ExchangeLedger::default();
        for peer in [left, right] {
            ledger.note_sent(peer, RELIABLE_LABEL);
        }
        ledger.note_received(left, RELIABLE_LABEL.to_string());

        assert!(!ledger.label_complete(&expected, RELIABLE_LABEL));
        ledger.note_received(right, RELIABLE_LABEL.to_string());
        assert!(ledger.label_complete(&expected, RELIABLE_LABEL));
        assert!(!ledger.label_complete(&BTreeSet::new(), RELIABLE_LABEL));
    }

    #[test]
    fn connected_departed_peer_exchange_debt_remains_latched() {
        let departed = PlayerId::from_u128(2);
        let mut ledger = ExchangeLedger::default();
        assert!(ledger.unmet_criteria().is_empty());
        ledger.note_connected(departed);
        ledger.note_sent(departed, RELIABLE_LABEL);
        ledger.note_received(departed, RELIABLE_LABEL.to_string());
        assert_eq!(
            ledger.unmet_criteria().len(),
            2,
            "membership/transport teardown must not erase either missing unreliable direction"
        );

        ledger.note_sent(departed, UNRELIABLE_LABEL);
        ledger.note_received(departed, UNRELIABLE_LABEL.to_string());
        assert!(ledger.unmet_criteria().is_empty());
    }

    #[test]
    fn retry_reconnects_current_pair_without_duplicate_logical_event() {
        let peer = PlayerId::from_u128(2);
        let mut connected = BTreeSet::new();
        let mut reported = BTreeSet::new();
        let mut retrying = BTreeSet::new();
        assert!(note_current_pair_connected(
            &mut connected,
            &mut reported,
            &mut retrying,
            peer
        ));

        connected.remove(&peer);
        retrying.insert(peer);
        assert!(!note_current_pair_connected(
            &mut connected,
            &mut reported,
            &mut retrying,
            peer
        ));
        assert!(connected.contains(&peer));
        assert!(retrying.is_empty());

        connected.remove(&peer);
        reported.remove(&peer);
        assert!(note_current_pair_connected(
            &mut connected,
            &mut reported,
            &mut retrying,
            peer
        ));
    }

    #[test]
    fn coordinated_rebuild_reserves_the_final_retry_attempt() {
        assert_eq!(automatic_p2p_retry_count(false, 2), 2);
        assert_eq!(automatic_p2p_retry_count(true, 2), 1);
        assert_eq!(automatic_p2p_retry_count(true, 1), 0);

        assert!(validate_p2p_rebuild_retry_count(false, 0).is_ok());
        assert!(validate_p2p_rebuild_retry_count(true, 1).is_ok());
        assert!(validate_p2p_rebuild_retry_count(true, 0).is_err());

        assert!(is_coordinated_p2p_rebuild_attempt(true, 2, 2));
        assert!(!is_coordinated_p2p_rebuild_attempt(true, 1, 2));
        assert!(!is_coordinated_p2p_rebuild_attempt(false, 2, 2));
        assert!(!is_coordinated_p2p_rebuild_attempt(true, 0, 0));

        assert!(should_report_retry_gap(true, Some(true), false));
        assert!(!should_report_retry_gap(true, Some(true), true));
        assert!(!should_report_retry_gap(false, Some(true), false));
        assert!(!should_report_retry_gap(true, None, false));
    }

    #[tokio::test]
    async fn coordinated_rebuild_rejects_zero_budget_before_connecting() {
        let cli = Cli::parse_from([
            "signal-fish-reference-native",
            "--server-url",
            "ws://127.0.0.1:1/v3/ws",
            "--create-room",
            "--exchange",
            "--exchange-release-file",
            "/tmp/signal-fish-exchange-release",
            "--p2p-rebuild-release-file",
            "/tmp/signal-fish-p2p-rebuild",
        ]);

        let error = super::run_inner(&cli)
            .await
            .expect_err("zero retry budget must fail before the socket connect");
        assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
        assert_eq!(
            error.message,
            "--p2p-rebuild-release-file requires a nonzero --p2p-retry-count"
        );
    }

    #[test]
    fn retry_preserves_the_p2p_window_while_initial_pairing_refreshes_it() {
        assert!(PairGeneration::Initial.arms_p2p_window());
        assert!(!PairGeneration::Retry.arms_p2p_window());

        let started = tokio::time::Instant::now();
        let original_deadline = started + Duration::from_secs(30);
        let original_retry = started + Duration::from_secs(15);
        let mut deadline = Some(Deadline::from(original_deadline));
        let mut retry_at = Some(original_retry);
        arm_pair_window(
            &mut deadline,
            &mut retry_at,
            PairGeneration::Retry,
            1,
            Duration::from_secs(30),
            started + Duration::from_secs(10),
        );
        assert_eq!(deadline, Some(Deadline::from(original_deadline)));
        assert_eq!(retry_at, Some(original_retry));

        arm_pair_window(
            &mut deadline,
            &mut retry_at,
            PairGeneration::Initial,
            1,
            Duration::from_secs(30),
            started + Duration::from_secs(20),
        );
        assert_eq!(
            deadline,
            Some(Deadline::from(started + Duration::from_secs(50)))
        );
        assert_eq!(retry_at, Some(started + Duration::from_secs(35)));
    }

    #[test]
    fn unrepresentable_p2p_window_remains_armed_and_non_due() {
        let started = tokio::time::Instant::now();
        let mut deadline = None;
        let mut retry_at = None;

        arm_pair_window(
            &mut deadline,
            &mut retry_at,
            PairGeneration::Initial,
            1,
            Duration::from_secs(u64::MAX),
            started,
        );

        let deadline = deadline.expect("initial pairing arms a P2P window");
        assert!(deadline.finite().is_none());
        assert!(!deadline.is_due(started));
        assert_eq!(retry_at, Some(started + Duration::from_secs(15)));
    }

    #[test]
    fn authoritative_plan_obligations_are_finalized_v3_and_epoch_scoped() {
        for (_scenario, version, expected) in [
            ("v2 relay finalization", 2, false),
            ("v3 WebRTC finalization", 3, true),
            ("v3 relay finalization", 3, true),
        ] {
            let mut plan_pending = requires_authoritative_finalization_plan(version);
            assert_eq!(plan_pending, expected);
            let simulated_plan_delay = super::EXIT_LINGER + std::time::Duration::from_millis(1);
            if expected {
                assert!(simulated_plan_delay > super::EXIT_LINGER && plan_pending);
            }
            plan_pending = false;
            assert!(!plan_pending);
        }

        let peer = PlayerId::from_u128(2);
        let mut pending = BTreeMap::new();
        assert!(!require_finalized_membership_plan(
            &mut pending,
            3,
            Some(&LobbyState::Lobby),
            peer,
            Some(1)
        ));
        assert!(!require_finalized_membership_plan(
            &mut pending,
            2,
            Some(&LobbyState::Finalized),
            peer,
            Some(1)
        ));
        assert!(require_finalized_membership_plan(
            &mut pending,
            3,
            Some(&LobbyState::Finalized),
            peer,
            Some(1)
        ));
        require_finalized_membership_plan(
            &mut pending,
            3,
            Some(&LobbyState::Finalized),
            peer,
            Some(2),
        );
        clear_departed_membership_plan(&mut pending, peer, Some(1));
        assert_eq!(pending.get(&peer), Some(&2));
        clear_departed_membership_plan(&mut pending, peer, Some(2));
        assert!(pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_drain_advice_does_not_hide_refusal_or_extend_deadline() {
        let advice = Message::Text(
            json!({"type": "GoingAway", "data": {
                "deadline_ms": 1000, "retry_after_secs": 30
            }})
            .to_string()
            .into(),
        );
        let refusal = Message::Text(
            json!({"type": "ReconnectionFailed", "data": {
                "reason": "The server is draining", "error_code": "SERVER_DRAINING"
            }})
            .to_string()
            .into(),
        );
        let mut input = futures_util::stream::iter([Ok(advice.clone()), Ok(refusal)]);
        assert!(matches!(
            next_handshake_message(
                &mut input,
                Deadline::after(Instant::now(), super::HANDSHAKE_TIMEOUT)
            )
            .await
            .unwrap(),
            ServerMessage::ReconnectionFailed {
                error_code: ErrorCode::ServerDraining,
                ..
            }
        ));
        let mut never_responds = futures_util::StreamExt::chain(
            futures_util::stream::iter([Ok(advice)]),
            futures_util::stream::pending(),
        );
        let started = Instant::now();
        let error = next_handshake_message(
            &mut never_responds,
            Deadline::after(Instant::now(), super::HANDSHAKE_TIMEOUT),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, super::EXIT_CONNECTION_ERROR);
        assert_eq!(Instant::now() - started, super::HANDSHAKE_TIMEOUT);
    }

    #[tokio::test]
    async fn pre_negotiation_application_frames_are_protocol_errors() {
        let frames = [
            Message::Binary(Bytes::new()),
            Message::Text("{".to_string().into()),
        ];
        for frame in frames {
            let mut input = futures_util::stream::iter([Ok::<
                Message,
                tokio_tungstenite::tungstenite::Error,
            >(frame)]);
            let error = next_handshake_message(
                &mut input,
                Deadline::after(Instant::now(), super::HANDSHAKE_TIMEOUT),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
        }
    }

    #[test]
    fn accountability_mode_follows_protocol_info_not_advertised_max() {
        let cases = [
            (3u16, json!({}), 2u16, false),
            (3u16, json!({ "protocol_version": 2 }), 2u16, false),
            (3u16, json!({ "protocol_version": 3 }), 3u16, true),
        ];
        for (offered, payload, expected, expected_v3) in cases {
            let frame: ServerMessage = serde_json::from_value(json!({
                "type": "ProtocolInfo",
                "data": payload,
            }))
            .unwrap();
            let negotiated =
                negotiated_version_from(frame, offered, GameDataEncoding::Json).unwrap();
            assert_eq!(negotiated, expected, "offered max {offered}");
            assert_eq!(
                negotiated >= 3,
                expected_v3,
                "offered max {offered} must not select accountability mode"
            );
        }

        for (offered, negotiated) in [(2, 3), (3, 1), (3, 4)] {
            let frame: ServerMessage = serde_json::from_value(json!({
                "type": "ProtocolInfo",
                "data": { "protocol_version": negotiated },
            }))
            .unwrap();
            assert!(
                negotiated_version_from(frame, offered, GameDataEncoding::Json).is_err(),
                "offered {offered} must reject negotiated {negotiated}"
            );
        }
        assert!(
            serde_json::from_value::<ServerMessage>(json!({
                "type": "ProtocolInfo",
                "data": { "protocol_version": null },
            }))
            .is_err(),
            "explicit null must not collapse into the absent-v2 sentinel"
        );

        let application_frame = ServerMessage::GameData {
            from_player: signal_fish_server::protocol::PlayerId::nil(),
            data: json!(null),
            seq: None,
            epoch: None,
            class: None,
            key: None,
            sender_index: None,
        };
        assert!(negotiated_version_from(application_frame, 3, GameDataEncoding::Json).is_err());
    }

    #[test]
    fn handshake_downgrade_error_adopts_json_and_continues() {
        // The server enforces an unsupported `game_data_format` with a
        // budget-charged Error BEFORE `Authenticated` (pinned wire order,
        // server `tests/e2e_tests.rs`) while downgrading the session to JSON.
        // Before this pin the reference client aborted a viable session with
        // `expected Authenticated, got Error` (audit 2026-10-04).
        fn downgrade_notice() -> ServerMessage {
            serde_json::from_value(json!({
                "type": "Error",
                "data": {
                    "message": "Requested game data format 'rkyv' is not supported. Falling back to JSON.",
                    "error_code": "UNSUPPORTED_GAME_DATA_FORMAT",
                },
            }))
            .unwrap()
        }

        let mut encoding = GameDataEncoding::Rkyv;
        let step = advance_authenticate_handshake(downgrade_notice(), &mut encoding).unwrap();
        assert!(!step, "a downgrade notice must continue the handshake");
        assert_eq!(encoding, GameDataEncoding::Json);

        let authenticated = serde_json::from_value::<ServerMessage>(json!({
            "type": "Authenticated",
            "data": {
                "app_name": "default",
                "rate_limits": { "per_minute": 60, "per_hour": 3600, "per_day": 86400 },
            },
        }))
        .unwrap();
        assert!(advance_authenticate_handshake(authenticated, &mut encoding).unwrap());
        assert_eq!(encoding, GameDataEncoding::Json);
    }

    #[test]
    fn handshake_stays_fatal_for_other_frames_and_repeat_notices() {
        // A downgrade notice for an already-JSON session cannot adopt JSON
        // again: the loop guard makes it a protocol violation, so a
        // contract-violating server cannot keep the handshake spinning.
        let mut encoding = GameDataEncoding::Json;
        let repeat_notice = serde_json::from_value::<ServerMessage>(json!({
            "type": "Error",
            "data": {
                "message": "Falling back to JSON.",
                "error_code": "UNSUPPORTED_GAME_DATA_FORMAT",
            },
        }))
        .unwrap();
        assert_eq!(
            advance_authenticate_handshake(repeat_notice, &mut encoding)
                .unwrap_err()
                .code,
            EXIT_PROTOCOL_ERROR
        );

        // Every other error code stays fatal at the handshake boundary.
        let mut encoding = GameDataEncoding::Rkyv;
        let room_full = serde_json::from_value::<ServerMessage>(json!({
            "type": "Error",
            "data": { "message": "full", "error_code": "ROOM_FULL" },
        }))
        .unwrap();
        assert_eq!(
            advance_authenticate_handshake(room_full, &mut encoding)
                .unwrap_err()
                .code,
            EXIT_PROTOCOL_ERROR
        );
        assert_eq!(encoding, GameDataEncoding::Rkyv);
    }

    #[test]
    fn message_pack_negotiation_checks_advertisement_in_both_versions() {
        for version in [None, Some(2), Some(3)] {
            for advertised in [false, true] {
                let mut value = json!({
                    "type": "ProtocolInfo", "data": {
                        "protocol_version": version,
                        "game_data_formats": if advertised { vec!["json", "message_pack"] } else { vec!["json"] },
                    },
                });
                if version.is_none() {
                    value["data"]
                        .as_object_mut()
                        .unwrap()
                        .remove("protocol_version");
                }
                let info = serde_json::from_value(value).unwrap();
                let result = negotiated_version_from(info, 3, GameDataEncoding::MessagePack);
                assert_eq!(
                    result.is_ok(),
                    advertised,
                    "version={version:?}, advertised={advertised}"
                );
                if advertised {
                    assert_eq!(result.unwrap(), version.unwrap_or(2));
                }
            }
        }
    }

    #[test]
    fn opaque_request_on_a_v2_negotiation_is_supported() {
        for encoding in [GameDataEncoding::Rkyv, GameDataEncoding::Protobuf] {
            let info = serde_json::from_value::<ServerMessage>(json!({
                "type": "ProtocolInfo",
                "data": { "game_data_formats": ["json", encoding.as_wire_str()] },
            }))
            .unwrap();
            assert_eq!(negotiated_version_from(info, 3, encoding).unwrap(), 2);
        }
    }

    #[test]
    fn opaque_negotiation_validates_the_advertised_game_data_formats() {
        fn protocol_info(formats: &[&str], version: u16) -> ServerMessage {
            serde_json::from_value(json!({
                "type": "ProtocolInfo",
                "data": {
                    "protocol_version": version,
                    "game_data_formats": formats,
                },
            }))
            .unwrap()
        }
        // Data-driven: (advertised formats, requested format, must succeed).
        let cases = [
            (vec!["json"], GameDataEncoding::Json, true),
            (vec!["json"], GameDataEncoding::Rkyv, false),
            (vec!["json", "rkyv"], GameDataEncoding::Rkyv, true),
            (vec!["json", "rkyv"], GameDataEncoding::Protobuf, false),
            // `message_pack` is a standard v3 encoding (default-on knob):
            // negotiable when advertised, and its refusal names the same
            // deployment knob as the opt-in encodings.
            (
                vec!["json", "message_pack"],
                GameDataEncoding::MessagePack,
                true,
            ),
            (vec!["json"], GameDataEncoding::MessagePack, false),
            (
                vec!["json", "message_pack", "rkyv", "protobuf"],
                GameDataEncoding::Protobuf,
                true,
            ),
        ];
        for (formats, requested, ok) in cases {
            let result = negotiated_version_from(protocol_info(&formats, 3), 3, requested);
            assert_eq!(
                result.is_ok(),
                ok,
                "requested {requested:?} against {formats:?} must be {ok}"
            );
            if let Err(error) = result {
                let knob = match requested {
                    GameDataEncoding::Rkyv => "protocol.enable_rkyv_game_data",
                    GameDataEncoding::Protobuf => "protocol.enable_protobuf_game_data",
                    GameDataEncoding::MessagePack => "protocol.enable_message_pack_game_data",
                    other => panic!("json requests must skip validation, got {other:?}"),
                };
                assert!(
                    error.message.contains(knob),
                    "refusal must name the advertising knob {knob}: {}",
                    error.message
                );
            }
        }

        // An absent `game_data_formats` field (serde default) advertises
        // nothing: any opaque request must be refused.
        let frame: ServerMessage = serde_json::from_value(json!({
            "type": "ProtocolInfo",
            "data": { "protocol_version": 3 },
        }))
        .unwrap();
        assert!(
            negotiated_version_from(frame, 3, GameDataEncoding::Rkyv).is_err(),
            "an unadvertised opaque encoding must be refused"
        );
    }

    #[test]
    fn json_negotiation_rejects_the_in_memory_binary_variant_on_text_wire() {
        let message = ServerMessage::GameDataBinary {
            from_player: PlayerId::nil(),
            encoding: GameDataEncoding::Json,
            payload: Bytes::new(),
            seq: Some(1),
            epoch: Some(1),
            class: None,
            key: None,
            sender_index: None,
            codec: None,
        };
        let error = validate_json_negotiated_server_message(&message).unwrap_err();
        assert_eq!(error.code, EXIT_PROTOCOL_ERROR);
        assert!(error.message.contains("text GameDataBinary"));
    }

    #[test]
    fn join_handshake_consumes_connection_accountability_prefaces_statefully() {
        let mut state = DeliveryAccountability::new(true);
        let frames = [
            ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                per_class: DeliveryCountersByClass::default(),
                gaps: Vec::new(),
            })),
            ServerMessage::RelayStats {
                interval_ms: 1_000,
                sent_to_you: 0,
                dropped_for_you: 0,
                backpressure_events: 0,
            },
        ];
        let mut observed_reports = Vec::new();
        for frame in &frames {
            assert!(
                consume_join_accountability_preface(&mut state, frame, |report| {
                    observed_reports.push(report.clone());
                })
                .unwrap()
            );
        }
        assert_eq!(
            observed_reports,
            vec![DeliveryReportPayload {
                per_class: DeliveryCountersByClass::default(),
                gaps: Vec::new(),
            }],
            "validated join-preface reports must reach the observable JSONL callback exactly once"
        );

        let mut v2 = DeliveryAccountability::new(false);
        assert!(consume_join_accountability_preface(&mut v2, &frames[1], |_| {}).is_err());
    }
}

#[cfg(test)]
#[path = "client_negotiation_tests.rs"]
mod negotiation_tests;

#[cfg(test)]
#[path = "peer_loss_tests.rs"]
mod peer_loss_tests;

#[cfg(test)]
#[path = "client_room_left_tests.rs"]
mod room_left_tests;

#[cfg(test)]
#[path = "client_exchange_progress_tests.rs"]
mod exchange_progress_tests;

#[cfg(test)]
#[path = "client_readiness_tests.rs"]
mod readiness_tests;
