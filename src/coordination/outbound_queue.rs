//! Bounded per-connection outbound queue with protocol-v3 delivery classes.
//!
//! Protocol v2 uses one FIFO lane. Once a connection negotiates v3, control
//! traffic and delivery reports use a dedicated priority lane while game data
//! uses a separately bounded data lane. Lossy data operations reserve report
//! capacity before changing the data queue, so every observable sequence gap
//! has a causally prior exact report.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;
use tokio::time::{Duration, Instant};

use crate::protocol::compact::GameDataCodecSet;
use crate::protocol::{
    DeliveryClass, DeliveryCountersByClass, DeliveryGap, DeliveryGapReason, DeliveryReportPayload,
    GameDataEncoding, PlayerId, RoomId, ServerMessage, DELIVERY_REPORT_MAX_GAPS,
};
use crate::websocket::RelayFrameCache;

/// How one recipient reads game data on the wire: the negotiated protocol
/// version, its game-data format, and whether it negotiated compact frames
/// (#2049). Compact implies v3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecipientWireProfile {
    pub(crate) v3: bool,
    pub(crate) format: GameDataEncoding,
    pub(crate) compact: bool,
    /// The codecs that the recipient negotiated in `game_data_codecs`
    /// (#2057). Empty unless `compact`.
    pub(crate) codecs: GameDataCodecSet,
}

impl RecipientWireProfile {
    /// A non-compact profile.
    #[cfg(any(test, feature = "allocation-tracking"))]
    pub(crate) const fn legacy(v3: bool, format: GameDataEncoding) -> Self {
        Self {
            v3,
            format,
            compact: false,
            codecs: GameDataCodecSet::EMPTY,
        }
    }

    /// A compact profile with no codec.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) const fn compact(format: GameDataEncoding) -> Self {
        Self {
            v3: true,
            format,
            compact: true,
            codecs: GameDataCodecSet::EMPTY,
        }
    }

    /// Whether the recipient negotiated `game_data_codecs` (#2057): it then
    /// reads each member's codecs, format and room index.
    pub(crate) const fn reads_codecs(self) -> bool {
        self.compact && !self.codecs.is_empty()
    }
}

/// Delivery metadata carried beside a stamped game-data message in memory.
///
/// `room_id` participates in the latest-value key but is intentionally absent
/// from [`DeliveryGap`]: a recipient has at most one active room and already
/// knows which room its sequence stream belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataDeliveryMetadata {
    pub class: DeliveryClass,
    pub key: Option<u32>,
    pub from_player: PlayerId,
    pub room_id: RoomId,
    pub epoch: u32,
    pub seq: u64,
}

impl DataDeliveryMetadata {
    fn latest_key(self) -> Option<LatestKey> {
        if self.class != DeliveryClass::Latest {
            return None;
        }
        let key = self.key?;
        Some(LatestKey {
            from_player: self.from_player,
            room_id: self.room_id,
            key,
        })
    }

