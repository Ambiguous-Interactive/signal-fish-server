//! Per-session (per-room) records for the metrics surface.
//!
//! One record per room answers "where did this room live, who was in it, and
//! how long did it run" for application-owned room directories and per-session
//! telemetry (issues #708, #763). Records are captured at the room-storage
//! seam ([`crate::database::InMemoryDatabase`]), so every create, join,
//! leave, and close path is counted exactly once.
//!
//! The registry is bounded two ways: active records track live rooms (already
//! capped by room admission), and completed records live in a fixed-size ring
//! that drops the oldest entry. The surface is JSON-only; session cardinality
//! makes Prometheus labels a poor fit.

use std::collections::{BTreeSet, BinaryHeap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use dashmap::DashMap;
use serde::Serialize;
use uuid::Uuid;

use crate::protocol::{Room, RoomId};

/// Maximum number of completed session records retained.
///
/// Records are small (identity plus counters); 1024 entries stay well under a
/// megabyte. Evicted entries are counted, never silently forgotten.
pub const SESSION_RECORDS_COMPLETED_CAP: usize = 1024;

/// Maximum number of active records one `/metrics/sessions` response lists.
///
/// Live rooms are admission-capped far above any single scrape's usefulness
/// (the server-wide ceiling is 10 000 at defaults), and the records are
/// room-cardinality data. The oldest records survive (the snapshot's
/// deterministic order), the omission is flagged `activeTruncated` with the
/// dropped count in `activeOmitted`, and every envelope counter keeps its
/// pre-truncation value.
pub const SESSION_RECORDS_ACTIVE_RESPONSE_CAP: usize = 512;

/// Whole-response byte budget for the `/metrics/sessions` JSON response.
///
/// Sized like the `/metrics` whole-response budget so the structural caps
/// compose: a full completed ring
/// ([`SESSION_RECORDS_COMPLETED_CAP`]) plus a full active response cap
/// ([`SESSION_RECORDS_ACTIVE_RESPONSE_CAP`]) of worst-case-sized records
/// stays inside the budget — pinned by
/// `full_caps_of_worst_case_records_fit_the_response_budget` — and
/// truncation stays a rare fail-visible backstop instead of a steady state.
/// 1.5 MiB: the per-session counters and encoding/version sets added with
/// the #766 fields push the full-caps worst case just past 1 MiB.
pub const SESSIONS_RESPONSE_MAX_BYTES: usize = 1536 * 1024;

/// Why a room closed. Coarse by design: the storage seam knows the deleting
/// path, not the caller's intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCloseReason {
    /// Empty-room cleanup (`cleanup_empty_rooms`).
    Empty,
    /// Inactive-room cleanup (`cleanup_expired_rooms`).
    Expired,
    /// Direct deletion (rollback, drain, or explicit teardown).
    Deleted,
}

/// One room's lifecycle record.
///
/// Timestamps are epoch milliseconds. `players_joined` counts every membership
/// added, including the creator's initial membership and reconnect
/// restorations; `players_left` counts every removal. Spectators are counted
/// separately.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub room_id: Uuid,
    pub room_code: String,
    pub game_name: String,
    pub application_id: Option<Uuid>,
    pub region_id: String,
    pub max_players: u8,
    pub created_at_ms: u64,
    /// Set when the room is removed from storage.
    pub ended_at_ms: Option<u64>,
    pub close_reason: Option<SessionCloseReason>,
    /// False while the room is a hidden pending creation.
    pub published: bool,
    pub players_joined: u64,
    pub players_left: u64,
    pub spectators_joined: u64,
    pub spectators_left: u64,
    /// Distinct player protocol versions observed at membership add, sorted.
    /// Membership is add-only: a version seen once stays listed for the
    /// session's lifetime, so the set describes the session's client mix.
    pub protocol_versions: BTreeSet<u16>,
    /// Distinct game-data wire encodings observed on budget-admitted relayed
    /// frames, sorted (`json`, `message_pack`, `rkyv`, `protobuf`).
    pub game_data_encodings: BTreeSet<String>,
    /// Sender-side budget-admitted game-data frames relayed in this room
    /// (the per-session twin of the charge path behind
    /// `players.relay_bytes_total`).
    pub game_data_messages: u64,
    /// Sender-side budget-admitted game-data payload bytes relayed in this
    /// room (the per-session twin of `players.relay_bytes_total`).
    pub relay_bytes: u64,
    /// Authority switches inside this room (the per-session twin of
    /// `players.authorityTransfers`).
    pub authority_transfers: u64,
    /// Accepted v3 transport reports that established a peer-to-peer path
    /// (the per-session twin of `transport.p2pEstablished`; same definition).
    pub p2p_established: u64,
    /// Accepted v3 transport reports that fell back to the relay floor (the
    /// per-session twin of `transport.relayFallback`; same definition).
    pub relay_fallback: u64,
    /// TURN credentials issued for this room's session plans and ICE
    /// pre-gathers (the per-session twin of
    /// `transport.turnCredentialsIssued`; same definition).
    pub turn_credentials_issued: u64,
    /// Monotonic completion sequence, stamped when the record enters the
    /// completed ring; `null` while the room is active. The `?since=` cursor
    /// compares against this, making completed-session ingest gapless within
    /// the ring's retention window.
    pub seq: Option<u64>,
}

