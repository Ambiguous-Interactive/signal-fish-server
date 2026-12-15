use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use super::types::{
    PeerConnectionInfo, PlayerId, PlayerInfo, RoomId, SpectatorInfo, DEFAULT_REGION_ID,
};

/// Maximum accepted join-password length in bytes (issue #525). The password
/// is a room-scoped convenience secret, not an account credential; the bound
/// keeps hashed storage and comparison bounded.
pub const MAX_ROOM_PASSWORD_LENGTH: usize = 256;

/// Salted hash of a room's join password (issue #525).
///
/// The plaintext password never lands in room state, logs, or metrics: the
/// server hashes it once with a per-room random salt and keeps only this
/// credential. Verification is constant-time. The hash is a single unsalted-
/// work pass (no KDF): this is a room-scoped convenience secret guarding
/// admission, not an account password — a process-memory dump (or a
/// persistence adapter's storage) must be treated as exposing the
/// credential to offline guessing.
#[derive(Clone)]
pub struct RoomPasswordCredential {
    salt: [u8; 16],
    hash: [u8; 32],
}

// Neither the salt nor the password hash belongs in diagnostic output.
impl std::fmt::Debug for RoomPasswordCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomPasswordCredential")
            .finish_non_exhaustive()
    }
}

impl RoomPasswordCredential {
    /// Hash a plaintext join password with a fresh random salt.
    pub fn new(password: &str) -> Self {
        use sha2::{Digest, Sha256};
        let salt = *Uuid::new_v4().as_bytes();
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(password.as_bytes());
        Self {
            salt,
            hash: hasher.finalize().into(),
        }
    }

    /// Constant-time comparison of a candidate plaintext against this
    /// credential.
    pub fn matches(&self, password: &str) -> bool {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(self.salt);
        hasher.update(password.as_bytes());
        let candidate: [u8; 32] = hasher.finalize().into();
        subtle_ct_eq(&self.hash, &candidate)
    }
}

/// Constant-time byte-slice equality (`subtle`), for secret comparisons.
fn subtle_ct_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.ct_eq(b).into()
}

// ============================================================================
// ROOM LIFECYCLE DOCUMENTATION
// ============================================================================
//
// This module defines the core room lifecycle state machine for the Signal Fish
// signaling server. Rooms progress through three main states with specific
// triggers and rules governing each transition.
//
// ## Room Lifecycle States
//
// ```text
// [*] --> Waiting: Room Created
//
// Waiting --> Lobby: First player present (max_players is a ceiling, not a gate)
// Lobby --> Finalized: Explicit StartGame (all current players ready)
//
// Finalized --> [*]: Game Started (Room Cleanup)
// Waiting --> [*]: Room Expired (Empty/Inactive Timeout)
// Lobby --> [*]: Room Expired (Inactive Timeout)
// ```
//
// ### 1. Waiting State
//
// - **Description**: Initial state when a room is created. The room is open
//   and accepting new players.
// - **Characteristics**:
//   - Room has fewer players than `max_players`
//   - Players can join freely
//   - Readiness toggles are honored and carried into the Lobby promotion
//   - Room can expire if empty for too long
//
// ### 2. Lobby State
//
// - **Description**: Room has at least one player and players are coordinating
//   readiness to start the game.
// - **Characteristics**:
//   - Room has ≥1 player; `max_players` is a ceiling, not a required count, so
//     the room keeps accepting players (up to `max_players`) while in Lobby
//   - Players can mark themselves ready/unready via `PlayerReady` messages
//   - `ready_players` list tracks who is ready
//   - Transitions to Finalized on an explicit `StartGame` (all current players
//     ready); a full all-ready room does NOT auto-start
//   - Broadcasts `LobbyStateChanged` (with `all_ready`) when ready state changes
//
// ### 3. Finalized State
//
// - **Description**: All players ready, game starting. Legacy, self-declared
//   peer metadata is exchanged.
// - **Characteristics**:
//   - All players have marked ready
//   - `game_finalized_at` timestamp recorded
//   - `GameStarting` message sent with legacy peer metadata
//   - Room typically cleaned up shortly after
//   - No further state transitions possible: Finalized is terminal. Departures
//     never regress room state, and post-finalize `PlayerReady` toggles are
//     rejected with `INVALID_ROOM_STATE`
//   - A Finalized room with an open seat (a member departed) still accepts
//     joins — `add_player_to_room` gates on fullness, plus the running-session
//     capability gate (issue #421: a joiner that cannot run the finalized
//     non-relay session is rejected with `ROOM_SESSION_INCOMPATIBLE`) — so
//     capable seat-filling late joins enter the running session without
//     replaying the lobby cycle
//
// ## Key State Transitions and Protocol Messages
//
// ### Waiting → Lobby
// - **Trigger**: The first player is present (the creator). `max_players` is a
//   ceiling, not a gate — the room enters Lobby immediately and keeps filling.
// - **Condition**: `should_enter_lobby()` returns true (Waiting and non-empty)
// - **Action**: Calls `enter_lobby()`, sets `lobby_started_at` timestamp
// - **Message**: Broadcasts `LobbyStateChanged` with `lobby_state: "lobby"`
//
// ### Lobby → Finalized
// - **Trigger**: An explicit `StartGame` from the authority — or any member when
//   no authority is set. Readiness alone does NOT finalize: `handle_player_ready`
//   only records readiness and broadcasts `all_ready` so clients know `StartGame`
//   is now permitted.
// - **Condition**: The room coordinator's `handle_start_game` (holding the
//   room-operation lock) re-checks that every current member is ready
// - **Action**: The coordinator persists the decision via the storage trait's
//   `finalize_room_game`, which sets `lobby_state = Finalized`, synchronizes
//   the per-player ready flags / `ready_players`, and records the
//   `game_finalized_at` timestamp. (`Room::finalize_game()` is a test-only
//   convenience and is not on the production path.)
// - **Message**: Broadcasts `GameStarting` with legacy peer metadata for all players
//
// ## Protocol Message Flow Example (2 Players)
//
// ```text
// Player1                Server                   Player2
//   |                      |                          |
//   |-- JoinRoom --------->|                          |
//   |<-- RoomJoined -------|                          |
//   |<-- LobbyStateChanged-|   (state: lobby; the     |
//   |                      |    one-time Waiting→Lobby|
//   |                      |    promotion snapshot)   |
//   |                      |<------- JoinRoom --------|
//   |<-- PlayerJoined -----|--- RoomJoined ---------->|
//   |-- PlayerReady ------>|                          |
//   |<-- LobbyStateChanged-|--- LobbyStateChanged --->|
//   |                      |<------- PlayerReady -----|
//   |<-- LobbyStateChanged-|--- LobbyStateChanged --->|
//   |                      |   (all_ready: true)      |
//   |-- StartGame -------->|   (creator finalizes)    |
//   |<-- GameStarting -----|--- GameStarting -------->|
// ```
//
// ## Related Client Messages
//
// - `JoinRoom`: Join or create a room (triggers room creation or player join)
// - `PlayerReady`: Toggle player ready state in lobby
// - `StartGame`: Finalize the lobby (authority, or any member if none set); the
//   server requires every current player ready, then broadcasts `GameStarting`
// - `LeaveRoom`: Leave a room without regressing its lifecycle state
// - `Reconnect`: Reconnect to a room after disconnection
//
// ## Related Server Messages
//
// - `RoomJoined`: Confirm successful room join
// - `PlayerJoined`: Notify others when a player joins
// - `PlayerLeft`: Notify others when a player leaves
// - `LobbyStateChanged`: Notify lobby state changes (waiting/lobby) and ready status
// - `GameStarting`: Notify game finalization with legacy peer metadata
//
// ## Edge Cases
//
// - **Single Player Rooms** (`max_players = 1`): The room enters Lobby as soon
//   as the lone player joins (`should_enter_lobby()` requires only ≥1 player).
//   The player readies and sends `StartGame`; the server permits a solo start
//   (min 1 ready), finalizing the room.
//
// - **Player Disconnection in Lobby**: The room remains in Lobby. The departing
//   player is removed from readiness; remaining members keep their ready state
//   and may still start once every current member is ready.
//
// - **Authority Player Leaves**: If the authority player disconnects, authority
//   is cleared (`authority_player = None`) with no automatic reassignment.
//
// - **Stale Finalization**: Ready-state version tracking and the process-local
//   room lock prevent concurrent handlers from finalizing the same room twice.
//
// ## Timestamps and Activity Tracking
//
// Rooms track several timestamps for lifecycle management:
// - `created_at`: Room creation time
// - `last_activity`: Last message/event (updated via `update_activity()`)
// - `lobby_started_at`: When lobby state was entered
// - `game_finalized_at`: When game was finalized
//
// Activity is updated on: player and spectator joins/leaves, throttled transport
// activity, GameData messages, ready toggles, and authority requests.
//
// ## Full Documentation
//
// For complete details including:
// - Player lifecycle within rooms
// - Authority protocol rules
// - Spectator lifecycle
// - Reconnection flow
// - Message flow examples
// - Code references and test coverage
//
// See: [`docs/concepts/rooms-and-lobbies.md`](../../../docs/concepts/rooms-and-lobbies.md)
//
// ============================================================================

