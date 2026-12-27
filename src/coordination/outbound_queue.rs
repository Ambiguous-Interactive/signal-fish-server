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
    #[cfg(test)]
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

    #[cfg(test)]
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
    counters: DeliveryCountersByClass,
    /// The counter frontier successfully written and flushed to the socket.
    ///
    /// A queued report is stamped against this frontier immediately before its
    /// socket write and advances it only after that write succeeds. A cancelled
    /// or failed write therefore cannot influence any later report.
    wire_counters: DeliveryCountersByClass,
    pending_unsupported: PendingUnsupported,
    enqueue_generation: u64,
    receive_generation: u64,
    active_room: Option<RoomId>,
    data_capacity: usize,
    control_capacity: usize,
    /// When each lane most recently became non-full and then stayed non-full.
    /// A refill to capacity clears the timestamp; later pops while capacity is
    /// already available preserve the original transition instant.
    capacity_available_since: [Option<Instant>; 3],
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
        let now = Instant::now();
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
            counters: DeliveryCountersByClass::default(),
            wire_counters: DeliveryCountersByClass::default(),
            pending_unsupported: PendingUnsupported::default(),
            enqueue_generation: 0,
            receive_generation: 0,
            active_room: None,
            data_capacity,
            control_capacity,
            capacity_available_since: [Some(now); 3],
        }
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
        let Some(available_since) = self.capacity_available_since.get_mut(lane.index()) else {
            tracing::error!(?lane, "outbound queue lane is missing capacity state");
            return;
        };
        if available {
            if available_since.is_none() {
                *available_since = Some(Instant::now());
            }
        } else {
            *available_since = None;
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
#[derive(Debug, Default)]
struct MemberIndexes {
    entries: Vec<(u64, u32)>,
}

impl MemberIndexes {
    fn record(&mut self, generation: u64, index: u32) {
        // A record for this or an older generation forgets the newer ones:
        // they were rolled back.
        self.entries.retain(|(recorded, _)| *recorded < generation);
        self.entries.push((generation, index));
        let excess = self.entries.len().saturating_sub(MEMBER_INDEX_GENERATIONS);
        self.entries.drain(..excess);
    }

    fn get(&self, generation: u64) -> Option<u32> {
        self.entries
            .iter()
            .find(|(recorded, _)| *recorded == generation)
            .map(|(_, index)| *index)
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
    unsupported_notices: Mutex<UnsupportedNoticeLimiter>,
    data_capacity: usize,
    control_capacity: usize,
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

    fn capacity(&self, lane: Lane) -> usize {
        match lane {
            Lane::Legacy | Lane::Data => self.data_capacity,
            Lane::Control => self.control_capacity,
        }
    }

    fn has_capacity(&self, state: &QueueState, lane: Lane) -> bool {
        state.lane_len_with_reservations(lane) < self.capacity(lane)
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
                .get(self.lane.index())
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
    #[cfg(test)]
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
#[cfg(test)]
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
        unsupported_notices: Mutex::new(UnsupportedNoticeLimiter::default()),
        data_capacity,
        control_capacity,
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
        increment_abandoned(&mut state.counters, class, count);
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
            if !can_record_gap(&state, self.shared.control_capacity, &gap) {
                return self.fail_accountability(state, data);
            }
            state.data.remove(position);
            state.counters.latest.superseded = state.counters.latest.superseded.saturating_add(1);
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
            if !can_record_gap(&state, self.shared.control_capacity, &gap) {
                return self.fail_accountability(state, data);
            }
            state.data.remove(position);
            state.counters.volatile.dropped = state.counters.volatile.dropped.saturating_add(1);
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
            if !can_record_gap(&state, self.shared.control_capacity, &gap) {
                return self.fail_accountability(state, data);
            }
            state.counters.latest.dropped_full =
                state.counters.latest.dropped_full.saturating_add(1);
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
        if !can_record_gap(&state, self.shared.control_capacity, &gap) {
            return self.fail_accountability(state, data);
        }

        state.counters.volatile.dropped = state.counters.volatile.dropped.saturating_add(1);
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
        increment_abandoned(&mut state.counters, data.class(), 1);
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
        let counters = state.counters;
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
        let available = self.shared.control_capacity.saturating_sub(occupied);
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
    #[cfg(test)]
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
        increment_delivered(&mut state.counters, class, 1);
        drop(state);
        self.shared.record_delivered(class);
    }

    /// Count one coalesced write under one queue lock. `written` holds the
    /// frames written per class, in [`WRITTEN_CLASS_ORDER`] order. The result
    /// equals one [`Self::record_written`] call per frame.
    pub(crate) fn record_written_by_class(&self, written: [u64; 3]) {
        let mut state = self.shared.state();
        for (class, count) in WRITTEN_CLASS_ORDER.into_iter().zip(written) {
            increment_delivered(&mut state.counters, class, count);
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
        increment_abandoned(&mut state.counters, class, count);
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
        increment_unsupported(&mut state.counters, metadata.class);
        self.shared.record_unsupported(metadata.class);
        // A recipient that never negotiated v3 receives no `DeliveryReport` at
        // all, so nothing may accumulate for it: the pending buffer must stay
        // empty or a later flush would emit a v3-only frame on a v2 wire.
        if !self.shared.v3() {
            return true;
        }
        let gap = metadata.gap(DeliveryGapReason::UnsupportedFormat);
        state.pending_unsupported.append(&gap, metadata.class)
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
        state.pending_unsupported.append(&gap, metadata.class)
    }

    /// Whether unsupported-format ranges are waiting for their report. That
    /// report goes before any other frame, so the coalesced writer leaves
    /// such a write to the single-item path.
    pub(crate) fn has_pending_unsupported_report(&self) -> bool {
        !self.shared.state().pending_unsupported.is_empty()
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
        state.pending_unsupported.peek(state.wire_counters)
    }

    /// Stamp a queued report against the last counter frontier successfully
    /// sent and flushed to the socket, without advancing that frontier.
    pub(crate) fn prepare_report_for_wire(&self, report: &mut DeliveryReportPayload) {
        let state = self.shared.state();
        report.per_class = max_counters(report.per_class, state.wire_counters);
        // `state.counters` may already count omissions that are still pending
        // (they are counted when discovered, reported when their coalesced range
        // reaches the wire), so clamp unsupported-format counters to the
        // frontier whose exact ranges were already written. The writer flushes
        // the pending ranges immediately after this report.
        report.per_class.reliable.unsupported_format =
            state.wire_counters.reliable.unsupported_format;
        report.per_class.latest.unsupported_format = state.wire_counters.latest.unsupported_format;
        report.per_class.volatile.unsupported_format =
            state.wire_counters.volatile.unsupported_format;
    }

    /// Advance the successful socket-write frontier after a queued report
    /// send/flush succeeds.
    pub(crate) fn confirm_report_written(&self, per_class: DeliveryCountersByClass) {
        let mut state = self.shared.state();
        state.wire_counters = max_counters(state.wire_counters, per_class);
    }

    /// Retire the ranges a written report carried and advance the wire frontier
    /// by exactly the omissions it accounted for.
    pub fn commit_pending_unsupported_report(&self, report: &DeliveryReportPayload) {
        let mut state = self.shared.state();
        state.pending_unsupported.commit(report);
        state.wire_counters = max_counters(state.wire_counters, report.per_class);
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
        self.shared.state().pending_unsupported.flush_deadline()
    }

    pub(crate) fn record_unsupported_class(&self, class: DeliveryClass) {
        let mut state = self.shared.state();
        increment_unsupported(&mut state.counters, class);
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

#[cfg(test)]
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
    let counters = state.counters;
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

fn can_record_gap(state: &QueueState, control_capacity: usize, gap: &DeliveryGap) -> bool {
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
            < control_capacity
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
            per_class: state.counters,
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// #2057: only a compact recipient with at least one codec reads codec
    /// profiles.
    #[test]
    fn only_a_compact_recipient_with_a_codec_reads_codecs() {
        let compact = RecipientWireProfile::compact(GameDataEncoding::MessagePack);
        assert!(!compact.reads_codecs());
        let codecs = RecipientWireProfile {
            codecs: GameDataCodecSet::all(),
            ..compact
        };
        assert!(codecs.reads_codecs());
        assert!(!RecipientWireProfile {
            compact: false,
            ..codecs
        }
        .reads_codecs());
    }

    fn message(id: u64) -> Arc<ServerMessage> {
        Arc::new(ServerMessage::Error {
            message: id.to_string(),
            error_code: None,
        })
    }

    fn relay_stats() -> Arc<ServerMessage> {
        Arc::new(ServerMessage::RelayStats {
            interval_ms: 1_000,
            sent_to_you: 0,
            dropped_for_you: 0,
            backpressure_events: 0,
        })
    }

    #[tokio::test]
    async fn zero_capacities_are_normalized_to_one_slot_per_lane() {
        let (tx, mut rx) = channel(0, 0);
        assert_eq!(rx.shared.data_capacity, 1);
        assert_eq!(rx.shared.control_capacity, 1);

        tx.try_enqueue_control(message(1)).unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);

        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 1))
            .unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    }

    #[test]
    fn counter_underflow_is_contained_at_zero() {
        let mut counter = 0;
        decrement_counter(&mut counter, "test_counter");
        assert_eq!(counter, 0);
    }

    fn data(id: u64, class: DeliveryClass, key: Option<u32>, seq: u64) -> OutboundData {
        data_with_epoch(id, class, key, 1, seq)
    }

    fn data_with_epoch(
        id: u64,
        class: DeliveryClass,
        key: Option<u32>,
        epoch: u32,
        seq: u64,
    ) -> OutboundData {
        data_for(id, class, key, epoch, seq, 1, 2)
    }

    /// Generalizes [`data_with_epoch`] so negative-composition tests can vary
    /// the stream owner and room independently of the queue under test.
    fn data_for(
        id: u64,
        class: DeliveryClass,
        key: Option<u32>,
        epoch: u32,
        seq: u64,
        from_player: u128,
        room_id: u128,
    ) -> OutboundData {
        OutboundData::new(
            Arc::new(ServerMessage::GameData {
                from_player: PlayerId::from_u128(from_player),
                data: json!({ "id": id }),
                seq: Some(seq),
                epoch: Some(epoch),
                class: Some(class),
                key,
                sender_index: None,
            }),
            DataDeliveryMetadata {
                class,
                key,
                from_player: PlayerId::from_u128(from_player),
                room_id: RoomId::from_u128(room_id),
                epoch,
                seq,
            },
        )
    }

    fn message_id(queued: &QueuedOutbound) -> u64 {
        match &queued.payload {
            OutboundPayload::Message(message) => match message.as_ref() {
                ServerMessage::Error { message, .. } => message.parse().unwrap(),
                ServerMessage::GameData { data, .. } => data["id"].as_u64().unwrap(),
                other => panic!("unexpected message: {other:?}"),
            },
            OutboundPayload::Data(delivery) => match delivery.message() {
                ServerMessage::GameData { data, .. } => data["id"].as_u64().unwrap(),
                other => panic!("unexpected data message: {other:?}"),
            },
            OutboundPayload::DeliveryReport(_) => panic!("expected message"),
        }
    }

    fn report(queued: QueuedOutbound) -> DeliveryReportPayload {
        match queued.payload {
            OutboundPayload::DeliveryReport(report) => *report,
            other => panic!("expected report, got {other:?}"),
        }
    }

    /// Drains a closed queue to its terminal `None`, collecting every payload
    /// (data, controls, barriers, and reports) in pop order.
    async fn drain_to_end(rx: &mut OutboundReceiver) -> Vec<QueuedOutbound> {
        let mut items = Vec::new();
        while let Some(item) = rx.recv().await.unwrap() {
            items.push(item);
        }
        items
    }

    #[tokio::test]
    async fn pre_v3_uses_one_fifo_and_backpressures_every_class() {
        let (tx, mut rx) = channel(2, 1);
        tx.try_enqueue_control(message(1)).unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 1))
            .unwrap();
        assert!(matches!(
            tx.try_enqueue_control(message(3)),
            Err(TryEnqueueError::Full(_, _))
        ));
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    }

    #[test]
    fn receiver_retains_negotiated_projection_after_registration_sender_drops() {
        let (tx, rx) = channel(1, 1);
        tx.set_protocol_version(3);
        tx.set_game_data_format(GameDataEncoding::MessagePack);
        drop(tx);

        assert!(rx.supports_v3());
        assert_eq!(rx.game_data_format(), GameDataEncoding::MessagePack);
    }

    #[tokio::test]
    async fn v3_control_is_strictly_prioritized_over_data() {
        let (tx, mut rx) = channel(4, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.try_enqueue_control(message(9)).unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 9);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    }

    fn binary_data(id: u8, encoding: GameDataEncoding, seq: u64) -> OutboundData {
        let from_player = PlayerId::from_u128(1);
        OutboundData::new(
            Arc::new(ServerMessage::GameDataBinary {
                from_player,
                encoding,
                payload: bytes::Bytes::from(vec![id]),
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
                room_id: RoomId::from_u128(2),
                epoch: 1,
                seq,
            },
        )
    }

    /// Reliable game data on the shared relay carrier, which the queue keeps
    /// as an `OutboundPayload::Data` item.
    fn relay_data(id: u64, seq: u64) -> OutboundData {
        let plain = data(id, DeliveryClass::Reliable, None, seq);
        let delivery = DeliveryMessage::shared_relay(Arc::new(plain.delivery.message().clone()));
        assert!(
            delivery.relay_frame_cache().is_some(),
            "game data must get a relay frame cache"
        );
        OutboundData::from_delivery(delivery, plain.metadata)
    }

    /// Everything that identifies a popped item, except its enqueue time.
    fn describe(item: &QueuedOutbound) -> String {
        let payload = match &item.payload {
            OutboundPayload::Message(message) => format!("message {message:?}"),
            OutboundPayload::Data(delivery) => format!("data {:?}", delivery.message()),
            OutboundPayload::DeliveryReport(report) => format!("report {report:?}"),
        };
        format!(
            "{payload} class={:?} generation={} barrier={}",
            item.class(),
            item.generation,
            item.transition_barrier
        )
    }

    /// One queue script for the coalesced-pop order table.
    struct CoalescibleCase {
        context: &'static str,
        recipient_format: GameDataEncoding,
        script: fn(&OutboundSender),
        /// Length of each coalesced run. A run ends at an item that cannot
        /// join a coalesced write, or at the end of the queue.
        runs: &'static [usize],
    }

    fn coalescible_cases() -> [CoalescibleCase; 9] {
        fn v3_reliable_run(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            for seq in 1..=3 {
                tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
                    .unwrap();
            }
        }
        fn v3_relay_carriers(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            tx.try_enqueue_data(relay_data(1, 1)).unwrap();
            tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
                .unwrap();
            tx.try_enqueue_data(relay_data(3, 3)).unwrap();
        }
        fn v3_control_overtakes_data(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
                .unwrap();
            tx.try_enqueue_control(message(9)).unwrap();
        }
        fn v3_report_heads_the_queue(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
                .unwrap();
            tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
                .unwrap();
        }
        fn v3_generation_barrier(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
                .unwrap();
            tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
                .unwrap();
        }
        fn v3_mixed_carriers(tx: &OutboundSender) {
            tx.set_protocol_version(3);
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_data(binary_data(2, GameDataEncoding::MessagePack, 2))
                .unwrap();
            tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
                .unwrap();
        }
        fn v2_fifo(tx: &OutboundSender) {
            tx.try_enqueue_control(message(1)).unwrap();
            tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
                .unwrap();
            tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
                .unwrap();
            tx.try_enqueue_control(message(4)).unwrap();
            tx.try_enqueue_data(data(5, DeliveryClass::Volatile, None, 5))
                .unwrap();
        }
        fn legacy_prefix_before_v3_control(tx: &OutboundSender) {
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
                .unwrap();
            tx.set_protocol_version(3);
            tx.try_enqueue_control(message(9)).unwrap();
            tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3))
                .unwrap();
        }
        [
            CoalescibleCase {
                context: "v3 reliable data coalesces to the end of the queue",
                recipient_format: GameDataEncoding::Json,
                script: v3_reliable_run,
                runs: &[3],
            },
            CoalescibleCase {
                context: "shared relay carriers coalesce like plain data",
                recipient_format: GameDataEncoding::Json,
                script: v3_relay_carriers,
                runs: &[3],
            },
            CoalescibleCase {
                context: "v3 control is written alone before older data",
                recipient_format: GameDataEncoding::Json,
                script: v3_control_overtakes_data,
                runs: &[0, 2],
            },
            CoalescibleCase {
                context: "a queued delivery report is never coalesced",
                recipient_format: GameDataEncoding::Json,
                script: v3_report_heads_the_queue,
                runs: &[0, 2],
            },
            CoalescibleCase {
                context: "a run stops at the generation barrier",
                recipient_format: GameDataEncoding::Json,
                script: v3_generation_barrier,
                runs: &[1, 1],
            },
            CoalescibleCase {
                context: "binary data in another format ends the run",
                recipient_format: GameDataEncoding::Json,
                script: v3_mixed_carriers,
                runs: &[1, 1],
            },
            CoalescibleCase {
                context: "binary data in the recipient format joins the run",
                recipient_format: GameDataEncoding::MessagePack,
                script: v3_mixed_carriers,
                runs: &[3],
            },
            CoalescibleCase {
                context: "pre-v3 FIFO coalesces only data between controls",
                recipient_format: GameDataEncoding::Json,
                script: v2_fifo,
                runs: &[0, 2, 1],
            },
            CoalescibleCase {
                context: "the legacy prefix drains before v3 priority control",
                recipient_format: GameDataEncoding::Json,
                script: legacy_prefix_before_v3_control,
                runs: &[2, 1],
            },
        ]
    }

    /// A coalesced run takes exactly the items `try_recv` would return next,
    /// in the same order, and stops only at an item it cannot take. Draining
    /// with coalesced runs plus one `try_recv` between them gives the same
    /// sequence as draining with `try_recv` alone.
    #[tokio::test]
    async fn coalesced_runs_keep_the_unbatched_order() {
        for case in coalescible_cases() {
            let context = case.context;
            let (tx, mut unbatched) = channel(8, 8);
            (case.script)(&tx);
            drop(tx);
            let mut expected = Vec::new();
            loop {
                match unbatched.try_recv() {
                    Ok(item) => expected.push(describe(&item)),
                    Err(TryReceiveError::Disconnected) => break,
                    Err(error) => panic!("{context}: unbatched drain failed: {error:?}"),
                }
            }

            let (tx, mut coalesced) = channel(8, 8);
            (case.script)(&tx);
            drop(tx);
            let mut observed = Vec::new();
            let mut runs = Vec::new();
            loop {
                let mut run = 0;
                while let Some(item) = coalesced
                    .try_recv_coalescible(case.recipient_format)
                    .unwrap_or_else(|error| panic!("{context}: coalesced pop failed: {error:?}"))
                {
                    observed.push(describe(&item));
                    run += 1;
                }
                runs.push(run);
                match coalesced.try_recv() {
                    Ok(item) => {
                        assert!(
                            !item.is_coalescible(case.recipient_format),
                            "{context}: a run stopped before an item it can take: {}",
                            describe(&item)
                        );
                        observed.push(describe(&item));
                    }
                    Err(TryReceiveError::Disconnected) => break,
                    Err(error) => panic!("{context}: unbatched pop failed: {error:?}"),
                }
            }
            assert_eq!(observed, expected, "{context}: pop order");
            assert_eq!(runs, case.runs, "{context}: coalesced run lengths");
        }
    }

    /// A coalesced pop releases the same queue state as `try_recv`: the
    /// reliable deadline head moves to the next reliable row, and a producer
    /// parked on the full data lane wakes and takes the free slot.
    #[tokio::test(start_paused = true)]
    async fn coalesced_pop_releases_capacity_and_reliable_age() {
        let (tx, rx) = channel(2, 2);
        tx.set_protocol_version(3);
        let first_at = Instant::now();
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tokio::time::advance(Duration::from_millis(5)).await;
        let second_at = Instant::now();
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        assert!(matches!(
            tx.try_enqueue_data(data(3, DeliveryClass::Reliable, None, 3)),
            Err(TryEnqueueError::Full(_, _))
        ));
        assert_eq!(rx.oldest_reliable_enqueued_at(), Some(first_at));
        // A scoped producer for the room in `data` parks on the full lane.
        rx.shared.state().active_room = Some(RoomId::from_u128(2));
        let mut parked =
            Box::pin(tx.enqueue_data_scoped(data(3, DeliveryClass::Reliable, None, 3), 0));
        assert!(
            futures_util::poll!(parked.as_mut()).is_pending(),
            "the full data lane parks the producer"
        );

        let popped = rx
            .try_recv_coalescible(GameDataEncoding::Json)
            .unwrap()
            .expect("reliable game data is coalescible");
        assert_eq!(message_id(&popped), 1);
        assert_eq!(
            rx.oldest_reliable_enqueued_at(),
            Some(second_at),
            "the reliable deadline head moves to the next reliable row"
        );
        let outcome = tokio::time::timeout(Duration::from_secs(1), parked)
            .await
            .expect("the coalesced pop wakes the parked producer")
            .expect("the woken producer enqueues");
        assert!(outcome.enqueued);
    }

    /// A producer-side accountability breach stops the coalesced pop, as it
    /// stops `try_recv`, and leaves the queued data in place.
    #[tokio::test]
    async fn coalesced_pop_refuses_after_an_accountability_breach() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let state = tx.shared.state();
        assert!(matches!(
            tx.fail_accountability(state, data(2, DeliveryClass::Latest, Some(7), 2)),
            Err(TryEnqueueError::AccountabilityUnavailable(_))
        ));

        let coalesced = rx.try_recv_coalescible(GameDataEncoding::Json);
        assert!(
            matches!(coalesced, Err(TryReceiveError::AccountabilityFailed)),
            "the breach must stop the coalesced pop: {coalesced:?}"
        );
        let unbatched = rx.try_recv();
        assert!(
            matches!(unbatched, Err(TryReceiveError::AccountabilityFailed)),
            "the breach must stop the unbatched pop: {unbatched:?}"
        );
        assert_eq!(rx.len(), 1, "a refused pop leaves the data queued");
    }

    /// One batch count equals one `record_written` call per frame, in both the
    /// queue counters and the server metrics.
    #[test]
    fn batch_written_counts_equal_per_frame_counts() {
        let per_frame_metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let batch_metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let (_per_frame_tx, per_frame) = channel_with_metrics(1, 1, Arc::clone(&per_frame_metrics));
        let (_batch_tx, batch) = channel_with_metrics(1, 1, Arc::clone(&batch_metrics));

        for _ in 0..3 {
            per_frame.record_written(DeliveryClass::Reliable);
        }
        for _ in 0..2 {
            per_frame.record_written(DeliveryClass::Volatile);
        }
        batch.record_written_by_class([3, 0, 2]);

        let counters = batch.shared.state().counters;
        assert_eq!(counters, per_frame.shared.state().counters);
        assert_eq!(
            (
                counters.reliable.delivered,
                counters.latest.delivered,
                counters.volatile.delivered
            ),
            (3, 0, 2)
        );
        let by_class = batch_metrics.delivery_metrics_by_class();
        assert_eq!(by_class, per_frame_metrics.delivery_metrics_by_class());
        assert_eq!(
            (
                by_class.reliable.delivered,
                by_class.latest.delivered,
                by_class.volatile.delivered
            ),
            (3, 0, 2)
        );
    }

    #[tokio::test]
    async fn transition_fence_orders_old_data_before_new_generation_control() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        tx.try_enqueue_control_scoped(message(2), None, 1).unwrap();

        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert!(matches!(
            rx.recv().await.unwrap().unwrap().payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    }

    #[tokio::test]
    async fn drained_control_lanes_release_their_capacity() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        tx.try_enqueue_control_scoped(message(2), None, 1).unwrap();
        {
            let state = rx.shared.state();
            assert!(state.barriers.capacity() > 0, "the transition is queued");
            assert!(state.control.capacity() > 0, "the control is queued");
        }
        // The barrier lane releases its capacity when the barrier is
        // received, not when a later control row drains.
        let mut barrier_received = false;
        for _ in 0..3 {
            let item = rx.recv().await.unwrap().unwrap();
            if matches!(
                &item.payload,
                OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
            ) {
                let state = rx.shared.state();
                assert_eq!(
                    state.barriers.capacity(),
                    0,
                    "a drained barrier lane keeps capacity"
                );
                assert_eq!(state.control.len(), 1, "the control is still queued");
                barrier_received = true;
            }
        }
        assert!(barrier_received, "the transition was received");
        {
            let state = rx.shared.state();
            assert_eq!(
                state.control.capacity(),
                0,
                "a drained control lane keeps capacity"
            );
            assert!(
                state.data.capacity() > 0,
                "the data lane keeps its capacity for the next delivery"
            );
        }

        // The control-only receive path releases the lane too.
        tx.try_enqueue_control(message(3)).unwrap();
        assert!(rx.shared.state().control.capacity() > 0);
        assert_eq!(message_id(&rx.try_recv_control().unwrap().unwrap()), 3);
        assert_eq!(rx.shared.state().control.capacity(), 0);
    }

    #[tokio::test]
    async fn correlated_success_transitions_advance_scope_and_fence_generations() {
        let wrong_room = RoomId::from_u128(4);
        let cases = correlated_transition_cases();
        let initial_room_transition = Arc::clone(&cases[0].1);

        for (context, transition, target_room) in cases {
            assert_eq!(
                transition_target(transition.as_ref()),
                Some(target_room),
                "{context}: transition target"
            );

            let (tx, mut rx) = channel(4, 4);
            tx.set_protocol_version(3);
            tx.try_enqueue_transition(Arc::clone(&initial_room_transition), 1)
                .unwrap();
            assert!(
                matches!(
                    rx.recv().await.unwrap().unwrap().payload,
                    OutboundPayload::Message(message)
                        if Arc::ptr_eq(&message, &initial_room_transition)
                ),
                "{context}: setup room transition"
            );
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            tx.try_enqueue_transition(Arc::clone(&transition), 2)
                .unwrap();

            assert_eq!(
                tx.try_enqueue_control_scoped(message(90), target_room, 1)
                    .unwrap(),
                EnqueueOutcome::CANCELED,
                "{context}: old generation must be stale"
            );
            assert_eq!(
                tx.try_enqueue_data_scoped(data(91, DeliveryClass::Reliable, None, 91), 1)
                    .unwrap(),
                EnqueueOutcome::CANCELED,
                "{context}: old-generation data must be stale"
            );
            let rejected_room = target_room.map_or(RoomId::from_u128(2), |_| wrong_room);
            assert_eq!(
                tx.try_enqueue_control_scoped(message(92), Some(rejected_room), 2)
                    .unwrap(),
                EnqueueOutcome::CANCELED,
                "{context}: wrong room must be stale"
            );
            assert_eq!(
                tx.try_enqueue_control_scoped(message(2), target_room, 2)
                    .unwrap(),
                EnqueueOutcome::ENQUEUED,
                "{context}: current control scope"
            );

            let current_data = tx
                .try_enqueue_data_scoped(data(3, DeliveryClass::Reliable, None, 2), 2)
                .unwrap();
            assert_eq!(
                current_data,
                if target_room.is_some() {
                    EnqueueOutcome::ENQUEUED
                } else {
                    EnqueueOutcome::CANCELED
                },
                "{context}: current data scope"
            );

            assert_eq!(
                message_id(&rx.recv().await.unwrap().unwrap()),
                1,
                "{context}: old data precedes transition"
            );
            assert!(
                matches!(
                    rx.recv().await.unwrap().unwrap().payload,
                    OutboundPayload::Message(message) if Arc::ptr_eq(&message, &transition)
                ),
                "{context}: transition barrier follows old data"
            );
            assert_eq!(
                message_id(&rx.recv().await.unwrap().unwrap()),
                2,
                "{context}: current control follows transition"
            );
            if target_room.is_some() {
                assert_eq!(
                    message_id(&rx.recv().await.unwrap().unwrap()),
                    3,
                    "{context}: current-room data follows transition"
                );
            }
        }
    }

    #[test]
    fn correlated_failure_does_not_advance_scope_or_generation() {
        let (tx, _rx) = channel(4, 4);
        tx.set_protocol_version(3);
        let initial_room_transition = Arc::clone(&correlated_transition_cases()[0].1);
        tx.try_enqueue_transition(initial_room_transition, 1)
            .unwrap();

        let failure = Arc::new(ServerMessage::room_operation_failed(
            uuid::Uuid::from_u128(9),
            "rejected",
            None,
        ));
        assert_eq!(transition_target(failure.as_ref()), None);
        assert!(matches!(
            tx.try_enqueue_transition(failure, 2),
            Err(TryEnqueueError::InvalidMetadata(_))
        ));
        assert_eq!(
            tx.try_enqueue_data_scoped(data(1, DeliveryClass::Reliable, None, 1), 1)
                .unwrap(),
            EnqueueOutcome::ENQUEUED
        );
        assert_eq!(
            tx.try_enqueue_data_scoped(data(2, DeliveryClass::Reliable, None, 2), 2)
                .unwrap(),
            EnqueueOutcome::CANCELED
        );
    }

    #[test]
    fn stale_generation_is_canceled_even_after_same_scope_transition() {
        let (tx, _rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        assert_eq!(
            tx.try_enqueue_control_scoped(message(9), None, 0).unwrap(),
            EnqueueOutcome::CANCELED
        );
        assert_eq!(
            tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
                .unwrap(),
            EnqueueOutcome::CANCELED
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_control_cannot_hide_old_data_sojourn_age() {
        let (tx, mut rx) = channel(2, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let data_enqueued_at = rx.oldest_enqueued_at().unwrap();

        for id in 2..=4 {
            tokio::time::advance(std::time::Duration::from_secs(1)).await;
            tx.try_enqueue_control(message(id)).unwrap();
            assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), id);
            assert_eq!(rx.oldest_enqueued_at(), Some(data_enqueued_at));
        }
        assert_eq!(
            data_enqueued_at.elapsed(),
            std::time::Duration::from_secs(3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_control_cannot_hide_overtaken_report_sojourn_age() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let dropped = tx
            .try_enqueue_data(data(2, DeliveryClass::Volatile, None, 2))
            .unwrap();
        assert_eq!(
            dropped,
            EnqueueOutcome {
                enqueued: false,
                losses: 1
            }
        );
        let report_enqueued_at = rx.oldest_enqueued_at().unwrap();

        // A report remains at the control-lane tail so later control can be
        // delivered first, and the in-place refills never re-stamp it: its
        // original timestamp stays the oldest-resident observation no matter
        // how often that slot is refilled. (The writer expires the carrier's
        // own write by progress rather than by this age, so a healthy
        // recipient is not evicted for the server's own parking.)
        for id in 3..=5 {
            tokio::time::advance(std::time::Duration::from_secs(1)).await;
            tx.try_enqueue_control(message(id)).unwrap();
            assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), id);
            assert_eq!(rx.oldest_enqueued_at(), Some(report_enqueued_at));
        }

        let report = rx.recv().await.unwrap().unwrap();
        assert!(matches!(report.payload, OutboundPayload::DeliveryReport(_)));
        assert_eq!(report.enqueued_at, report_enqueued_at);
        assert_eq!(
            report_enqueued_at.elapsed(),
            std::time::Duration::from_secs(3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn batching_wait_keeps_latest_data_coalescible() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .unwrap();

        let waiter = tokio::spawn(async move {
            let report = rx
                .recv_batched(4, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            let successor = rx
                .recv_batched(4, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            (report, successor)
        });
        tokio::task::yield_now().await;

        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(10), 2))
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(10)).await;

        let (gap, successor) = waiter.await.unwrap();
        assert_eq!(report(gap).gaps[0].from_seq, 1);
        assert_eq!(message_id(&successor), 2);
    }

    // #1155: draining a full lane must not rescan its tail on every pop.
    #[tokio::test(start_paused = true)]
    async fn batching_phase_work_is_linear_in_queued_rows() {
        // The visit count is exact at each depth, so Miri uses a shallow queue.
        const DEPTH: usize = if cfg!(miri) { 128 } else { 1_024 };
        for (mode, fixed_class) in [
            ("reliable", Some(DeliveryClass::Reliable)),
            ("volatile", Some(DeliveryClass::Volatile)),
            ("latest", Some(DeliveryClass::Latest)),
            ("mixed", None),
        ] {
            let (tx, mut rx) = channel(DEPTH, 4);
            tx.set_protocol_version(3);
            let depth = u64::try_from(DEPTH).unwrap();
            let class_for = |seq| {
                fixed_class.unwrap_or_else(|| {
                    if (seq - 1) % 32 == 0 {
                        DeliveryClass::Latest
                    } else if seq % 2 == 0 {
                        DeliveryClass::Reliable
                    } else {
                        DeliveryClass::Volatile
                    }
                })
            };
            for seq in 1..=depth {
                let class = class_for(seq);
                let key = (class == DeliveryClass::Latest).then_some(u32::try_from(seq).unwrap());
                tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
            }
            let started = Instant::now();
            for seq in 1..=depth {
                if seq % 17 == 0 {
                    tx.try_enqueue_control(message(depth + seq)).unwrap();
                    let control = rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap();
                    assert!(control.is_control());
                    assert_eq!(message_id(&control), depth + seq);
                }
                let item = rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap();
                assert_eq!(message_id(&item), seq);
                assert_eq!(item.class(), Some(class_for(seq)));
            }
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert_eq!(rx.len(), 0);
            let budget = if matches!(
                fixed_class,
                Some(DeliveryClass::Reliable | DeliveryClass::Volatile)
            ) {
                0
            } else {
                DEPTH
            };
            assert!(
                rx.batch_phase_visits <= budget,
                "{mode}: {} phase visits exceed {budget} for {DEPTH} rows",
                rx.batch_phase_visits
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn batching_depth_threshold_stops_at_the_generation_barrier() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        for seq in [2, 3] {
            tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
                .unwrap();
        }
        let interval = Duration::from_millis(16);
        let mut first = Box::pin(rx.recv_batched(2, interval));
        assert!(
            futures_util::poll!(first.as_mut()).is_pending(),
            "future-generation rows cannot complete the current Latest batch"
        );
        tokio::time::advance(interval).await;
        assert_eq!(message_id(&first.await.unwrap().unwrap()), 1);
        let barrier = rx.recv_batched(2, interval).await.unwrap().unwrap();
        assert!(matches!(barrier.payload, OutboundPayload::Message(message)
            if matches!(message.as_ref(), ServerMessage::RoomLeft)));
        let after_barrier = Instant::now();
        for seq in [2, 3] {
            assert_eq!(
                message_id(&rx.recv_batched(2, interval).await.unwrap().unwrap()),
                seq
            );
        }
        assert_eq!(after_barrier.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_batch_deadline_waits_for_queue_progress() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue first latest value");

        let mut waiter = std::pin::pin!(rx.recv_batched(2, std::time::Duration::MAX));
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "an overflowing coalesce deadline must not flush immediately"
        );

        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(11), 2))
            .expect("enqueue enough data to complete the batch");
        let released = waiter
            .await
            .expect("queue remains healthy")
            .expect("batch threshold releases an item");
        assert_eq!(message_id(&released), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_batch_deadline_drains_after_last_sender_drops() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue final latest value");

        let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
        assert!(
            futures_util::poll!(receive.as_mut()).is_pending(),
            "an open producer keeps coalescing active"
        );
        drop(tx);
        let item = receive
            .await
            .expect("queue remains healthy")
            .expect("last-sender wake releases buffered data");
        assert_eq!(message_id(&item), 1);
        assert!(rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue reaches clean EOF")
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_batch_deadline_drains_after_receiver_closes() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue final latest value");

        rx.close();
        let item = rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue remains healthy")
            .expect("receiver close releases buffered data");
        assert_eq!(message_id(&item), 1);
        assert!(rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue reaches clean EOF")
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn pre_v3_data_never_arms_latest_coalescing_deadline() {
        let (tx, mut rx) = channel(4, 4);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue pre-v3 data");

        let item = rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue remains healthy")
            .expect("pre-v3 data releases immediately as reliable FIFO");
        assert_eq!(item.class(), Some(DeliveryClass::Reliable));
        assert_eq!(message_id(&item), 1);
        drop(tx);
        assert!(rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("pre-v3 queue reaches clean EOF")
            .is_none());
    }

    /// The compatibility lane releases every row immediately under the batched
    /// reader too: a class-less transition barrier crosses the generation fence
    /// without ever arming a coalescing window (asserted via the receiver's
    /// private counter), so the next phase's scoped row follows it out
    /// untouched (#444).
    #[tokio::test(start_paused = true)]
    async fn pre_v3_batched_pop_crosses_transition_barrier_and_releases_rows_immediately() {
        let (tx, mut rx) = channel(4, 4);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue pre-v3 data");
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .expect("enqueue pre-v3 transition");
        tx.try_enqueue_control_scoped(message(2), None, 1)
            .expect("enqueue post-transition control");

        let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
        let first = match futures_util::poll!(receive.as_mut()) {
            std::task::Poll::Ready(Ok(Some(item))) => item,
            other => panic!("a pre-v3 front must release immediately: {other:?}"),
        };
        drop(receive);
        assert_eq!(message_id(&first), 1);
        assert_eq!(
            rx.batch_remaining, 0,
            "a pre-v3 pop must never arm a window"
        );

        let barrier = rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue remains healthy")
            .expect("transition barrier crosses the fence");
        assert!(
            barrier.transition_barrier,
            "expected the transition barrier row"
        );
        assert_eq!(
            rx.batch_remaining, 0,
            "crossing the fence must not arm a window"
        );
        assert_eq!(
            message_id(
                &rx.recv_batched(2, std::time::Duration::MAX)
                    .await
                    .expect("queue remains healthy")
                    .expect("post-fence row releases immediately")
            ),
            2
        );
        drop(tx);
        assert!(rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue reaches clean EOF")
            .is_none());
    }

    /// The legacy-lane classing rule is load-bearing now that its Latest arm is
    /// gone (#444): this plants a corrupt `Some(Latest)` row directly in the
    /// lane behind one legitimate row and expects fail-closed behavior from
    /// both consumers — the healthy row still releases, then the queue refuses
    /// every further pop as a terminal accountability breach instead of
    /// guessing FIFO semantics for the corrupted row.
    #[tokio::test(start_paused = true)]
    async fn latest_row_on_legacy_lane_fails_closed_as_accountability_breach() {
        // Each consumer seam maps the internal terminal state to the same
        // public `TryReceiveError::AccountabilityFailed`.
        #[derive(Clone, Copy)]
        enum Consumer {
            Unbatched,
            Batched,
            Coalescible,
        }
        async fn pop(
            rx: &mut OutboundReceiver,
            consumer: Consumer,
        ) -> Result<Option<QueuedOutbound>, TryReceiveError> {
            match consumer {
                Consumer::Unbatched => rx.recv().await,
                Consumer::Batched => rx.recv_batched(2, std::time::Duration::MAX).await,
                Consumer::Coalescible => rx.try_recv_coalescible(GameDataEncoding::Json),
            }
        }
        let consumers = [
            ("unbatched recv", Consumer::Unbatched),
            ("batched recv", Consumer::Batched),
            ("coalescible pop", Consumer::Coalescible),
        ];
        for (context, consumer) in consumers {
            let (tx, mut rx) = channel(4, 4);
            tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
                .expect("enqueue healthy pre-v3 data (forced Reliable)");
            {
                let mut state = rx.shared.state();
                let generation = state.receive_generation;
                state.legacy.push_back(QueuedOutbound {
                    payload: OutboundPayload::Message(message(2)),
                    delivery_class: Some(DeliveryClass::Latest),
                    metadata: None,
                    enqueued_at: Instant::now(),
                    generation,
                    transition_barrier: false,
                });
            }

            let healthy = pop(&mut rx, consumer)
                .await
                .unwrap_or_else(|error| {
                    panic!("{context}: queue remains healthy before the corrupt front: {error:?}")
                })
                .unwrap_or_else(|| {
                    panic!("{context}: rows ahead of the corrupt row are unaffected")
                });
            assert_eq!(message_id(&healthy), 1, "{context}");

            let terminal = pop(&mut rx, consumer).await;
            assert!(
                matches!(terminal, Err(TryReceiveError::AccountabilityFailed)),
                "{context}: the corrupt Latest front must fail the queue closed: {terminal:?}"
            );
            let sticky = pop(&mut rx, consumer).await;
            assert!(
                matches!(sticky, Err(TryReceiveError::AccountabilityFailed)),
                "{context}: terminal failure must be sticky: {sticky:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unrepresentable_batch_deadline_waits_for_last_permit() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .expect("enqueue final latest value");
        let permit = tx
            .try_reserve_control()
            .expect("reserve producer capability");
        drop(tx);

        let mut receive = Box::pin(rx.recv_batched(2, std::time::Duration::MAX));
        assert!(
            futures_util::poll!(receive.as_mut()).is_pending(),
            "an outstanding permit keeps coalescing open after the last sender drops"
        );
        drop(permit);
        let item = receive
            .await
            .expect("queue remains healthy")
            .expect("final permit wake drains buffered data");
        assert_eq!(message_id(&item), 1);
        assert!(rx
            .recv_batched(2, std::time::Duration::MAX)
            .await
            .expect("queue reaches EOF after final permit")
            .is_none());
    }

    /// A `Latest` key that is superseded faster than `batch_interval` must
    /// still reach the socket. The coalesce window measures how long the KEY has
    /// been pending, not how long the newest value has been: restarting it on
    /// every supersede starves state sync indefinitely while still spending a
    /// `DeliveryReport` frame per update.
    #[tokio::test(start_paused = true)]
    async fn continuously_superseded_latest_key_still_reaches_the_socket() {
        let batch_interval = std::time::Duration::from_millis(16);
        let supersede_gap = std::time::Duration::from_millis(8);
        let (tx, mut rx) = channel(8, 64);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .unwrap();

        let started = Instant::now();
        let mut delivered_data = Vec::new();
        for seq in 2..=20u64 {
            tokio::time::advance(supersede_gap).await;
            tx.try_enqueue_data(data(seq, DeliveryClass::Latest, Some(10), seq))
                .unwrap();
            // Drain everything releasable at this instant without advancing the
            // clock, so only the coalesce rule decides what reaches the socket.
            loop {
                let mut receive = std::pin::pin!(rx.recv_batched(10, batch_interval));
                match futures_util::poll!(receive.as_mut()) {
                    std::task::Poll::Ready(Ok(Some(item))) => {
                        if item.class() == Some(DeliveryClass::Latest) {
                            delivered_data.push((message_id(&item), Instant::now()));
                        }
                    }
                    std::task::Poll::Ready(other) => panic!("queue ended early: {other:?}"),
                    std::task::Poll::Pending => break,
                }
            }
        }

        // The key is pending for the whole run, so no value may wait longer than
        // one coalesce window past the instant its key became pending. Bounding
        // the gap BETWEEN releases (rather than counting them) states exactly
        // that: a release, the next enqueue that reopens the window, and that
        // window elapsing.
        let max_wait = batch_interval + supersede_gap;
        let mut previous = started;
        for (id, released_at) in &delivered_data {
            let waited = released_at.duration_since(previous);
            assert!(
                waited <= max_wait,
                "value {id} left the key unsent for {waited:?} (bound {max_wait:?}): {delivered_data:?}"
            );
            previous = *released_at;
        }
        assert!(
            !delivered_data.is_empty() && previous.elapsed() <= max_wait,
            "the key must still be reaching the socket when the run ends: {delivered_data:?}"
        );
        // ...and the window must still coalesce. Under the paused clock the
        // cadence is exact: a value is released one window after its key became
        // pending, and the next enqueue reopens the window, so releases are
        // `batch_interval + supersede_gap` apart. A regression that abandons
        // coalescing — releasing on every supersede, spending exactly the
        // per-update frame the window exists to avoid — exceeds this.
        let elapsed = supersede_gap.saturating_mul(19);
        let max_releases = elapsed.as_millis() / max_wait.as_millis() + 1;
        assert!(
            delivered_data.len() as u128 <= max_releases,
            "the coalesce window must still hold values back: {} releases over {elapsed:?} \
             (at most {max_releases} at one per {max_wait:?})",
            delivered_data.len()
        );
    }

    /// Regression: issue #198 — the outbound batch timer must never delay
    /// latency-sensitive traffic. Only `Latest` waits for a fuller batch (to
    /// coalesce); `Reliable` and `Volatile` are released immediately, on both
    /// the pre-v3 legacy FIFO lane and the v3 data lane. Under the paused clock
    /// an idle-hold shows up as elapsed virtual time; the release must be
    /// instantaneous (`Duration::ZERO`).
    #[tokio::test(start_paused = true)]
    async fn regression_198_latency_sensitive_data_bypasses_batch_timer() {
        for v3 in [false, true] {
            for class in [DeliveryClass::Reliable, DeliveryClass::Volatile] {
                let (tx, mut rx) = channel(4, 4);
                if v3 {
                    tx.set_protocol_version(3);
                }
                tx.try_enqueue_data(data(1, class, None, 1)).unwrap();

                let started = Instant::now();
                let item = rx
                    .recv_batched(10, std::time::Duration::from_millis(16))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(message_id(&item), 1);
                assert_eq!(
                    started.elapsed(),
                    std::time::Duration::ZERO,
                    "class {class:?} (v3={v3}) must not be held by the 16ms batch timer (#198)"
                );
            }
        }
    }

    /// Regression: issue #198 refinement — a `Reliable` release must not start a
    /// batch, so a `Latest` queued behind it keeps its own coalesce wait instead
    /// of riding out immediately. Proves the batch is armed only by a `Latest`
    /// front.
    #[tokio::test(start_paused = true)]
    async fn regression_198_latest_behind_reliable_still_coalesces() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(10), 2))
            .unwrap();

        // The Reliable front is released immediately without arming a batch.
        let started = Instant::now();
        let first = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message_id(&first), 1);
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "Reliable must not be held by the batch timer (#198)"
        );

        // The trailing Latest now waits its coalesce window; a newer same-key
        // value supersedes it during the wait.
        let waiter = tokio::spawn(async move {
            let report = rx
                .recv_batched(4, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            let successor = rx
                .recv_batched(4, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            (report, successor)
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "a Latest behind a Reliable must still wait to coalesce"
        );

        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
            .unwrap();
        tokio::time::advance(std::time::Duration::from_secs(10)).await;

        let (gap, successor) = waiter.await.unwrap();
        assert_eq!(report(gap).gaps[0].from_seq, 2);
        assert_eq!(message_id(&successor), 3);
    }

    /// A control pop between pops of one fully-armed `Latest` acceleration
    /// window must leave `batch_remaining` untouched. A four-row phase armed
    /// off depth releases row-by-row with one slot per row; if an interleaved
    /// control consumed a slot, the final row would miss its still-open
    /// acceleration and block on the full batch interval (the re-arm below the
    /// ready gate cannot rescue it until that interval expires, exposing both
    /// latency and supersede-widening). Control latency is free by contract
    /// (#198 class), so it must not be billed to Latest's window.
    #[tokio::test(start_paused = true)]
    async fn interleaved_control_pop_preserves_armed_latest_batch_budget() {
        let (tx, mut rx) = channel(8, 8);
        tx.set_protocol_version(3);
        for seq in 1..=4_u64 {
            let key = u32::try_from(seq * 10).expect("test keys fit in u32");
            tx.try_enqueue_data(data(seq, DeliveryClass::Latest, Some(key), seq))
                .unwrap();
        }

        // The first pop sees four same-generation Latest rows against
        // batch_size 4, so depth alone releases it instantly while arming a
        // four-slot window.
        let started = Instant::now();
        let first = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message_id(&first), 1);

        tx.try_enqueue_control(message(100)).unwrap();
        let second = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message_id(&second),
            100,
            "same-generation control precedes queued data"
        );

        for expected in [2, 3, 4] {
            let item = rx
                .recv_batched(4, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message_id(&item), expected);
        }
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "every drain step must resolve without re-entering a wait window"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn batching_wait_preserves_pre_v3_fifo_across_message_kinds() {
        // Pre-v3 FIFO is preserved and, per issue #198, latency-sensitive
        // Reliable data is not held by the batch timer: the data frame and the
        // trailing control frame are both delivered immediately, in order.
        let (tx, mut rx) = channel(4, 1);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_control(message(2)).unwrap();

        let started = Instant::now();
        let first = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        let second = rx
            .recv_batched(4, std::time::Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((message_id(&first), message_id(&second)), (1, 2));
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "Reliable data and control must not be held by the batch timer (#198)"
        );
    }

    #[tokio::test]
    async fn latest_supersession_appends_successor_and_reports_exact_predecessor() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(20), 2))
            .unwrap();
        assert_eq!(
            tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
                .unwrap(),
            EnqueueOutcome {
                enqueued: true,
                losses: 1
            }
        );

        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].from_seq, 1);
        assert_eq!(report.gaps[0].to_seq, 1);
        assert_eq!(report.gaps[0].reason, DeliveryGapReason::LatestSuperseded);
        assert_eq!(report.per_class.latest.superseded, 1);
        // Remove-and-append preserves global sequence order across keys.
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);
    }

    fn binary_latest(seq: u64, key: u32) -> OutboundData {
        OutboundData::new(
            Arc::new(ServerMessage::GameDataBinary {
                from_player: PlayerId::from_u128(1),
                encoding: GameDataEncoding::MessagePack,
                payload: vec![0x81, 0xa1, 0x78, 0x01].into(),
                seq: Some(seq),
                epoch: Some(1),
                class: Some(DeliveryClass::Latest),
                key: Some(key),
                sender_index: Some(0),
                codec: None,
            }),
            DataDeliveryMetadata {
                class: DeliveryClass::Latest,
                key: Some(key),
                from_player: PlayerId::from_u128(1),
                room_id: RoomId::from_u128(2),
                epoch: 1,
                seq,
            },
        )
    }

    /// #2049: a classified binary payload from a compact sender keeps its
    /// class for a compact recipient and for a v3 JSON recipient (whose
    /// fallback echoes the class). A v3 binary-map recipient in the payload's
    /// format has no class field on its frame, so it gets the payload as
    /// reliable: nothing is superseded and no gap is reported.
    #[tokio::test]
    async fn classified_binary_is_reliable_only_for_a_same_format_binary_map_recipient() {
        for (format, compact, superseded) in [
            (GameDataEncoding::MessagePack, true, true),
            (GameDataEncoding::Json, true, true),
            (GameDataEncoding::Json, false, true),
            (GameDataEncoding::MessagePack, false, false),
        ] {
            let (tx, mut rx) = channel(4, 4);
            tx.set_protocol_version(3);
            tx.set_game_data_format(format);
            tx.set_compact_game_data(compact);
            tx.try_enqueue_data(binary_latest(1, 10)).unwrap();
            let outcome = tx.try_enqueue_data(binary_latest(2, 10)).unwrap();
            assert_eq!(
                outcome.losses,
                u64::from(superseded),
                "format={format:?} compact={compact}"
            );
            if superseded {
                let report = report(rx.recv().await.unwrap().unwrap());
                assert_eq!(report.gaps.len(), 1);
                assert_eq!(report.gaps[0].from_seq, 1);
                assert_eq!(report.gaps[0].reason, DeliveryGapReason::LatestSuperseded);
                assert_eq!(report.per_class.latest.superseded, 1);
            } else {
                for _ in 0..2 {
                    let queued = rx.recv().await.unwrap().unwrap();
                    assert_eq!(queued.delivery_class, Some(DeliveryClass::Reliable));
                    let message = match &queued.payload {
                        OutboundPayload::Message(message) => message.as_ref(),
                        OutboundPayload::Data(delivery) => delivery.message(),
                        OutboundPayload::DeliveryReport(report) => {
                            panic!("expected data, got {report:?}")
                        }
                    };
                    assert!(matches!(message, ServerMessage::GameDataBinary { .. }));
                }
                let next = rx.try_recv();
                assert!(matches!(next, Err(TryReceiveError::Empty)), "no report");
            }
        }
    }

    /// #2049: a same-format v3 binary-map recipient reads a classified binary
    /// payload as reliable. When its data lane is full, the item that comes
    /// back for the retry must still pass the metadata check, so a waiting
    /// sender can enqueue it once space frees instead of closing the recipient.
    #[tokio::test]
    async fn a_full_retry_of_a_binary_payload_read_as_reliable_keeps_valid_metadata() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.set_game_data_format(GameDataEncoding::MessagePack);
        tx.set_compact_game_data(false);
        for seq in 1..=4 {
            tx.try_enqueue_data(binary_latest(seq, 10)).unwrap();
        }
        let Err(TryEnqueueError::Full(returned, _witness)) =
            tx.try_enqueue_data(binary_latest(5, 10))
        else {
            panic!("expected a full data lane");
        };
        assert!(returned.metadata_matches_message());
        let queued = rx.recv().await.unwrap().unwrap();
        assert_eq!(queued.delivery_class, Some(DeliveryClass::Reliable));
        tx.try_enqueue_data(returned)
            .expect("the returned item enqueues once space frees");
    }

    /// The coalescing scan matches the full `(from_player, room_id, key)`
    /// composition: an equal application key from a different stream owner or
    /// routed through a different room is an independent value. Dropping either
    /// discriminant would silently merge unrelated gameplay streams and emit a
    /// causal gap for data that was never superseded.
    #[tokio::test]
    async fn latest_supersede_requires_matching_stream_owner_and_room() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data_for(1, DeliveryClass::Latest, Some(10), 1, 1, 1, 2))
            .unwrap();

        assert_eq!(
            tx.try_enqueue_data(data_for(2, DeliveryClass::Latest, Some(10), 1, 2, 3, 2))
                .unwrap(),
            EnqueueOutcome {
                enqueued: true,
                losses: 0
            },
            "a different player's equal key must not supersede"
        );
        assert_eq!(
            tx.try_enqueue_data(data_for(3, DeliveryClass::Latest, Some(10), 1, 3, 1, 9))
                .unwrap(),
            EnqueueOutcome {
                enqueued: true,
                losses: 0
            },
            "an equal key from another room must not supersede"
        );

        {
            let state = rx.shared.state();
            assert_eq!(state.data.len(), 3);
            assert_eq!(state.counters.latest.superseded, 0);
            drop(state);
        }
        drop(tx);
        let drained = drain_to_end(&mut rx).await;
        assert_eq!(
            drained.iter().map(message_id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "all three independent values must survive in enqueue order"
        );
        for item in &drained {
            assert!(
                !matches!(&item.payload, OutboundPayload::DeliveryReport(_)),
                "an independent stream must never produce an omission gap"
            );
        }
    }

    /// The coalescing scan matches the full `(from_player, room_id, key)`
    /// composition: two distinct application keys of one sender in one room are
    /// independent streams. Dropping the `key` discriminant would coalesce
    /// unrelated state channels of the same player and emit a causal gap for
    /// data that was never superseded.
    #[tokio::test]
    async fn latest_supersede_requires_the_matching_key_value() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        assert_eq!(
            tx.try_enqueue_data(data_for(1, DeliveryClass::Latest, Some(7), 1, 1, 1, 2))
                .unwrap(),
            EnqueueOutcome {
                enqueued: true,
                losses: 0
            },
            "the first key's arrival must enqueue without loss"
        );

        assert_eq!(
            tx.try_enqueue_data(data_for(2, DeliveryClass::Latest, Some(8), 1, 2, 1, 2))
                .unwrap(),
            EnqueueOutcome {
                enqueued: true,
                losses: 0
            },
            "a different key of the same sender must not supersede"
        );

        {
            let state = rx.shared.state();
            assert_eq!(state.data.len(), 2);
            assert_eq!(state.counters.latest.superseded, 0);
            drop(state);
        }
        drop(tx);
        let drained = drain_to_end(&mut rx).await;
        assert_eq!(
            drained.iter().map(message_id).collect::<Vec<_>>(),
            vec![1, 2],
            "both keys' newest values must survive in enqueue order"
        );
        for (item, key) in drained.iter().zip([Some(7), Some(8)]) {
            assert!(
                !matches!(&item.payload, OutboundPayload::DeliveryReport(_)),
                "independent keys must never produce an omission gap"
            );
            assert!(
                matches!(&item.payload, OutboundPayload::Message(message)
                    if matches!(message.as_ref(), ServerMessage::GameData {
                        key: carried, ..
                    } if *carried == key)),
                "each stream must keep its own key metadata"
            );
        }
    }

    /// After a room transition, both eviction scans see only current-generation
    /// rows: a pre-transition `Latest` row can never be matched as a same-key
    /// predecessor and no pre-transition `Volatile` row can be picked as an
    /// eviction victim, so saturating the data lane reports `LatestDroppedFull`
    /// instead of touching cross-generation rows. The dropped arrival is
    /// reported causally and every retained row drains in fence order.
    #[tokio::test]
    async fn room_transition_shields_stale_generation_rows_from_latest_scans() {
        let (tx, mut rx) = channel(3, 4);
        tx.set_protocol_version(3);
        // A stale same-key `Latest` predecessor and a stale `Volatile` victim
        // candidate: a scan that ignores generations would touch either.
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .unwrap();
        tx.try_enqueue_data(data(5, DeliveryClass::Volatile, None, 1))
            .unwrap();
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        // Saturate the data lane with a current-generation Reliable neighbor.
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        assert_eq!(rx.shared.state().data.len(), 3);

        let outcome = tx
            .try_enqueue_data(data(3, DeliveryClass::Latest, Some(10), 3))
            .unwrap();
        assert_eq!(
            outcome,
            EnqueueOutcome {
                enqueued: false,
                losses: 1
            },
            "no current-generation same-key predecessor and no volatile \
             victim means the arrival drops full"
        );
        {
            let state = rx.shared.state();
            assert_eq!(state.data.len(), 3);
            assert_eq!(state.counters.latest.dropped_full, 1);
            assert_eq!(state.counters.latest.superseded, 0);
            assert_eq!(state.counters.volatile.dropped, 0);
            drop(state);
        }
        assert!(!tx.is_closed());

        drop(tx);
        let drained = drain_to_end(&mut rx).await;
        assert_eq!(drained.len(), 5);
        assert_eq!(message_id(&drained[0]), 1, "the stale Latest survived");
        assert_eq!(
            message_id(&drained[1]),
            5,
            "the stale Volatile survived as a potential victim"
        );
        assert!(
            matches!(&drained[2].payload, OutboundPayload::Message(message)
                if matches!(message.as_ref(), ServerMessage::RoomLeft)),
            "the transition barrier gates current-generation delivery"
        );
        let dropped_report = report(drained[3].clone());
        assert_eq!(dropped_report.gaps.len(), 1);
        assert_eq!(dropped_report.gaps[0].from_seq, 3);
        assert_eq!(dropped_report.gaps[0].to_seq, 3);
        assert_eq!(
            dropped_report.gaps[0].reason,
            DeliveryGapReason::LatestDroppedFull
        );
        assert_eq!(dropped_report.per_class.latest.dropped_full, 1);
        assert_eq!(message_id(&drained[4]), 2, "the Reliable neighbor survived");
    }

    #[tokio::test]
    async fn sustained_latest_overload_coalesces_reports_without_fail_close() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(10), 1))
            .unwrap();
        for seq in 2..=1_000 {
            let outcome = tx
                .try_enqueue_data(data(seq, DeliveryClass::Latest, Some(10), seq))
                .unwrap();
            assert!(outcome.enqueued);
            assert_eq!(outcome.losses, 1);
        }

        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(report.gaps.len(), 1);
        assert_eq!(report.gaps[0].from_seq, 1);
        assert_eq!(report.gaps[0].to_seq, 999);
        assert_eq!(report.per_class.latest.superseded, 999);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1_000);
        assert!(!tx.is_closed());
    }

    #[test]
    fn nonmergeable_gap_reports_are_bounded_by_control_capacity() {
        let worst_case = DeliveryGap {
            from_player: PlayerId::from_u128(u128::MAX),
            epoch: u32::MAX,
            from_seq: u64::MAX,
            to_seq: u64::MAX,
            reason: DeliveryGapReason::LatestDroppedFull,
        };
        let wire_size = serde_json::to_vec(&ServerMessage::DeliveryReport(Box::new(
            DeliveryReportPayload {
                per_class: DeliveryCountersByClass::default(),
                gaps: vec![worst_case; DELIVERY_REPORT_MAX_GAPS],
            },
        )))
        .expect("worst-case report serializes")
        .len();
        assert!(
            wire_size < 64 * 1024,
            "bounded report must fit the default WebSocket frame cap: {wire_size} bytes"
        );

        fn fill_nonmergeable_gaps(
            control_capacity: usize,
            count: usize,
        ) -> (OutboundSender, OutboundReceiver, bool) {
            let (tx, rx) = channel(1, control_capacity);
            tx.set_protocol_version(3);
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            let mut accountability_failed = false;
            for index in 0..count {
                let seq = u64::try_from(index).expect("test index fits u64") + 2;
                let (class, key) = if index.is_multiple_of(2) {
                    (
                        DeliveryClass::Latest,
                        Some(u32::try_from(seq).expect("test sequence fits u32")),
                    )
                } else {
                    (DeliveryClass::Volatile, None)
                };
                match tx.try_enqueue_data(data(seq, class, key, seq)) {
                    Ok(_) => {}
                    Err(TryEnqueueError::AccountabilityUnavailable(_)) => {
                        accountability_failed = true;
                        break;
                    }
                    Err(other) => panic!("unexpected enqueue failure: {other:?}"),
                }
            }
            (tx, rx, accountability_failed)
        }

        let (tx, rx, failed) = fill_nonmergeable_gaps(2, DELIVERY_REPORT_MAX_GAPS + 1);
        assert!(!failed, "a second control slot should hold overflow");
        let gap_counts: Vec<_> = rx
            .shared
            .state()
            .control
            .iter()
            .map(|queued| match &queued.payload {
                OutboundPayload::DeliveryReport(report) => report.gaps.len(),
                other => panic!("expected delivery report, got {other:?}"),
            })
            .collect();
        assert_eq!(gap_counts, vec![DELIVERY_REPORT_MAX_GAPS, 1]);
        let state = rx.shared.state();
        let reports: Vec<_> = state
            .control
            .iter()
            .map(|queued| match &queued.payload {
                OutboundPayload::DeliveryReport(report) => report,
                other => panic!("expected delivery report, got {other:?}"),
            })
            .collect();
        assert_eq!(reports[0].per_class.latest.dropped_full, 128);
        assert_eq!(reports[0].per_class.volatile.dropped, 128);
        assert_eq!(reports[1].per_class.latest.dropped_full, 129);
        assert_eq!(reports[1].per_class.volatile.dropped, 128);
        drop(state);
        assert!(!tx.is_closed());

        let (tx, rx, failed) = fill_nonmergeable_gaps(1, DELIVERY_REPORT_MAX_GAPS + 1);
        assert!(failed);
        let state = rx.shared.state();
        let OutboundPayload::DeliveryReport(report) = &state.control[0].payload else {
            panic!("expected bounded delivery report")
        };
        assert_eq!(report.gaps.len(), DELIVERY_REPORT_MAX_GAPS);
        assert_eq!(state.data.len(), 1, "failed omission must not mutate data");
        drop(state);
        assert!(tx.is_closed());
    }

    /// A queued report popped while the writer still holds coalesced omissions
    /// must not advertise an `unsupported_format` delta it carries no ranges for:
    /// the writer flushes those ranges in their own frame immediately after, and
    /// a counter that moved early would then be reported as lower.
    #[tokio::test]
    async fn a_queued_report_never_advances_the_unsupported_frontier() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let active = rx.recv().await.unwrap().unwrap();
        let active_metadata = active.metadata.expect("stamped active data");

        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(3), 3))
            .unwrap();

        assert!(
            rx.record_unsupported_format(active_metadata),
            "the first omission coalesces instead of costing its own frame"
        );

        let mut queued = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(queued.per_class.latest.dropped_full, 1);
        assert_eq!(
            rx.shared.state().wire_counters,
            DeliveryCountersByClass::default(),
            "popping a report must not advance the frontier before its write succeeds"
        );
        rx.prepare_report_for_wire(&mut queued);
        assert_eq!(
            queued.per_class.reliable.unsupported_format, 0,
            "the frontier may not advance without the ranges that explain it"
        );
        let reasons: Vec<_> = queued.gaps.iter().map(|gap| gap.reason).collect();
        assert_eq!(reasons, vec![DeliveryGapReason::LatestDroppedFull]);

        // Until that frame is confirmed written it may never reach the
        // recipient, so a report built now must not inherit its deltas: the
        // coalesced report is built on the last frame that actually landed.
        let unconfirmed = rx
            .pending_unsupported_report()
            .expect("a teardown must still be able to report the coalesced range");
        assert_eq!(
            unconfirmed.per_class.latest.dropped_full, 0,
            "an unwritten frame's deltas must not ride along on a later report"
        );
        assert_eq!(unconfirmed.per_class.reliable.unsupported_format, 1);

        rx.confirm_report_written(queued.per_class);
        let pending = rx
            .pending_unsupported_report()
            .expect("the coalesced range is still waiting for its own frame");
        assert_eq!(
            pending.per_class.latest.dropped_full, 1,
            "once that frame landed, the report builds on the counters it carried"
        );
        assert_eq!(pending.per_class.reliable.unsupported_format, 1);
        assert_eq!(pending.gaps.len(), 1);
        assert_eq!(pending.gaps[0].reason, DeliveryGapReason::UnsupportedFormat);
    }

    #[test]
    fn report_write_guard_preserves_evidence_and_fences_retries() {
        let (tx, rx) = channel(1, 1);
        tx.set_protocol_version(3);
        assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
        let evidence = rx.pending_unsupported_report().expect("pending evidence");
        rx.begin_report_write().resolve();
        assert!(
            !rx.report_write_is_ambiguous(),
            "a resolved write does not fence reports"
        );
        rx.record_abandoned_in_flight_write();
        assert!(
            !rx.report_write_is_ambiguous(),
            "cancelled game data must not suppress known pending reports"
        );
        drop(rx.begin_report_write());
        assert!(rx.report_write_is_ambiguous());
        assert!(rx.abandoned_in_flight_write());
        assert_eq!(rx.pending_unsupported_report(), Some(evidence));
        assert_eq!(
            rx.shared.state().wire_counters,
            DeliveryCountersByClass::default()
        );
        rx.begin_report_write().resolve();
        assert!(
            rx.report_write_is_ambiguous(),
            "ambiguity is sticky for the physical connection"
        );
    }

    /// The ranges must survive a write that never completes: the send task's
    /// close `select!` can cancel between building the report and committing it,
    /// and coalescing means a lost frame would take a whole burst with it.
    #[test]
    fn an_uncommitted_report_leaves_every_range_pending() {
        let (tx, rx) = channel(1, 1);
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            assert!(rx.record_unsupported_format(unsupported_metadata(
                DeliveryClass::Reliable,
                4,
                seq
            )));
        }

        let first = rx
            .pending_unsupported_report()
            .expect("a coalesced range is pending");
        assert_eq!(first.per_class.reliable.unsupported_format, 3);

        // Peeking is idempotent and preserves evidence. A socket-write guard
        // separately fences re-emission when the sink may retain a copy.
        let retry = rx
            .pending_unsupported_report()
            .expect("an uncommitted report stays pending");
        assert_eq!(retry, first);

        rx.commit_pending_unsupported_report(&retry);
        assert!(
            rx.pending_unsupported_report().is_none(),
            "a committed report retires its ranges"
        );
        assert_eq!(
            rx.shared.state().wire_counters.reliable.unsupported_format,
            3,
            "the frontier advances on commit, and only then"
        );
    }

    #[tokio::test]
    async fn per_class_metrics_conserve_every_terminal_outcome() {
        let metrics = Arc::new(crate::metrics::ServerMetrics::new());
        let (tx, mut rx) = channel_with_metrics(2, 4, Arc::clone(&metrics));
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(7), 3))
            .unwrap();
        tx.try_enqueue_data(data(4, DeliveryClass::Volatile, None, 4))
            .unwrap();

        let _report = report(rx.recv().await.unwrap().unwrap());
        for _ in 0..2 {
            let queued = rx.recv().await.unwrap().unwrap();
            rx.record_written(queued.class().unwrap());
        }

        let by_class = metrics.delivery_metrics_by_class();
        assert_eq!(by_class.reliable.attempted, 1);
        assert_eq!(by_class.reliable.delivered, 1);
        assert_eq!(by_class.latest.attempted, 2);
        assert_eq!(by_class.latest.delivered, 1);
        assert_eq!(by_class.latest.superseded, 1);
        assert_eq!(by_class.volatile.attempted, 1);
        assert_eq!(by_class.volatile.dropped, 1);
        for counters in [by_class.reliable, by_class.latest, by_class.volatile] {
            assert_eq!(
                counters.attempted,
                counters.delivered
                    + counters.superseded
                    + counters.dropped_full
                    + counters.dropped
                    + counters.abandoned
                    + counters.unsupported_format
            );
        }
    }

    #[tokio::test]
    async fn latest_key_spans_sender_epochs_and_reports_the_replaced_epoch() {
        let (tx, mut rx) = channel(2, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Latest, Some(10), 4, 8))
            .unwrap();
        tx.try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(10), 5, 1))
            .unwrap();

        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(report.gaps[0].epoch, 4);
        assert_eq!(report.gaps[0].from_seq, 8);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
    }

    /// Cross-epoch exact accounting: each incarnation restarts `seq` at 1, so
    /// a sender's loss ranges from different epochs are numerically
    /// overlapping and a merge that ignored `epoch` would swallow the newer
    /// incarnation's loss record into the older epoch's range (the client
    /// would never learn of the newer loss). The report must keep one
    /// distinct range per epoch.
    #[tokio::test]
    async fn cross_epoch_gaps_of_one_sender_stay_distinct_ranges() {
        let (tx, mut rx) = channel(2, 2);
        tx.set_protocol_version(3);
        // Epoch 4: each successor supersedes its same-key predecessor.
        tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Latest, Some(10), 4, 1))
            .unwrap();
        tx.try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(10), 4, 2))
            .unwrap();
        tx.try_enqueue_data(data_with_epoch(3, DeliveryClass::Latest, Some(10), 4, 3))
            .unwrap();
        // Epoch 5 incarnation of the same sender: the key spans epochs and the
        // seq stream restarts, so the ranges overlap numerically.
        tx.try_enqueue_data(data_with_epoch(4, DeliveryClass::Latest, Some(10), 5, 1))
            .unwrap();
        tx.try_enqueue_data(data_with_epoch(5, DeliveryClass::Latest, Some(10), 5, 2))
            .unwrap();

        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(
            report.gaps.len(),
            2,
            "one distinct range per epoch: {:?}",
            report.gaps
        );
        assert_eq!(
            (
                report.gaps[0].epoch,
                report.gaps[0].from_seq,
                report.gaps[0].to_seq
            ),
            (4, 1, 3)
        );
        assert_eq!(
            (
                report.gaps[1].epoch,
                report.gaps[1].from_seq,
                report.gaps[1].to_seq
            ),
            (5, 1, 1)
        );
        assert_eq!(report.per_class.latest.superseded, 4);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 5);
    }

    #[tokio::test]
    async fn queued_reports_materialize_current_counters_without_regression() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(1), 2))
            .unwrap();
        tx.try_enqueue_data(data(3, DeliveryClass::Latest, Some(2), 3))
            .unwrap();
        tx.try_enqueue_data(data(4, DeliveryClass::Latest, Some(2), 4))
            .unwrap();
        tx.try_enqueue_report_snapshot().unwrap();

        let mut first = report(rx.recv().await.unwrap().unwrap());
        rx.prepare_report_for_wire(&mut first);
        rx.confirm_report_written(first.per_class);
        let mut second = report(rx.recv().await.unwrap().unwrap());
        rx.prepare_report_for_wire(&mut second);
        assert_eq!(first.per_class.latest.superseded, 2);
        assert_eq!(second.per_class.latest.superseded, 2);
        assert_eq!(first.gaps.len(), 2);
        assert!(second.gaps.is_empty());
    }

    #[tokio::test]
    async fn advisory_never_consumes_the_trailing_causal_report_slot() {
        for control_capacity in [1, 2, 3] {
            let (tx, mut rx) = channel(1, control_capacity);
            tx.set_protocol_version(3);
            assert_eq!(
                tx.try_enqueue_delivery_advisories(relay_stats()).unwrap(),
                control_capacity >= 2
            );
            if control_capacity == 3 {
                tx.try_enqueue_control(Arc::new(ServerMessage::PlayerReconnected {
                    player_id: PlayerId::from_u128(1),
                    epoch: Some(2),
                    player: None,
                    sender_index: None,
                }))
                .expect("lifecycle control fits before the trailing report");
            }

            let epoch = if control_capacity == 3 { 2 } else { 1 };
            tx.try_enqueue_data(data_with_epoch(1, DeliveryClass::Reliable, None, epoch, 1))
                .unwrap();
            let outcome = tx
                .try_enqueue_data(data_with_epoch(2, DeliveryClass::Latest, Some(7), epoch, 2))
                .expect("the future exact gap appends to the trailing snapshot");
            assert_eq!(outcome.losses, 1);
            assert!(!outcome.enqueued);
            assert!(
                !tx.is_closed(),
                "capacity={control_capacity}: an advisory must not fail accountability"
            );

            if control_capacity >= 2 {
                assert!(matches!(
                    rx.recv().await.unwrap().unwrap().payload,
                    OutboundPayload::Message(message)
                        if matches!(message.as_ref(), ServerMessage::RelayStats { .. })
                ));
            }
            if control_capacity == 3 {
                assert!(matches!(
                    rx.recv().await.unwrap().unwrap().payload,
                    OutboundPayload::Message(message)
                        if matches!(
                            message.as_ref(),
                            ServerMessage::PlayerReconnected {
                                player_id,
                                epoch: Some(2),
                                player: None,
                                ..
                            } if *player_id == PlayerId::from_u128(1)
                        )
                ));
            }
            let report = report(rx.recv().await.unwrap().unwrap());
            assert_eq!(report.gaps.len(), 1);
            assert_eq!(report.gaps[0].epoch, epoch);
            assert_eq!(report.gaps[0].from_seq, 2);
            assert_eq!(report.gaps[0].to_seq, 2);
            assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        }
    }

    #[test]
    fn repeated_advisory_ticks_reuse_one_appendable_report() {
        let cases: &[(usize, &[bool])] = &[
            (1, &[false, false, false]),
            (2, &[true, false, false]),
            (3, &[true, true, false]),
        ];

        for &(control_capacity, expected_stats) in cases {
            let (tx, rx) = channel(1, control_capacity);
            tx.set_protocol_version(3);
            for (tick, &expected) in expected_stats.iter().enumerate() {
                if tick == 1 {
                    tx.record_abandoned(DeliveryClass::Latest, 3);
                }
                assert_eq!(
                    tx.try_enqueue_delivery_advisories(relay_stats())
                        .expect("an appendable tail remains usable when the lane is full"),
                    expected,
                    "control_capacity={control_capacity}, tick={tick}"
                );
            }

            let state = rx.shared.state();
            assert_eq!(state.control.len(), control_capacity);
            assert_eq!(
                state
                    .control
                    .iter()
                    .filter(|queued| matches!(&queued.payload, OutboundPayload::Message(_)))
                    .count(),
                control_capacity - 1
            );
            let reports: Vec<_> = state
                .control
                .iter()
                .filter_map(|queued| match &queued.payload {
                    OutboundPayload::DeliveryReport(report) => Some((queued.generation, report)),
                    OutboundPayload::Message(_) | OutboundPayload::Data(_) => None,
                })
                .collect();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].0, state.enqueue_generation);
            assert!(reports[0].1.gaps.is_empty());
            assert_eq!(reports[0].1.per_class.latest.abandoned, 3);
        }
    }

    #[test]
    fn full_advisory_report_rolls_over_only_when_capacity_exists() {
        let full_gaps: Vec<_> = (0..DELIVERY_REPORT_MAX_GAPS)
            .map(|index| DeliveryGap {
                from_player: PlayerId::from_u128(1),
                epoch: 1,
                from_seq: (index as u64) * 2 + 1,
                to_seq: (index as u64) * 2 + 1,
                reason: DeliveryGapReason::VolatileDropped,
            })
            .collect();

        for (control_capacity, expected_stats, expected_reports) in
            [(1, None, 1), (2, Some(false), 2), (3, Some(true), 2)]
        {
            let (tx, rx) = channel(1, control_capacity);
            tx.set_protocol_version(3);
            enqueue_delivery_report(&mut rx.shared.state(), full_gaps.clone());

            let result = tx.try_enqueue_delivery_advisories(relay_stats());
            match expected_stats {
                Some(expected) => assert_eq!(result.unwrap(), expected),
                None => assert!(matches!(result, Err(TryEnqueueError::Full(_, _)))),
            }

            let state = rx.shared.state();
            assert_eq!(state.control.len(), control_capacity);
            let report_lengths: Vec<_> = state
                .control
                .iter()
                .filter_map(|queued| match &queued.payload {
                    OutboundPayload::DeliveryReport(report) => Some(report.gaps.len()),
                    OutboundPayload::Message(_) | OutboundPayload::Data(_) => None,
                })
                .collect();
            assert_eq!(report_lengths.len(), expected_reports);
            assert_eq!(report_lengths[0], DELIVERY_REPORT_MAX_GAPS);
            if expected_reports == 2 {
                assert_eq!(report_lengths[1], 0);
            }
        }
    }

    #[test]
    fn advisory_preserves_reservations_and_prior_generation_reports() {
        let (tx, rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        assert!(!tx.try_enqueue_delivery_advisories(relay_stats()).unwrap());
        assert!(!tx.try_enqueue_delivery_advisories(relay_stats()).unwrap());
        permit.send_control(message(9)).unwrap();

        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2))
            .expect("the reserved control and reused report leave exact gap capacity");
        let state = rx.shared.state();
        assert_eq!(state.reserved_control, 0);
        assert_eq!(state.permit_count, 0);
        assert_eq!(state.control.len(), 2);
        let OutboundPayload::DeliveryReport(report) = &state.control.back().unwrap().payload else {
            panic!("expected trailing report")
        };
        assert_eq!(report.gaps.len(), 1);
        drop(state);

        let full_gaps = vec![
            DeliveryGap {
                from_player: PlayerId::from_u128(1),
                epoch: 1,
                from_seq: 1,
                to_seq: 1,
                reason: DeliveryGapReason::VolatileDropped,
            };
            DELIVERY_REPORT_MAX_GAPS
        ];
        let (tx, rx) = channel(1, 2);
        tx.set_protocol_version(3);
        enqueue_delivery_report(&mut rx.shared.state(), full_gaps);
        let _permit = tx.try_reserve_control().unwrap();
        assert!(matches!(
            tx.try_enqueue_delivery_advisories(relay_stats()),
            Err(TryEnqueueError::Full(_, _))
        ));
        assert_eq!(rx.shared.state().control.len(), 1);

        for (control_capacity, expected_stats) in [(2, None), (3, Some(false)), (4, Some(true))] {
            let (tx, rx) = channel(1, control_capacity);
            tx.set_protocol_version(3);
            tx.try_enqueue_report_snapshot().unwrap();
            tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
                .unwrap();
            let result = tx.try_enqueue_delivery_advisories(relay_stats());
            match expected_stats {
                Some(expected) => assert_eq!(result.unwrap(), expected),
                None => assert!(matches!(result, Err(TryEnqueueError::Full(_, _)))),
            }

            let state = rx.shared.state();
            let report_generations: Vec<_> = state
                .control
                .iter()
                .filter_map(|queued| {
                    matches!(&queued.payload, OutboundPayload::DeliveryReport(_))
                        .then_some(queued.generation)
                })
                .collect();
            let expected_generations = if expected_stats.is_some() {
                vec![0, 1]
            } else {
                vec![0]
            };
            assert_eq!(report_generations, expected_generations);
            assert_eq!(state.barriers.len(), 1);
        }
    }

    #[tokio::test]
    async fn full_latest_evicts_oldest_volatile_before_dropping_arrival() {
        let (tx, mut rx) = channel(2, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Volatile, None, 2))
            .unwrap();
        let outcome = tx
            .try_enqueue_data(data(3, DeliveryClass::Latest, Some(8), 3))
            .unwrap();
        assert_eq!(outcome.losses, 1);
        assert!(outcome.enqueued);
        let first_report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(first_report.gaps[0].from_seq, 2);
        assert_eq!(
            first_report.gaps[0].reason,
            DeliveryGapReason::VolatileDropped
        );
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);

        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let outcome = tx
            .try_enqueue_data(data(2, DeliveryClass::Latest, Some(8), 2))
            .unwrap();
        assert_eq!(
            outcome,
            EnqueueOutcome {
                enqueued: false,
                losses: 1
            }
        );
        let second_report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(second_report.gaps[0].from_seq, 2);
        assert_eq!(
            second_report.gaps[0].reason,
            DeliveryGapReason::LatestDroppedFull
        );
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
    }

    #[tokio::test]
    async fn volatile_replaces_oldest_volatile_but_never_reliable() {
        let (tx, mut rx) = channel(3, 4);
        tx.set_protocol_version(3);
        for item in [
            data(1, DeliveryClass::Reliable, None, 1),
            data(2, DeliveryClass::Volatile, None, 2),
            data(3, DeliveryClass::Volatile, None, 3),
        ] {
            tx.try_enqueue_data(item).unwrap();
        }
        tx.try_enqueue_data(data(4, DeliveryClass::Volatile, None, 4))
            .unwrap();
        let report = report(rx.recv().await.unwrap().unwrap());
        assert_eq!(report.gaps[0].from_seq, 2);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 3);
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 4);
    }

    #[tokio::test]
    async fn legacy_prefix_stays_ahead_of_post_negotiation_control() {
        let (tx, mut rx) = channel(2, 2);
        tx.try_enqueue_control(message(1)).unwrap();
        tx.set_protocol_version(3);
        tx.try_enqueue_control(message(2)).unwrap();
        assert!(rx.try_recv_control().unwrap().is_none());
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 1);
        assert_eq!(message_id(&rx.try_recv_control().unwrap().unwrap()), 2);
    }

    #[test]
    fn class_counts_ignore_control_and_treat_pre_v3_lossy_as_reliable() {
        let (tx, rx) = channel(2, 1);
        tx.try_enqueue_control(message(1)).unwrap();
        tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(3), 1))
            .unwrap();
        assert_eq!(
            rx.count_by_class(),
            [
                (DeliveryClass::Reliable, 1),
                (DeliveryClass::Latest, 0),
                (DeliveryClass::Volatile, 0),
            ]
        );
    }

    #[test]
    fn queue_rejects_control_data_and_mismatched_delivery_metadata() {
        let (tx, rx) = channel(2, 2);
        tx.set_protocol_version(3);
        let game_data = data(1, DeliveryClass::Reliable, None, 1);
        assert!(matches!(
            tx.try_enqueue_control(Arc::new(game_data.delivery.message().clone())),
            Err(TryEnqueueError::InvalidMetadata(_))
        ));
        let permit = tx.try_reserve_control().unwrap();
        assert!(permit
            .send_control(Arc::new(game_data.delivery.message().clone()))
            .is_err());
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
        }
        tx.try_enqueue_control(message(8))
            .expect("invalid permit payload must release its reserved slot");

        let stamped_without_metadata =
            OutboundData::reliable_unstamped(Arc::new(game_data.delivery.message().clone()));
        assert!(matches!(
            tx.try_enqueue_data(stamped_without_metadata),
            Err(TryEnqueueError::InvalidMetadata(_))
        ));

        let mut mismatched = game_data;
        mismatched.metadata.as_mut().unwrap().seq = 9;
        assert!(matches!(
            tx.try_enqueue_data(mismatched),
            Err(TryEnqueueError::InvalidMetadata(_))
        ));
    }

    #[tokio::test]
    async fn lossy_change_fails_closed_when_report_lane_is_full() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        tx.try_enqueue_control(message(9)).unwrap();
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(1), 1))
            .unwrap();
        assert!(matches!(
            tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(1), 2)),
            Err(TryEnqueueError::AccountabilityUnavailable(_))
        ));
        assert!(tx.is_closed());
        assert!(matches!(
            tx.try_enqueue_control(message(10)),
            Err(TryEnqueueError::Closed(_))
        ));
        assert!(matches!(
            tx.try_reserve_control(),
            Err(ReserveError::Closed)
        ));
        let receive_error = rx
            .try_recv()
            .expect_err("accountability failure is terminal");
        assert_eq!(receive_error, TryReceiveError::AccountabilityFailed);
        assert_eq!(
            rx.try_recv_control().unwrap_err(),
            TryReceiveError::AccountabilityFailed
        );
        assert_eq!(
            rx.recv().await.unwrap_err(),
            TryReceiveError::AccountabilityFailed
        );
    }

    #[tokio::test]
    async fn permit_drop_releases_capacity_and_last_sender_closes_receiver() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        assert!(matches!(
            tx.try_enqueue_control(message(1)),
            Err(TryEnqueueError::Full(_, _))
        ));
        drop(permit);
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
        }
        tx.try_enqueue_control(message(2)).unwrap();
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 2);
        drop(tx);
        assert!(rx.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn permit_keeps_receiver_open_after_last_sender_and_can_commit() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        drop(tx);
        let receive_error = rx
            .try_recv()
            .expect_err("reserved capacity keeps the queue empty");
        assert_eq!(receive_error, TryReceiveError::Empty);
        permit.send_control(message(4)).unwrap();
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
        }
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 4);
        assert!(rx.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn last_permit_drop_wakes_receiver_after_last_sender() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        drop(tx);

        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "the reserved permit must keep an empty receiver live"
        );

        drop(permit);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("permit Drop must wake the already-waiting receiver")
                .expect("queue state remains valid")
                .is_none(),
            "dropping the final producer capability must wake terminal EOF"
        );
    }

    #[tokio::test]
    async fn last_permit_commit_wakes_receiver_after_last_sender() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        drop(tx);

        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "the reserved permit must keep an empty receiver live"
        );

        permit.send_control(message(6)).unwrap();
        assert_eq!(
            message_id(
                &tokio::time::timeout(Duration::from_secs(1), waiter)
                    .await
                    .expect("permit commit must wake the already-waiting receiver")
                    .expect("queue state remains valid")
                    .expect("the committed control must be delivered")
            ),
            6
        );
    }

    #[tokio::test]
    async fn two_permits_conserve_counts_across_mixed_drop_and_commit() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let dropped = tx.try_reserve_control().unwrap();
        let committed = tx.try_reserve_control().unwrap();
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 2);
            assert_eq!(state.permit_count, 2);
        }
        drop(tx);
        drop(dropped);
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 1);
            assert_eq!(state.permit_count, 1);
            assert!(state.producers_open());
        }

        let delivered = {
            let waiter = rx.recv();
            tokio::pin!(waiter);
            assert!(futures_util::poll!(waiter.as_mut()).is_pending());
            committed.send_control(message(9)).unwrap();
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("the surviving permit commit must wake the receiver")
                .expect("queue state remains valid")
                .expect("the committed control must be delivered")
        };
        assert_eq!(message_id(&delivered), 9);
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
            assert!(!state.producers_open());
        }
        assert!(rx.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stale_final_permit_wakes_receiver_to_eof_after_transition_drains() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let transition_sender = tx.clone();
        let permit = tx
            .try_reserve_control_scoped(0, None)
            .expect("reserve generation-zero control capacity");
        transition_sender
            .try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .expect("the second producer advances the generation");
        drop(tx);
        drop(transition_sender);

        assert!(matches!(
            rx.recv().await.unwrap().unwrap().payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "the stale permit remains the final producer capability"
        );

        assert_eq!(
            permit
                .send_control_scoped(message(7), 0, None)
                .expect("stale scoped send resolves as cancellation"),
            EnqueueOutcome::CANCELED
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("stale cancellation must wake the already-waiting receiver")
                .expect("queue state remains valid")
                .is_none(),
            "the receiver must observe EOF after its last stale permit resolves"
        );
    }

    #[tokio::test]
    async fn stale_final_permit_wakes_batched_receiver_to_eof_after_transition_drains() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let transition_sender = tx.clone();
        let permit = tx
            .try_reserve_control_scoped(0, None)
            .expect("reserve generation-zero control capacity");
        transition_sender
            .try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .expect("the second producer advances the generation");
        drop(tx);
        drop(transition_sender);

        assert!(matches!(
            rx.recv_batched(16, Duration::from_secs(10))
                .await
                .unwrap()
                .unwrap()
                .payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        let waiter = rx.recv_batched(16, Duration::from_secs(10));
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "the stale permit remains the final producer capability"
        );

        assert_eq!(
            permit
                .send_control_scoped(message(7), 0, None)
                .expect("stale scoped send resolves as cancellation"),
            EnqueueOutcome::CANCELED
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("stale cancellation must wake the batched production receiver")
                .expect("queue state remains valid")
                .is_none(),
            "the batched receiver must observe EOF after its last stale permit resolves"
        );
    }

    #[tokio::test]
    async fn stale_transition_permit_wakes_receiver_to_eof_after_peer_transition() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let committed = tx
            .try_reserve_control_scoped(1, None)
            .expect("reserve the first next-generation transition permit");
        let stale = tx
            .try_reserve_control_scoped(1, None)
            .expect("reserve the second next-generation transition permit");
        committed
            .send_control_scoped(Arc::new(ServerMessage::RoomLeft), 1, None)
            .expect("the first permit commits generation one");
        drop(tx);

        assert!(matches!(
            rx.recv().await.unwrap().unwrap().payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(
            futures_util::poll!(waiter.as_mut()).is_pending(),
            "the second transition permit remains the final producer"
        );

        assert_eq!(
            stale
                .send_control_scoped(Arc::new(ServerMessage::RoomLeft), 1, None)
                .expect("the duplicate transition resolves as stale"),
            EnqueueOutcome::CANCELED
        );
        assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("stale transition cancellation must wake the receiver")
            .expect("queue state remains valid")
            .is_none());
    }

    #[tokio::test]
    async fn unscoped_transition_permit_error_wakes_final_receiver() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx
            .try_reserve_control()
            .expect("reserve through the raw unscoped test seam");
        drop(tx);

        let waiter = rx.recv();
        tokio::pin!(waiter);
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        assert!(
            permit
                .send_control(Arc::new(ServerMessage::RoomLeft))
                .is_err(),
            "a transition requires the DeliveryPermit scope wrapper"
        );
        assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("unscoped transition rejection must wake the receiver")
            .expect("queue state remains valid")
            .is_none());
    }

    #[tokio::test]
    async fn closed_receiver_rejects_held_permit_and_releases_last_producer() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        drop(tx);
        rx.close();

        assert!(
            permit.send_control(message(4)).is_err(),
            "a closed receiver must reject an already-reserved control"
        );
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
            assert_eq!(state.control.len(), 0);
            assert!(!state.producers_open());
        }
        assert!(rx.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn accountability_failure_rejects_held_permit_and_releases_capacity() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        let permit = tx.try_reserve_control().unwrap();
        tx.try_enqueue_data(data(1, DeliveryClass::Latest, Some(7), 1))
            .expect("fill the data lane while control capacity is reserved");
        assert!(matches!(
            tx.try_enqueue_data(data(2, DeliveryClass::Latest, Some(7), 2)),
            Err(TryEnqueueError::AccountabilityUnavailable(_))
        ));

        assert!(
            permit.send_control(message(4)).is_err(),
            "an accountability-terminal queue must reject a held control permit"
        );
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
            assert_eq!(state.control.len(), 0);
            assert!(!state.accepting());
        }
        assert_eq!(
            rx.recv().await.unwrap_err(),
            TryReceiveError::AccountabilityFailed
        );
    }

    #[tokio::test]
    async fn scoped_permit_revalidates_generation_at_commit_and_releases_capacity() {
        let (tx, mut rx) = channel(1, 2);
        tx.set_protocol_version(3);
        let permit = tx
            .try_reserve_control_scoped(0, None)
            .expect("reserve generation-zero control capacity");
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .expect("the second slot admits a competing generation transition");

        assert_eq!(
            permit
                .send_control_scoped(message(4), 0, None)
                .expect("stale scoped send resolves as cancellation"),
            EnqueueOutcome::CANCELED
        );
        {
            let state = rx.shared.state();
            assert_eq!(state.reserved_control, 0);
            assert_eq!(state.permit_count, 0);
            assert_eq!(state.enqueue_generation, 1);
            assert_eq!(state.barriers.len(), 1);
            assert_eq!(state.control.len(), 0);
        }

        tx.try_enqueue_control_scoped(message(5), None, 1)
            .expect("canceled permit must return its slot to the new generation");
        assert!(matches!(
            rx.recv().await.unwrap().unwrap().payload,
            OutboundPayload::Message(message) if matches!(message.as_ref(), ServerMessage::RoomLeft)
        ));
        assert_eq!(message_id(&rx.recv().await.unwrap().unwrap()), 5);
    }

    #[tokio::test]
    async fn cloned_sender_keeps_receiver_open_until_last_sender_drops() {
        let (tx, mut rx) = channel(1, 1);
        let clone = tx.clone();
        drop(tx);
        let result = rx.try_recv();
        assert_eq!(result.unwrap_err(), TryReceiveError::Empty);

        drop(clone);
        assert!(rx.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn waiting_receiver_observes_final_producer_enqueue_before_disconnect() {
        let (tx, mut rx) = channel(1, 1);
        let waiter = tokio::spawn(async move {
            let item = rx.recv().await;
            let closed = rx.recv().await;
            (item, closed)
        });
        tokio::task::yield_now().await;
        tx.try_enqueue_control(message(5)).unwrap();
        drop(tx);
        let (item, closed) = waiter.await.unwrap();
        assert_eq!(message_id(&item.unwrap().unwrap()), 5);
        assert!(closed.unwrap().is_none());
    }

    fn unsupported_metadata(
        class: DeliveryClass,
        from_player: u128,
        seq: u64,
    ) -> DataDeliveryMetadata {
        DataDeliveryMetadata {
            class,
            key: None,
            from_player: PlayerId::from_u128(from_player),
            room_id: RoomId::from_u128(5),
            epoch: 6,
            seq,
        }
    }

    /// One frame per omitted message made accountability cost the weakest
    /// recipient several times the payload it replaced (issue #212). Contiguous
    /// omissions must collapse into one range while the counters stay exact.
    #[test]
    fn unsupported_format_reports_coalesce_and_stay_exact_per_class() {
        let (tx, rx) = channel(1, 1);
        tx.set_protocol_version(3);
        for seq in 7..=9 {
            assert!(
                rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Volatile, 4, seq)),
                "contiguous omissions from one sender must coalesce"
            );
        }
        // A different class cannot share a range: `UnsupportedFormat` is the one
        // gap reason every class uses, so merging across classes would lose the
        // attribution the per-class counters need.
        assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 10)));
        // A different sender starts its own range.
        assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Volatile, 11, 1)));

        let report = rx
            .pending_unsupported_report()
            .expect("pending accountability must be reportable");
        assert_eq!(report.per_class.volatile.unsupported_format, 4);
        assert_eq!(report.per_class.reliable.unsupported_format, 1);
        let ranges: Vec<_> = report
            .gaps
            .iter()
            .map(|gap| (gap.from_player, gap.from_seq, gap.to_seq, gap.reason))
            .collect();
        assert_eq!(
            ranges,
            vec![
                (
                    PlayerId::from_u128(4),
                    10,
                    10,
                    DeliveryGapReason::UnsupportedFormat
                ),
                (
                    PlayerId::from_u128(4),
                    7,
                    9,
                    DeliveryGapReason::UnsupportedFormat
                ),
                (
                    PlayerId::from_u128(11),
                    1,
                    1,
                    DeliveryGapReason::UnsupportedFormat
                ),
            ],
            "five omissions must be reported as three exact ranges"
        );
        rx.commit_pending_unsupported_report(&report);
        assert!(
            rx.pending_unsupported_report().is_none(),
            "a committed report leaves nothing pending"
        );
    }

    /// The connection's teardown flushes whatever is still coalesced, so closing
    /// the queue must not strand it: `finalize_closed_connection` reports the
    /// pending ranges *after* `rx.close()`, and a cleared or refused buffer there
    /// would silently drop the last omissions instead of reporting them.
    #[test]
    fn closing_the_queue_preserves_pending_unsupported_accountability() {
        let (tx, mut rx) = channel(1, 1);
        tx.set_protocol_version(3);
        assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
        rx.close();
        let report = rx
            .pending_unsupported_report()
            .expect("a closing connection must still be able to report its last omissions");
        assert_eq!(report.per_class.reliable.unsupported_format, 1);
        assert_eq!(report.gaps.len(), 1);
    }

    /// The pending report is bounded by the canonical per-report gap maximum.
    /// Hitting the bound asks the writer to flush rather than dropping
    /// accountability, and the displaced omission is held once that write lands.
    #[test]
    fn pending_unsupported_report_is_bounded_and_asks_for_a_flush_when_full() {
        let (tx, rx) = channel(1, 1);
        tx.set_protocol_version(3);
        // Every second sequence is a hole, so no two omissions can merge.
        let mut needed_flush = 0usize;
        let mut displaced = None;
        for index in 0..=DELIVERY_REPORT_MAX_GAPS {
            let metadata = unsupported_metadata(DeliveryClass::Reliable, 4, (index as u64) * 2);
            if !rx.record_unsupported_format(metadata) {
                needed_flush += 1;
                displaced = Some(metadata);
            }
        }
        assert_eq!(
            needed_flush, 1,
            "only the omission past the bound needs its own frame"
        );

        let full = rx
            .pending_unsupported_report()
            .expect("the bounded report is ready to write");
        assert_eq!(full.gaps.len(), DELIVERY_REPORT_MAX_GAPS);
        assert_eq!(
            full.per_class.reliable.unsupported_format,
            DELIVERY_REPORT_MAX_GAPS as u64
        );
        rx.commit_pending_unsupported_report(&full);

        // The writer holds the displaced omission only after that write landed.
        assert!(
            rx.hold_unsupported_format(displaced.expect("an omission was displaced")),
            "the emptied report has room for the displaced range"
        );
        let remainder = rx
            .pending_unsupported_report()
            .expect("the displaced omission is still accounted for");
        assert_eq!(remainder.gaps.len(), 1);
        assert_eq!(
            remainder.per_class.reliable.unsupported_format,
            DELIVERY_REPORT_MAX_GAPS as u64 + 1,
            "counters advance monotonically with the ranges that explain them"
        );
    }

    /// A recipient that never negotiated v3 receives no `DeliveryReport` at all,
    /// so nothing may accumulate for it — a later flush would put a v3-only
    /// frame on a frozen v2 wire.
    #[test]
    fn pre_v3_recipients_accumulate_no_delivery_report() {
        let (_tx, rx) = channel(1, 1);
        assert!(rx.record_unsupported_format(unsupported_metadata(DeliveryClass::Reliable, 4, 1)));
        assert!(rx.pending_unsupported_report().is_none());
        assert_eq!(
            rx.shared.state().counters.reliable.unsupported_format,
            1,
            "the omission is still counted internally"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unsupported_notice_limiter_is_per_sender_and_reports_suppression() {
        let (_tx, rx) = channel(1, 1);
        let first = PlayerId::from_u128(1);
        let second = PlayerId::from_u128(2);

        assert_eq!(rx.unsupported_notice(first), Some(0));
        assert_eq!(rx.unsupported_notice(first), None);
        assert_eq!(rx.unsupported_notice(second), Some(0));
        tokio::time::advance(UNSUPPORTED_NOTICE_INTERVAL - Duration::from_millis(1)).await;
        assert_eq!(rx.unsupported_notice(first), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(rx.unsupported_notice(first), Some(2));
        assert_eq!(rx.unsupported_notice(first), None);
    }

    #[tokio::test(start_paused = true)]
    async fn unsupported_notice_limiter_bounds_sender_state() {
        let (_tx, rx) = channel(1, 1);
        for ordinal in 0..=MAX_UNSUPPORTED_NOTICE_SENDERS {
            assert_eq!(
                rx.unsupported_notice(PlayerId::from_u128(ordinal as u128 + 1)),
                Some(0)
            );
        }
        assert_eq!(
            rx.shared
                .unsupported_notices
                .lock()
                .expect("notice limiter poisoned")
                .senders
                .len(),
            MAX_UNSUPPORTED_NOTICE_SENDERS
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_observes_enqueue_after_startup_in_both_lanes() {
        for protocol_version in [2, 3] {
            let (tx, rx) = channel(4, 4);
            tx.set_protocol_version(protocol_version);
            let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
            assert!(futures_util::poll!(expiry.as_mut()).is_pending());

            // Pre-v3 must watch the effective reliable class, even when the
            // producer requested a lossy class.
            let class = if protocol_version == 2 {
                DeliveryClass::Volatile
            } else {
                DeliveryClass::Reliable
            };
            tx.try_enqueue_data(data(1, class, None, 1)).unwrap();
            assert!(futures_util::poll!(expiry.as_mut()).is_pending());
            tokio::time::advance(Duration::from_millis(99)).await;
            tokio::task::yield_now().await;
            assert!(
                futures_util::poll!(expiry.as_mut()).is_pending(),
                "protocol {protocol_version} must retain the full reliable budget"
            );
            tokio::time::timeout(Duration::from_millis(2), expiry)
                .await
                .unwrap_or_else(|_| panic!("protocol {protocol_version} missed reliable expiry"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_deadline_lookup_stops_at_each_lanes_first_reliable_row() {
        // The visit count is exact at each depth, so Miri uses a shallow queue.
        const DEPTH: usize = if cfg!(miri) { 128 } else { 1_024 };
        for version in [2, 3] {
            let (tx, mut rx) = channel(DEPTH, 4);
            tx.set_protocol_version(version);
            for seq in 1..=u64::try_from(DEPTH).unwrap() {
                tx.try_enqueue_data(data(seq, DeliveryClass::Reliable, None, seq))
                    .unwrap();
                tokio::time::advance(Duration::from_micros(1)).await;
            }
            let mut visits = 0;
            for seq in 1..=u64::try_from(DEPTH).unwrap() {
                {
                    let state = rx.shared.state();
                    let lane = if version == 2 {
                        &state.legacy
                    } else {
                        &state.data
                    };
                    let expected = lane
                        .iter()
                        .filter(|row| row.class() == Some(DeliveryClass::Reliable))
                        .map(|row| row.enqueued_at)
                        .min();
                    let actual =
                        oldest_reliable_in_lane(&state, lane.iter().inspect(|_| visits += 1));
                    assert_eq!(actual, expected);
                    assert_eq!(oldest_reliable_enqueued_at(&state), expected);
                }
                let item = rx.try_recv().unwrap();
                assert_eq!(message_id(&item), seq);
            }
            assert_eq!(
                visits, DEPTH,
                "v{version}: reliable drain must use linear lookup work"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_deadlines_match_full_scan_across_lossy_rows_and_generations() {
        let (tx, mut rx) = channel(16, 16);
        tx.try_enqueue_control(message(100)).unwrap();
        tx.try_enqueue_data(data(1, DeliveryClass::Volatile, None, 1))
            .unwrap();
        tx.set_protocol_version(3);
        for (seq, class, key) in [
            (2, DeliveryClass::Latest, Some(10)),
            (3, DeliveryClass::Volatile, None),
            (4, DeliveryClass::Reliable, None),
            (5, DeliveryClass::Latest, Some(10)),
            (6, DeliveryClass::Reliable, None),
        ] {
            tokio::time::advance(Duration::from_micros(1)).await;
            tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
        }
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        tokio::time::advance(Duration::from_micros(1)).await;
        tx.try_enqueue_data(data(7, DeliveryClass::Reliable, None, 7))
            .unwrap();
        for (kind, id) in [
            ("message", 100),
            ("message", 1),
            ("report", 2),
            ("message", 3),
            ("message", 4),
            ("message", 5),
            ("message", 6),
            ("barrier", 0),
            ("message", 7),
        ] {
            {
                let state = rx.shared.state();
                let expected = [&state.legacy, &state.control, &state.data, &state.barriers]
                    .into_iter()
                    .flatten()
                    .filter(|row| row.class() == Some(DeliveryClass::Reliable))
                    .map(|row| row.enqueued_at)
                    .min();
                assert_eq!(oldest_reliable_enqueued_at(&state), expected);
            }
            let item = rx.try_recv().unwrap();
            match kind {
                "report" => assert_eq!(report(item).gaps[0].from_seq, id),
                "barrier" => assert!(matches!(
                    item.payload,
                    OutboundPayload::Message(message) if matches!(*message, ServerMessage::RoomLeft)
                )),
                _ => assert_eq!(message_id(&item), id),
            }
        }
        let empty = rx.try_recv();
        assert_eq!(empty.unwrap_err(), TryReceiveError::Empty);
        assert_eq!(rx.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_rechecks_removed_rows_and_fresh_successors() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(50)).await;
        assert_eq!(message_id(&rx.try_recv().unwrap()), 1);

        // Settle the obsolete timer before adding a new row. A timer wake
        // alone must never close a queue whose reliable row already left.
        tokio::time::advance(Duration::from_millis(51)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), expiry.as_mut())
                .await
                .is_err(),
            "an obsolete timer must stay pending through timer-driver progress"
        );

        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(99)).await;
        tokio::task::yield_now().await;
        assert!(
            futures_util::poll!(expiry.as_mut()).is_pending(),
            "the successor must receive its own enqueue-age budget"
        );
        tokio::time::timeout(Duration::from_millis(2), expiry)
            .await
            .expect("the fresh successor must eventually expire");
        assert_eq!(message_id(&rx.try_recv().unwrap()), 2);
    }

    /// #1941: a reliable row behind a resident reliable row cannot move the
    /// oldest reliable age, so it must not wake the sojourn watcher. Only the
    /// change from no resident reliable row to one does, on both lanes.
    #[test]
    fn only_the_first_resident_reliable_row_wakes_the_sojourn_watcher() {
        for version in [2, 3] {
            let (tx, mut rx) = channel(16, 4);
            tx.set_protocol_version(version);
            let notifications = |rx: &OutboundReceiver| {
                rx.shared
                    .reliable_added_notifications
                    .load(Ordering::Relaxed)
            };
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            assert_eq!(notifications(&rx), 1, "v{version}: none to some");
            for id in 2..=9 {
                tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
                    .unwrap();
            }
            assert_eq!(
                notifications(&rx),
                1,
                "v{version}: rows behind a resident row keep the oldest age"
            );
            for id in 1..=9 {
                assert_eq!(message_id(&rx.try_recv().unwrap()), id);
            }
            let drained = rx.try_recv();
            assert!(matches!(drained, Err(TryReceiveError::Empty)));
            assert_eq!(rx.oldest_reliable_enqueued_at(), None);
            tx.try_enqueue_data(data(10, DeliveryClass::Reliable, None, 10))
                .unwrap();
            assert_eq!(notifications(&rx), 2, "v{version}: none to some again");
        }
    }

    /// #2018: while the sojourn watcher waits on a resident row's deadline,
    /// an admission cannot move that deadline earlier, so it takes no wake.
    /// The watcher still closes on time for the row that stays.
    #[tokio::test(start_paused = true)]
    async fn a_sojourn_watcher_on_a_deadline_takes_no_wake_per_admission() {
        let (tx, mut rx) = channel(16, 4);
        tx.set_protocol_version(3);
        let wakes = |rx: &OutboundReceiver| rx.shared.reliable_added_wakes.load(Ordering::Relaxed);
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        assert_eq!(
            wakes(&rx),
            1,
            "the watcher waits for an admission, so the first one wakes it"
        );
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        // Each row leaves after 10 ms and the next one arrives at once: a
        // healthy stream, far below the budget, for 4 budgets.
        for id in 2..=40 {
            tokio::time::advance(Duration::from_millis(10)).await;
            assert!(futures_util::poll!(expiry.as_mut()).is_pending());
            assert_eq!(message_id(&rx.try_recv().unwrap()), id - 1);
            tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
                .unwrap();
        }
        assert_eq!(
            wakes(&rx),
            1,
            "admissions behind a deadline timer must not wake the watcher"
        );
        // The last row stays: it expires one budget after its admission, not
        // at a removed row's deadline.
        let admitted = Instant::now();
        tokio::time::advance(Duration::from_millis(99)).await;
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::timeout(Duration::from_millis(2), expiry)
            .await
            .expect("the resident row must expire");
        assert_eq!(Instant::now(), admitted + Duration::from_millis(100));
    }

    /// #2018: a pop wakes capacity waiters only while a producer waits, and a
    /// waiting producer still wakes.
    #[tokio::test]
    async fn pops_notify_capacity_only_while_a_producer_waits() {
        let (tx, mut rx) = channel(2, 2);
        tx.set_protocol_version(3);
        let notifications =
            |rx: &OutboundReceiver| rx.shared.capacity_notifications.load(Ordering::Relaxed);
        for id in 1..=20 {
            tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
                .unwrap();
            assert_eq!(message_id(&rx.try_recv().unwrap()), id);
        }
        assert_eq!(
            notifications(&rx),
            0,
            "no producer waits, so no pop notifies"
        );

        rx.shared.state().active_room = Some(RoomId::from_u128(2));
        tx.try_enqueue_data(data(21, DeliveryClass::Reliable, None, 21))
            .unwrap();
        tx.try_enqueue_data(data(22, DeliveryClass::Reliable, None, 22))
            .unwrap();
        let mut parked =
            Box::pin(tx.enqueue_data_scoped(data(23, DeliveryClass::Reliable, None, 23), 0));
        assert!(futures_util::poll!(parked.as_mut()).is_pending());
        assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 1);
        assert_eq!(message_id(&rx.try_recv().unwrap()), 21);
        assert_eq!(notifications(&rx), 1, "the pop wakes the waiting producer");
        let outcome = tokio::time::timeout(Duration::from_secs(1), parked)
            .await
            .expect("the pop wakes the parked producer")
            .expect("the woken producer enqueues");
        assert!(outcome.enqueued);
        assert_eq!(
            rx.shared.capacity_waiters.load(Ordering::SeqCst),
            0,
            "a finished wait is no longer counted"
        );

        // A canceled wait is no longer counted either.
        let mut canceled =
            Box::pin(tx.enqueue_data_scoped(data(24, DeliveryClass::Reliable, None, 24), 0));
        assert!(futures_util::poll!(canceled.as_mut()).is_pending());
        assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 1);
        drop(canceled);
        assert_eq!(rx.shared.capacity_waiters.load(Ordering::SeqCst), 0);
    }

    /// #1941: a receive with an item ready registers no waiter. A receive on
    /// an empty queue still registers one, and the next enqueue wakes it.
    #[tokio::test]
    async fn receive_registers_a_waiter_only_on_an_empty_queue() {
        let (tx, mut rx) = channel(16, 4);
        tx.set_protocol_version(3);
        let registrations =
            |rx: &OutboundReceiver| rx.shared.item_waiter_registrations.load(Ordering::Relaxed);
        for id in 1..=4 {
            tx.try_enqueue_data(data(id, DeliveryClass::Reliable, None, id))
                .unwrap();
        }
        for id in 1..=2 {
            let item = rx.recv().await.unwrap().unwrap();
            assert_eq!(message_id(&item), id);
        }
        for id in 3..=4 {
            let item = rx.recv_batched(1, Duration::ZERO).await.unwrap().unwrap();
            assert_eq!(message_id(&item), id);
        }
        assert_eq!(registrations(&rx), 0, "ready items need no waiter");
        let mut waiting = Box::pin(rx.recv());
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        tx.try_enqueue_data(data(5, DeliveryClass::Reliable, None, 5))
            .unwrap();
        let item = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the enqueue wakes the waiting receive")
            .unwrap()
            .unwrap();
        assert_eq!(message_id(&item), 5);
        assert!(registrations(&rx) >= 1, "an empty queue registers a waiter");
    }

    /// #1941: a receive tries the queue before it registers a waiter, so it
    /// must try again after it registers. The last sender drops in that gap
    /// and wakes no waiter (`notify_waiters` stores no permit), so only the
    /// second try sees the closed queue.
    #[tokio::test]
    async fn receive_sees_a_close_between_its_first_try_and_its_waiter() {
        for batched in [false, true] {
            let (tx, mut rx) = channel(16, 4);
            tx.set_protocol_version(3);
            tx.drop_before_item_waiter_for_test();
            let received = if batched {
                tokio::time::timeout(Duration::from_secs(5), rx.recv_batched(4, Duration::ZERO))
                    .await
            } else {
                tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
            };
            assert!(
                matches!(received, Ok(Ok(None))),
                "batched={batched}: the receive must end, not wait for a wakeup"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_includes_rows_behind_generation_barriers() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
            .unwrap();
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let expiry = rx.reliable_sojourn_expired(Duration::from_millis(100));
        tokio::time::timeout(Duration::from_millis(102), expiry)
            .await
            .expect("a future-generation reliable row must retain its enqueue-age bound");
        assert!(
            rx.try_recv().unwrap().transition_barrier,
            "watching expiry must preserve the transition barrier"
        );
        assert_eq!(message_id(&rx.try_recv().unwrap()), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_stale_timer_does_not_expire_fresh_resident_row() {
        let (tx, mut rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(50)).await;
        assert_eq!(message_id(&rx.try_recv().unwrap()), 1);
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tokio::time::advance(Duration::from_millis(51)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), expiry.as_mut())
                .await
                .is_err(),
            "the removed row's timer must not expire its fresh successor"
        );
        tokio::time::advance(Duration::from_millis(47)).await;
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::timeout(Duration::from_millis(2), expiry)
            .await
            .expect("the successor expires at its own absolute deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_keeps_zero_and_overflow_budgets_inert() {
        for budget in [Duration::ZERO, Duration::from_secs(u64::MAX)] {
            let (tx, rx) = channel(4, 4);
            tx.set_protocol_version(3);
            let mut expiry = Box::pin(rx.reliable_sojourn_expired(budget));
            assert!(futures_util::poll!(expiry.as_mut()).is_pending());
            tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(60), expiry)
                    .await
                    .is_err(),
                "budget {budget:?} must not become an immediate reliable expiry"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_sojourn_watcher_enqueue_at_expiry_cannot_refresh_oldest_age() {
        let (tx, rx) = channel(4, 4);
        tx.set_protocol_version(3);
        tx.try_enqueue_data(data(1, DeliveryClass::Reliable, None, 1))
            .unwrap();
        let mut expiry = Box::pin(rx.reliable_sojourn_expired(Duration::from_millis(100)));
        assert!(futures_util::poll!(expiry.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(100)).await;
        tx.try_enqueue_data(data(2, DeliveryClass::Reliable, None, 2))
            .unwrap();
        tokio::time::timeout(Duration::from_millis(2), expiry)
            .await
            .expect("a simultaneous enqueue must not reset the overdue row's deadline");
        assert_eq!(rx.len(), 2, "the watcher must leave queue ownership intact");
    }
    /// Compare the cache with all resident lanes through loss, cancellation and generation changes.
    #[tokio::test(start_paused = true)]
    async fn reliable_deadline_cache_survives_lossy_mutation_and_receive_cancellation() {
        fn check(rx: &OutboundReceiver) {
            let state = rx.shared.state();
            let expected = [&state.legacy, &state.control, &state.data, &state.barriers]
                .into_iter()
                .flatten()
                .filter(|row| row.class() == Some(DeliveryClass::Reliable))
                .map(|row| row.enqueued_at)
                .min();
            assert_eq!(oldest_reliable_enqueued_at(&state), expected);
        }
        for version in [2, 3] {
            for batched in [false, true] {
                let (tx, mut rx) = channel(3, 16);
                tx.set_protocol_version(version);
                for (seq, class, key) in [
                    (1, DeliveryClass::Reliable, None),
                    (2, DeliveryClass::Volatile, None),
                    (3, DeliveryClass::Latest, Some(10)),
                ] {
                    tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
                    check(&rx);
                    tokio::time::advance(Duration::from_micros(1)).await;
                }
                if version == 3 {
                    tx.try_enqueue_data(data(4, DeliveryClass::Latest, Some(10), 4))
                        .unwrap();
                    check(&rx);
                    tx.try_enqueue_data(data(5, DeliveryClass::Latest, Some(11), 5))
                        .unwrap();
                    check(&rx);
                    assert_eq!(rx.shared.state().counters.latest.superseded, 1);
                    assert_eq!(rx.shared.state().counters.volatile.dropped, 1);
                }
                while !rx.is_empty() {
                    check(&rx);
                    let selected = if batched {
                        rx.recv_batched(16, Duration::ZERO).await.unwrap().unwrap()
                    } else {
                        rx.recv().await.unwrap().unwrap()
                    };
                    check(&rx);
                    // A writer can discard its selected frame without restoring resident debt.
                    drop(selected);
                }
                {
                    let waiting = async {
                        if batched {
                            rx.recv_batched(16, Duration::ZERO).await
                        } else {
                            rx.recv().await
                        }
                    };
                    tokio::pin!(waiting);
                    assert!(futures_util::poll!(&mut waiting).is_pending());
                }
                check(&rx);
                tx.try_enqueue_transition(Arc::new(ServerMessage::RoomLeft), 1)
                    .unwrap();
                tx.try_enqueue_data(data(6, DeliveryClass::Reliable, None, 6))
                    .unwrap();
                check(&rx);
                while !rx.is_empty() {
                    let selected = if batched {
                        rx.recv_batched(16, Duration::ZERO).await.unwrap().unwrap()
                    } else {
                        rx.recv().await.unwrap().unwrap()
                    };
                    drop(selected);
                    check(&rx);
                }
                assert_eq!(rx.oldest_reliable_enqueued_at(), None);
            }
        }
    }
    mod deadline_scan_cost {
        use super::*;

        /// Bound production deadline-scan work while preserving exact frame order and timestamps.
        #[tokio::test(start_paused = true)]
        async fn live_writer_deadline_lookups_do_linear_work_across_lossy_backlogs() {
            const DEPTH: usize = 1_024;
            for mode in [
                "volatile",
                "latest",
                "reliable",
                "lossy_prefix",
                "alternating",
            ] {
                for batched in [false, true] {
                    let (tx, mut rx) = channel(DEPTH, 4);
                    tx.set_protocol_version(3);
                    let mut reliable_deadlines = std::collections::VecDeque::new();
                    for seq in 1..=u64::try_from(DEPTH).unwrap() {
                        let class = match mode {
                            "latest" => DeliveryClass::Latest,
                            "reliable" => DeliveryClass::Reliable,
                            "lossy_prefix" if seq == u64::try_from(DEPTH).unwrap() => {
                                DeliveryClass::Reliable
                            }
                            "alternating" if seq % 2 == 0 => DeliveryClass::Reliable,
                            _ => DeliveryClass::Volatile,
                        };
                        let key =
                            (class == DeliveryClass::Latest).then_some(u32::try_from(seq).unwrap());
                        if class == DeliveryClass::Reliable {
                            reliable_deadlines.push_back((seq, Instant::now()));
                        }
                        tx.try_enqueue_data(data(seq, class, key, seq)).unwrap();
                        tokio::time::advance(Duration::from_micros(1)).await;
                    }
                    for seq in 1..=u64::try_from(DEPTH).unwrap() {
                        let expected = reliable_deadlines.front().map(|(_, deadline)| *deadline);
                        assert_eq!(rx.oldest_reliable_enqueued_at(), expected);
                        let item = if batched {
                            rx.recv_batched(32, Duration::ZERO).await.unwrap().unwrap()
                        } else {
                            rx.try_recv().unwrap()
                        };
                        assert_eq!(message_id(&item), seq);
                        if reliable_deadlines
                            .front()
                            .is_some_and(|(reliable_seq, _)| *reliable_seq == seq)
                        {
                            reliable_deadlines.pop_front();
                        }
                    }
                    assert!(reliable_deadlines.is_empty());
                    assert_eq!(rx.oldest_reliable_enqueued_at(), None);
                    let visits = rx.shared.state().reliable_scan_visits.get();
                    println!("RELIABLE_DEADLINE_SCAN mode={mode} batched={batched} depth={DEPTH} visits={visits}");
                    assert!(
                        visits <= 2 * DEPTH,
                        "{mode} batched={batched}: deadline scans must be linear, got {visits}"
                    );
                }
            }
        }
    }

    /// Keep receiver EOF independent of metrics observation ownership.
    #[tokio::test]
    async fn queue_observers_do_not_keep_producers_open() {
        let (sender, mut receiver) = channel(4, 4);
        let observer = sender.observer();
        sender.try_enqueue_control(message(1)).unwrap();
        drop(sender);
        assert_eq!(observer.depth_and_oldest().0, 1);
        assert_eq!(message_id(&receiver.recv().await.unwrap().unwrap()), 1);
        let end = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("observers must not extend the producer lifetime")
            .unwrap();
        assert!(end.is_none());
        assert_eq!(observer.depth_and_oldest(), (0, None));
    }
}