    fn gap(self, reason: DeliveryGapReason) -> DeliveryGap {
        DeliveryGap {
            from_player: self.from_player,
            epoch: self.epoch,
            from_seq: self.seq,
            to_seq: self.seq,
            reason,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LatestKey {
    from_player: PlayerId,
    room_id: RoomId,
    key: u32,
}

/// One logical server message together with its optional relay-wide wire cache.
///
/// Keeping these in one carrier guarantees a reliable queue's full/retry path
/// cannot accidentally detach a message from frames materialized for a
/// different relay.
#[derive(Debug)]
struct CoownedRelay {
    message: ServerMessage,
    relay_frame_cache: RelayFrameCache,
}

#[derive(Debug, Clone)]
enum DeliveryMessageStorage {
    Separate {
        message: Arc<ServerMessage>,
        relay_frame_cache: Option<Arc<RelayFrameCache>>,
    },
    Coowned(Arc<CoownedRelay>),
}

#[derive(Debug, Clone)]
pub struct DeliveryMessage {
    storage: DeliveryMessageStorage,
}

impl DeliveryMessage {
    pub fn new(message: Arc<ServerMessage>) -> Self {
        Self {
            storage: DeliveryMessageStorage::Separate {
                message,
                relay_frame_cache: None,
            },
        }
    }

    pub(crate) fn shared_relay(message: Arc<ServerMessage>) -> Self {
        match RelayFrameCache::for_message(message.as_ref()) {
            Some(relay_frame_cache) => Self {
                storage: DeliveryMessageStorage::Separate {
                    message,
                    relay_frame_cache: Some(Arc::new(relay_frame_cache)),
                },
            },
            None => Self::new(message),
        }
    }

    /// Co-own a newly built relay envelope and cache in one allocation.
    ///
    /// The production ingress seam still owns the newly built message when the
    /// routing snapshot is taken. Keeping both values in the same `Arc` removes
    /// the otherwise separate cache allocation while preserving one shared
    /// cache identity across every recipient and retry.
    pub(crate) fn coowned_shared_relay(message: ServerMessage) -> Self {
        match RelayFrameCache::for_message(&message) {
            Some(relay_frame_cache) => Self {
                storage: DeliveryMessageStorage::Coowned(Arc::new(CoownedRelay {
                    message,
                    relay_frame_cache,
                })),
            },
            None => Self::new(Arc::new(message)),
        }
    }

    pub(crate) fn from_parts(
        message: Arc<ServerMessage>,
        relay_frame_cache: Option<Arc<RelayFrameCache>>,
    ) -> Self {
        match relay_frame_cache {
            Some(relay_frame_cache) => Self {
                storage: DeliveryMessageStorage::Separate {
                    message,
                    relay_frame_cache: Some(relay_frame_cache),
                },
            },
            None => Self::new(message),
        }
    }

    pub fn message(&self) -> &ServerMessage {
        match &self.storage {
            DeliveryMessageStorage::Separate { message, .. } => message.as_ref(),
            DeliveryMessageStorage::Coowned(relay) => &relay.message,
        }
    }

    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn shares_message_arc_with(&self, expected: &Arc<ServerMessage>) -> bool {
        match &self.storage {
            DeliveryMessageStorage::Separate { message, .. } => Arc::ptr_eq(message, expected),
            DeliveryMessageStorage::Coowned(_) => false,
        }
    }

    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn shares_relay_carrier_with(&self, expected: &Self) -> bool {
        match (&self.storage, &expected.storage) {
            (DeliveryMessageStorage::Coowned(left), DeliveryMessageStorage::Coowned(right)) => {
                Arc::ptr_eq(left, right)
            }
            (
                DeliveryMessageStorage::Separate {
                    message: left_message,
                    relay_frame_cache: left_cache,
                },
                DeliveryMessageStorage::Separate {
                    message: right_message,
                    relay_frame_cache: right_cache,
                },
            ) => {
                Arc::ptr_eq(left_message, right_message)
                    && matches!(
                        (left_cache, right_cache),
                        (Some(left), Some(right)) if Arc::ptr_eq(left, right)
                    )
            }
            _ => false,
        }
    }

    pub(crate) fn relay_frame_cache(&self) -> Option<&RelayFrameCache> {
        match &self.storage {
            DeliveryMessageStorage::Separate {
                relay_frame_cache, ..
            } => relay_frame_cache.as_deref(),
            DeliveryMessageStorage::Coowned(relay) => Some(&relay.relay_frame_cache),
        }
    }

    pub(crate) fn into_parts(self) -> (Arc<ServerMessage>, Option<Arc<RelayFrameCache>>) {
        match self.storage {
            DeliveryMessageStorage::Separate {
                message,
                relay_frame_cache,
            } => (message, relay_frame_cache),
            DeliveryMessageStorage::Coowned(relay) => {
                // Co-owned carriers are created only for classified game-data
                // queues, whose retry and writer paths preserve this carrier.
                // Keep the compatibility conversion semantically safe if a
                // future caller routes one through a legacy/control path.
                (Arc::new(relay.message.clone()), None)
            }
        }
    }
}

/// One game-data item submitted to the outbound queue.
#[derive(Debug)]
pub struct OutboundData {
    pub delivery: DeliveryMessage,
    /// Stamped metadata is present for normal routed game data. A reliable
    /// unstamped item remains supported for disconnect races and test doubles;
    /// lossy classes require metadata so a gap can be reported exactly.
    pub metadata: Option<DataDeliveryMetadata>,
}

impl OutboundData {
    /// The same delivery on the reliable lane: no lossy class, no key. Used
    /// for a recipient whose frame cannot carry the class (#2049), so a later
    /// `latest` value can never supersede it.
    fn into_reliable(self) -> Self {
        Self {
            delivery: self.delivery,
            metadata: self.metadata.map(|metadata| DataDeliveryMetadata {
                class: DeliveryClass::Reliable,
                key: None,
                ..metadata
            }),
        }
    }

    /// Put back metadata that [`Self::into_reliable`] replaced, so an item that
    /// a failed enqueue returns is the item the caller passed.
    fn with_metadata(self, metadata: Option<DataDeliveryMetadata>) -> Self {
        Self {
            delivery: self.delivery,
            metadata,
        }
    }

    #[cfg(any(test, feature = "allocation-tracking"))]
    pub fn new(message: Arc<ServerMessage>, metadata: DataDeliveryMetadata) -> Self {
        Self {
            delivery: DeliveryMessage::new(message),
            metadata: Some(metadata),
        }
    }

    #[cfg(any(test, feature = "allocation-tracking"))]
    pub fn reliable_unstamped(message: Arc<ServerMessage>) -> Self {
        Self {
            delivery: DeliveryMessage::new(message),
            metadata: None,
        }
    }

    pub(crate) fn from_delivery(
        delivery: DeliveryMessage,
        metadata: Option<DataDeliveryMetadata>,
    ) -> Self {
        Self { delivery, metadata }
    }

    fn room_id(&self) -> Option<RoomId> {
        match self.delivery.message() {
            ServerMessage::AddressedGameDataBinary { room_id, .. } => Some(*room_id),
            _ => self.metadata.map(|metadata| metadata.room_id),
        }
    }

    fn class(&self) -> DeliveryClass {
        self.metadata
            .map_or(DeliveryClass::Reliable, |metadata| metadata.class)
    }

    fn metadata_matches_message(&self) -> bool {
        let message = self.delivery.message();
        let Some(metadata) = self.metadata else {
            if let Some(text) = message.text_game_data() {
                return text.class.unwrap_or_default() == DeliveryClass::Reliable
                    && text.key.is_none()
                    && valid_class_key(text.class, text.key)
                    && text.seq.is_none()
                    && text.epoch.is_none();
            }
            return match message {
                ServerMessage::GameDataBinary {
                    seq,
                    epoch,
                    class,
                    key,
                    ..
                } => {
                    seq.is_none()
                        && epoch.is_none()
                        && class.unwrap_or_default() == DeliveryClass::Reliable
                        && key.is_none()
                }
                ServerMessage::AddressedGameDataBinary { receipt, epoch, .. } => {
                    *receipt != 0 && *epoch != 0
                }
                _ => false,
            };
        };
        if !valid_class_key(Some(metadata.class), metadata.key) {
            return false;
        }
        if let Some(text) = message.text_game_data() {
            return text.from_player == metadata.from_player
                && text.seq == Some(metadata.seq)
                && text.epoch == Some(metadata.epoch)
                && text.class.unwrap_or_default() == metadata.class
                && text.key == metadata.key
                && valid_class_key(text.class, text.key);
        }
        match message {
            ServerMessage::GameDataBinary {
                from_player,
                seq,
                epoch,
                class,
                key,
                ..
            } => {
                *from_player == metadata.from_player
                    && *seq == Some(metadata.seq)
                    && *epoch == Some(metadata.epoch)
                    && class.unwrap_or_default() == metadata.class
                    && *key == metadata.key
                    && valid_class_key(*class, *key)
            }
            _ => false,
        }
    }
}

/// Queue payload. Delivery reports are represented directly until the socket
/// writer materializes the corresponding `ServerMessage` frame.
///
/// A report is boxed: it is 120 bytes and rare, and inline it would make every
/// queued row 208 bytes instead of 112. Each lane and the writer's staging
/// queue keep at least four rows of capacity once they have held data, for
/// the connection's life (#2019).
#[derive(Debug, Clone)]
pub enum OutboundPayload {
    Message(Arc<ServerMessage>),
    Data(DeliveryMessage),
    DeliveryReport(Box<DeliveryReportPayload>),
}

/// One dequeued outbound item with its original enqueue timestamp.
#[derive(Debug, Clone)]
pub struct QueuedOutbound {
    pub payload: OutboundPayload,
    delivery_class: Option<DeliveryClass>,
    pub metadata: Option<DataDeliveryMetadata>,
    pub enqueued_at: Instant,
    generation: u64,
    transition_barrier: bool,
}

impl QueuedOutbound {
    /// The queue generation that this item was enqueued in.
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_control(&self) -> bool {
        self.delivery_class.is_none()
    }

    pub fn class(&self) -> Option<DeliveryClass> {
        self.delivery_class
    }

    /// Whether this item can join a coalesced write for a recipient that reads
    /// `recipient_format`.
    ///
    /// Only `GameData` and `GameDataBinary` already in the recipient's format
    /// qualify. Each normally projects to one frame. These are not
    /// protocol-v3-only, so the answer is the same for v2 and v3 recipients.
    /// A writer must still handle every projection outcome: if the direct
    /// binary encode fails, the JSON fallback can end as undeliverable.
    ///
    /// Everything else is written alone. A delivery report is stamped against
    /// the wire frontier at write time, binary data in another format needs a
    /// fallback that often ends in a report, and control is rare and can be
    /// protocol-v3-only.
    pub(crate) fn is_coalescible(&self, recipient_format: GameDataEncoding) -> bool {
        let message = match &self.payload {
            OutboundPayload::Message(message) => message.as_ref(),
            OutboundPayload::Data(delivery) => delivery.message(),
            OutboundPayload::DeliveryReport(_) => return false,
        };
        if message.text_game_data().is_some() {
            return true;
        }
        match message {
            ServerMessage::GameDataBinary { encoding, .. } => *encoding == recipient_format,
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_control(message: Arc<ServerMessage>) -> Self {
        Self {
            payload: OutboundPayload::Message(message),
            delivery_class: None,
            metadata: None,
            enqueued_at: Instant::now(),
            generation: 0,
            transition_barrier: false,
        }
    }
}

#[cfg(test)]
impl From<Arc<ServerMessage>> for QueuedOutbound {
    fn from(message: Arc<ServerMessage>) -> Self {
        Self::test_control(message)
    }
}

/// Successful queue operation and any older/current data loss it accounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnqueueOutcome {
    /// Whether the submitted item itself remains queued.
    pub enqueued: bool,
    /// Number of data items omitted by this operation. Every loss has an exact
    /// report queued before any successor data can be dequeued.
    pub losses: u64,
}

impl EnqueueOutcome {
    const ENQUEUED: Self = Self {
        enqueued: true,
        losses: 0,
    };
    const CANCELED: Self = Self {
        enqueued: false,
        losses: 0,
    };
}

/// Non-blocking enqueue failure, preserving ownership of the submitted item.
#[derive(Debug)]
pub enum TryEnqueueError<T> {
    Full(T, CapacityReleaseWitness),
    Closed(T),
    /// A lossy operation could not reserve causal report capacity. The caller
    /// must close the connection loudly instead of continuing its data stream.
    AccountabilityUnavailable(T),
    /// A lossy class was missing the stamp/key needed for exact accountability.
    InvalidMetadata(T),
}

impl<T> TryEnqueueError<T> {
    fn map_item<U>(self, f: impl FnOnce(T) -> U) -> TryEnqueueError<U> {
        match self {
            Self::Full(item, witness) => TryEnqueueError::Full(f(item), witness),
            Self::Closed(item) => TryEnqueueError::Closed(f(item)),
            Self::AccountabilityUnavailable(item) => {
                TryEnqueueError::AccountabilityUnavailable(f(item))
            }
            Self::InvalidMetadata(item) => TryEnqueueError::InvalidMetadata(f(item)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Legacy,
    Control,
    Data,
}

impl Lane {
    const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataLane {
    Legacy,
    Classified,
}

/// Where the unbatched receiver takes its next item from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextSource {
    /// The pre-negotiation FIFO prefix. It always drains first.
    Legacy,
    /// Priority control in the current generation.
    Control,
    /// Data in the current generation.
    Data,
    /// The transition barrier that opens the next generation.
    Barrier,
}

fn decrement_counter(counter: &mut usize, counter_name: &'static str) {
    if let Some(next) = counter.checked_sub(1) {
        *counter = next;
    } else {
        tracing::error!(
            counter = counter_name,
            "Outbound queue counter underflow avoided"
        );
    }
}

/// Per-connection delivery counters and the flushed wire frontier.
///
/// The two copies are equal to the all-zero default on a connection that has
/// not relayed game data, so they allocate only on first delivery (#636).
#[derive(Debug, Default)]
struct DeliveryCounters {
    current: DeliveryCountersByClass,
    /// The counter frontier successfully written and flushed to the socket.
    ///
    /// A queued report is stamped against this frontier immediately before its
    /// socket write and advances it only after that write succeeds. A cancelled
    /// or failed write therefore cannot influence any later report.
    wire: DeliveryCountersByClass,
}

#[derive(Debug)]
struct QueueState {
    legacy: VecDeque<QueuedOutbound>,
    control: VecDeque<QueuedOutbound>,
    data: VecDeque<QueuedOutbound>,
    barriers: VecDeque<QueuedOutbound>,
    oldest_reliable_legacy: Option<Instant>,
    oldest_reliable_data: Option<Instant>,
    #[cfg(test)]
    reliable_scan_visits: std::cell::Cell<usize>,
    reserved_legacy: usize,
    reserved_control: usize,
    reserved_data: usize,
    receiver_open: bool,
    accountability_failed: bool,
    sender_count: usize,
    /// Deterministic evidence for the allocation benchmark's per-recipient
    /// handle-ownership boundary; excluded from normal builds.
    #[cfg(feature = "allocation-tracking")]
    sender_clone_operations: usize,
    permit_count: usize,
    /// Delivery counters and wire frontier, allocated on first delivery.
    delivery_counters: Option<Box<DeliveryCounters>>,
    /// Unsupported-format omissions waiting for their report, allocated only
    /// after the first omission.
    pending_unsupported: Option<Box<PendingUnsupported>>,
    enqueue_generation: u64,
    receive_generation: u64,
    active_room: Option<RoomId>,
    data_capacity: usize,
    control_capacity: usize,
    /// When each lane most recently became non-full and then stayed non-full.
    /// A refill to capacity clears the timestamp; later pops while capacity is
    /// already available preserve the original transition instant. Allocated
    /// only after a lane first fills.
    capacity_available_since: Option<Box<[Option<Instant>; 3]>>,
}

/// Exact omissions discovered by the socket writer that have not reached the
/// wire yet, coalesced under the same merge rule the queue applies to its own
/// gap reports ([`try_append_gap`]).
///
/// `QueueState::wire_counters` deliberately does **not** advance while these are
/// pending: a recipient must never see an `unsupported_format` counter move
/// without the exact ranges that explain it, so the increments and their gaps
/// always reach the socket in the same frame. The per-class counts are carried
/// alongside the ranges because [`DeliveryGap`] does not name a delivery class,
/// and the flushed report must advance exactly the counters its ranges explain.
///
/// Ranges are bucketed by delivery class for that reason: `UnsupportedFormat`
/// is the one gap reason every class shares, so a single list could merge two
/// adjacent omissions of different classes into one range and lose the
/// attribution the counters need. Merging within a bucket keeps the per-class
/// totals derivable from the ranges themselves.
#[derive(Debug, Default)]
struct PendingUnsupported {
    reliable: Vec<DeliveryGap>,
    latest: Vec<DeliveryGap>,
    volatile: Vec<DeliveryGap>,
    /// When the oldest unsent range was recorded, so an idle writer still tells
    /// the recipient about it within a bounded time instead of holding it until
    /// the next omission or the connection's close.
    since: Option<Instant>,
}

impl PendingUnsupported {
    fn bucket(&mut self, class: DeliveryClass) -> &mut Vec<DeliveryGap> {
        match class {
            DeliveryClass::Reliable => &mut self.reliable,
            DeliveryClass::Latest => &mut self.latest,
            DeliveryClass::Volatile => &mut self.volatile,
        }
    }

    fn len(&self) -> usize {
        self.reliable
            .len()
            .saturating_add(self.latest.len())
            .saturating_add(self.volatile.len())
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Merge one omission into the pending report. `false` means the report
    /// cannot absorb it and must be flushed first.
    fn append(&mut self, gap: &DeliveryGap, class: DeliveryClass) -> bool {
        // One report carries at most `DELIVERY_REPORT_MAX_GAPS` ranges however
        // they are distributed across classes, so the bound is checked against
        // the combined length before a bucket is allowed to grow.
        let would_grow = self
            .bucket(class)
            .last()
            .is_none_or(|previous| !gaps_merge(previous, gap));
        if would_grow && self.len() >= DELIVERY_REPORT_MAX_GAPS {
            return false;
        }
        if self.is_empty() {
            self.since = Some(Instant::now());
        }
        append_gap(self.bucket(class), gap)
    }

    /// When this report must reach the recipient even if nothing else is
    /// written.
    fn flush_deadline(&self) -> Option<Instant> {
        self.since
            .and_then(|since| since.checked_add(PENDING_UNSUPPORTED_FLUSH_INTERVAL))
    }

    /// Build the report these ranges would produce, **without** consuming them.
    ///
    /// The ranges stay pending until [`Self::commit`] is called with the same
    /// report. Cancellation preserves the accounting as evidence, but the
    /// report-write guard prevents retrying a copy the sink may still hold.
    /// `wire` is likewise only advanced at commit.
    fn peek(&self, wire: DeliveryCountersByClass) -> Option<DeliveryReportPayload> {
        if self.is_empty() {
            return None;
        }
        let mut per_class = wire;
        let mut gaps = Vec::with_capacity(self.len().min(DELIVERY_REPORT_MAX_GAPS));
        for (bucket, counter) in [
            (&self.reliable, &mut per_class.reliable.unsupported_format),
            (&self.latest, &mut per_class.latest.unsupported_format),
            (&self.volatile, &mut per_class.volatile.unsupported_format),
        ] {
            for gap in bucket {
                // `append` already bounds the buffer, so this is belt-and-braces:
                // it keeps "one report carries at most the canonical maximum"
                // true by construction, and any remainder stays pending.
                if gaps.len() >= DELIVERY_REPORT_MAX_GAPS {
                    break;
                }
                *counter = counter
                    .saturating_add(gap.to_seq.saturating_sub(gap.from_seq).saturating_add(1));
                gaps.push(gap.clone());
            }
        }
        Some(DeliveryReportPayload { per_class, gaps })
    }

    /// Drop exactly the ranges a written report carried, in the order
    /// [`Self::peek`] emitted them.
    ///
    /// INVARIANT (load-bearing): this drains *positionally* — the first
    /// `report.gaps.len()` pending ranges, not a match of their contents. That
    /// is only correct because every [`Self::append`] and every
    /// peek/commit pair executes on the single per-recipient socket-writer
    /// task, so no range can be appended between a report being built and its
    /// write resolving. A second flusher (or a direct append from a relay
    /// task) would silently retire merged/extended ranges the wire report
    /// never advertised — an accounting loss. Keep appends writer-task-local.
    fn commit(&mut self, report: &DeliveryReportPayload) {
        let mut remaining = report.gaps.len();
        for bucket in [&mut self.reliable, &mut self.latest, &mut self.volatile] {
            let taken = remaining.min(bucket.len());
            bucket.drain(..taken);
            remaining = remaining.saturating_sub(taken);
            if remaining == 0 {
                break;
            }
        }
        if self.is_empty() {
            self.since = None;
        }
    }
}

impl QueueState {
    /// Resident item count and oldest enqueue instant in ONE pass. The
    /// control lane is not timestamp-FIFO because fresh control is inserted
    /// ahead of a trailing causal delivery report, so inspect every resident
    /// item rather than only each lane's front. The receiver reads the age
    /// for the slow-consumer sojourn decision (a parked report's age stays
    /// observability only there) and the sender half reads both for the
    /// scrape-time queue gauges; both are reads, never mutations.
    fn depth_and_oldest(&self) -> (usize, Option<Instant>) {
        let mut depth: usize = 0;
        let mut oldest = None;
        for queued in self
            .legacy
            .iter()
            .chain(self.control.iter())
            .chain(self.data.iter())
            .chain(self.barriers.iter())
        {
            depth = depth.saturating_add(1);
            oldest = Some(match oldest {
                Some(existing) if existing < queued.enqueued_at => existing,
                _ => queued.enqueued_at,
            });
        }
        (depth, oldest)
    }

    /// Initialize queue lanes, delivery counters and reliable deadline caches.
    fn new(data_capacity: usize, control_capacity: usize) -> Self {
        Self {
            legacy: VecDeque::new(),
            control: VecDeque::new(),
            data: VecDeque::new(),
            barriers: VecDeque::new(),
            oldest_reliable_legacy: None,
            oldest_reliable_data: None,
            #[cfg(test)]
            reliable_scan_visits: std::cell::Cell::new(0),
            reserved_legacy: 0,
            reserved_control: 0,
            reserved_data: 0,
            receiver_open: true,
            accountability_failed: false,
            sender_count: 1,
            #[cfg(feature = "allocation-tracking")]
            sender_clone_operations: 0,
            permit_count: 0,
            delivery_counters: None,
            pending_unsupported: None,
            enqueue_generation: 0,
            receive_generation: 0,
            active_room: None,
            data_capacity,
            control_capacity,
            capacity_available_since: None,
        }
    }

    fn delivery_counters(&self) -> DeliveryCountersByClass {
        self.delivery_counters
            .as_ref()
            .map_or(DeliveryCountersByClass::default(), |counters| {
                counters.current
            })
    }

    fn wire_counters(&self) -> DeliveryCountersByClass {
        self.delivery_counters
            .as_ref()
            .map_or(DeliveryCountersByClass::default(), |counters| counters.wire)
    }

    fn delivery_counters_mut(&mut self) -> &mut DeliveryCounters {
        self.delivery_counters
            .get_or_insert_with(|| Box::new(DeliveryCounters::default()))
    }

    fn current_counters_mut(&mut self) -> &mut DeliveryCountersByClass {
        &mut self.delivery_counters_mut().current
    }

    fn set_wire_counters(&mut self, counters: DeliveryCountersByClass) {
        if self.delivery_counters.is_none() && counters == DeliveryCountersByClass::default() {
            return;
        }
        self.delivery_counters_mut().wire = counters;
    }

    fn pending_unsupported_mut(&mut self) -> &mut PendingUnsupported {
        self.pending_unsupported
            .get_or_insert_with(|| Box::new(PendingUnsupported::default()))
    }

    /// Refresh the selected lane after a reliable row leaves the resident queue.
    fn refresh_after_pop(&mut self, lane: Lane, class: Option<DeliveryClass>) {
        if class == Some(DeliveryClass::Reliable) {
            match lane {
                Lane::Legacy => {
                    self.oldest_reliable_legacy = oldest_reliable_in_lane(self, self.legacy.iter());
                }
                Lane::Data => {
                    self.oldest_reliable_data = oldest_reliable_in_lane(self, self.data.iter());
                }
                Lane::Control => {}
            }
        }
        self.refresh_capacity_availability(lane);
    }

    /// Mark the queue terminal if the legacy lane has a `Some(Latest)` front.
    ///
    /// The legacy lane has no `Latest` coalescing. Its rows come only from
    /// class-less control pushes, pre-v3 data forced to `Reliable`
    /// (`try_enqueue_legacy_data`), and class-less transition barriers, so
    /// such a front means a producer broke the lane's wire-ordering contract
    /// (#444). Fail closed instead of guessing FIFO semantics for it.
    fn fail_on_legacy_latest_front(&mut self) -> bool {
        let corrupt = self
            .legacy
            .front()
            .is_some_and(|front| front.class() == Some(DeliveryClass::Latest));
        if corrupt {
            self.accountability_failed = true;
        }
        corrupt
    }

    /// Choose the lane of the next unbatched item. The legacy prefix drains
    /// first. Then control in the current generation is strict priority over
    /// data in that generation. The next generation's barrier releases last.
    fn next_source(&self) -> Option<NextSource> {
        let current = |item: &QueuedOutbound| item.generation == self.receive_generation;
        if !self.legacy.is_empty() {
            Some(NextSource::Legacy)
        } else if self.control.front().is_some_and(current) {
            Some(NextSource::Control)
        } else if self.data.front().is_some_and(current) {
            Some(NextSource::Data)
        } else if self
            .barriers
            .front()
            .is_some_and(|item| item.generation == self.receive_generation.saturating_add(1))
        {
            Some(NextSource::Barrier)
        } else {
            None
        }
    }

    fn front_of(&self, source: NextSource) -> Option<&QueuedOutbound> {
        match source {
            NextSource::Legacy => self.legacy.front(),
            NextSource::Control => self.control.front(),
            NextSource::Data => self.data.front(),
            NextSource::Barrier => self.barriers.front(),
        }
    }

    /// Pop the front of `source`, enter the generation it opens, and refresh
    /// the lane it released.
    fn pop_from(&mut self, source: NextSource) -> Option<QueuedOutbound> {
        let (item, lane) = match source {
            NextSource::Legacy => (self.legacy.pop_front()?, Lane::Legacy),
            NextSource::Control => (self.control.pop_front()?, Lane::Control),
            NextSource::Data => (self.data.pop_front()?, Lane::Data),
            NextSource::Barrier => (self.barriers.pop_front()?, Lane::Control),
        };
        let opens_generation = match source {
            NextSource::Legacy => item.transition_barrier,
            NextSource::Barrier => true,
            NextSource::Control | NextSource::Data => false,
        };
        if opens_generation {
            self.receive_generation = item.generation;
        }
        self.refresh_after_pop(lane, item.class());
        Some(item)
    }

    fn refresh_capacity_availability(&mut self, lane: Lane) {
        if lane == Lane::Control {
            self.release_drained_control_lanes();
        }
        let capacity = match lane {
            Lane::Legacy | Lane::Data => self.data_capacity,
            Lane::Control => self.control_capacity,
        };
        let available = self.lane_len_with_reservations(lane) < capacity;
        if !available {
            let available_since = self
                .capacity_available_since
                .get_or_insert_with(|| Box::new([Some(Instant::now()); 3]));
            if let Some(entry) = available_since.get_mut(lane.index()) {
                *entry = None;
            } else {
                tracing::error!(?lane, "outbound queue lane is missing capacity state");
            }
            return;
        }
        let Some(available_since) = self.capacity_available_since.as_deref_mut() else {
            return;
        };
        let Some(entry) = available_since.get_mut(lane.index()) else {
            tracing::error!(?lane, "outbound queue lane is missing capacity state");
            return;
        };
        if entry.is_none() {
            *entry = Some(Instant::now());
        }
    }

    /// Control replies and generation barriers are rare, so a lane of them
    /// that has drained gives its capacity back: four 208-byte rows each,
    /// which a connection would otherwise hold for its whole life. The data
    /// and legacy lanes keep theirs, as they refill with each delivery
    /// (#2019).
    fn release_drained_control_lanes(&mut self) {
        for lane in [&mut self.control, &mut self.barriers] {
            if lane.is_empty() && lane.capacity() > 0 {
                *lane = VecDeque::new();
            }
        }
    }

    fn len(&self) -> usize {
        self.legacy
            .len()
            .saturating_add(self.control.len())
            .saturating_add(self.data.len())
            .saturating_add(self.barriers.len())
    }

    fn accepting(&self) -> bool {
        self.receiver_open && !self.accountability_failed
    }

    fn producers_open(&self) -> bool {
        self.sender_count > 0 || self.permit_count > 0
    }

    fn lane_len_with_reservations(&self, lane: Lane) -> usize {
        match lane {
            Lane::Legacy => self.legacy.len().saturating_add(self.reserved_legacy),
            Lane::Control => self
                .control
                .len()
                .saturating_add(self.barriers.len())
                .saturating_add(self.reserved_control),
            Lane::Data => self.data.len().saturating_add(self.reserved_data),
        }
    }

    fn reserve(&mut self, lane: Lane) {
        match lane {
            Lane::Legacy => self.reserved_legacy = self.reserved_legacy.saturating_add(1),
            Lane::Control => self.reserved_control = self.reserved_control.saturating_add(1),
            Lane::Data => self.reserved_data = self.reserved_data.saturating_add(1),
        }
        self.refresh_capacity_availability(lane);
    }

    fn release_reservation(&mut self, lane: Lane) {
        let reserved = match lane {
            Lane::Legacy => &mut self.reserved_legacy,
            Lane::Control => &mut self.reserved_control,
            Lane::Data => &mut self.reserved_data,
        };
        decrement_counter(reserved, "lane_reservation");
        self.refresh_capacity_availability(lane);
    }
}

/// How many queue generations keep a member index (#2057). The writer drains
/// at most the current generation and the next one's barrier, so four leave
/// room for quick membership changes.
const MEMBER_INDEX_GENERATIONS: usize = 4;

/// The member indexes of a connection's recent queue generations (#2057),
/// ordered by generation. The writer can still drain an older generation's
/// items after a newer generation records its index, and a rolled-back
/// assignment returns to an older generation, so each generation keeps its
/// own index.
///
/// The common single-generation case stays inline. A Vec grows only when a
/// reconnect or room switch records a second generation (#636).
#[derive(Debug, Default)]
enum MemberIndexes {
    #[default]
    Empty,
    One {
        generation: u64,
        index: u32,
    },
    Many(Vec<(u64, u32)>),
}

impl MemberIndexes {
    fn record(&mut self, generation: u64, index: u32) {
        match self {
            Self::Empty => {
                *self = Self::One { generation, index };
            }
            Self::One {
                generation: recorded,
                index: recorded_index,
            } => {
                // A record for this or an older generation forgets the newer
                // one: it was rolled back.
                if *recorded < generation {
                    let previous = (*recorded, *recorded_index);
                    *self = Self::Many(vec![previous, (generation, index)]);
                } else {
                    *self = Self::One { generation, index };
                }
            }
            Self::Many(entries) => {
                // A record for this or an older generation forgets the newer
                // ones: they were rolled back.
                entries.retain(|(recorded, _)| *recorded < generation);
                entries.push((generation, index));
                let excess = entries.len().saturating_sub(MEMBER_INDEX_GENERATIONS);
                if excess > 0 {
                    entries.drain(..excess);
                }
                if entries.len() <= 1 {
                    let entry = entries.pop();
                    *self = match entry {
                        Some((recorded, recorded_index)) => Self::One {
                            generation: recorded,
                            index: recorded_index,
                        },
                        None => Self::Empty,
                    };
                }
            }
        }
    }

    fn get(&self, generation: u64) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::One {
                generation: recorded,
                index,
            } => (*recorded == generation).then_some(*index),
            Self::Many(entries) => entries
                .iter()
                .find(|(recorded, _)| *recorded == generation)
                .map(|(_, index)| *index),
        }
    }
}

#[derive(Debug)]
struct SharedQueue {
    #[cfg(test)]
    sample_started: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    state: Mutex<QueueState>,
    /// The receiver's waker (issue #2018). The queue has one receiver, and
    /// it registers before its second pop try, so a wake never needs a
    /// stored permit. Unlike `Notify`, a wake and a registration take no
    /// waiter-list lock, and a delivery to an idle writer does both.
    item_waker: futures_util::task::AtomicWaker,
    reliable_added: Notify,
    /// Set while the sojourn watcher waits for the next reliable admission
    /// (issue #2018). A producer wakes `reliable_added` only then. While the
    /// watcher waits for a deadline timer, no admission can move its deadline
    /// earlier, so the producer skips the wake (and the `Notify` lock).
    sojourn_awaits_admission: std::sync::atomic::AtomicBool,
    capacity_available: Notify,
    /// Producers between registering on `capacity_available` and dropping
    /// that registration (issue #2018). [`SharedQueue::notify_capacity`]
    /// skips `notify_waiters`, which always takes the `Notify` lock, while
    /// this is zero. Every pop frees capacity, so without this count every
    /// delivery would take that lock.
    capacity_waiters: std::sync::atomic::AtomicUsize,
    /// Test-only count of `reliable_added` notifications (#1941).
    #[cfg(test)]
    reliable_added_notifications: std::sync::atomic::AtomicU64,
    /// Test-only count of notifications that woke `reliable_added` (#2018).
    #[cfg(test)]
    reliable_added_wakes: std::sync::atomic::AtomicU64,
    /// Test-only count of `capacity_available` notifications (#2018).
    #[cfg(test)]
    capacity_notifications: std::sync::atomic::AtomicU64,
    /// Test-only count of receive waiters registered on `item_waker`
    /// (#1941).
    #[cfg(test)]
    item_waiter_registrations: std::sync::atomic::AtomicU64,
    /// Test-only sender that a receive drops after its first try finds the
    /// queue empty and before it registers a waiter (#1941).
    #[cfg(test)]
    drop_before_item_waiter: Mutex<Option<OutboundSender>>,
    protocol_version: AtomicU16,
    game_data_format: AtomicU8,
    /// Whether the connection negotiated `compact_game_data` (#2049).
    compact_game_data: AtomicBool,
    /// The codecs that the connection negotiated (#2057), as
    /// [`GameDataCodecSet`] bits.
    game_data_codecs: AtomicU8,
    /// The member index of each recent room or spectator incarnation, with
    /// the queue generation that it belongs to (#2057). The writer applies
    /// the codec stream barrier with the index of the item's own generation;
    /// an item of a generation without an index gets no stateful codec frame.
    member_indexes: Mutex<MemberIndexes>,
    /// Set once a queued payload was abandoned while a socket write owned it.
    /// See [`OutboundReceiver::record_abandoned_in_flight_write`].
    abandoned_in_flight_write: AtomicBool,
    /// A report may be retained by the sink without a confirmed ledger commit.
    ambiguous_report_write: AtomicBool,
    /// Unsupported-format advisory throttle, allocated on first use.
    unsupported_notices: Mutex<Option<Box<UnsupportedNoticeLimiter>>>,
    metrics: Option<Arc<crate::metrics::ServerMetrics>>,
}

const UNSUPPORTED_NOTICE_INTERVAL: Duration = Duration::from_secs(1);
/// How long the writer may keep coalescing undeliverable omissions before the
/// recipient is told, when nothing else is being written to it.
///
/// Matched to [`UNSUPPORTED_NOTICE_INTERVAL`] so the exact report and its prose
/// advisory share one cadence: at most one of each per second, instead of one of
/// each per omitted message.
const PENDING_UNSUPPORTED_FLUSH_INTERVAL: Duration = UNSUPPORTED_NOTICE_INTERVAL;
const MAX_UNSUPPORTED_NOTICE_SENDERS: usize = 256;

#[derive(Debug, Default)]
struct UnsupportedNoticeLimiter {
    senders: BTreeMap<PlayerId, UnsupportedNoticeState>,
}

#[derive(Debug, Clone, Copy)]
struct UnsupportedNoticeState {
    last_emitted: Instant,
    suppressed: u64,
}

impl UnsupportedNoticeLimiter {
    fn observe(&mut self, sender: PlayerId, now: Instant) -> Option<u64> {
        if let Some(state) = self.senders.get_mut(&sender) {
            if now.duration_since(state.last_emitted) < UNSUPPORTED_NOTICE_INTERVAL {
                state.suppressed = state.suppressed.saturating_add(1);
                return None;
            }
            let suppressed = std::mem::take(&mut state.suppressed);
            state.last_emitted = now;
            return Some(suppressed);
        }

        if self.senders.len() >= MAX_UNSUPPORTED_NOTICE_SENDERS {
            let oldest = self
                .senders
                .iter()
                .min_by_key(|(_, state)| state.last_emitted)
                .map(|(sender, _)| *sender);
            if let Some(oldest) = oldest {
                self.senders.remove(&oldest);
            }
        }
        self.senders.insert(
            sender,
            UnsupportedNoticeState {
                last_emitted: now,
                suppressed: 0,
            },
        );
        Some(0)
    }
}

/// One producer counted in [`SharedQueue::capacity_waiters`] (issue #2018).
struct CapacityWaiter<'a>(&'a SharedQueue);

impl Drop for CapacityWaiter<'_> {
    fn drop(&mut self) {
        self.0.capacity_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SharedQueue {
    /// Wake the reliable sojourn watcher after the first resident reliable
    /// row was queued (#1941). A reliable row is stamped under the queue lock
    /// with `Instant::now()`, so a row behind a resident reliable row cannot
    /// move the oldest reliable age, and the watcher needs no wakeup for it.
    /// When older rows leave, the watcher's timer fires at the old deadline
    /// and it reads the new oldest age then. A later reliable push no longer
    /// repairs a missed wakeup, so every path that adds a reliable row to a
    /// queue with none must call this.
    /// Drop the parked test sender, if any (#1941).
    #[cfg(test)]
    fn before_item_waiter(&self) {
        drop(
            self.drop_before_item_waiter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take(),
        );
    }

    /// Call after the admission's queue lock is released. The watcher sets
    /// `sojourn_awaits_admission` before it takes the queue lock to find no
    /// resident reliable row; this admission took the same lock after it, so
    /// this load sees the flag, and the watcher's registered waiter wakes.
    fn notify_reliable_added(&self) {
        #[cfg(test)]
        self.reliable_added_notifications
            .fetch_add(1, Ordering::Relaxed);
        if self.sojourn_awaits_admission.load(Ordering::SeqCst) {
            #[cfg(test)]
            self.reliable_added_wakes.fetch_add(1, Ordering::Relaxed);
            self.reliable_added.notify_waiters();
        }
    }

    /// Wake the receiver if it waits for an item or a state change.
    fn wake_receiver(&self) {
        self.item_waker.wake();
    }

    /// Wake the producers that wait for capacity, if any (issue #2018).
    ///
    /// Call after the change that frees capacity is visible under the queue
    /// lock. A waiter counts itself before it registers and before it takes
    /// the queue lock to find the queue full; this caller took the same lock
    /// after it, so this load sees the count.
    fn notify_capacity(&self) {
        if self.capacity_waiters.load(Ordering::SeqCst) > 0 {
            #[cfg(test)]
            self.capacity_notifications.fetch_add(1, Ordering::Relaxed);
            self.capacity_available.notify_waiters();
        }
    }

    /// Count a producer that waits for capacity until the guard drops.
    fn capacity_waiter(&self) -> CapacityWaiter<'_> {
        self.capacity_waiters.fetch_add(1, Ordering::SeqCst);
        CapacityWaiter(self)
    }

    fn state(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Read resident queue statistics under one state lock.
    fn depth_and_oldest(&self) -> (usize, Option<Instant>) {
        #[cfg(test)]
        if let Some(started) = self
            .sample_started
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = started.send(());
        }
        self.state().depth_and_oldest()
    }

    fn has_capacity(&self, state: &QueueState, lane: Lane) -> bool {
        let capacity = match lane {
            Lane::Legacy | Lane::Data => state.data_capacity,
            Lane::Control => state.control_capacity,
        };
        state.lane_len_with_reservations(lane) < capacity
    }

    fn v3(&self) -> bool {
        self.protocol_version.load(Ordering::Acquire) >= 3
    }

    /// Whether this recipient gets a classified binary payload (#2049) as
    /// reliable: a v3 binary-map recipient in the payload's own format has
    /// no class field on its frame. Its JSON fallback and compact frames
    /// keep the class.
    fn reads_binary_class_as_reliable(&self, message: &ServerMessage) -> bool {
        let ServerMessage::GameDataBinary {
            encoding,
            class: Some(class),
            ..
        } = message
        else {
            return false;
        };
        let profile = self.wire_profile();
        *class != DeliveryClass::Reliable
            && profile.v3
            && !profile.compact
            && profile.format == *encoding
    }

    fn wire_profile(&self) -> RecipientWireProfile {
        let v3 = self.v3();
        RecipientWireProfile {
            v3,
            format: encoding_from_tag(self.game_data_format.load(Ordering::Acquire)),
            // Compact framing is a v3 capability; a lower version never uses it.
            compact: v3 && self.compact_game_data.load(Ordering::Acquire),
            codecs: GameDataCodecSet::from_bits(self.game_data_codecs.load(Ordering::Acquire)),
        }
    }

    fn record_attempted(&self, class: DeliveryClass) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_attempted(class);
        }
    }

    fn record_delivered(&self, class: DeliveryClass) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_delivered(class);
        }
    }

    fn record_delivered_count(&self, class: DeliveryClass, count: u64) {
        if let Some(metrics) = &self.metrics {
            metrics.add_delivery_class_delivered(class, count);
        }
    }

    fn record_superseded(&self) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_superseded();
        }
    }

    fn record_dropped_full(&self) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_dropped_full();
        }
    }

    fn record_dropped(&self, class: DeliveryClass) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_dropped(class);
        }
    }

    fn record_abandoned(&self, class: DeliveryClass, count: u64) {
        if let Some(metrics) = &self.metrics {
            metrics.add_delivery_class_abandoned(class, count);
        }
    }

    fn record_unsupported(&self, class: DeliveryClass) {
        if let Some(metrics) = &self.metrics {
            metrics.increment_delivery_class_unsupported_format(class);
        }
    }
}