/// Room lobby state
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LobbyState {
    #[default]
    Waiting,
    Lobby,
    Finalized,
}

/// Room configuration and state
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Room {
    pub id: RoomId,
    pub code: String,
    pub game_name: String,
    pub max_players: u8,
    pub supports_authority: bool,
    pub players: HashMap<PlayerId, PlayerInfo>,
    pub authority_player: Option<PlayerId>,
    pub lobby_state: LobbyState,
    pub ready_players: Vec<PlayerId>,
    pub lobby_started_at: Option<jiff::Timestamp>,
    pub game_finalized_at: Option<jiff::Timestamp>,
    /// Deployment-defined legacy integration label persisted with the room.
    ///
    /// Informational only: it does not select or prove an active transport.
    pub relay_type: String,
    /// Deployment region currently hosting this room.
    pub region_id: String,
    /// Owning application for per-app rate limiting and access control.
    pub application_id: Option<Uuid>,
    pub created_at: jiff::Timestamp,
    pub last_activity: jiff::Timestamp,
    /// Spectators watching the room (read-only observers)
    pub spectators: HashMap<PlayerId, SpectatorInfo>,
    /// Maximum number of spectators allowed (None = unlimited)
    pub max_spectators: Option<u8>,
    /// Hashed join password set by the authority (issue #525). `None` = the
    /// room is open; `Some` = every later seated or spectator join must
    /// present the password.
    pub password: Option<RoomPasswordCredential>,
    /// Player ids banned by the authority (issue #525). In-memory and
    /// room-scoped: the ban list dies with the room.
    pub banned_players: HashSet<PlayerId>,
}

impl Room {
    #[allow(dead_code)]
    pub fn new(
        game_name: String,
        room_code: String,
        max_players: u8,
        supports_authority: bool,
        relay_type: String,
    ) -> Self {
        // Wall clock (durable record): creation/last-activity stamps must stay
        // meaningful across process restarts.
        let now = jiff::Timestamp::now();
        Self {
            id: Uuid::new_v4(),
            code: room_code,
            game_name,
            max_players,
            supports_authority,
            players: HashMap::new(),
            authority_player: None,
            lobby_state: LobbyState::Waiting,
            ready_players: Vec::new(),
            lobby_started_at: None,
            game_finalized_at: None,
            relay_type,
            region_id: DEFAULT_REGION_ID.to_string(),
            application_id: None,
            created_at: now,
            last_activity: now,
            spectators: HashMap::new(),
            max_spectators: None, // Unlimited spectators by default
            password: None,
            banned_players: HashSet::new(),
        }
    }

    /// Update the last activity timestamp
    #[allow(dead_code)]
    pub fn update_activity(&mut self) {
        // Wall clock (durable record): `last_activity` keys the GC windows,
        // which must survive process restarts; the in-process GC decision
        // pairs this stamp with a monotonic liveness stamp (see
        // `InMemoryDatabase`).
        self.last_activity = jiff::Timestamp::now();
    }

