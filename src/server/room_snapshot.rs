//! Shared projection for room baselines (`RoomJoined`, `SpectatorJoined`,
//! and `Reconnected`).

use super::connection_manager::ConnectionManager;
use crate::protocol::{
    IceServer, LobbyState, PlayerId, PlayerInfo, ReconnectedPayload, ReplayStatus, Room, RoomId,
    RoomJoinedPayload, SenderWatermark, ServerMessage, SpectatorInfo, SpectatorJoinedPayload,
    SpectatorStateChangeReason,
};

pub(super) struct RoomSnapshotRecipient {
    pub(super) is_v3: bool,
    pub(super) is_compact: bool,
    pub(super) reads_codecs: bool,
}

impl RoomSnapshotRecipient {
    pub(super) fn for_connection(
        connection_manager: &ConnectionManager,
        player_id: &PlayerId,
    ) -> Self {
        let is_v3 = connection_manager.supports_v3(player_id);
        let is_compact = is_v3 && connection_manager.supports_compact_game_data(player_id);
        let reads_codecs = is_compact && !connection_manager.game_data_codecs(player_id).is_empty();
        Self {
            is_v3,
            is_compact,
            reads_codecs,
        }
    }
}

pub(super) struct RoomSnapshotProjection {
    pub(super) current_players: Vec<PlayerInfo>,
    pub(super) ready_players: Vec<PlayerId>,
    pub(super) current_spectators: Vec<SpectatorInfo>,
}

pub(super) fn project_room_roster(
    players: impl IntoIterator<Item = PlayerInfo>,
    mut current_spectators: Vec<SpectatorInfo>,
    mut ready_players: Vec<PlayerId>,
    fenced_seated_ids: &[PlayerId],
) -> RoomSnapshotProjection {
    let mut current_players: Vec<PlayerInfo> = players
        .into_iter()
        .filter(|player| fenced_seated_ids.binary_search(&player.id).is_ok())
        .map(|mut player| {
            player.clear_connection_fields();
            player
        })
        .collect();
    super::ready_state::apply_snapshot_readiness(&mut current_players, &ready_players);
    current_players.sort_unstable_by_key(|player| player.id);
    current_spectators.sort_unstable_by_key(|spectator| spectator.id);
    ready_players.sort_unstable();
    RoomSnapshotProjection {
        current_players,
        ready_players,
        current_spectators,
    }
}

pub(super) fn project_room_recipient(
    connection_manager: &ConnectionManager,
    room_id: &RoomId,
    snapshot: RoomSnapshotProjection,
    recipient: &RoomSnapshotRecipient,
) -> RoomSnapshotProjection {
    let RoomSnapshotProjection {
        mut current_players,
        mut ready_players,
        mut current_spectators,
    } = snapshot;
    if recipient.is_v3 {
        current_players.retain_mut(|player| {
            let Some(stamp) = connection_manager.current_relay_stamp_in_room(&player.id, room_id)
            else {
                return false;
            };
            player.epoch = Some(stamp.epoch);
            player.seq = Some(stamp.seq);
            player.sender_index = recipient.is_compact.then_some(stamp.sender_index);
            true
        });
    }
    ready_players.retain(|ready_id| {
        current_players
            .binary_search_by_key(ready_id, |player| player.id)
            .is_ok()
    });
    if recipient.reads_codecs {
        connection_manager.fill_snapshot_codec_profiles(
            &mut current_players,
            &mut current_spectators,
            room_id,
        );
    }
    RoomSnapshotProjection {
        current_players,
        ready_players,
        current_spectators,
    }
}

impl RoomSnapshotProjection {
    pub(super) fn into_room_joined(
        self,
        room: &Room,
        player_id: PlayerId,
        ice_servers: Vec<IceServer>,
        reconnection_token: Option<String>,
    ) -> ServerMessage {
        ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
            room_id: room.id,
            room_code: room.code.clone(),
            player_id,
            game_name: room.game_name.clone(),
            max_players: room.max_players,
            supports_authority: room.supports_authority,
            current_players: self.current_players,
            is_authority: room.authority_player == Some(player_id),
            lobby_state: room.lobby_state.clone(),
            ready_players: self.ready_players,
            relay_type: room.relay_type.clone(),
            current_spectators: self.current_spectators,
            ice_servers,
            reconnection_token,
        }))
    }

    pub(super) fn into_spectator_joined(
        self,
        room_id: RoomId,
        room_code: String,
        game_name: String,
        lobby_state: LobbyState,
        spectator_id: PlayerId,
        reason: SpectatorStateChangeReason,
    ) -> ServerMessage {
        ServerMessage::SpectatorJoined(Box::new(SpectatorJoinedPayload {
            room_id,
            room_code,
            spectator_id,
            game_name,
            current_players: self.current_players,
            current_spectators: self.current_spectators,
            lobby_state,
            reason: Some(reason),
        }))
    }

    pub(super) fn into_reconnected(
        self,
        room: &Room,
        player_id: PlayerId,
        ice_servers: Vec<IceServer>,
        missed_events: Vec<ServerMessage>,
        replay: Option<ReplayStatus>,
        sender_watermarks: Vec<SenderWatermark>,
        reconnection_token: Option<String>,
    ) -> ServerMessage {
        ServerMessage::Reconnected(Box::new(ReconnectedPayload {
            room_id: room.id,
            room_code: room.code.clone(),
            player_id,
            game_name: room.game_name.clone(),
            max_players: room.max_players,
            supports_authority: room.supports_authority,
            current_players: self.current_players,
            is_authority: room.authority_player == Some(player_id),
            lobby_state: room.lobby_state.clone(),
            ready_players: self.ready_players,
            relay_type: room.relay_type.clone(),
            current_spectators: self.current_spectators,
            ice_servers,
            missed_events,
            replay,
            sender_watermarks,
            reconnection_token,
        }))
    }
}