/// Sender half of a bounded outbound queue.
#[derive(Debug)]
pub struct OutboundSender {
    shared: Arc<SharedQueue>,
}

/// Queue-local evidence retained for one full-capacity wait.
///
/// The writer records when a full lane first becomes non-full while holding
/// the queue-state lock, and clears that time if the lane fills again. This
/// witness can therefore prove capacity became and remained available strictly
/// before the logical deadline, even when the producer is not promptly polled.
#[derive(Debug, Clone)]
pub struct CapacityReleaseWitness {
    shared: Arc<SharedQueue>,
    lane: Lane,
    full_observed_at: Instant,
}

impl CapacityReleaseWitness {
    pub(crate) fn full_observed_at(&self) -> Instant {
        self.full_observed_at
    }

    fn permits_locked(
        &self,
        shared: &Arc<SharedQueue>,
        state: &QueueState,
        deadline: Instant,
    ) -> bool {
        // Release evidence is evaluated on the lane this witness froze when it
        // observed Full — not on the caller's currently computed target lane.
        // A protocol upgrade while parked (v2 → v3) legitimately changes the
        // target lane mid-wait; requiring lane identity here would discard
        // genuine pre-deadline release evidence and evict a drained, on-rate
        // recipient purely for upgrading (#416). Actual space on the current
        // target lane is still enforced separately via `has_capacity`.
        Arc::ptr_eq(&self.shared, shared)
            && state
                .capacity_available_since
                .as_deref()
                .and_then(|available_since| available_since.get(self.lane.index()))
                .copied()
                .flatten()
                .is_some_and(|available_since| {
                    available_since >= self.full_observed_at && available_since < deadline
                })
    }
}