    /// Check if room is expired at the given instant, based on the given
    /// timeouts.
    ///
    /// This is the decision seam: the comparison runs entirely on the caller's
    /// `now`, so expiry boundaries are deterministic to test and immune to
    /// wall-clock steps. The production GC decision lives in
    /// `InMemoryDatabase`'s monotonic liveness path; this method is an embedder
    /// surface over the same `last_activity` policy.
    #[allow(dead_code)]
    pub fn is_expired_at(
        &self,
        now: jiff::Timestamp,
        empty_timeout: jiff::SignedDuration,
        inactive_timeout: jiff::SignedDuration,
    ) -> bool {
        if !self.has_occupants() {
            // Empty room - time from the LAST activity (which `remove_player_from_room`
            // refreshes on the final departure), not `created_at`. A long-lived room
            // that just emptied must get the full `empty_timeout` window from when it
            // emptied, otherwise it is deleted immediately off a stale creation time,
            // collapsing the reconnection window (BUG-1 corollary B). This also keeps
            // the two cleanup paths (`cleanup_empty_rooms` / `cleanup_expired_rooms`)
            // consistent, since the former already keys off `last_activity`.
            now.duration_since(self.last_activity) > empty_timeout
        } else {
            // Occupied room - check against last activity
            now.duration_since(self.last_activity) > inactive_timeout
        }
    }

    /// Check if room is expired based on the given timeouts.
    ///
    /// Wall clock (embedder convenience): the server's own GC decision never
    /// comes through here (see `is_expired_at` and the monotonic liveness path
    /// in `InMemoryDatabase`).
    #[allow(dead_code)]
    pub fn is_expired(
        &self,
        empty_timeout: jiff::SignedDuration,
        inactive_timeout: jiff::SignedDuration,
    ) -> bool {
        self.is_expired_at(jiff::Timestamp::now(), empty_timeout, inactive_timeout)
    }

    /// Whether a player or spectator still occupies this room.
    pub fn has_occupants(&self) -> bool {
        !self.players.is_empty() || !self.spectators.is_empty()
    }

    #[allow(dead_code)]
    pub fn can_join(&self) -> bool {
        self.players.len() < self.max_players as usize
    }

    #[allow(dead_code)]
    /// Admit a new player without replacing an existing member or spectator.
    ///
    /// Authority follows the room's selected member. Open-room readiness
    /// follows the room's ready list. A finalized room also preserves a
    /// returning member's ready flag, which removal pruned from that list.
    /// A successful admission refreshes activity; a refusal does not.
    pub fn add_player(&mut self, mut player: PlayerInfo) -> bool {
        if self.can_join()
            && !self.players.contains_key(&player.id)
            && !self.spectators.contains_key(&player.id)
        {
            player.is_authority = self.authority_player == Some(player.id);
            player.is_ready = self.ready_players.contains(&player.id)
                || (self.lobby_state == LobbyState::Finalized && player.is_ready);
            if player.is_ready && !self.ready_players.contains(&player.id) {
                self.ready_players.push(player.id);
            }
            self.players.insert(player.id, player);
            self.update_activity();
            true
        } else {
            false
        }
    }

    #[allow(dead_code)]
    /// Remove a member and refresh activity only when a member was present.
    pub fn remove_player(&mut self, player_id: &PlayerId) -> Option<PlayerInfo> {
        let removed = self.players.remove(player_id);
        if removed.is_some() {
            self.update_activity();
        }

        // Readiness follows the membership: leaving an id in `ready_players`
        // would let a later admission read it back as readiness this membership
        // never declared (see `GameDatabase::add_player_to_room`).
        self.ready_players.retain(|id| id != player_id);

        // If the authority player left, clear authority. Guarded by an actual
        // removal, and clearing every member's flag, so the authority handling
        // matches `InMemoryDatabase::remove_player_from_room`.
        if removed.is_some() && self.authority_player == Some(*player_id) {
            self.authority_player = None;
            for player in self.players.values_mut() {
                player.is_authority = false;
            }
        }

        removed
    }

    /// Assign or clear authority for a supported room and current member.
    /// Reconcile every member flag. Changed authority or flags refresh activity;
    /// refusal and consistent repetition do not.
    #[allow(dead_code)]
    pub fn set_authority(&mut self, player_id: Option<PlayerId>) -> bool {
        self.set_authority_with_change(player_id).is_some()
    }

    /// Return whether an accepted assignment changed the selected member or flags.
    pub(crate) fn set_authority_with_change(
        &mut self,
        player_id: Option<PlayerId>,
    ) -> Option<bool> {
        if !self.supports_authority || player_id.is_some_and(|id| !self.players.contains_key(&id)) {
            return None;
        }

        let mut changed = self.authority_player != player_id;
        for (id, player) in &mut self.players {
            let is_authority = player_id == Some(*id);
            changed |= player.is_authority != is_authority;
            player.is_authority = is_authority;
        }
        self.authority_player = player_id;
        if changed {
            self.update_activity();
        }
        Some(changed)
    }

    #[allow(dead_code)]
    pub fn clear_authority(&mut self) -> bool {
        self.set_authority(None)
    }

    /// Check if room should transition to lobby (ready-coordination) state.
    ///
    /// `max_players` is a *ceiling*, not a required count: a room enters the
    /// lobby as soon as it has at least one player (the creator), so players can
    /// ready up while the room continues to fill up to `max_players`. The game
    /// does not start automatically when all are ready — an explicit `StartGame`
    /// from the authority (or any member if no authority is set) finalizes it.
    #[allow(dead_code)]
    pub fn should_enter_lobby(&self) -> bool {
        self.lobby_state == LobbyState::Waiting && !self.players.is_empty()
    }

    /// Transition room to lobby state and refresh activity without changing readiness.
    #[allow(dead_code)]
    pub fn enter_lobby(&mut self) -> bool {
        if self.should_enter_lobby() {
            self.lobby_state = LobbyState::Lobby;
            self.update_activity();
            // Wall clock (durable record): lifecycle timestamps are absolute
            // by design.
            self.lobby_started_at = Some(jiff::Timestamp::now());
            true
        } else {
            false
        }
    }