impl SessionRecord {
    fn from_room(room: &Room, published: bool) -> Self {
        Self {
            room_id: room.id,
            room_code: room.code.clone(),
            game_name: room.game_name.clone(),
            application_id: room.application_id,
            region_id: room.region_id.clone(),
            max_players: room.max_players,
            // The room row's own stamp is the single source of truth.
            created_at_ms: u64::try_from(room.created_at.as_millisecond()).unwrap_or(0),
            ended_at_ms: None,
            close_reason: None,
            published,
            // The creator's membership is part of the room row, so the record
            // starts with one joined player (mirroring the server-wide
            // `players.joined` counter, which counts the creator).
            players_joined: 1,
            players_left: 0,
            spectators_joined: 0,
            spectators_left: 0,
            protocol_versions: BTreeSet::new(),
            game_data_encodings: BTreeSet::new(),
            game_data_messages: 0,
            relay_bytes: 0,
            authority_transfers: 0,
            p2p_established: 0,
            relay_fallback: 0,
            turn_credentials_issued: 0,
            seq: None,
        }
    }
}

/// Bounded registry of active and completed session records.
pub struct SessionRecords {
    /// Boxed so each shard table holds pointers, not the full inline record
    /// fields; the records are looked up by pointer on the relay path (#636).
    active: DashMap<RoomId, Box<SessionRecord>>,
    completed: Mutex<VecDeque<SessionRecord>>,
    completed_dropped_total: AtomicU64,
    /// Rooms removed before their first publication. No directory ever saw
    /// them, so they leave no completed record; the counter keeps the drop
    /// visible to operators.
    unpublished_dropped_total: AtomicU64,
    /// Source of the per-record completion sequence ([`SessionRecord::seq`]).
    /// Stamped in ring-insertion order so a `?since=` cursor over the
    /// completed list is gapless within the ring's retention window. Starts
    /// at 1 so a `since=0` bootstrap cursor keeps every completed record.
    next_completed_seq: AtomicU64,
    #[cfg(test)]
    snapshot_pause_for_test: Mutex<Option<std::sync::Arc<std::sync::Barrier>>>,
}

impl Default for SessionRecords {
    fn default() -> Self {
        Self {
            active: DashMap::with_shard_amount(crate::CONNECTION_MAP_SHARD_AMOUNT),
            completed: Mutex::default(),
            completed_dropped_total: AtomicU64::default(),
            unpublished_dropped_total: AtomicU64::default(),
            next_completed_seq: AtomicU64::new(1),
            #[cfg(test)]
            snapshot_pause_for_test: Mutex::default(),
        }
    }
}

/// Point-in-time copy of the registry for one scrape.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionsSnapshot {
    /// Records for live rooms, oldest first (ties broken by room id for a
    /// deterministic order).
    pub active: Vec<SessionRecord>,
    /// Completed records, newest first.
    pub completed: Vec<SessionRecord>,
    /// Live-room count (`active.len()`, kept adjacent to the lists for
    /// convenience).
    pub active_count: usize,
    /// Completed-record count (`completed.len()`).
    pub completed_count: usize,
    /// Ring capacity; oldest completed records are dropped beyond it.
    pub completed_cap: usize,
    /// Total completed records dropped by the ring over the process lifetime.
    pub completed_dropped_total: u64,
    /// Total rooms removed before their first publication. They leave no
    /// completed record because no directory ever saw them.
    pub unpublished_dropped_total: u64,
}

impl SessionRecords {
    pub fn new() -> Self {
        Self::default()
    }