impl Clone for OutboundSender {
    fn clone(&self) -> Self {
        let mut state = self.shared.state();
        state.sender_count = state.sender_count.saturating_add(1);
        #[cfg(feature = "allocation-tracking")]
        {
            state.sender_clone_operations = state.sender_clone_operations.saturating_add(1);
        }
        drop(state);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Scrape-only queue ownership that does not count as a producer.
pub(crate) struct OutboundQueueObserver {
    shared: Arc<SharedQueue>,
}

impl OutboundQueueObserver {
    /// Sample resident rows without owning a producer.
    pub(crate) fn depth_and_oldest(&self) -> (usize, Option<Instant>) {
        self.shared.depth_and_oldest()
    }
}

impl OutboundSender {
    /// Capture observation ownership without taking the queue state lock.
    pub(crate) fn observer(&self) -> OutboundQueueObserver {
        OutboundQueueObserver {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Return the number of sender clones for deterministic hot-path
    /// benchmarking.
    #[cfg(feature = "allocation-tracking")]
    #[doc(hidden)]
    pub fn clone_operations_for_allocation_benchmark(&self) -> usize {
        self.shared.state().sender_clone_operations
    }

    /// Resident item count and oldest enqueue instant across every lane,
    /// read in one pass under the shared state lock — the connection's
    /// sender-half view for the scrape-time queue-depth/age gauges.
    /// Observability only; never a deadline input.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn depth_and_oldest(&self) -> (usize, Option<Instant>) {
        self.shared.depth_and_oldest()
    }

    /// Park this sender until the next receive finds the queue empty on its
    /// first try; the receive drops it before it registers a waiter (#1941).
    #[cfg(all(test, signal_fish_repository_tests))]
    fn drop_before_item_waiter_for_test(self) {
        let shared = Arc::clone(&self.shared);
        *shared
            .drop_before_item_waiter
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(self);
    }

    /// Observe the next scrape before it waits for queue state.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn sample_started_for_test(&self, started: std::sync::mpsc::Sender<()>) {
        *self.shared.sample_started.lock().unwrap() = Some(started);
    }

    /// Keep queue state held while a test drives independent registry work.
    #[cfg(test)]
    #[cfg(signal_fish_repository_tests)]
    pub(crate) fn with_state_locked_for_test(&self, action: impl FnOnce()) {
        let _state = self.shared.state();
        action();
    }
}

impl Drop for OutboundSender {
    fn drop(&mut self) {
        let no_producers = {
            let mut state = self.shared.state();
            decrement_counter(&mut state.sender_count, "sender_count");
            !state.producers_open()
        };
        if no_producers {
            self.shared.wake_receiver();
        }
    }
}

/// Receiver half of a bounded outbound queue. There is exactly one socket
/// writer per connection, so this type intentionally is not cloneable.
#[derive(Debug)]
pub struct OutboundReceiver {
    shared: Arc<SharedQueue>,
    batch_remaining: usize,
    #[cfg(test)]
    batch_phase_visits: usize,
}

impl Drop for OutboundReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

/// Create one bounded outbound queue. Zero capacities are normalized to one;
/// production config validation supplies larger values before reaching here.
#[cfg(all(test, signal_fish_repository_tests))]
pub fn channel(
    data_capacity: usize,
    control_capacity: usize,
) -> (OutboundSender, OutboundReceiver) {
    channel_inner(data_capacity, control_capacity, None)
}

pub fn channel_with_metrics(
    data_capacity: usize,
    control_capacity: usize,
    metrics: Arc<crate::metrics::ServerMetrics>,
) -> (OutboundSender, OutboundReceiver) {
    channel_inner(data_capacity, control_capacity, Some(metrics))
}

fn channel_inner(
    data_capacity: usize,
    control_capacity: usize,
    metrics: Option<Arc<crate::metrics::ServerMetrics>>,
) -> (OutboundSender, OutboundReceiver) {
    let data_capacity = data_capacity.max(1);
    let control_capacity = control_capacity.max(1);
    let shared = Arc::new(SharedQueue {
        #[cfg(test)]
        sample_started: Mutex::new(None),
        state: Mutex::new(QueueState::new(data_capacity, control_capacity)),
        item_waker: futures_util::task::AtomicWaker::new(),
        reliable_added: Notify::new(),
        sojourn_awaits_admission: std::sync::atomic::AtomicBool::new(false),
        capacity_available: Notify::new(),
        capacity_waiters: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        reliable_added_notifications: std::sync::atomic::AtomicU64::new(0),
        #[cfg(test)]
        reliable_added_wakes: std::sync::atomic::AtomicU64::new(0),
        #[cfg(test)]
        capacity_notifications: std::sync::atomic::AtomicU64::new(0),
        #[cfg(test)]
        item_waiter_registrations: std::sync::atomic::AtomicU64::new(0),
        #[cfg(test)]
        drop_before_item_waiter: Mutex::new(None),
        protocol_version: AtomicU16::new(crate::config::SERVER_MIN_PROTOCOL_VERSION),
        game_data_format: AtomicU8::new(encoding_tag(GameDataEncoding::Json)),
        compact_game_data: AtomicBool::new(false),
        game_data_codecs: AtomicU8::new(0),
        member_indexes: Mutex::new(MemberIndexes::default()),
        abandoned_in_flight_write: AtomicBool::new(false),
        ambiguous_report_write: AtomicBool::new(false),
        unsupported_notices: Mutex::new(None),
        metrics,
    });
    (
        OutboundSender {
            shared: Arc::clone(&shared),
        },
        OutboundReceiver {
            shared,
            batch_remaining: 0,
            #[cfg(test)]
            batch_phase_visits: 0,
        },
    )
}

impl OutboundSender {
    fn full_witness(&self, lane: Lane) -> CapacityReleaseWitness {
        CapacityReleaseWitness {
            shared: Arc::clone(&self.shared),
            lane,
            full_observed_at: Instant::now(),
        }
    }

    pub fn delivery_classes_enabled(&self) -> bool {
        self.shared.v3()
    }

    /// The recipient's game-data wire profile, read by the relay planner.
    pub(crate) fn wire_profile(&self) -> RecipientWireProfile {
        self.shared.wire_profile()
    }

    /// Whether this recipient gets a classified binary payload as reliable
    /// (#2049). See [`SharedQueue::reads_binary_class_as_reliable`].
    pub(crate) fn reads_binary_class_as_reliable(&self, message: &ServerMessage) -> bool {
        self.shared.reads_binary_class_as_reliable(message)
    }

    pub fn record_abandoned(&self, class: DeliveryClass, count: u64) {
        let mut state = self.shared.state();
        increment_abandoned(state.current_counters_mut(), class, count);
        drop(state);
        self.shared.record_abandoned(class, count);
    }

    pub fn record_rejected_with_close(&self, class: DeliveryClass) {
        self.shared.record_attempted(class);
        self.record_abandoned(class, 1);
    }

    /// Count one classified item as attempted-then-abandoned without it ever
    /// entering the queue and without requesting a close: drop-path accounting
    /// for parked deliveries whose owning future was cancelled before
    /// resolution. Pairs both halves so the exported per-class conservation
    /// identity stays intact.
    pub(crate) fn record_cancelled_before_enqueue(&self, class: DeliveryClass) {
        self.shared.record_attempted(class);
        self.record_abandoned(class, 1);
    }

    pub fn set_protocol_version(&self, version: u16) {
        self.shared
            .protocol_version
            .store(version, Ordering::Release);
    }

    pub fn set_game_data_format(&self, format: GameDataEncoding) {
        self.shared
            .game_data_format
            .store(encoding_tag(format), Ordering::Release);
    }

    /// Select compact game-data frames for this recipient (#2049).
    pub fn set_compact_game_data(&self, enabled: bool) {
        self.shared
            .compact_game_data
            .store(enabled, Ordering::Release);
    }

    /// Record the codecs that this recipient negotiated (#2057).
    pub fn set_game_data_codecs(&self, codecs: GameDataCodecSet) {
        self.shared
            .game_data_codecs
            .store(codecs.bits(), Ordering::Release);
    }

    /// Record the member index of the incarnation that queue generation
    /// `generation` serves (#2057). Older generations keep their indexes, so
    /// their queued items still pass the barrier. A record for an older
    /// generation is a rollback: it forgets the newer generations.
    pub(crate) fn record_member_index(&self, generation: u64, index: u32) {
        self.shared
            .member_indexes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(generation, index);
    }

    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub(super) fn has_active_room_scope(&self, generation: u64, room_id: RoomId) -> bool {
        let state = self.shared.state();
        state.accepting() && scope_matches(&state, generation, Some(room_id))
    }

    #[cfg(test)]
    pub fn is_closed(&self) -> bool {
        !self.shared.state().accepting()
    }

    pub fn try_enqueue_control(
        &self,
        message: Arc<ServerMessage>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        self.try_enqueue_control_inner(message, None, None)
    }

    pub fn try_enqueue_control_scoped(
        &self,
        message: Arc<ServerMessage>,
        room_id: Option<RoomId>,
        generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        self.try_enqueue_control_inner(message, Some((generation, room_id)), None)
    }

    pub(crate) fn try_enqueue_control_scoped_released_before(
        &self,
        message: Arc<ServerMessage>,
        room_id: Option<RoomId>,
        generation: u64,
        witness: &CapacityReleaseWitness,
        deadline: Instant,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        self.try_enqueue_control_inner(
            message,
            Some((generation, room_id)),
            Some((witness, deadline)),
        )
    }

    fn try_enqueue_control_inner(
        &self,
        message: Arc<ServerMessage>,
        expected_scope: Option<(u64, Option<RoomId>)>,
        admission: Option<(&CapacityReleaseWitness, Instant)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        if is_data_message(&message) {
            return Err(TryEnqueueError::InvalidMetadata(message));
        }
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(message));
        }
        if expected_scope
            .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
        {
            return Ok(EnqueueOutcome::CANCELED);
        }
        if admission.is_some_and(|(witness, deadline)| {
            !witness.permits_locked(&self.shared, &state, deadline)
        }) || !self.shared.has_capacity(&state, lane)
        {
            return Err(TryEnqueueError::Full(message, self.full_witness(lane)));
        }
        push_message(&mut state, lane, message, None, None);
        drop(state);
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }

    pub async fn enqueue_control_scoped(
        &self,
        mut message: Arc<ServerMessage>,
        room_id: Option<RoomId>,
        generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        loop {
            let _waiter = self.shared.capacity_waiter();
            let notified = self.shared.capacity_available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_enqueue_control_scoped(message, room_id, generation) {
                Ok(outcome) => return Ok(outcome),
                Err(TryEnqueueError::Full(returned, _witness)) => message = returned,
                Err(other) => return Err(other),
            }
            notified.as_mut().await;
        }
    }

    #[cfg(test)]
    pub fn try_enqueue_data(
        &self,
        data: OutboundData,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        self.try_enqueue_data_inner(data, None, None)
    }

    pub fn try_enqueue_data_scoped(
        &self,
        data: OutboundData,
        generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let room_id = data.room_id();
        self.try_enqueue_data_inner(data, Some((generation, room_id)), None)
    }

    pub(crate) fn try_enqueue_data_scoped_released_before(
        &self,
        data: OutboundData,
        generation: u64,
        witness: &CapacityReleaseWitness,
        deadline: Instant,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let room_id = data.room_id();
        self.try_enqueue_data_inner(data, Some((generation, room_id)), Some((witness, deadline)))
    }

    fn try_enqueue_data_inner(
        &self,
        data: OutboundData,
        expected_scope: Option<(u64, Option<RoomId>)>,
        admission: Option<(&CapacityReleaseWitness, Instant)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        if !data.metadata_matches_message() {
            return Err(TryEnqueueError::InvalidMetadata(data));
        }
        if !self.shared.v3() {
            return self.try_enqueue_legacy_data(data, expected_scope, admission);
        }
        if !self
            .shared
            .reads_binary_class_as_reliable(data.delivery.message())
        {
            return match data.class() {
                DeliveryClass::Reliable => {
                    self.try_enqueue_reliable_data(data, expected_scope, admission)
                }
                DeliveryClass::Latest => self.try_enqueue_latest(data, expected_scope),
                DeliveryClass::Volatile => self.try_enqueue_volatile(data, expected_scope),
            };
        }
        // The recipient reads this classified binary payload as reliable
        // (#2049). A failed attempt hands back the item as the caller passed
        // it, so a retry passes the metadata check and is read again here.
        let metadata = data.metadata;
        self.try_enqueue_reliable_data(data.into_reliable(), expected_scope, admission)
            .map_err(|error| error.map_item(|data| data.with_metadata(metadata)))
    }

    pub async fn enqueue_data_scoped(
        &self,
        mut data: OutboundData,
        generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        loop {
            let _waiter = self.shared.capacity_waiter();
            let notified = self.shared.capacity_available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_enqueue_data_scoped(data, generation) {
                Ok(outcome) => return Ok(outcome),
                Err(TryEnqueueError::Full(returned, _witness)) => data = returned,
                Err(other) => return Err(other),
            }
            notified.as_mut().await;
        }
    }