    /// Mark a player as ready in the lobby.
    ///
    /// Readiness can be toggled at any time before the game is `Finalized`; the
    /// room need not be full. Keep one ready-list entry per ready member.
    /// A changed flag or list refreshes activity.
    #[allow(dead_code)]
    pub fn set_player_ready(&mut self, player_id: &PlayerId, ready: bool) -> bool {
        if self.lobby_state == LobbyState::Finalized || !self.players.contains_key(player_id) {
            return false;
        }

        let flag_changed = self
            .players
            .get(player_id)
            .is_some_and(|player| player.is_ready != ready);
        let previous_length = self.ready_players.len();
        let mut retained = false;
        self.ready_players.retain(|id| {
            if id != player_id {
                return true;
            }
            let keep = ready && !retained;
            retained = true;
            keep
        });
        if ready && !retained {
            self.ready_players.push(*player_id);
        }
        if flag_changed || self.ready_players.len() != previous_length {
            self.update_activity();
        }
        if let Some(player) = self.players.get_mut(player_id) {
            player.is_ready = ready;
        }

        true
    }

    /// Check if all current players are ready (the `StartGame` precondition).
    ///
    /// True when the room is not yet `Finalized`, has at least one player, and
    /// every current player has a ready flag and appears exactly once in the
    /// ready list. `max_players` is not consulted — a room
    /// can be all-ready (and so startable) before it is full.
    #[allow(dead_code)]
    pub fn all_players_ready(&self) -> bool {
        if self.lobby_state == LobbyState::Finalized {
            return false;
        }
        !self.players.is_empty()
            && self.ready_players.len() == self.players.len()
            && self
                .players
                .iter()
                .all(|(id, player)| player.is_ready && self.ready_players.contains(id))
    }

    /// Finalize the game and prepare legacy peer metadata.
    ///
    /// Finalization is driven by an explicit `StartGame` (whose authorization is
    /// enforced by the handler); this transition only requires that the room is
    /// not already `Finalized` and that every current player is ready.
    /// A successful transition refreshes activity.
    #[allow(dead_code)]
    pub fn finalize_game(&mut self) -> bool {
        if self.lobby_state != LobbyState::Finalized && self.all_players_ready() {
            self.lobby_state = LobbyState::Finalized;
            self.update_activity();
            // Wall clock (durable record): lifecycle timestamps are absolute
            // by design.
            self.game_finalized_at = Some(jiff::Timestamp::now());
            true
        } else {
            false
        }
    }

    /// Get legacy `GameStarting` peer metadata for all players.
    #[allow(dead_code)]
    pub fn get_peer_connections(&self) -> Vec<PeerConnectionInfo> {
        PeerConnectionInfo::from_players(self.players.values(), &self.relay_type)
    }

    /// Check if room is finalized and ready for cleanup
    #[allow(dead_code)]
    pub fn is_finalized(&self) -> bool {
        self.lobby_state == LobbyState::Finalized
    }

    /// Check if spectators can join this room
    #[allow(dead_code)]
    pub fn can_spectate(&self) -> bool {
        if let Some(max_spectators) = self.max_spectators {
            self.spectators.len() < max_spectators as usize
        } else {
            true // Unlimited spectators
        }
    }

    /// Admit a new spectator without replacing an existing spectator or player.
    #[allow(dead_code)]
    pub fn add_spectator(&mut self, spectator: SpectatorInfo) -> bool {
        if self.can_spectate()
            && !self.spectators.contains_key(&spectator.id)
            && !self.players.contains_key(&spectator.id)
        {
            self.spectators.insert(spectator.id, spectator);
            self.update_activity();
            true
        } else {
            false
        }
    }

    /// Remove a spectator from the room
    #[allow(dead_code)]
    pub fn remove_spectator(&mut self, spectator_id: &PlayerId) -> Option<SpectatorInfo> {
        let removed = self.spectators.remove(spectator_id);
        if removed.is_some() {
            self.update_activity();
        }
        removed
    }

    /// Get list of all spectators
    #[allow(dead_code)]
    pub fn get_spectators(&self) -> Vec<SpectatorInfo> {
        self.spectators.values().cloned().collect()
    }