    fn now_ms() -> u64 {
        // Wall clock (durable record): the ended stamp is the storage-removal
        // time on the observability surface; no deadline reads it.
        u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0)
    }

    /// Record a committed room row. `published` is false for hidden pending
    /// creations that become visible through [`Self::record_published`].
    pub(crate) fn record_created(&self, room: &Room, published: bool) {
        self.active
            .insert(room.id, Box::new(SessionRecord::from_room(room, published)));
    }

    /// Mark a pending room visible.
    pub(crate) fn record_published(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.published = true;
        }
    }

    /// Record the room code rotation so the record always carries the
    /// currently routable code.
    pub(crate) fn record_room_code_changed(&self, room_id: &RoomId, new_code: &str) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.room_code = new_code.to_string();
        }
    }

    /// Follow a later application claim or clear so the record never keeps a
    /// stale creation-time owner: the admission path claims the room's owner
    /// at first claimed join, and rollback clears it.
    pub(crate) fn record_application_id_changed(
        &self,
        room_id: &RoomId,
        application_id: Option<Uuid>,
    ) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.application_id = application_id;
        }
    }

    pub(crate) fn record_player_joined(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.players_joined = record.players_joined.saturating_add(1);
        }
    }

    pub(crate) fn record_player_left(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.players_left = record.players_left.saturating_add(1);
        }
    }

    pub(crate) fn record_spectator_joined(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.spectators_joined = record.spectators_joined.saturating_add(1);
        }
    }

    pub(crate) fn record_spectator_left(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.spectators_left = record.spectators_left.saturating_add(1);
        }
    }

    /// Attribute one budget-admitted game-data frame (sender-side payload
    /// bytes and wire encoding) to its room's session.
    pub(crate) fn record_game_data(&self, room_id: &RoomId, bytes: u64, encoding: &str) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.game_data_messages = record.game_data_messages.saturating_add(1);
            record.relay_bytes = record.relay_bytes.saturating_add(bytes);
            // Probe before inserting: the owned insert would allocate on
            // every frame, and the relay charge path stays allocation-free
            // in steady state (one encoding per room in the common case).
            if !record.game_data_encodings.contains(encoding) {
                record.game_data_encodings.insert(encoding.to_string());
            }
        }
    }

    /// Attribute a member's negotiated protocol version to its room's
    /// session. The set is add-only (see [`SessionRecord::protocol_versions`]).
    pub(crate) fn record_member_protocol_version(&self, room_id: &RoomId, version: u16) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.protocol_versions.insert(version);
        }
    }

    /// Attribute one authority switch to the room's session.
    pub(crate) fn record_authority_transfer(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.authority_transfers = record.authority_transfers.saturating_add(1);
        }
    }

    /// Attribute one accepted P2P-establishing transport report to the
    /// reporter's room's session (same definition as the server-wide
    /// `transport.p2pEstablished` counter).
    pub(crate) fn record_p2p_established(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.p2p_established = record.p2p_established.saturating_add(1);
        }
    }

    /// Attribute one accepted relay-fallback transport report to the
    /// reporter's room's session (same definition as the server-wide
    /// `transport.relayFallback` counter).
    pub(crate) fn record_relay_fallback(&self, room_id: &RoomId) {
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.relay_fallback = record.relay_fallback.saturating_add(1);
        }
    }

    /// Attribute TURN credential issuances to the room whose session plan (or
    /// ICE pre-gather) minted them. Zero-count calls are no-ops so callers can
    /// forward their totals unconditionally.
    pub(crate) fn record_turn_credentials(&self, room_id: &RoomId, count: u64) {
        if count == 0 {
            return;
        }
        if let Some(mut record) = self.active.get_mut(room_id) {
            record.turn_credentials_issued = record.turn_credentials_issued.saturating_add(count);
        }
    }

    /// Finalize a removed room. Published rooms move to the completed ring;
    /// rooms that were never visible are dropped without a record (no
    /// directory ever saw them), with the drop counted.
    pub(crate) fn record_closed(&self, room_id: &RoomId, reason: SessionCloseReason) {
        let mut completed = self
            .completed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((_, record)) = self.active.remove(room_id) {
            let mut record = *record;
            if !record.published {
                self.unpublished_dropped_total
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            record.ended_at_ms = Some(Self::now_ms());
            record.close_reason = Some(reason);
            self.push_completed(record, &mut completed);
        }
    }

    fn push_completed(&self, mut record: SessionRecord, completed: &mut VecDeque<SessionRecord>) {
        // Stamp only after taking the ring mutex, so sequence order equals
        // ring order by construction: a scrape takes the same mutex and can
        // never observe a stamped-but-unpushed sequence that would let a
        // `?since=` cursor skip a completion still inside the ring. (Closes
        // are additionally serialized by the storage layer's rooms write
        // lock; the invariant here must not depend on that.)
        record.seq = Some(self.next_completed_seq.fetch_add(1, Ordering::Relaxed));
        if completed.len() == SESSION_RECORDS_COMPLETED_CAP {
            completed.pop_front();
            self.completed_dropped_total.fetch_add(1, Ordering::Relaxed);
        }
        completed.push_back(record);
    }

    /// Copy the registry for one scrape.
    pub fn snapshot(&self) -> SessionsSnapshot {
        self.snapshot_view(None, None)
    }

    /// Snapshot for one scrape with the `/metrics/sessions` query filters
    /// applied (issue #766): `application_id` restricts both lists to one
    /// application's rooms, `since` cursor-filters the completed list to
    /// records whose completion sequence exceeds it (the active list is a
    /// live snapshot and is unaffected). The envelope counts describe the
    /// filtered view — they equal the returned list lengths before response
    /// truncation — while the process-lifetime drop counters stay global.
    pub fn snapshot_view(
        &self,
        since: Option<u64>,
        application_id: Option<Uuid>,
    ) -> SessionsSnapshot {
        self.snapshot_with_active_limit(since, application_id, usize::MAX)
    }

    pub(crate) fn response_snapshot(
        &self,
        since: Option<u64>,
        application_id: Option<Uuid>,
    ) -> SessionsSnapshot {
        self.snapshot_with_active_limit(since, application_id, SESSION_RECORDS_ACTIVE_RESPONSE_CAP)
    }

    fn snapshot_with_active_limit(
        &self,
        since: Option<u64>,
        application_id: Option<Uuid>,
        active_limit: usize,
    ) -> SessionsSnapshot {
        /* A close must not move an active room into this snapshot's completed list. */
        let completed = self
            .completed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scan_started = tracing::enabled!(tracing::Level::TRACE).then(tokio::time::Instant::now);
        let matches_application = |record: &SessionRecord| {
            application_id.is_none_or(|id| record.application_id == Some(id))
        };
        let mut active = Vec::new();
        let mut selected = BinaryHeap::new();
        let mut active_count = 0_usize;
        let mut active_scanned = 0_usize;
        for entry in self.active.iter() {
            active_scanned = active_scanned.saturating_add(1);
            let record = entry.value().as_ref();
            if !matches_application(record) {
                continue;
            }
            active_count = active_count.saturating_add(1);
            if active_limit == usize::MAX {
                active.push(record.clone());
            } else if active.len() < active_limit {
                selected.push((record.created_at_ms, record.room_id, active.len()));
                active.push(record.clone());
            } else if let Some(mut newest) = selected.peek_mut() {
                if (record.created_at_ms, record.room_id) < (newest.0, newest.1) {
                    let position = newest.2;
                    if let Some(selected_record) = active.get_mut(position) {
                        selected_record.clone_from(record);
                        *newest = (record.created_at_ms, record.room_id, position);
                    }
                }
            }
        }
        let scan_duration = scan_started.map(|started| started.elapsed());
        let order = |a: &SessionRecord, b: &SessionRecord| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.room_id.cmp(&b.room_id))
        };
        active.sort_unstable_by(order);
        #[cfg(test)]
        if let Some(pause) = self.snapshot_pause_for_test.lock().unwrap().take() {
            pause.wait();
            pause.wait();
        }
        let completed_records: Vec<SessionRecord> = if since.is_none() && application_id.is_none() {
            completed.iter().rev().cloned().collect()
        } else {
            completed
                .iter()
                .rev()
                .filter(|record| {
                    matches_application(record)
                        && since.is_none_or(|cursor| record.seq.is_some_and(|seq| seq > cursor))
                })
                .cloned()
                .collect()
        };
        let completed_count = completed_records.len();
        let snapshot = SessionsSnapshot {
            active,
            completed: completed_records,
            active_count,
            completed_count,
            completed_cap: SESSION_RECORDS_COMPLETED_CAP,
            completed_dropped_total: self.completed_dropped_total.load(Ordering::Relaxed),
            unpublished_dropped_total: self.unpublished_dropped_total.load(Ordering::Relaxed),
        };
        let capture_duration = scan_started.map(|started| started.elapsed());
        drop(completed);
        if let (Some(scan_duration), Some(capture_duration)) = (scan_duration, capture_duration) {
            tracing::trace!(
                active_scanned,
                active_count,
                active_limit,
                scan_duration_us = u64::try_from(scan_duration.as_micros()).unwrap_or(u64::MAX),
                capture_duration_us =
                    u64::try_from(capture_duration.as_micros()).unwrap_or(u64::MAX),
                "Session snapshot scan completed"
            );
        }
        snapshot
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "session_records_tests.rs"]
mod tests;