    fn try_enqueue_legacy_data(
        &self,
        data: OutboundData,
        expected_scope: Option<(u64, Option<RoomId>)>,
        admission: Option<(&CapacityReleaseWitness, Instant)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(data));
        }
        if expected_scope
            .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
        {
            return Ok(EnqueueOutcome::CANCELED);
        }
        if admission.is_some_and(|(witness, deadline)| {
            !witness.permits_locked(&self.shared, &state, deadline)
        }) || !self.shared.has_capacity(&state, Lane::Legacy)
        {
            return Err(TryEnqueueError::Full(data, self.full_witness(Lane::Legacy)));
        }
        let first_reliable = oldest_reliable_enqueued_at(&state).is_none();
        push_data(&mut state, DataLane::Legacy, data, DeliveryClass::Reliable);
        self.shared.record_attempted(DeliveryClass::Reliable);
        drop(state);
        if first_reliable {
            self.shared.notify_reliable_added();
        }
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }

    fn try_enqueue_reliable_data(
        &self,
        data: OutboundData,
        expected_scope: Option<(u64, Option<RoomId>)>,
        admission: Option<(&CapacityReleaseWitness, Instant)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(data));
        }
        if expected_scope
            .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
        {
            return Ok(EnqueueOutcome::CANCELED);
        }
        if admission.is_some_and(|(witness, deadline)| {
            !witness.permits_locked(&self.shared, &state, deadline)
        }) || !self.shared.has_capacity(&state, Lane::Data)
        {
            return Err(TryEnqueueError::Full(data, self.full_witness(Lane::Data)));
        }
        let first_reliable = oldest_reliable_enqueued_at(&state).is_none();
        push_data(
            &mut state,
            DataLane::Classified,
            data,
            DeliveryClass::Reliable,
        );
        self.shared.record_attempted(DeliveryClass::Reliable);
        drop(state);
        if first_reliable {
            self.shared.notify_reliable_added();
        }
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }

    fn try_enqueue_latest(
        &self,
        data: OutboundData,
        expected_scope: Option<(u64, Option<RoomId>)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let Some(metadata) = data.metadata else {
            return Err(TryEnqueueError::InvalidMetadata(data));
        };
        let Some(latest_key) = metadata.latest_key() else {
            return Err(TryEnqueueError::InvalidMetadata(data));
        };

        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(data));
        }
        if expected_scope
            .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
        {
            return Ok(EnqueueOutcome::CANCELED);
        }

        if let Some(position) = state.data.iter().position(|queued| {
            queued.generation == state.enqueue_generation
                && queued.metadata.and_then(DataDeliveryMetadata::latest_key) == Some(latest_key)
        }) {
            let Some(predecessor) = state.data.get(position) else {
                return self.fail_accountability(state, data);
            };
            // The successor continues the key's pendency (see
            // `push_data_arrived_at`), so capture when the key first became
            // pending before the predecessor is dropped.
            let key_pending_since = predecessor.enqueued_at;
            let Some(predecessor_metadata) = predecessor.metadata else {
                return self.fail_accountability(state, data);
            };
            let gap = predecessor_metadata.gap(DeliveryGapReason::LatestSuperseded);
            if !can_record_gap(&state, &gap) {
                return self.fail_accountability(state, data);
            }
            state.data.remove(position);
            let counters = state.current_counters_mut();
            counters.latest.superseded = counters.latest.superseded.saturating_add(1);
            self.shared.record_superseded();
            enqueue_gap_report(&mut state, gap);
            push_data_arrived_at(
                &mut state,
                DataLane::Classified,
                data,
                DeliveryClass::Latest,
                key_pending_since,
            );
            self.shared.record_attempted(DeliveryClass::Latest);
            drop(state);
            self.shared.wake_receiver();
            return Ok(EnqueueOutcome {
                enqueued: true,
                losses: 1,
            });
        }

        if self.shared.has_capacity(&state, Lane::Data) {
            push_data(
                &mut state,
                DataLane::Classified,
                data,
                DeliveryClass::Latest,
            );
            self.shared.record_attempted(DeliveryClass::Latest);
            drop(state);
            self.shared.wake_receiver();
            return Ok(EnqueueOutcome::ENQUEUED);
        }

        if let Some(position) = oldest_volatile_position(&state.data, state.enqueue_generation) {
            let Some(evicted_metadata) = state
                .data
                .get(position)
                .and_then(|evicted| evicted.metadata)
            else {
                return self.fail_accountability(state, data);
            };
            let gap = evicted_metadata.gap(DeliveryGapReason::VolatileDropped);
            if !can_record_gap(&state, &gap) {
                return self.fail_accountability(state, data);
            }
            state.data.remove(position);
            let counters = state.current_counters_mut();
            counters.volatile.dropped = counters.volatile.dropped.saturating_add(1);
            self.shared.record_dropped(DeliveryClass::Volatile);
            enqueue_gap_report(&mut state, gap);
            push_data(
                &mut state,
                DataLane::Classified,
                data,
                DeliveryClass::Latest,
            );
            self.shared.record_attempted(DeliveryClass::Latest);
            drop(state);
            self.shared.wake_receiver();
            Ok(EnqueueOutcome {
                enqueued: true,
                losses: 1,
            })
        } else {
            let gap = metadata.gap(DeliveryGapReason::LatestDroppedFull);
            if !can_record_gap(&state, &gap) {
                return self.fail_accountability(state, data);
            }
            let counters = state.current_counters_mut();
            counters.latest.dropped_full = counters.latest.dropped_full.saturating_add(1);
            self.shared.record_attempted(DeliveryClass::Latest);
            self.shared.record_dropped_full();
            enqueue_gap_report(&mut state, gap);
            drop(state);
            self.shared.wake_receiver();
            Ok(EnqueueOutcome {
                enqueued: false,
                losses: 1,
            })
        }
    }

    fn try_enqueue_volatile(
        &self,
        data: OutboundData,
        expected_scope: Option<(u64, Option<RoomId>)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        let Some(metadata) = data.metadata else {
            return Err(TryEnqueueError::InvalidMetadata(data));
        };
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(data));
        }
        if expected_scope
            .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
        {
            return Ok(EnqueueOutcome::CANCELED);
        }
        if self.shared.has_capacity(&state, Lane::Data) {
            push_data(
                &mut state,
                DataLane::Classified,
                data,
                DeliveryClass::Volatile,
            );
            self.shared.record_attempted(DeliveryClass::Volatile);
            drop(state);
            self.shared.wake_receiver();
            return Ok(EnqueueOutcome::ENQUEUED);
        }
        let volatile_position = oldest_volatile_position(&state.data, state.enqueue_generation);
        let gap = match volatile_position {
            Some(position) => {
                let Some(evicted) = state.data.get(position).and_then(|queued| queued.metadata)
                else {
                    return self.fail_accountability(state, data);
                };
                evicted.gap(DeliveryGapReason::VolatileDropped)
            }
            None => metadata.gap(DeliveryGapReason::VolatileDropped),
        };
        if !can_record_gap(&state, &gap) {
            return self.fail_accountability(state, data);
        }

        let counters = state.current_counters_mut();
        counters.volatile.dropped = counters.volatile.dropped.saturating_add(1);
        self.shared.record_attempted(DeliveryClass::Volatile);
        self.shared.record_dropped(DeliveryClass::Volatile);
        if let Some(position) = volatile_position {
            state.data.remove(position);
            enqueue_gap_report(&mut state, gap);
            push_data(
                &mut state,
                DataLane::Classified,
                data,
                DeliveryClass::Volatile,
            );
            drop(state);
            self.shared.wake_receiver();
            Ok(EnqueueOutcome {
                enqueued: true,
                losses: 1,
            })
        } else {
            enqueue_gap_report(&mut state, gap);
            drop(state);
            self.shared.wake_receiver();
            Ok(EnqueueOutcome {
                enqueued: false,
                losses: 1,
            })
        }
    }

    pub fn try_enqueue_transition(
        &self,
        message: Arc<ServerMessage>,
        target_generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        self.try_enqueue_transition_inner(message, target_generation, None)
    }

    pub(crate) fn try_enqueue_transition_released_before(
        &self,
        message: Arc<ServerMessage>,
        target_generation: u64,
        witness: &CapacityReleaseWitness,
        deadline: Instant,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        self.try_enqueue_transition_inner(message, target_generation, Some((witness, deadline)))
    }

    fn try_enqueue_transition_inner(
        &self,
        message: Arc<ServerMessage>,
        target_generation: u64,
        admission: Option<(&CapacityReleaseWitness, Instant)>,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        let Some(target_room) = transition_target(message.as_ref()) else {
            return Err(TryEnqueueError::InvalidMetadata(message));
        };
        let v3 = self.shared.v3();
        let lane = if v3 { Lane::Control } else { Lane::Legacy };
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(message));
        }
        if target_generation != state.enqueue_generation.saturating_add(1) {
            return Ok(EnqueueOutcome::CANCELED);
        }
        if admission.is_some_and(|(witness, deadline)| {
            !witness.permits_locked(&self.shared, &state, deadline)
        }) || !self.shared.has_capacity(&state, lane)
        {
            return Err(TryEnqueueError::Full(message, self.full_witness(lane)));
        }

        let barrier = QueuedOutbound {
            payload: OutboundPayload::Message(message),
            delivery_class: None,
            metadata: None,
            enqueued_at: Instant::now(),
            generation: target_generation,
            transition_barrier: true,
        };
        if v3 {
            state.barriers.push_back(barrier);
        } else {
            state.legacy.push_back(barrier);
        }
        state.refresh_capacity_availability(lane);
        state.enqueue_generation = target_generation;
        state.active_room = target_room;
        drop(state);
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }

    pub async fn enqueue_transition(
        &self,
        mut message: Arc<ServerMessage>,
        target_generation: u64,
    ) -> Result<EnqueueOutcome, TryEnqueueError<Arc<ServerMessage>>> {
        loop {
            let _waiter = self.shared.capacity_waiter();
            let notified = self.shared.capacity_available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_enqueue_transition(message, target_generation) {
                Ok(outcome) => return Ok(outcome),
                Err(TryEnqueueError::Full(returned, _witness)) => message = returned,
                Err(other) => return Err(other),
            }
            notified.as_mut().await;
        }
    }

    #[cfg(test)]
    pub fn try_reserve_control(&self) -> Result<OutboundPermit, ReserveError> {
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        self.try_reserve(lane, None)
    }

    pub fn try_reserve_control_scoped(
        &self,
        generation: u64,
        room_id: Option<RoomId>,
    ) -> Result<OutboundPermit, ReserveError> {
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        self.try_reserve(lane, Some((generation, room_id)))
    }

    pub(crate) fn try_reserve_control_scoped_released_before(
        &self,
        generation: u64,
        room_id: Option<RoomId>,
        witness: &CapacityReleaseWitness,
        deadline: Instant,
    ) -> Result<Option<OutboundPermit>, ReserveError> {
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(ReserveError::Closed);
        }
        let expected_scope = Some((generation, room_id));
        if expected_scope.is_some_and(|(generation, room_id)| {
            let current = scope_matches(&state, generation, room_id);
            let possible_transition =
                room_id.is_none() && generation == state.enqueue_generation.saturating_add(1);
            !current && !possible_transition
        }) {
            return Err(ReserveError::Canceled);
        }
        if !witness.permits_locked(&self.shared, &state, deadline)
            || !self.shared.has_capacity(&state, lane)
        {
            return Ok(None);
        }
        state.reserve(lane);
        state.permit_count = state.permit_count.saturating_add(1);
        Ok(Some(OutboundPermit {
            shared: Arc::clone(&self.shared),
            lane,
            active: true,
        }))
    }

    pub async fn reserve_control_scoped(
        &self,
        generation: u64,
        room_id: Option<RoomId>,
    ) -> Result<OutboundPermit, ReserveError> {
        let lane = if self.shared.v3() {
            Lane::Control
        } else {
            Lane::Legacy
        };
        self.reserve(lane, Some((generation, room_id))).await
    }

    fn try_reserve(
        &self,
        lane: Lane,
        expected_scope: Option<(u64, Option<RoomId>)>,
    ) -> Result<OutboundPermit, ReserveError> {
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(ReserveError::Closed);
        }
        if expected_scope.is_some_and(|(generation, room_id)| {
            let current = scope_matches(&state, generation, room_id);
            let possible_transition =
                room_id.is_none() && generation == state.enqueue_generation.saturating_add(1);
            !current && !possible_transition
        }) {
            return Err(ReserveError::Canceled);
        }
        if !self.shared.has_capacity(&state, lane) {
            return Err(ReserveError::Full(self.full_witness(lane)));
        }
        state.reserve(lane);
        state.permit_count = state.permit_count.saturating_add(1);
        Ok(OutboundPermit {
            shared: Arc::clone(&self.shared),
            lane,
            active: true,
        })
    }

    async fn reserve(
        &self,
        lane: Lane,
        expected_scope: Option<(u64, Option<RoomId>)>,
    ) -> Result<OutboundPermit, ReserveError> {
        loop {
            let _waiter = self.shared.capacity_waiter();
            let notified = self.shared.capacity_available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_reserve(lane, expected_scope) {
                Ok(permit) => return Ok(permit),
                Err(ReserveError::Closed) => return Err(ReserveError::Closed),
                Err(ReserveError::Canceled) => return Err(ReserveError::Canceled),
                Err(ReserveError::Full(_witness)) => notified.as_mut().await,
            }
        }
    }

    fn fail_accountability(
        &self,
        mut state: MutexGuard<'_, QueueState>,
        data: OutboundData,
    ) -> Result<EnqueueOutcome, TryEnqueueError<OutboundData>> {
        state.accountability_failed = true;
        increment_abandoned(state.current_counters_mut(), data.class(), 1);
        self.shared.record_attempted(data.class());
        self.shared.record_abandoned(data.class(), 1);
        drop(state);
        self.shared.notify_capacity();
        self.shared.wake_receiver();
        Err(TryEnqueueError::AccountabilityUnavailable(data))
    }

    /// Queue a counter-only report with the current cumulative snapshot.
    /// Dequeue only raises that snapshot to the prior wire watermark, keeping
    /// reports monotonic without attributing later queue activity to this one.
    #[cfg(test)]
    pub fn try_enqueue_report_snapshot(&self) -> Result<EnqueueOutcome, ReserveError> {
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(ReserveError::Closed);
        }
        if !self.shared.has_capacity(&state, Lane::Control) {
            return Err(ReserveError::Full(self.full_witness(Lane::Control)));
        }
        enqueue_delivery_report(&mut state, Vec::new());
        drop(state);
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }

    /// Atomically queue periodic delivery advisories while keeping a trailing
    /// report available for future exact gaps. An appendable same-generation
    /// report is refreshed in place; otherwise one control slot is reserved for
    /// a new report. Any remaining slot may carry `RelayStats`. Returns whether
    /// RelayStats was queued.
    pub fn try_enqueue_delivery_advisories(
        &self,
        relay_stats: Arc<ServerMessage>,
    ) -> Result<bool, TryEnqueueError<Arc<ServerMessage>>> {
        if !matches!(relay_stats.as_ref(), ServerMessage::RelayStats { .. }) {
            return Err(TryEnqueueError::InvalidMetadata(relay_stats));
        }
        let mut state = self.shared.state();
        if !state.accepting() {
            return Err(TryEnqueueError::Closed(relay_stats));
        }
        let counters = state.delivery_counters();
        let generation = state.enqueue_generation;
        let report_reused = state.control.back_mut().is_some_and(|queued| {
            if queued.generation != generation {
                return false;
            }
            let OutboundPayload::DeliveryReport(report) = &mut queued.payload else {
                return false;
            };
            if report.gaps.len() >= DELIVERY_REPORT_MAX_GAPS {
                return false;
            }
            report.per_class = counters;
            true
        });

        let occupied = state.lane_len_with_reservations(Lane::Control);
        let available = state.control_capacity.saturating_sub(occupied);
        let report_slots = usize::from(!report_reused);
        if available < report_slots {
            return Err(TryEnqueueError::Full(
                relay_stats,
                self.full_witness(Lane::Control),
            ));
        }
        let stats_enqueued = available > report_slots;
        if stats_enqueued {
            push_message(&mut state, Lane::Control, relay_stats, None, None);
        }
        if !report_reused {
            enqueue_delivery_report(&mut state, Vec::new());
        }
        drop(state);
        if stats_enqueued || !report_reused {
            self.shared.wake_receiver();
        }
        Ok(stats_enqueued)
    }
}