    /// Whether this join request satisfies the room's join-password policy
    /// (issue #525). A password-protected room admits only requests
    /// presenting the matching password; a missing and a mismatched password
    /// are deliberately indistinguishable. An open room admits only
    /// password-less joins (issue #546): a join that presents a password
    /// states the intent to enter a *sealed* room, so when the code already
    /// exists as an open room the room under that code was created by someone
    /// else (the squat) and seating the requester would deliver them to that
    /// room's authority. Refusing keeps the failure loud and the outcome the
    /// same non-enumerating one a sealed-room mismatch produces.
    pub fn admits_join_password(&self, provided: Option<&str>) -> bool {
        match (&self.password, provided) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(credential), Some(password)) => credential.matches(password),
            (Some(_), None) => false,
        }
    }

    /// Whether this player id is banned from the room (issue #525).
    pub fn is_banned(&self, player_id: &PlayerId) -> bool {
        self.banned_players.contains(player_id)
    }

    /// Whether the requested password is acceptable for `SetRoomAccess`
    /// (issue #525): `None` opens the room, `Some` must be non-empty and
    /// within [`MAX_ROOM_PASSWORD_LENGTH`].
    pub fn is_valid_room_password(password: Option<&str>) -> bool {
        match password {
            None => true,
            Some(password) => !password.is_empty() && password.len() <= MAX_ROOM_PASSWORD_LENGTH,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_room() -> Room {
        Room::new(
            "game".to_string(),
            "CODE01".to_string(),
            4,
            true,
            "relay".to_string(),
        )
    }

    /// #1306: state changes renew expiry; rejected and repeated calls do not.
    #[test]
    fn room_state_activity_tracks_changes_only() {
        let mut room = empty_room();
        let member = Uuid::from_u128(1);
        assert!(room.add_player(PlayerInfo {
            id: member,
            name: "member".into(),
            is_authority: false,
            is_ready: false,
            connected_at: None,
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            region_id: DEFAULT_REGION_ID.into(),
            game_data_codecs: None,
            game_data_format: None,
        }));
        let stale = room.created_at - jiff::SignedDuration::from_hours(2);
        for operation in ["lobby", "ready", "authority", "release", "finalize"] {
            room.last_activity = stale;
            match operation {
                "lobby" => assert!(room.enter_lobby()),
                "ready" => assert!(room.set_player_ready(&member, true)),
                "authority" => assert!(room.set_authority(Some(member))),
                "release" => assert!(room.clear_authority()),
                "finalize" => assert!(room.finalize_game()),
                _ => unreachable!(),
            }
            assert!(room.last_activity > stale, "{operation}");
            room.last_activity = stale;
            match operation {
                "lobby" => assert!(!room.enter_lobby()),
                "ready" => assert!(room.set_player_ready(&member, true)),
                "authority" => assert!(room.set_authority(Some(member))),
                "release" => assert!(room.clear_authority()),
                "finalize" => assert!(!room.finalize_game()),
                _ => unreachable!(),
            }
            assert_eq!(room.last_activity, stale, "{operation}: repeated call");
            assert!(!room.set_player_ready(&Uuid::nil(), true));
            assert!(!room.set_authority(Some(Uuid::nil())));
            assert_eq!(room.last_activity, stale, "{operation}: rejected call");
        }
        room.last_activity = stale;
        assert!(!room.set_player_ready(&member, false));
        room.supports_authority = false;
        assert!(!room.set_authority(Some(member)));
        assert_eq!(room.last_activity, stale);
    }

    /// #1320: repeated readiness must repair restored duplicates before start.
    #[test]
    fn repeated_readiness_repairs_duplicates_without_reordering_peers() {
        let mut room = empty_room();
        for number in 1..=2 {
            let id = Uuid::from_u128(number);
            room.players.insert(
                id,
                PlayerInfo {
                    id,
                    name: format!("member-{number}"),
                    is_authority: false,
                    is_ready: true,
                    connected_at: None,
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: DEFAULT_REGION_ID.into(),
                    game_data_codecs: None,
                    game_data_format: None,
                },
            );
        }
        let member = Uuid::from_u128(1);
        let peer = Uuid::from_u128(2);
        room.ready_players = vec![peer, member, peer, member];
        assert!(!room.all_players_ready());
        assert!(room.set_player_ready(&member, true));
        assert_eq!(room.ready_players, [peer, member, peer]);
        assert!(!room.all_players_ready());
        assert!(room.set_player_ready(&peer, true));
        assert_eq!(room.ready_players, [peer, member]);
        assert!(room.all_players_ready());
        assert!(room.finalize_game());
        assert_eq!(room.lobby_state, LobbyState::Finalized);
    }

    /// #1320: list-only changes renew activity; consistent calls do not.
    #[test]
    fn ready_assignment_repairs_duplicate_entries_and_tracks_list_changes() {
        for ready in [false, true] {
            for copies in [0, 1, 2, 3] {
                for flag in [false, true] {
                    let mut room = empty_room();
                    let member = Uuid::from_u128(1);
                    room.players.insert(
                        member,
                        PlayerInfo {
                            id: member,
                            name: "member".into(),
                            is_authority: false,
                            is_ready: flag,
                            connected_at: None,
                            connection_info: None,
                            epoch: None,
                            seq: None,
                            sender_index: None,
                            region_id: DEFAULT_REGION_ID.into(),
                            game_data_codecs: None,
                            game_data_format: None,
                        },
                    );
                    room.ready_players = vec![member; copies];
                    let stale = room.created_at - jiff::SignedDuration::from_hours(2);
                    room.last_activity = stale;
                    assert!(room.set_player_ready(&member, ready));
                    assert_eq!(
                        room.ready_players,
                        if ready { vec![member] } else { vec![] },
                        "ready={ready}, copies={copies}, flag={flag}"
                    );
                    assert_eq!(room.players[&member].is_ready, ready);
                    assert_eq!(room.all_players_ready(), ready);
                    let changed = flag != ready || copies != usize::from(ready);
                    assert_eq!(
                        room.last_activity > stale,
                        changed,
                        "ready={ready}, copies={copies}, flag={flag}"
                    );
                    room.last_activity = stale;
                    assert!(room.set_player_ready(&member, ready));
                    assert_eq!(room.last_activity, stale);
                    assert!(!room.set_player_ready(&Uuid::nil(), ready));
                    assert_eq!(room.last_activity, stale);
                    room.lobby_state = LobbyState::Finalized;
                    let before = room.ready_players.clone();
                    assert!(!room.set_player_ready(&member, !ready));
                    assert_eq!(room.ready_players, before);
                    assert_eq!(room.last_activity, stale);
                }
            }
        }
    }

    /// #1317: restored public room snapshots can carry stale authority flags.
    #[test]
    fn authority_assignment_reconciles_all_member_flags() {
        for previous in [None, Some(Uuid::from_u128(1)), Some(Uuid::nil())] {
            for selected in [None, Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2))] {
                let mut room = empty_room();
                for number in 1..=3 {
                    let id = Uuid::from_u128(number);
                    room.players.insert(
                        id,
                        PlayerInfo {
                            id,
                            name: format!("member-{number}"),
                            is_authority: true,
                            is_ready: false,
                            connected_at: None,
                            connection_info: None,
                            epoch: None,
                            seq: None,
                            sender_index: None,
                            region_id: DEFAULT_REGION_ID.into(),
                            game_data_codecs: None,
                            game_data_format: None,
                        },
                    );
                }
                room.authority_player = previous;
                let stale = room.created_at - jiff::SignedDuration::from_hours(2);
                room.last_activity = stale;
                let original = serde_json::to_value(&room.players).unwrap();
                assert!(!room.set_authority(Some(Uuid::nil())));
                assert_eq!(serde_json::to_value(&room.players).unwrap(), original);
                assert_eq!(room.authority_player, previous);
                assert_eq!(room.last_activity, stale);
                assert!(room.set_authority(selected));
                assert_eq!(room.authority_player, selected);
                for (id, player) in &room.players {
                    assert_eq!(
                        player.is_authority,
                        Some(*id) == selected,
                        "previous={previous:?}, selected={selected:?}, member={id}"
                    );
                }
                assert!(room.last_activity > stale);
                room.last_activity = stale;
                assert!(room.set_authority(selected));
                assert_eq!(room.last_activity, stale);
                let before = serde_json::to_value(&room.players).unwrap();
                assert!(!room.set_authority(Some(Uuid::nil())));
                assert_eq!(serde_json::to_value(&room.players).unwrap(), before);
                assert_eq!(room.authority_player, selected);
                assert_eq!(room.last_activity, stale);
                room.supports_authority = false;
                assert!(!room.clear_authority());
                assert_eq!(serde_json::to_value(&room.players).unwrap(), before);
                assert_eq!(room.authority_player, selected);
                assert_eq!(room.last_activity, stale);
            }
        }
    }

    /// Regression #1304: a room role stays exclusive until its holder leaves.
    #[test]
    fn room_admission_keeps_player_and_spectator_roles_exclusive() {
        for finalized in [false, true] {
            for spectator_first in [false, true] {
                let mut room = empty_room();
                room.max_spectators = Some(2);
                if finalized {
                    room.lobby_state = LobbyState::Finalized;
                }
                let id = Uuid::from_u128(1);
                let player = PlayerInfo {
                    id,
                    name: "member".into(),
                    is_authority: false,
                    is_ready: finalized,
                    connected_at: None,
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: DEFAULT_REGION_ID.into(),
                    game_data_codecs: None,
                    game_data_format: None,
                };
                if spectator_first {
                    assert!(room.add_spectator(watcher(id)));
                    let mut distinct_player = player.clone();
                    distinct_player.id = Uuid::from_u128(2);
                    assert!(room.add_player(distinct_player));
                } else {
                    assert!(room.add_player(player.clone()));
                    assert!(room.set_authority(Some(id)));
                    assert!(room.add_spectator(watcher(Uuid::from_u128(2))));
                }
                let before = room.clone();
                if spectator_first {
                    assert!(!room.add_player(player.clone()));
                } else {
                    assert!(!room.add_spectator(watcher(id)));
                }
                assert_eq!(room.last_activity, before.last_activity);
                assert_eq!(room.authority_player, before.authority_player);
                assert_eq!(room.ready_players, before.ready_players);
                assert_eq!(
                    serde_json::to_value(&room.players).unwrap(),
                    serde_json::to_value(&before.players).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(&room.spectators).unwrap(),
                    serde_json::to_value(&before.spectators).unwrap()
                );
                if spectator_first {
                    assert!(room.remove_spectator(&id).is_some());
                    assert!(room.add_player(player));
                } else {
                    assert!(room.remove_player(&id).is_some());
                    assert!(room.add_spectator(watcher(id)));
                }
            }
        }
    }

    // #1302: membership activity must restart the public expiry window.
    #[test]
    /// Successful membership changes restart expiry; refused changes do not.
    fn player_membership_restarts_room_expiry_only_on_success() {
        let stale = jiff::Timestamp::new(946_684_800, 0).unwrap();
        let timeout = jiff::SignedDuration::from_secs(60);
        for finalized in [false, true] {
            let mut room = empty_room();
            room.max_players = 1;
            let created_at = room.created_at;
            if finalized {
                room.lobby_state = LobbyState::Finalized;
            }
            let id = Uuid::from_u128(1);
            let player = PlayerInfo {
                id,
                name: "member".into(),
                is_authority: false,
                is_ready: finalized,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.into(),
                game_data_codecs: None,
                game_data_format: None,
            };
            room.last_activity = stale;
            assert!(room.add_player(player.clone()));
            assert!(room.last_activity > stale, "join must refresh activity");
            assert_eq!(room.created_at, created_at);

            room.last_activity = stale;
            assert!(!room.add_player(player.clone()));
            assert_eq!(room.last_activity, stale, "duplicate is not activity");
            let mut extra = player;
            extra.id = Uuid::from_u128(2);
            assert!(!room.add_player(extra));
            assert_eq!(
                room.last_activity, stale,
                "full-room refusal is not activity"
            );
            assert!(room.remove_player(&Uuid::from_u128(3)).is_none());
            assert_eq!(room.last_activity, stale, "absent removal is not activity");

            assert!(room.remove_player(&id).is_some());
            assert!(
                room.last_activity > stale,
                "departure must restart empty expiry"
            );
            let emptied_at = room.last_activity;
            assert!(!room.is_expired_at(emptied_at + timeout, timeout, timeout));
            assert!(room.is_expired_at(
                emptied_at + timeout + jiff::SignedDuration::from_millis(1),
                timeout,
                timeout,
            ));
            assert!(room.remove_player(&id).is_none());
            assert_eq!(room.last_activity, emptied_at);
            assert_eq!(room.created_at, created_at);
        }
    }

    #[test]
    /// Duplicate spectators must leave activity and the original record unchanged.
    fn duplicate_room_spectator_admission_preserves_original() {
        for cap in [None, Some(1), Some(2)] {
            let mut room = empty_room();
            room.max_spectators = cap;
            let spectator = watcher(Uuid::from_u128(1));
            assert!(room.add_spectator(spectator.clone()));
            let activity = room.last_activity;
            let mut duplicate = spectator.clone();
            duplicate.name = "replacement".to_string();
            assert!(!room.add_spectator(duplicate), "cap={cap:?}");
            assert_eq!(room.spectators[&spectator.id].name, spectator.name);
            assert_eq!(room.last_activity, activity);
        }
    }

    #[test]
    /// Duplicate players must not lose readiness or authority at any capacity.
    fn duplicate_room_admission_preserves_ready_member() {
        let mut room = empty_room();
        let id = Uuid::from_u128(1);
        let player = PlayerInfo {
            id,
            name: "original".to_string(),
            is_authority: false,
            is_ready: false,
            connected_at: None,
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            region_id: DEFAULT_REGION_ID.to_string(),
            game_data_codecs: None,
            game_data_format: None,
        };
        assert!(room.add_player(player.clone()));
        assert!(room.set_player_ready(&id, true));
        assert!(room.set_authority(Some(id)));
        for capacity in [1, 4] {
            room.max_players = capacity;
            assert!(!room.add_player(player.clone()), "capacity={capacity}");
            assert!(room.players[&id].is_ready);
            assert!(room.players[&id].is_authority);
            assert_eq!(room.ready_players, [id]);
            assert_eq!(room.authority_player, Some(id));
        }
        assert!(room.remove_player(&id).is_some());
        assert!(room.add_player(player));
    }

    // #1300: a restored snapshot must not contradict current room state.
    #[test]
    fn room_admission_reconciles_stale_player_flags() {
        for finalized in [false, true] {
            for restored_ready in [false, true] {
                let mut room = empty_room();
                let id = Uuid::from_u128(1);
                let member = |id, ready| PlayerInfo {
                    id,
                    name: "member".to_string(),
                    is_authority: true,
                    is_ready: ready,
                    connected_at: None,
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: DEFAULT_REGION_ID.to_string(),
                    game_data_codecs: None,
                    game_data_format: None,
                };
                assert!(room.add_player(member(id, false)));
                assert!(room.set_authority(Some(id)));
                assert!(room.set_player_ready(&id, true));
                if finalized {
                    assert!(room.finalize_game());
                }
                let arriving = Uuid::from_u128(2);
                assert!(room.add_player(member(arriving, restored_ready)));
                let expected_ready = finalized && restored_ready;
                assert!(!room.players[&arriving].is_authority);
                assert_eq!(room.players[&arriving].is_ready, expected_ready);
                assert_eq!(room.ready_players.contains(&arriving), expected_ready);
                assert_eq!(room.authority_player, Some(id));
                let departed = room.remove_player(&id).unwrap();
                assert!(room.add_player(departed));
                assert!(!room.players[&id].is_authority);
                assert_eq!(room.players[&id].is_ready, finalized);
                assert_eq!(room.ready_players.contains(&id), finalized);
            }
        }
    }

    #[test]
    fn lobby_promotion_preserves_waiting_readiness_and_start_preconditions() {
        for ready_count in 0..=2 {
            let mut room = empty_room();
            let members = [Uuid::from_u128(1), Uuid::from_u128(2)];
            for id in members {
                assert!(room.add_player(PlayerInfo {
                    id,
                    name: id.to_string(),
                    is_authority: false,
                    is_ready: false,
                    connected_at: None,
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: DEFAULT_REGION_ID.to_string(),
                    game_data_codecs: None,
                    game_data_format: None,
                }));
            }
            for id in members.iter().take(ready_count) {
                assert!(room.set_player_ready(id, true));
            }
            let ready_before = room.ready_players.clone();
            assert!(room.enter_lobby());
            assert_eq!(
                room.ready_players, ready_before,
                "ready_count={ready_count}"
            );
            assert_eq!(room.all_players_ready(), ready_count == members.len());
            for (position, id) in members.iter().enumerate() {
                assert_eq!(room.players[id].is_ready, position < ready_count);
            }
            let started_at = room.lobby_started_at;
            assert!(started_at.is_some());
            assert!(!room.enter_lobby());
            assert_eq!(room.lobby_started_at, started_at);
            assert_eq!(room.ready_players, ready_before);
            assert_eq!(room.finalize_game(), ready_count == members.len());
        }
    }

    /// Regression #1315: stale lists and flags must not start a game.
    #[test]
    fn finalization_requires_exact_ready_members_and_matching_flags() {
        let mut room = empty_room();
        let members = [Uuid::from_u128(1), Uuid::from_u128(2)];
        for id in members {
            assert!(room.add_player(PlayerInfo {
                id,
                name: id.to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: None,
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: DEFAULT_REGION_ID.to_string(),
                game_data_codecs: None,
                game_data_format: None,
            }));
        }
        assert!(room.enter_lobby());
        assert!(room.set_player_ready(&members[0], true));
        for ready in [
            vec![members[0], members[0]],
            vec![members[0], Uuid::nil()],
            members.to_vec(),
        ] {
            let mut inconsistent = room.clone();
            inconsistent.ready_players = ready;
            let before = format!("{inconsistent:?}");
            assert!(!inconsistent.all_players_ready());
            assert!(!inconsistent.finalize_game());
            assert_eq!(format!("{inconsistent:?}"), before);
        }
        assert!(room.set_player_ready(&members[1], true));
        for ready in [vec![members[0], members[0]], vec![members[0], Uuid::nil()]] {
            let mut inconsistent = room.clone();
            inconsistent.ready_players = ready;
            let before = format!("{inconsistent:?}");
            assert!(!inconsistent.all_players_ready());
            assert!(!inconsistent.finalize_game());
            assert_eq!(format!("{inconsistent:?}"), before);
        }
        room.ready_players.reverse();
        assert!(room.all_players_ready());
        assert!(room.finalize_game());
        assert!(!room.all_players_ready());
        assert!(!room.finalize_game());
        assert!(!empty_room().all_players_ready());
    }

    /// `is_expired_at` times every window off `last_activity` at the caller's
    /// `now`, so the whole matrix is deterministic:
    /// - an empty room uses `empty_timeout` from the FINAL departure refresh,
    ///   NOT `created_at` (BUG-1 corollary B);
    /// - an occupied room (players or spectators) uses `inactive_timeout`
    ///   (BUG-1 corollary A);
    /// - the boundary is strict: exactly at the timeout the room survives.
    #[test]
    fn is_expired_at_times_windows_off_last_activity_at_the_callers_now() {
        let empty = jiff::SignedDuration::from_secs(300);
        let inactive = jiff::SignedDuration::from_secs(3600);
        let now = jiff::Timestamp::now();

        let created_long_ago = now - jiff::SignedDuration::from_hours(2);
        let player_room = |last_activity: jiff::Timestamp| {
            let mut room = empty_room();
            room.created_at = created_long_ago;
            room.last_activity = last_activity;
            let player_id = Uuid::new_v4();
            room.players.insert(
                player_id,
                PlayerInfo {
                    id: player_id,
                    name: "P".to_string(),
                    is_authority: false,
                    is_ready: false,
                    connected_at: Some(last_activity),
                    connection_info: None,
                    epoch: None,
                    seq: None,
                    sender_index: None,
                    region_id: "us-east-1".to_string(),
                    game_data_codecs: None,
                    game_data_format: None,
                },
            );
            room
        };
        let spectator_room = |last_activity: jiff::Timestamp| {
            let mut room = empty_room();
            room.created_at = created_long_ago;
            room.last_activity = last_activity;
            let spectator_id = Uuid::new_v4();
            room.spectators.insert(
                spectator_id,
                SpectatorInfo {
                    id: spectator_id,
                    name: "Watcher".to_string(),
                    connected_at: Some(last_activity),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
            );
            room
        };

        let cases: Vec<(Room, bool, &str)> = vec![
            (
                {
                    let mut room = empty_room();
                    room.created_at = created_long_ago;
                    room.last_activity = now;
                    room
                },
                false,
                "freshly-emptied long-lived room: survives off fresh last_activity, \
                 not the stale creation time",
            ),
            (
                {
                    let mut room = empty_room();
                    room.created_at = created_long_ago;
                    room.last_activity = now - empty;
                    room
                },
                false,
                "empty room exactly at empty_timeout: boundary is strict",
            ),
            (
                {
                    let mut room = empty_room();
                    room.created_at = created_long_ago;
                    room.last_activity = now - empty - jiff::SignedDuration::from_secs(1);
                    room
                },
                true,
                "empty room past empty_timeout from the last departure: reaped",
            ),
            (
                player_room(now),
                false,
                "active room with fresh activity: alive",
            ),
            (
                player_room(now - inactive),
                false,
                "occupied room exactly at inactive_timeout: boundary is strict",
            ),
            (
                player_room(now - inactive - jiff::SignedDuration::from_secs(1)),
                true,
                "occupied room past inactive_timeout: reaped",
            ),
            (
                spectator_room(now - inactive),
                false,
                "spectator-only room is occupied: inactive_timeout, boundary strict",
            ),
            (
                spectator_room(now - inactive - jiff::SignedDuration::from_secs(1)),
                true,
                "spectator-only room past inactive_timeout: reaped",
            ),
        ];

        for (room, expected_expired, description) in cases {
            assert_eq!(
                room.is_expired_at(now, empty, inactive),
                expected_expired,
                "{description}"
            );
        }
    }

    fn watcher(id: Uuid) -> SpectatorInfo {
        SpectatorInfo {
            id,
            name: "Watcher".to_string(),
            connected_at: Some(jiff::Timestamp::now()),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    /// The spectator-cap contract behind `TOO_MANY_SPECTATORS`: admissions are
    /// allowed strictly below the configured maximum (`<`, never `<=`), a full
    /// room refuses without mutating its roster, an uncapped room always
    /// admits, and a departure frees exactly the seat it occupied.
    #[test]
    fn spectator_cap_admits_up_to_the_limit_and_frees_on_departure() {
        let mut room = empty_room();
        assert!(
            room.can_spectate(),
            "an uncapped room admits spectators unconditionally"
        );

        room.max_spectators = Some(2);
        let departed = Uuid::new_v4();
        assert!(room.add_spectator(watcher(Uuid::new_v4())));
        assert!(room.add_spectator(watcher(departed)));
        assert!(!room.can_spectate(), "a full room refuses new spectators");
        assert!(
            !room.add_spectator(watcher(Uuid::new_v4())),
            "refusal must not mutate the roster"
        );
        assert_eq!(room.get_spectators().len(), 2);

        room.remove_spectator(&departed);
        assert!(room.can_spectate(), "departure frees exactly one seat");
        assert!(room.add_spectator(watcher(departed)));
    }
}

#[test]
fn join_password_credential_and_policy_are_data_driven() {
    let cases: &[(&str, Option<&str>, Option<&str>, bool)] = &[
        // (name, room password, presented password, admitted)
        ("open room admits a password-less join", None, None, true),
        // Issue #546: a password-carrying join states the intent to enter a
        // sealed room. When the code already exists as an open room, the room
        // under that code was created by someone else (the squat), so
        // seating the requester would deliver them to that room's authority.
        ("open room refuses a stray password", None, Some("x"), false),
        ("protected room refuses nothing", Some("pw"), None, false),
        (
            "protected room refuses wrong",
            Some("pw"),
            Some("wrong"),
            false,
        ),
        ("protected room admits match", Some("pw"), Some("pw"), true),
    ];
    for (name, room_password, presented, admitted) in cases {
        let mut room = Room::new(
            "game".to_string(),
            "POLICY".to_string(),
            4,
            true,
            "relay".to_string(),
        );
        room.password = room_password.map(RoomPasswordCredential::new);
        assert_eq!(room.admits_join_password(*presented), *admitted, "{name}");
    }

    // The hashed credential never round-trips to plaintext and verifies
    // constant-time (the API contract, exercised here for behavior).
    let credential = RoomPasswordCredential::new("hunter2");
    assert!(credential.matches("hunter2"));
    assert!(!credential.matches("Hunter2"));
    assert!(!credential.matches("hunter2 "));

    // SetRoomAccess payload validation.
    let valid: &[(&str, bool)] = &[
        ("non-empty", true),
        ("max length", true),
        ("empty", false),
        ("over max", false),
    ];
    let max = MAX_ROOM_PASSWORD_LENGTH;
    let payloads: &[(&str, &str)] = &[
        ("non-empty", "secret"),
        ("max length", &"a".repeat(max)),
        ("empty", ""),
        ("over max", &"a".repeat(max + 1)),
    ];
    for ((name, payload), (_, expected)) in payloads.iter().zip(valid.iter()) {
        assert_eq!(
            Room::is_valid_room_password(Some(payload)),
            *expected,
            "{name}"
        );
    }
    assert!(Room::is_valid_room_password(None));
}