/// Reservation error for conditional control delivery.
#[derive(Debug, Clone)]
pub enum ReserveError {
    Full(CapacityReleaseWitness),
    Closed,
    Canceled,
}

/// One reserved queue slot. Dropping it releases capacity; sending consumes it.
#[derive(Debug)]
pub struct OutboundPermit {
    shared: Arc<SharedQueue>,
    lane: Lane,
    active: bool,
}

impl OutboundPermit {
    #[cfg(test)]
    pub fn send_control(
        mut self,
        message: Arc<ServerMessage>,
    ) -> Result<EnqueueOutcome, Arc<ServerMessage>> {
        self.send_control_inner(message, None)
    }

    pub fn send_control_scoped(
        mut self,
        message: Arc<ServerMessage>,
        generation: u64,
        room_id: Option<RoomId>,
    ) -> Result<EnqueueOutcome, Arc<ServerMessage>> {
        self.send_control_inner(message, Some((generation, room_id)))
    }

    fn send_control_inner(
        &mut self,
        message: Arc<ServerMessage>,
        expected_scope: Option<(u64, Option<RoomId>)>,
    ) -> Result<EnqueueOutcome, Arc<ServerMessage>> {
        if is_data_message(&message) {
            return Err(message);
        }
        let mut state = self.shared.state();
        state.release_reservation(self.lane);
        decrement_counter(&mut state.permit_count, "permit_count");
        self.active = false;
        let no_producers = !state.producers_open();
        if !state.accepting() {
            drop(state);
            self.shared.notify_capacity();
            if no_producers {
                self.shared.wake_receiver();
            }
            return Err(message);
        }
        if let Some(target_room) = transition_target(message.as_ref()) {
            let Some((target_generation, _)) = expected_scope else {
                drop(state);
                self.shared.notify_capacity();
                if no_producers {
                    self.shared.wake_receiver();
                }
                return Err(message);
            };
            if target_generation != state.enqueue_generation.saturating_add(1) {
                drop(state);
                self.shared.notify_capacity();
                if no_producers {
                    self.shared.wake_receiver();
                }
                return Ok(EnqueueOutcome::CANCELED);
            }
            let barrier = QueuedOutbound {
                payload: OutboundPayload::Message(message),
                delivery_class: None,
                metadata: None,
                enqueued_at: Instant::now(),
                generation: target_generation,
                transition_barrier: true,
            };
            if self.lane == Lane::Legacy {
                state.legacy.push_back(barrier);
            } else {
                state.barriers.push_back(barrier);
            }
            state.refresh_capacity_availability(self.lane);
            state.enqueue_generation = target_generation;
            state.active_room = target_room;
        } else {
            if expected_scope
                .is_some_and(|(generation, room_id)| !scope_matches(&state, generation, room_id))
            {
                drop(state);
                self.shared.notify_capacity();
                if no_producers {
                    self.shared.wake_receiver();
                }
                return Ok(EnqueueOutcome::CANCELED);
            }
            push_message(&mut state, self.lane, message, None, None);
        }
        drop(state);
        self.shared.notify_capacity();
        self.shared.wake_receiver();
        Ok(EnqueueOutcome::ENQUEUED)
    }
}

impl Drop for OutboundPermit {
    fn drop(&mut self) {
        if self.active {
            {
                let mut state = self.shared.state();
                state.release_reservation(self.lane);
                decrement_counter(&mut state.permit_count, "permit_count");
            }
            self.shared.wake_receiver();
            self.shared.notify_capacity();
        }
    }
}

/// Fence report retries if cancellation leaves their socket position unknown.
/// Successful writes and pre-write size rejections resolve the guard; neither
/// resolution can clear ambiguity from an earlier write on this connection.
#[must_use]
pub(crate) struct ReportWriteGuard<'a> {
    receiver: &'a OutboundReceiver,
    resolved: bool,
}

impl ReportWriteGuard<'_> {
    pub(crate) fn resolve(mut self) {
        self.resolved = true;
    }
}

impl Drop for ReportWriteGuard<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.receiver
                .shared
                .ambiguous_report_write
                .store(true, Ordering::Release);
            self.receiver.record_abandoned_in_flight_write();
        }
    }
}

impl OutboundReceiver {
    /// A sender used only by an explicitly armed socket writer test gate.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn sender_for_test(&self) -> OutboundSender {
        let mut state = self.shared.state();
        state.sender_count = state.sender_count.saturating_add(1);
        drop(state);
        OutboundSender {
            shared: Arc::clone(&self.shared),
        }
    }

    pub(crate) fn begin_report_write(&self) -> ReportWriteGuard<'_> {
        ReportWriteGuard {
            receiver: self,
            resolved: false,
        }
    }

    pub(crate) fn report_write_is_ambiguous(&self) -> bool {
        self.shared.ambiguous_report_write.load(Ordering::Acquire)
    }

    /// Stop all producers before teardown snapshots or drains the queue.
    /// Existing items remain readable by this receiver.
    pub fn close(&mut self) {
        {
            let mut state = self.shared.state();
            state.receiver_open = false;
        }
        self.shared.notify_capacity();
        self.shared.wake_receiver();
    }

    pub(crate) fn supports_v3(&self) -> bool {
        self.shared.v3()
    }

    pub(crate) fn game_data_format(&self) -> GameDataEncoding {
        encoding_from_tag(self.shared.game_data_format.load(Ordering::Acquire))
    }

    /// The recipient's game-data wire profile: protocol v3, the negotiated
    /// format, and compact framing (#2049).
    pub(crate) fn wire_profile(&self) -> RecipientWireProfile {
        self.shared.wire_profile()
    }

    /// The member index that queue generation `generation` serves, if one
    /// is recorded (#2057).
    pub(crate) fn member_index(&self, generation: u64) -> Option<u32> {
        self.shared
            .member_indexes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(generation)
    }

    /// Decide whether this recipient should receive the supplemental
    /// unsupported-format advisory for `sender`. Exact `DeliveryReport` gaps
    /// are never throttled; only the redundant prose `Error` is rate-limited.
    pub(crate) fn unsupported_notice(&self, sender: PlayerId) -> Option<u64> {
        self.shared
            .unsupported_notices
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(|| Box::new(UnsupportedNoticeLimiter::default()))
            .observe(sender, Instant::now())
    }

    /// Receive the next item. Pre-v3 traffic stays FIFO; after v3 negotiation,
    /// any pre-negotiation FIFO prefix drains first and then control is strict
    /// priority over data.
    pub async fn recv(&mut self) -> Result<Option<QueuedOutbound>, TryReceiveError> {
        std::future::poll_fn(|cx| {
            // A ready item needs no waiter (#1941). Only an empty queue
            // registers one, and then tries once more, so that an item queued
            // between the two tries still wakes this receive.
            if let Some(outcome) = self.pop_outcome() {
                return std::task::Poll::Ready(outcome);
            }
            #[cfg(test)]
            self.shared.before_item_waiter();
            self.shared.item_waker.register(cx.waker());
            #[cfg(test)]
            self.shared
                .item_waiter_registrations
                .fetch_add(1, Ordering::Relaxed);
            match self.pop_outcome() {
                Some(outcome) => std::task::Poll::Ready(outcome),
                None => std::task::Poll::Pending,
            }
        })
        .await
    }

    /// The result of one [`Self::try_pop`] for [`Self::recv`], or `None`
    /// when the queue is empty.
    fn pop_outcome(&self) -> Option<Result<Option<QueuedOutbound>, TryReceiveError>> {
        match self.try_pop() {
            Ok(item) => Some(Ok(Some(item))),
            Err(PopState::Disconnected) => Some(Ok(None)),
            Err(PopState::Terminal) => Some(Err(TryReceiveError::AccountabilityFailed)),
            Err(PopState::Empty) => None,
        }
    }

    /// Receive the next item while leaving a not-yet-ready data batch inside
    /// the accountable queue. This preserves v2 FIFO and lets `latest`
    /// supersede data until the writer actually starts sending it.
    pub async fn recv_batched(
        &mut self,
        batch_size: usize,
        batch_interval: std::time::Duration,
    ) -> Result<Option<QueuedOutbound>, TryReceiveError> {
        let batch_size = batch_size.max(1);
        // The batch timer is armed only when a pop asks to wait for a
        // deadline; an unpolled `Sleep` takes no timer entry.
        let timer = tokio::time::sleep_until(Instant::now());
        tokio::pin!(timer);
        std::future::poll_fn(|cx| loop {
            // As in `recv`: a ready item needs no waiter (#1941). A failed
            // pop changes no queue state, so the registered retry below sees
            // the same queue plus anything queued since.
            match self.try_pop_batched(batch_size, batch_interval) {
                Ok(item) => return std::task::Poll::Ready(Ok(Some(item))),
                Err(BatchedPopState::Disconnected) => return std::task::Poll::Ready(Ok(None)),
                Err(BatchedPopState::Terminal) => {
                    return std::task::Poll::Ready(Err(TryReceiveError::AccountabilityFailed))
                }
                Err(BatchedPopState::Empty | BatchedPopState::WaitUntil(_)) => {}
            }
            #[cfg(test)]
            self.shared.before_item_waiter();
            self.shared.item_waker.register(cx.waker());
            #[cfg(test)]
            self.shared
                .item_waiter_registrations
                .fetch_add(1, Ordering::Relaxed);
            match self.try_pop_batched(batch_size, batch_interval) {
                Ok(item) => return std::task::Poll::Ready(Ok(Some(item))),
                Err(BatchedPopState::Disconnected) => return std::task::Poll::Ready(Ok(None)),
                Err(BatchedPopState::Terminal) => {
                    return std::task::Poll::Ready(Err(TryReceiveError::AccountabilityFailed))
                }
                Err(BatchedPopState::Empty | BatchedPopState::WaitUntil(None)) => {
                    return std::task::Poll::Pending
                }
                Err(BatchedPopState::WaitUntil(Some(deadline))) => {
                    if timer.deadline() != deadline {
                        timer.as_mut().reset(deadline);
                    }
                    if std::future::Future::poll(timer.as_mut(), cx).is_pending() {
                        return std::task::Poll::Pending;
                    }
                    // The batch deadline passed: pop again.
                }
            }
        })
        .await
    }

    pub fn try_recv(&mut self) -> Result<QueuedOutbound, TryReceiveError> {
        match self.try_pop() {
            Ok(item) => Ok(item),
            Err(PopState::Empty) => Err(TryReceiveError::Empty),
            Err(PopState::Disconnected) => Err(TryReceiveError::Disconnected),
            Err(PopState::Terminal) => Err(TryReceiveError::AccountabilityFailed),
        }
    }

    /// Pop only a priority control item, leaving the legacy prefix and data lane
    /// untouched. Used between data writes so a newly arrived control can bypass
    /// the remaining data batch.
    pub fn try_recv_control(&mut self) -> Result<Option<QueuedOutbound>, TryReceiveError> {
        let mut state = self.shared.state();
        if state.accountability_failed {
            return Err(TryReceiveError::AccountabilityFailed);
        }
        let item = if state.legacy.is_empty()
            && state
                .control
                .front()
                .is_some_and(|item| item.generation == state.receive_generation)
        {
            state.control.pop_front()
        } else {
            None
        };
        if item.is_some() {
            state.refresh_capacity_availability(Lane::Control);
        }
        drop(state);
        if item.is_some() {
            self.shared.notify_capacity();
        }
        Ok(item)
    }

    /// Pop the next item only when it can join a coalesced socket write.
    ///
    /// The selection is exactly the one [`Self::try_recv`] makes. The selected
    /// item is popped only when it is game data in a form this recipient reads
    /// (see `QueuedOutbound::is_coalescible`). Otherwise it stays at the head
    /// and this returns `Ok(None)`, so the writer ends the batch and sends that
    /// item alone. An empty or closed queue also returns `Ok(None)`; the next
    /// [`Self::recv`] waits for an item or reports the close. It ignores the
    /// [`Self::recv_batched`] window, so use it only with [`Self::recv`].
    ///
    /// The writer must project each popped item with the same
    /// `recipient_format`, because the reader task can change the format.
    /// This takes `&self` so a writer can pop while its accounting still
    /// borrows the receiver.
    pub(crate) fn try_recv_coalescible(
        &self,
        recipient_format: GameDataEncoding,
    ) -> Result<Option<QueuedOutbound>, TryReceiveError> {
        let mut state = self.shared.state();
        if state.accountability_failed || state.fail_on_legacy_latest_front() {
            return Err(TryReceiveError::AccountabilityFailed);
        }
        let source = state.next_source().filter(|source| {
            state
                .front_of(*source)
                .is_some_and(|front| front.is_coalescible(recipient_format))
        });
        let item = source.and_then(|source| state.pop_from(source));
        drop(state);
        if item.is_some() {
            self.shared.notify_capacity();
        }
        Ok(item)
    }

    /// Select the next frame and refresh only its reliable lane head.
    fn try_pop(&self) -> Result<QueuedOutbound, PopState> {
        let mut state = self.shared.state();
        if state.accountability_failed || state.fail_on_legacy_latest_front() {
            return Err(PopState::Terminal);
        }
        let item = state
            .next_source()
            .and_then(|source| state.pop_from(source));
        let result = match item {
            Some(item) => Ok(item),
            None if state.receiver_open && state.producers_open() => Err(PopState::Empty),
            None => Err(PopState::Disconnected),
        };
        drop(state);
        if result.is_ok() {
            self.shared.notify_capacity();
        }
        result
    }

    /// Select a fair batch while preserving exact reliable deadline heads.
    fn try_pop_batched(
        &mut self,
        batch_size: usize,
        batch_interval: std::time::Duration,
    ) -> Result<QueuedOutbound, BatchedPopState> {
        let mut state = self.shared.state();
        if state.accountability_failed {
            return Err(BatchedPopState::Terminal);
        }

        let now = Instant::now();
        let mut decrement_batch = false;
        let mut crossed_barrier = false;
        // A `Some(Latest)` legacy row fails closed here too (#444).
        if state.fail_on_legacy_latest_front() {
            return Err(BatchedPopState::Terminal);
        }
        let (item, released_lane) = if !state.legacy.is_empty() {
            // Every legacy row releases immediately without arming or spending
            // a batch window; coalescing waits are protocol-v3 behavior,
            // deliberately not implemented for the compatibility lane.
            let item = state.legacy.pop_front();
            if item.as_ref().is_some_and(|item| item.transition_barrier) {
                crossed_barrier = true;
            }
            (item, Some(Lane::Legacy))
        } else if state
            .control
            .front()
            .is_some_and(|item| item.generation == state.receive_generation)
        {
            (state.control.pop_front(), Some(Lane::Control))
        } else if state
            .data
            .front()
            .is_some_and(|item| item.generation == state.receive_generation)
        {
            let Some((front_class, front_enqueued_at)) = state
                .data
                .front()
                .map(|front| (front.class(), front.enqueued_at))
            else {
                return Err(BatchedPopState::Empty);
            };
            /*
             * Only a new Latest batch needs a depth threshold. Counting more
             * than one batch, or recounting while a batch is armed, makes a
             * full-lane drain quadratic without changing any release choice.
             */
            let phase_len =
                if front_class == Some(DeliveryClass::Latest) && self.batch_remaining == 0 {
                    state
                        .data
                        .iter()
                        .take(batch_size)
                        .inspect(|_| {
                            #[cfg(test)]
                            {
                                self.batch_phase_visits = self.batch_phase_visits.saturating_add(1);
                            }
                        })
                        .take_while(|item| item.generation == state.receive_generation)
                        .count()
                } else {
                    0
                };
            // Only a `Latest` front waits (and starts a batch);
            // control/Reliable/Volatile release immediately and never arm one,
            // so a trailing Latest keeps its coalesce wait (#198). The legacy
            // lane deliberately has none of this logic (#444).
            let ready = front_class != Some(DeliveryClass::Latest)
                || self.batch_remaining > 0
                || phase_len >= batch_size
                || !state.receiver_open
                || !state.producers_open()
                || front_enqueued_at
                    .checked_add(batch_interval)
                    .is_some_and(|deadline| now >= deadline);
            if !ready {
                return Err(BatchedPopState::WaitUntil(
                    front_enqueued_at.checked_add(batch_interval),
                ));
            }
            if front_class == Some(DeliveryClass::Latest) && self.batch_remaining == 0 {
                self.batch_remaining = phase_len.min(batch_size);
            }
            decrement_batch = self.batch_remaining > 0;
            (state.data.pop_front(), Some(Lane::Data))
        } else if state
            .barriers
            .front()
            .is_some_and(|item| item.generation == state.receive_generation.saturating_add(1))
        {
            crossed_barrier = true;
            (state.barriers.pop_front(), Some(Lane::Control))
        } else {
            (None, None)
        };

        let result = match item {
            Some(item) => {
                if decrement_batch {
                    self.batch_remaining = self.batch_remaining.saturating_sub(1);
                }
                if crossed_barrier {
                    // Crossing a generation boundary ends any open
                    // acceleration window: slots were armed only for the
                    // previous phase's rows.
                    self.batch_remaining = 0;
                    state.receive_generation = item.generation;
                }
                Ok(item)
            }
            None if state.receiver_open && state.producers_open() => Err(BatchedPopState::Empty),
            None => Err(BatchedPopState::Disconnected),
        };
        if let Ok(item) = &result {
            if let Some(lane) = released_lane {
                state.refresh_after_pop(lane, item.class());
            }
        }
        drop(state);
        if result.is_ok() {
            self.shared.notify_capacity();
        }
        result
    }

    pub fn len(&self) -> usize {
        self.shared.state().len()
    }

    #[cfg(any(test, feature = "allocation-tracking"))]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Oldest timestamp still resident in any queue lane. The control lane is
    /// not timestamp-FIFO because fresh control is inserted ahead of a trailing
    /// causal delivery report, so inspect every resident item rather than only
    /// each lane's front. Reliable-lane age (among the writer's per-class
    /// deadline policies) drives the slow-consumer sojourn close; a parked
    /// report's age stays observability only — its own write expires by write
    /// progress, not queue age. Test-only: the production scrape reads the
    /// same walk through the connection's sender half.
    #[cfg(all(test, signal_fish_repository_tests))]
    pub(crate) fn oldest_enqueued_at(&self) -> Option<Instant> {
        self.shared.state().depth_and_oldest().1
    }

    /// Oldest reliable item still resident in any queue lane.
    ///
    /// Reliable queue age drives the slow-consumer sojourn close. Control and
    /// lossy traffic deliberately do not lend their age to reliable traffic:
    /// each has an independent writer deadline policy.
    pub(crate) fn oldest_reliable_enqueued_at(&self) -> Option<Instant> {
        oldest_reliable_enqueued_at(&self.shared.state())
    }

    /// Watch resident reliable age independently of queue selection and socket
    /// progress. The owned future does not borrow the sole mutable receiver.
    pub(crate) fn reliable_sojourn_expired(
        &self,
        budget: Duration,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let shared = Arc::clone(&self.shared);
        async move {
            if budget.is_zero() {
                std::future::pending::<()>().await;
            }
            loop {
                let oldest = oldest_reliable_enqueued_at(&shared.state());
                if let Some(oldest) = oldest {
                    let Some(deadline) = crate::deadline::after(oldest, budget) else {
                        // Beyond the process lifetime, as is every later row's.
                        std::future::pending::<()>().await;
                        return;
                    };
                    if Instant::now() >= deadline {
                        return;
                    }
                    // Reliable rows are stamped under the queue lock, so a row
                    // admitted after this read has a later deadline: wait for
                    // this timer alone (#2018). A selected or discarded row no
                    // longer owns it, so re-read after expiry instead of
                    // closing from a stale snapshot.
                    crate::deadline::wait_until(Some(deadline)).await;
                    continue;
                }
                // No resident reliable row. Publish the wait and register before
                // reading again, so an admission cannot be lost between the
                // snapshot and the wait. A separate notification keeps the
                // queue receiver's wakeup.
                shared
                    .sojourn_awaits_admission
                    .store(true, Ordering::SeqCst);
                let added = shared.reliable_added.notified();
                tokio::pin!(added);
                added.as_mut().enable();
                if oldest_reliable_enqueued_at(&shared.state()).is_none() {
                    added.await;
                }
                shared
                    .sojourn_awaits_admission
                    .store(false, Ordering::SeqCst);
            }
        }
    }

    pub fn record_written(&self, class: DeliveryClass) {
        let mut state = self.shared.state();
        increment_delivered(state.current_counters_mut(), class, 1);
        drop(state);
        self.shared.record_delivered(class);
    }

    /// Count one coalesced write under one queue lock. `written` holds the
    /// frames written per class, in [`WRITTEN_CLASS_ORDER`] order. The result
    /// equals one [`Self::record_written`] call per frame.
    pub(crate) fn record_written_by_class(&self, written: [u64; 3]) {
        let mut state = self.shared.state();
        for (class, count) in WRITTEN_CLASS_ORDER.into_iter().zip(written) {
            increment_delivered(state.current_counters_mut(), class, count);
        }
        drop(state);
        for (class, count) in WRITTEN_CLASS_ORDER.into_iter().zip(written) {
            if count > 0 {
                self.shared.record_delivered_count(class, count);
            }
        }
    }

    pub fn record_abandoned(&self, class: DeliveryClass, count: u64) {
        let mut state = self.shared.state();
        increment_abandoned(state.current_counters_mut(), class, count);
        drop(state);
        self.shared.record_abandoned(class, count);
    }

    /// Record that one queued payload was abandoned while a socket write owned
    /// it — the write future was dropped before it could resolve to a written
    /// frame or to an accounted drop.
    ///
    /// The payload's wire position is then **unknown**: the sink may have
    /// accepted the frame into its own buffer before the cancellation, or the
    /// cancellation may have landed before the frame was ever handed over.
    /// Either way the payload can no longer be described exactly, so nothing
    /// still queued behind it may be written afterwards — the recipient would
    /// observe a delivered sequence that skips a sequence it was never told
    /// about, which is exactly the hole `DeliveryReport` exists to make
    /// impossible.
    pub fn record_abandoned_in_flight_write(&self) {
        self.shared
            .abandoned_in_flight_write
            .store(true, Ordering::Release);
    }

    /// Whether a queued payload was abandoned while a socket write owned it.
    pub fn abandoned_in_flight_write(&self) -> bool {
        self.shared
            .abandoned_in_flight_write
            .load(Ordering::Acquire)
    }

    /// Account an encoding failure discovered only by the socket writer,
    /// coalescing contiguous omissions into one pending exact report.
    ///
    /// One frame per omitted message made accountability cost the recipient
    /// least able to afford it several times the bytes of the payload it
    /// replaced — measured at 5.4x for a MessagePack burst relayed to a JSON
    /// peer — which is what evicted that peer as a slow consumer under a
    /// bandwidth fault (issue #212). Contiguous ranges from one sender now
    /// merge under exactly the rules the queue applies to its own gap reports
    /// ([`try_append_gap`]), so the accounting stays exact while the wire cost
    /// collapses to one report per burst.
    ///
    /// A `true` return means the omission needs nothing more from the caller:
    /// either its exact range merged into the pending report — which
    /// [`Self::pending_unsupported_report`] emits before the next frame of any
    /// other kind, alongside the rate-limited advisory, or at close — or the
    /// recipient is pre-v3, where no report may accumulate at all.
    ///
    /// Returns `false` when the pending report is full or cannot merge this
    /// range: the caller must write the pending report
    /// ([`Self::pending_unsupported_report`] +
    /// [`Self::commit_pending_unsupported_report`]) and then hold this omission
    /// with [`Self::hold_unsupported_format`]. The omission is counted here
    /// exactly once either way.
    pub fn record_unsupported_format(&self, metadata: DataDeliveryMetadata) -> bool {
        let mut state = self.shared.state();
        increment_unsupported(state.current_counters_mut(), metadata.class);
        self.shared.record_unsupported(metadata.class);
        // A recipient that never negotiated v3 receives no `DeliveryReport` at
        // all, so nothing may accumulate for it: the pending buffer must stay
        // empty or a later flush would emit a v3-only frame on a v2 wire.
        if !self.shared.v3() {
            return true;
        }
        let gap = metadata.gap(DeliveryGapReason::UnsupportedFormat);
        state.pending_unsupported_mut().append(&gap, metadata.class)
    }

    /// Hold an already-counted omission whose range could not be coalesced
    /// until the pending report was written.
    ///
    /// Returns whether the range is now held. `false` means it still exists
    /// nowhere — the caller must fence rather than assume the write made room.
    #[must_use]
    pub fn hold_unsupported_format(&self, metadata: DataDeliveryMetadata) -> bool {
        if !self.shared.v3() {
            return true;
        }
        let gap = metadata.gap(DeliveryGapReason::UnsupportedFormat);
        let mut state = self.shared.state();
        state.pending_unsupported_mut().append(&gap, metadata.class)
    }

    /// Whether unsupported-format ranges are waiting for their report. That
    /// report goes before any other frame, so the coalesced writer leaves
    /// such a write to the single-item path.
    pub(crate) fn has_pending_unsupported_report(&self) -> bool {
        self.shared
            .state()
            .pending_unsupported
            .as_ref()
            .is_some_and(|pending| !pending.is_empty())
    }

    /// The coalesced unsupported-format report to write before any other frame,
    /// with the advisory that explains it, or at close.
    ///
    /// The ranges remain pending until
    /// [`Self::commit_pending_unsupported_report`] confirms the write, so a
    /// cancelled write preserves evidence instead of losing it. A report with
    /// an ambiguous socket position must not be re-emitted. `wire_counters` advances only
    /// on commit, so emitting any other report first would advertise an
    /// `unsupported_format` counter delta whose exact ranges had not been sent.
    pub fn pending_unsupported_report(&self) -> Option<DeliveryReportPayload> {
        let state = self.shared.state();
        let pending = state.pending_unsupported.as_ref()?;
        pending.peek(state.wire_counters())
    }

    /// Stamp a queued report against the last counter frontier successfully
    /// sent and flushed to the socket, without advancing that frontier.
    pub(crate) fn prepare_report_for_wire(&self, report: &mut DeliveryReportPayload) {
        let state = self.shared.state();
        let wire_counters = state.wire_counters();
        report.per_class = max_counters(report.per_class, wire_counters);
        // The current counters may already count omissions that are still
        // pending (they are counted when discovered, reported when their
        // coalesced range reaches the wire), so clamp unsupported-format
        // counters to the frontier whose exact ranges were already written.
        // The writer flushes the pending ranges immediately after this report.
        report.per_class.reliable.unsupported_format = wire_counters.reliable.unsupported_format;
        report.per_class.latest.unsupported_format = wire_counters.latest.unsupported_format;
        report.per_class.volatile.unsupported_format = wire_counters.volatile.unsupported_format;
    }

    /// Advance the successful socket-write frontier after a queued report
    /// send/flush succeeds.
    pub(crate) fn confirm_report_written(&self, per_class: DeliveryCountersByClass) {
        let mut state = self.shared.state();
        let next = max_counters(state.wire_counters(), per_class);
        state.set_wire_counters(next);
    }

    /// Retire the ranges a written report carried and advance the wire frontier
    /// by exactly the omissions it accounted for.
    pub fn commit_pending_unsupported_report(&self, report: &DeliveryReportPayload) {
        let mut state = self.shared.state();
        let pending_is_empty = state.pending_unsupported.as_mut().is_some_and(|pending| {
            pending.commit(report);
            pending.is_empty()
        });
        if pending_is_empty {
            state.pending_unsupported = None;
        }
        let next = max_counters(state.wire_counters(), report.per_class);
        state.set_wire_counters(next);
    }

    /// When a coalesced unsupported-format report must reach the recipient even
    /// though nothing else is queued for it. The writer races this against its
    /// next item so an idle recipient still learns about the last omissions.
    ///
    /// `None` also when the queue cannot ever flush the report: the frame is
    /// v3-only, so a pre-v3 queue reports no deadline and the writer's idle
    /// arm keeps sleeping instead of spinning on a deadline its gated flush
    /// will never meet (pending ranges can only exist on a queue that
    /// negotiated v3 — see `write_pending_unsupported_report`).
    pub fn pending_unsupported_flush_deadline(&self) -> Option<Instant> {
        if !self.supports_v3() {
            return None;
        }
        self.shared
            .state()
            .pending_unsupported
            .as_ref()
            .and_then(|pending| pending.flush_deadline())
    }

    pub(crate) fn record_unsupported_class(&self, class: DeliveryClass) {
        let mut state = self.shared.state();
        increment_unsupported(state.current_counters_mut(), class);
        drop(state);
        self.shared.record_unsupported(class);
    }

    pub fn count_by_class(&self) -> [(DeliveryClass, u64); 3] {
        let state = self.shared.state();
        let mut counts = [
            (DeliveryClass::Reliable, 0u64),
            (DeliveryClass::Latest, 0u64),
            (DeliveryClass::Volatile, 0u64),
        ];
        for class in state
            .legacy
            .iter()
            .chain(state.data.iter())
            .filter_map(|queued| queued.delivery_class)
        {
            match class {
                DeliveryClass::Reliable => counts[0].1 = counts[0].1.saturating_add(1),
                DeliveryClass::Latest => counts[1].1 = counts[1].1.saturating_add(1),
                DeliveryClass::Volatile => counts[2].1 = counts[2].1.saturating_add(1),
            }
        }
        counts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryReceiveError {
    Empty,
    Disconnected,
    AccountabilityFailed,
}

enum PopState {
    Empty,
    Disconnected,
    Terminal,
}

enum BatchedPopState {
    Empty,
    Disconnected,
    Terminal,
    WaitUntil(Option<Instant>),
}

fn valid_class_key(class: Option<DeliveryClass>, key: Option<u32>) -> bool {
    matches!(
        (class, key),
        (
            None | Some(DeliveryClass::Reliable | DeliveryClass::Volatile),
            None
        ) | (Some(DeliveryClass::Latest), Some(_))
    )
}

const fn encoding_tag(format: GameDataEncoding) -> u8 {
    match format {
        GameDataEncoding::Json => 0,
        GameDataEncoding::MessagePack => 1,
        GameDataEncoding::Rkyv => 2,
        GameDataEncoding::Protobuf => 3,
    }
}

const fn encoding_from_tag(tag: u8) -> GameDataEncoding {
    match tag {
        1 => GameDataEncoding::MessagePack,
        2 => GameDataEncoding::Rkyv,
        3 => GameDataEncoding::Protobuf,
        _ => GameDataEncoding::Json,
    }
}

/// Read the cached reliable deadlines from both data-bearing lanes.
fn oldest_reliable_enqueued_at(state: &QueueState) -> Option<Instant> {
    state
        .oldest_reliable_legacy
        .into_iter()
        .chain(state.oldest_reliable_data)
        .min()
}

/// Find the next reliable timestamp after selecting a lane's oldest reliable row.
fn oldest_reliable_in_lane<'a>(
    _queue_state: &QueueState,
    lane: impl Iterator<Item = &'a QueuedOutbound>,
) -> Option<Instant> {
    // Reliable rows are stamped and appended while holding the queue lock.
    // Only Latest successors inherit an older stamp. Removing or superseding
    // lossy rows cannot change reliable timestamp order within a lane.
    lane.inspect(|_| {
        #[cfg(test)]
        _queue_state
            .reliable_scan_visits
            .set(_queue_state.reliable_scan_visits.get().saturating_add(1));
    })
    .find(|queued| queued.class() == Some(DeliveryClass::Reliable))
    .map(|queued| queued.enqueued_at)
}

fn scope_matches(state: &QueueState, generation: u64, room_id: Option<RoomId>) -> bool {
    generation == state.enqueue_generation
        && room_id.is_none_or(|room_id| state.active_room == Some(room_id))
}

fn transition_target(message: &ServerMessage) -> Option<Option<RoomId>> {
    match message {
        ServerMessage::RoomJoined(payload) => Some(Some(payload.room_id)),
        ServerMessage::RoomLeft => Some(None),
        ServerMessage::Reconnected(payload) => Some(Some(payload.room_id)),
        ServerMessage::SpectatorJoined(payload) => Some(Some(payload.room_id)),
        ServerMessage::SpectatorLeft { .. } => Some(None),
        ServerMessage::RoomOperationResult { result, .. } => match result.as_ref() {
            crate::protocol::RoomOperationResult::RoomJoined(payload) => {
                Some(Some(payload.room_id))
            }
            crate::protocol::RoomOperationResult::RoomLeft => Some(None),
            crate::protocol::RoomOperationResult::Reconnected(payload) => {
                Some(Some(payload.room_id))
            }
            crate::protocol::RoomOperationResult::SpectatorJoined(payload) => {
                Some(Some(payload.room_id))
            }
            crate::protocol::RoomOperationResult::SpectatorLeft { .. } => Some(None),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) fn correlated_transition_cases(
) -> Vec<(&'static str, Arc<ServerMessage>, Option<RoomId>)> {
    let operation_id = uuid::Uuid::from_u128(1);
    let room_id = RoomId::from_u128(2);
    let player_id = PlayerId::from_u128(3);
    let correlated = |result| {
        Arc::new(ServerMessage::RoomOperationResult {
            operation_id,
            result: Box::new(result),
        })
    };

    vec![
        (
            "correlated room join",
            correlated(crate::protocol::RoomOperationResult::RoomJoined(Box::new(
                crate::protocol::RoomJoinedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    player_id,
                    game_name: "game".to_string(),
                    max_players: 4,
                    supports_authority: true,
                    current_players: Vec::new(),
                    is_authority: true,
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "matchbox".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    reconnection_token: None,
                },
            ))),
            Some(room_id),
        ),
        (
            "correlated room leave",
            correlated(crate::protocol::RoomOperationResult::RoomLeft),
            None,
        ),
        (
            "correlated reconnect",
            correlated(crate::protocol::RoomOperationResult::Reconnected(Box::new(
                crate::protocol::ReconnectedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    player_id,
                    game_name: "game".to_string(),
                    max_players: 4,
                    supports_authority: true,
                    current_players: Vec::new(),
                    is_authority: true,
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    ready_players: Vec::new(),
                    relay_type: "matchbox".to_string(),
                    current_spectators: Vec::new(),
                    ice_servers: Vec::new(),
                    missed_events: Vec::new(),
                    replay: None,
                    sender_watermarks: Vec::new(),
                    reconnection_token: None,
                },
            ))),
            Some(room_id),
        ),
        (
            "correlated spectator join",
            correlated(crate::protocol::RoomOperationResult::SpectatorJoined(
                Box::new(crate::protocol::SpectatorJoinedPayload {
                    room_id,
                    room_code: "ABC123".to_string(),
                    spectator_id: player_id,
                    game_name: "game".to_string(),
                    current_players: Vec::new(),
                    current_spectators: Vec::new(),
                    lobby_state: crate::protocol::LobbyState::Lobby,
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Joined),
                }),
            )),
            Some(room_id),
        ),
        (
            "correlated spectator leave",
            correlated(crate::protocol::RoomOperationResult::SpectatorLeft {
                room_id: Some(room_id),
                room_code: Some("ABC123".to_string()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: Vec::new(),
            }),
            None,
        ),
    ]
}

pub(super) fn is_data_message(message: &ServerMessage) -> bool {
    message.text_game_data().is_some()
        || matches!(
            message,
            ServerMessage::GameDataBinary { .. } | ServerMessage::AddressedGameDataBinary { .. }
        )
}

fn push_message(
    state: &mut QueueState,
    lane: Lane,
    message: Arc<ServerMessage>,
    delivery_class: Option<DeliveryClass>,
    metadata: Option<DataDeliveryMetadata>,
) {
    let queued = QueuedOutbound {
        payload: OutboundPayload::Message(message),
        delivery_class,
        metadata,
        enqueued_at: Instant::now(),
        generation: state.enqueue_generation,
        transition_barrier: false,
    };
    match lane {
        Lane::Legacy => push_data_row(&mut state.legacy, queued),
        Lane::Control => {
            let trailing_current_report = state.control.back().is_some_and(|trailing| {
                trailing.generation == state.enqueue_generation
                    && matches!(&trailing.payload, OutboundPayload::DeliveryReport(_))
            });
            if trailing_current_report {
                if let Some(position) = state.control.len().checked_sub(1) {
                    state.control.insert(position, queued);
                } else {
                    state.control.push_back(queued);
                }
            } else {
                state.control.push_back(queued);
            }
        }
        Lane::Data => push_data_row(&mut state.data, queued),
    }
    state.refresh_capacity_availability(lane);
}

/// Append a row to a data or legacy lane. A lane keeps its capacity for the
/// connection's life, and a `VecDeque`'s first allocation would hold four
/// rows; most connections never queue a second row before the writer takes
/// the first, so the first allocation holds one (#2019). A second row grows
/// the lane as before.
fn push_data_row(lane: &mut VecDeque<QueuedOutbound>, row: QueuedOutbound) {
    if lane.capacity() == 0 {
        lane.reserve_exact(1);
    }
    lane.push_back(row);
}

fn push_data(
    state: &mut QueueState,
    lane: DataLane,
    data: OutboundData,
    effective_class: DeliveryClass,
) {
    push_data_arrived_at(state, lane, data, effective_class, Instant::now());
}

/// Queue data that inherits an earlier arrival instant.
///
/// A superseding `Latest` value continues its key's pendency rather than
/// starting a new one: the batched writer releases a `Latest` front once it has
/// waited `batch_interval`, so stamping each successor with `Instant::now()`
/// would restart that window on every supersede and a key updated faster than
/// the interval would never reach the socket.
fn push_data_arrived_at(
    state: &mut QueueState,
    lane: DataLane,
    data: OutboundData,
    effective_class: DeliveryClass,
    arrival: Instant,
) {
    let payload = if data.delivery.relay_frame_cache().is_some() {
        OutboundPayload::Data(data.delivery)
    } else {
        let (message, _) = data.delivery.into_parts();
        OutboundPayload::Message(message)
    };
    let queued = QueuedOutbound {
        payload,
        delivery_class: Some(effective_class),
        metadata: data.metadata,
        enqueued_at: arrival,
        generation: state.enqueue_generation,
        transition_barrier: false,
    };
    if effective_class == DeliveryClass::Reliable {
        match lane {
            DataLane::Legacy => {
                state.oldest_reliable_legacy.get_or_insert(arrival);
            }
            DataLane::Classified => {
                state.oldest_reliable_data.get_or_insert(arrival);
            }
        }
    }
    let capacity_lane = match lane {
        DataLane::Legacy => {
            push_data_row(&mut state.legacy, queued);
            Lane::Legacy
        }
        DataLane::Classified => {
            push_data_row(&mut state.data, queued);
            Lane::Data
        }
    };
    state.refresh_capacity_availability(capacity_lane);
}

fn oldest_volatile_position(data: &VecDeque<QueuedOutbound>, generation: u64) -> Option<usize> {
    data.iter().position(|queued| {
        queued.generation == generation
            && queued.metadata.map(|metadata| metadata.class) == Some(DeliveryClass::Volatile)
    })
}

fn enqueue_gap_report(state: &mut QueueState, gap: DeliveryGap) {
    let generation = state.enqueue_generation;
    let counters = state.delivery_counters();
    if let Some(QueuedOutbound {
        payload: OutboundPayload::DeliveryReport(report),
        generation: report_generation,
        ..
    }) = state.control.back_mut()
    {
        if *report_generation == generation && try_append_gap(report, &gap) {
            report.per_class = counters;
            return;
        }
    }
    enqueue_delivery_report(state, vec![gap]);
}

fn can_record_gap(state: &QueueState, gap: &DeliveryGap) -> bool {
    let can_append = state.control.back().is_some_and(|queued| {
        queued.generation == state.enqueue_generation
            && matches!(
                &queued.payload,
                OutboundPayload::DeliveryReport(report) if report_can_append(report, gap)
            )
    });
    can_append
        || state
            .control
            .len()
            .saturating_add(state.barriers.len())
            .saturating_add(state.reserved_control)
            < state.control_capacity
}

fn report_can_append(report: &DeliveryReportPayload, gap: &DeliveryGap) -> bool {
    report
        .gaps
        .last()
        .is_some_and(|previous| gaps_merge(previous, gap))
        || report.gaps.len() < DELIVERY_REPORT_MAX_GAPS
}

fn try_append_gap(report: &mut DeliveryReportPayload, gap: &DeliveryGap) -> bool {
    append_gap(&mut report.gaps, gap)
}

/// The single merge rule for exact gap ranges: extend the trailing range when
/// it is adjacent or overlapping ([`gaps_merge`]), otherwise start a new range
/// while the bounded report still has room. Shared by the queue's own gap
/// reports and by the writer's pending unsupported-format report so both
/// coalesce identically.
fn append_gap(gaps: &mut Vec<DeliveryGap>, gap: &DeliveryGap) -> bool {
    if let Some(previous) = gaps.last_mut() {
        if gaps_merge(previous, gap) {
            previous.from_seq = previous.from_seq.min(gap.from_seq);
            previous.to_seq = previous.to_seq.max(gap.to_seq);
            return true;
        }
    }
    if gaps.len() >= DELIVERY_REPORT_MAX_GAPS {
        return false;
    }
    gaps.push(gap.clone());
    true
}

fn gaps_merge(left: &DeliveryGap, right: &DeliveryGap) -> bool {
    left.from_player == right.from_player
        && left.epoch == right.epoch
        && left.reason == right.reason
        && right.from_seq <= left.to_seq.saturating_add(1)
        && left.from_seq <= right.to_seq.saturating_add(1)
}

fn enqueue_delivery_report(state: &mut QueueState, gaps: Vec<DeliveryGap>) {
    state.control.push_back(QueuedOutbound {
        payload: OutboundPayload::DeliveryReport(Box::new(DeliveryReportPayload {
            per_class: state.delivery_counters(),
            gaps,
        })),
        delivery_class: None,
        metadata: None,
        enqueued_at: Instant::now(),
        generation: state.enqueue_generation,
        transition_barrier: false,
    });
    state.refresh_capacity_availability(Lane::Control);
}

fn max_counters(
    left: DeliveryCountersByClass,
    right: DeliveryCountersByClass,
) -> DeliveryCountersByClass {
    DeliveryCountersByClass {
        reliable: crate::protocol::ReliableDeliveryCounters {
            delivered: left.reliable.delivered.max(right.reliable.delivered),
            abandoned: left.reliable.abandoned.max(right.reliable.abandoned),
            unsupported_format: left
                .reliable
                .unsupported_format
                .max(right.reliable.unsupported_format),
        },
        latest: crate::protocol::LatestDeliveryCounters {
            delivered: left.latest.delivered.max(right.latest.delivered),
            superseded: left.latest.superseded.max(right.latest.superseded),
            dropped_full: left.latest.dropped_full.max(right.latest.dropped_full),
            abandoned: left.latest.abandoned.max(right.latest.abandoned),
            unsupported_format: left
                .latest
                .unsupported_format
                .max(right.latest.unsupported_format),
        },
        volatile: crate::protocol::VolatileDeliveryCounters {
            delivered: left.volatile.delivered.max(right.volatile.delivered),
            dropped: left.volatile.dropped.max(right.volatile.dropped),
            abandoned: left.volatile.abandoned.max(right.volatile.abandoned),
            unsupported_format: left
                .volatile
                .unsupported_format
                .max(right.volatile.unsupported_format),
        },
    }
}

/// Class order of the per-class counts in
/// [`OutboundReceiver::record_written_by_class`].
pub(crate) const WRITTEN_CLASS_ORDER: [DeliveryClass; 3] = [
    DeliveryClass::Reliable,
    DeliveryClass::Latest,
    DeliveryClass::Volatile,
];

fn increment_delivered(counters: &mut DeliveryCountersByClass, class: DeliveryClass, count: u64) {
    match class {
        DeliveryClass::Reliable => {
            counters.reliable.delivered = counters.reliable.delivered.saturating_add(count)
        }
        DeliveryClass::Latest => {
            counters.latest.delivered = counters.latest.delivered.saturating_add(count)
        }
        DeliveryClass::Volatile => {
            counters.volatile.delivered = counters.volatile.delivered.saturating_add(count)
        }
    }
}

fn increment_abandoned(counters: &mut DeliveryCountersByClass, class: DeliveryClass, count: u64) {
    match class {
        DeliveryClass::Reliable => {
            counters.reliable.abandoned = counters.reliable.abandoned.saturating_add(count)
        }
        DeliveryClass::Latest => {
            counters.latest.abandoned = counters.latest.abandoned.saturating_add(count)
        }
        DeliveryClass::Volatile => {
            counters.volatile.abandoned = counters.volatile.abandoned.saturating_add(count)
        }
    }
}

fn increment_unsupported(counters: &mut DeliveryCountersByClass, class: DeliveryClass) {
    match class {
        DeliveryClass::Reliable => {
            counters.reliable.unsupported_format =
                counters.reliable.unsupported_format.saturating_add(1)
        }
        DeliveryClass::Latest => {
            counters.latest.unsupported_format =
                counters.latest.unsupported_format.saturating_add(1)
        }
        DeliveryClass::Volatile => {
            counters.volatile.unsupported_format =
                counters.volatile.unsupported_format.saturating_add(1)
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "outbound_queue_tests.rs"]
mod tests;
