use super::connection_manager::RelayStamp;
use super::*;
use crate::config::{
    CoordinationConfig, MetricsConfig, ProtocolConfig, RelayTypeConfig, SessionConfig,
    TransportSecurityConfig, TurnConfig, WebSocketConfig,
};
use crate::coordination::{
    ClientDeliveryHandle, CloseReason, DeliveryOutcome, DeliveryTrySendError, MessageCoordinator,
    RoomEventCompletion, RoomEventJob, RoomEventMutationGuard, RoomEventSequencer,
    RoomOperationCoordinatorTrait,
};
use crate::database::{
    create_database, DatabaseConfig, GameDatabase, InMemoryDatabase, RoomCleanupOutcome,
};
use crate::distributed::LockHandle;
use crate::protocol::{
    ConnectionInfo, ErrorCode, LobbyState, PlayerId, PlayerInfo, Room, RoomId, ServerMessage,
    SpectatorInfo,
};
use dashmap::DashMap;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use tokio::sync::{mpsc, watch, Notify, RwLock};
use tokio::time::{timeout, Duration};

async fn create_test_server() -> Arc<EnhancedGameServer> {
    create_test_server_with_config(ServerConfig::default()).await
}

async fn create_test_server_with_config(config: ServerConfig) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        config,
        ProtocolConfig::default(),
        RelayTypeConfig::default(),
        SessionConfig::default(),
        TurnConfig::default(),
        DatabaseConfig::InMemory,
        MetricsConfig::default(),
        CoordinationConfig::default(),
        TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct test server")
}

async fn create_test_server_with_message_coordinator(
    config: ServerConfig,
    message_coordinator: Arc<dyn MessageCoordinator>,
) -> Arc<EnhancedGameServer> {
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let database = create_test_database().await;
    create_test_server_with_message_coordinator_and_lock(
        config,
        message_coordinator,
        distributed_lock,
        database,
    )
    .await
}

async fn create_test_database() -> Arc<dyn GameDatabase> {
    let database: Arc<dyn GameDatabase> = Arc::from(
        create_database(DatabaseConfig::InMemory)
            .await
            .expect("failed to create test database"),
    );
    database
        .initialize()
        .await
        .expect("failed to initialize test database");
    database
}

/// Shared in-process server builder for sibling `#[cfg(test)]` modules that
/// need to inject a specific database / coordinator / lock implementation.
pub(super) async fn create_test_server_with_message_coordinator_and_lock(
    config: ServerConfig,
    message_coordinator: Arc<dyn MessageCoordinator>,
    distributed_lock: Arc<dyn DistributedLock>,
    database: Arc<dyn GameDatabase>,
) -> Arc<EnhancedGameServer> {
    let instance_id = uuid::Uuid::new_v4();
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let metrics_config = MetricsConfig::default();
    let cache_refresh_interval =
        Duration::from_secs(metrics_config.dashboard_cache_refresh_interval_secs.max(1));
    let cache_ttl = Duration::from_secs(metrics_config.dashboard_cache_ttl_secs.max(1));
    let history_capacity = DashboardMetricsCache::history_capacity_for_window(
        cache_refresh_interval,
        metrics_config.dashboard_cache_history_window_secs.max(1),
    );
    let dashboard_metrics_cache = Arc::new(DashboardMetricsCache::new(
        cache_refresh_interval,
        cache_ttl,
        Arc::clone(&metrics),
        history_capacity,
        &metrics_config.dashboard_cache_history_fields,
    ));
    drop(dashboard_metrics_cache.spawn(Arc::clone(&database)));

    let rate_limiter = Arc::new(RoomRateLimiter::new(config.rate_limit_config.clone()));
    let _cleanup_task = Arc::clone(&rate_limiter).start_cleanup_task();

    let connection_manager = Arc::new(ConnectionManager::new(
        config.max_connections,
        config.max_connections_per_ip,
        Arc::clone(&metrics),
        Arc::clone(&message_coordinator),
        config.websocket_config.delivery_stats_interval_secs > 0,
        (
            config.rate_limit_config.max_inbound_error_replies,
            config.rate_limit_config.time_window,
        ),
    ));
    let reconnection_manager = if config.enable_reconnection {
        Some(Arc::new(crate::reconnection::ReconnectionManager::new(
            config.reconnection_window.as_secs(),
            config.event_buffer_size,
            Arc::clone(&metrics),
        )))
    } else {
        None
    };
    let room_coordinator = Arc::new(InMemoryRoomOperationCoordinator::new(
        Arc::clone(&message_coordinator),
        Arc::clone(&database),
        reconnection_manager.clone(),
    ));
    let protocol_config = ProtocolConfig::default();
    let room_applications = Arc::new(DashMap::new());
    let shutdown_drain_timing = Arc::new(OnceLock::new());
    let (shutdown_drain_tx, _) = watch::channel(false);
    let shutdown_drain_commit_gate = Arc::new(StdMutex::new(()));
    let spectator_service = SpectatorService::new(
        Arc::clone(&database),
        room_coordinator.clone(),
        Arc::clone(&message_coordinator),
        Arc::clone(&distributed_lock),
        Arc::clone(&metrics),
        Arc::clone(&room_applications),
        protocol_config.clone(),
        reconnection_manager.clone(),
        Arc::clone(&connection_manager),
        Arc::clone(&rate_limiter),
        Arc::clone(&shutdown_drain_timing),
        Arc::clone(&shutdown_drain_commit_gate),
        shutdown_drain_tx.subscribe(),
    );
    Arc::new(EnhancedGameServer {
        database,
        connection_manager,
        config,
        protocol_config,
        relay_type_config: RelayTypeConfig::default(),
        session_config: Arc::new(SessionConfig::default()),
        turn_config: Arc::new(TurnConfig::default()),
        rate_limiter,
        metrics,
        message_coordinator,
        room_coordinator,
        distributed_lock,
        instance_id,
        reconnection_manager,
        app_id_allowlist: Arc::new(crate::auth::AppIdAllowlist::disabled()),
        connect_token_keys: crate::security::connect_token::ConnectTokenKeyState::default(),
        connect_token_required: std::sync::atomic::AtomicBool::new(false),
        room_applications,
        active_session_plans: Arc::new(DashMap::new()),
        pending_session_replans: DashMap::new(),
        pending_durable_player_detaches: Arc::new(DashMap::new()),
        pending_authority_releases: Arc::new(DashMap::new()),
        pending_creation_rollbacks: Arc::clone(&spectator_service.pending_creation_rollbacks),
        moderation_player_gates: super::RoutingGateRegistry::default(),
        abandoned_room_workers: maintenance_workers::MaintenanceWorkers::default(),
        abandoned_room_deletion_workers: maintenance_workers::MaintenanceWorkers::default(),
        durable_detach_workers: maintenance_workers::MaintenanceWorkers::default(),
        expired_reconnect_workers: maintenance_workers::MaintenanceWorkers::default(),
        session_repair_workers: maintenance_workers::MaintenanceWorkers::default(),
        missing_room_workers: maintenance_workers::MaintenanceWorkers::default(),
        unregister_workers: maintenance_workers::MaintenanceWorkers::default(),
        fail_retain_room_publication_snapshot: AtomicBool::new(false),
        reconnect_teardown_test_gate: StdMutex::new(None),
        #[cfg(feature = "allocation-tracking")]
        close_cleanup_test_gate: StdMutex::new(None),
        missing_lifecycle_leave_test_gate: StdMutex::new(None),
        moderation_eviction_test_gate: StdMutex::new(None),
        moderation_lifecycle_test_gate: StdMutex::new(None),
        shutdown_drain_attempt_tx: StdMutex::new(None),
        scripted_room_codes: StdMutex::new(std::collections::VecDeque::new()),
        owned_room_operation_panic: Arc::new(std::sync::atomic::AtomicU8::new(0)),
        owned_room_supervisor_panic: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        coordination_lock_ttl_override_ms: std::sync::atomic::AtomicU64::new(0),
        spectator_service,
        transport_security: TransportSecurityConfig::default(),
        dashboard_metrics_cache,
        shutdown_drain_timing,
        #[cfg(all(feature = "core-runtimes", unix))]
        core_runtimes: OnceLock::new(),
        shutdown_drain_commit_gate,
        shutdown_drain_tx,
        metrics_rejection_log: crate::websocket::RejectionLogThrottle::new(),
        metrics_truncation_log: crate::websocket::RejectionLogThrottle::new(),
        upgrade_rejection_log: crate::websocket::UpgradeRejectionLogThrottle::new(),
        active_socket_tasks: AtomicUsize::new(0),
        active_socket_tasks_notify: Notify::new(),
    })
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn generated_room_code_collision_retries_instead_of_joining_existing_room() {
    let server = create_test_server().await;
    let existing_creator = PlayerId::new_v4();
    let existing_room = server
        .database
        .create_room(
            "collision-game".to_string(),
            Some("TAKEN1".to_string()),
            4,
            true,
            existing_creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("collision fixture room should be created");
    server.script_room_codes_for_test(["TAKEN1", "FRESH1"]);

    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48032".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "collision-game".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("generated create should finish")
        .expect("generated create should return a response");
    let ServerMessage::RoomJoined(payload) = response.as_ref() else {
        panic!("expected RoomJoined after collision retry, got {response:?}");
    };
    assert_eq!(payload.room_code, "FRESH1");
    assert_ne!(payload.room_id, existing_room.id);
    let race = server.metrics.snapshot().await.race_conditions;
    assert_eq!(race.room_code_collisions, 1);
    assert_eq!(race.room_code_retry_operations, 1);
    assert_eq!(race.room_code_retry_successes, 1);
    assert_eq!(race.room_code_retry_exhaustions, 0);
    assert_eq!(race.room_code_retry_success_rate, Some(1.0));
    assert_eq!(race.retry_attempts, 0, "generic retries stay independent");
    assert_eq!(race.retry_successes, 0, "generic retries stay independent");
    let rate_stats = server
        .rate_limiter
        .get_player_stats(&creator)
        .await
        .expect("room creation should create rate-limit stats");
    assert_eq!(
        (rate_stats.room_creations, rate_stats.join_attempts),
        (1, 1),
        "internal candidates must remain one client operation"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn room_join_rejects_unicode_case_fold_equivalent_player_name() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48039".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "unicode-name-game".to_string(),
            Some("FOLD01".to_string()),
            "Straße".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let created = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("room creation should finish")
        .expect("room creation should respond");
    assert!(
        matches!(created.as_ref(), ServerMessage::RoomJoined(_)),
        "creator must be seated before the uniqueness check: {created:?}"
    );

    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:48040".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner,
            "unicode-name-game".to_string(),
            Some("FOLD01".to_string()),
            "STRASSE".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let rejected = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("duplicate-name join should finish")
        .expect("duplicate-name join should respond");
    match rejected.as_ref() {
        ServerMessage::RoomJoinFailed { reason, error_code } => {
            assert_eq!(reason, "Player name already exists in this room");
            assert_eq!(*error_code, Some(ErrorCode::RoomCreationFailed));
        }
        other => panic!("fold-equivalent joiner must be rejected, got {other:?}"),
    }

    let room = server
        .database
        .get_room("unicode-name-game", "FOLD01")
        .await
        .expect("room lookup should succeed")
        .expect("created room should remain present");
    assert_eq!(room.players.len(), 1);
    assert!(room.players.contains_key(&creator));
    assert!(!room.players.contains_key(&joiner));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn legacy_adapter_untyped_atomic_collision_is_confirmed_and_retried() {
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let message_coordinator: Arc<dyn MessageCoordinator> =
        Arc::new(InMemoryMessageCoordinator::new());
    let database = Arc::new(DrainAfterCreateDatabase::with_legacy_collision_once(
        create_test_database().await,
    ));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    server.script_room_codes_for_test(["LEGACY", "FRESH2"]);

    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48037".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "legacy-collision".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("legacy collision recovery should finish")
        .expect("legacy collision recovery should respond");
    let ServerMessage::RoomJoined(payload) = response.as_ref() else {
        panic!("expected RoomJoined after legacy collision recovery, got {response:?}");
    };
    assert_eq!(payload.room_code, "FRESH2");
    assert!(
        server
            .database
            .get_room("legacy-collision", "LEGACY")
            .await
            .expect("winning room lookup should succeed")
            .is_some(),
        "the adapter's competing winner must remain intact"
    );
    let race = server.metrics.snapshot().await.race_conditions;
    assert_eq!(race.room_code_collisions, 1);
    assert_eq!(race.room_code_retry_operations, 1);
    assert_eq!(race.room_code_retry_successes, 1);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn default_classified_creation_refuses_password_before_storage_write() {
    let database =
        DrainAfterCreateDatabase::with_ambiguous_commit_once(create_test_database().await);
    let result = database
        .create_room_classified(
            "no-unsealed-window".to_string(),
            Some("SEALED".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "relay".to_string(),
            "local".to_string(),
            None,
            Some(crate::protocol::RoomPasswordCredential::new("secret")),
        )
        .await;

    assert!(matches!(
        result,
        Err(crate::database::CreateRoomError::Storage(_))
    ));
    assert!(
        database.ambiguous_commit_once.load(Ordering::Acquire),
        "a protected creation must not call the legacy storage insert"
    );
    assert_eq!(
        database
            .get_game_room_count("no-unsealed-window")
            .await
            .expect("room count succeeds"),
        0
    );
}

#[tokio::test]
async fn legacy_test_adapter_seals_a_successful_protected_creation() {
    let mut database = DrainAfterCreateDatabase::new(create_test_database().await);
    database.trigger_drain_after_create = false;
    let room = database
        .create_pending_room_classified(
            "legacy-password".to_string(),
            Some("SEAL01".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "relay".to_string(),
            "local".to_string(),
            None,
            Some(crate::protocol::RoomPasswordCredential::new("secret")),
        )
        .await
        .expect("the explicit legacy adapter accepts a protected creation");
    assert!(room.admits_join_password(Some("secret")));
    let stored = database
        .get_room_by_id(&room.id)
        .await
        .expect("room read succeeds")
        .expect("created room remains in storage");
    assert!(stored.admits_join_password(Some("secret")));
    assert!(!stored.admits_join_password(Some("wrong")));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn ambiguous_commit_for_a_password_creation_is_refused_not_adopted_unlocked() {
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let message_coordinator: Arc<dyn MessageCoordinator> =
        Arc::new(InMemoryMessageCoordinator::new());
    let database = Arc::new(DrainAfterCreateDatabase::with_ambiguous_commit_once(
        create_test_database().await,
    ));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    server.script_room_codes_for_test(["AMBIPW"]);

    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48039".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "ambiguous-commit".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            Some("secret".to_string()),
            None,
        )
        .await;

    // This test fixture explicitly opts into legacy visible creation. It
    // commits the row, then returns an untyped error before sealing. Adopting it would
    // hand the creator a "protected" room without its password, so the
    // creation must fail honestly instead of reporting success.
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("ambiguous commit recovery should finish")
        .expect("ambiguous commit recovery should respond");
    let ServerMessage::RoomJoinFailed { error_code, .. } = response.as_ref() else {
        panic!("expected a refused join for the unsealed ambiguous room, got {response:?}");
    };
    assert_eq!(
        error_code.as_ref(),
        Some(&ErrorCode::RoomCreationFailed),
        "the unsealed ambiguous room must not be adopted: got {response:?}"
    );
    assert_eq!(
        server
            .database
            .get_game_room_count("ambiguous-commit")
            .await
            .expect("room count should succeed"),
        0,
        "the unsealed row must not survive as a protected creation"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn legacy_adapter_ambiguous_success_is_adopted_without_duplicate_room() {
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let message_coordinator: Arc<dyn MessageCoordinator> =
        Arc::new(InMemoryMessageCoordinator::new());
    let database = Arc::new(DrainAfterCreateDatabase::with_ambiguous_commit_once(
        create_test_database().await,
    ));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    server.script_room_codes_for_test(["AMBIG1", "UNUSED"]);

    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48038".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "ambiguous-commit".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("ambiguous commit recovery should finish")
        .expect("ambiguous commit recovery should respond");
    let ServerMessage::RoomJoined(payload) = response.as_ref() else {
        panic!("expected RoomJoined after ambiguous commit recovery, got {response:?}");
    };
    assert_eq!(payload.room_code, "AMBIG1");
    assert_eq!(
        server
            .database
            .get_game_room_count("ambiguous-commit")
            .await
            .expect("room count should succeed"),
        1,
        "adopting the committed room must not create an orphaned duplicate"
    );
    let race = server.metrics.snapshot().await.race_conditions;
    assert_eq!(race.room_code_collisions, 0);
    assert_eq!(race.room_code_retry_operations, 0);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn generated_room_code_retry_budget_exhaustion_is_bounded_and_observable() {
    let server = create_test_server().await;
    server
        .database
        .create_room(
            "collision-game".to_string(),
            Some("TAKEN1".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("collision fixture room should be created");
    server.script_room_codes_for_test(["TAKEN1"; 8]);

    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48033".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "collision-game".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("bounded create should finish")
        .expect("bounded create should return a response");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { reason, error_code } => {
            assert_eq!(*error_code, Some(ErrorCode::RoomCreationFailed));
            assert_eq!(
                reason,
                "Unable to allocate a unique generated room code after 8 attempts"
            );
            assert!(
                !reason.contains("TAKEN1"),
                "exhaustion must not disclose a generated candidate"
            );
        }
        other => panic!("expected bounded RoomJoinFailed, got {other:?}"),
    }
    let race = server.metrics.snapshot().await.race_conditions;
    assert_eq!(race.room_code_collisions, 8);
    assert_eq!(race.room_code_retry_operations, 1);
    assert_eq!(race.room_code_retry_successes, 0);
    assert_eq!(race.room_code_retry_exhaustions, 1);
    assert_eq!(race.room_code_retry_success_rate, Some(0.0));
    let rate_stats = server
        .rate_limiter
        .get_player_stats(&creator)
        .await
        .expect("room creation should create rate-limit stats");
    assert_eq!(
        (rate_stats.room_creations, rate_stats.join_attempts),
        (1, 1),
        "exhausting internal retries must remain one client operation"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn explicit_room_code_keeps_existing_join_semantics_without_retry() {
    let server = create_test_server().await;
    let existing = server
        .database
        .create_room(
            "explicit-game".to_string(),
            Some("EXPL01".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("existing room should be created");
    server.script_room_codes_for_test(["UNUSED"]);

    let (joiner, mut receiver) = register_client(&server, "127.0.0.1:48034".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner,
            "explicit-game".to_string(),
            Some("EXPL01".to_string()),
            "distinct-joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("explicit join should finish")
        .expect("explicit join should return a response");
    let ServerMessage::RoomJoined(payload) = response.as_ref() else {
        panic!("expected explicit RoomJoined, got {response:?}");
    };
    assert_eq!(payload.room_id, existing.id);
    assert_eq!(payload.room_code, "EXPL01");
    let race = server.metrics.snapshot().await.race_conditions;
    assert_eq!(race.room_code_collisions, 0);
    assert_eq!(race.room_code_retry_operations, 0);
}

/// A room that used every compact sender index (#2049) refuses a join with
/// `RoomJoinFailed` and `ROOM_FULL`. The room and the connection stay as they
/// were.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_room_that_used_every_sender_index_refuses_a_join() {
    let server = create_test_server().await;
    let room = server
        .database
        .create_room(
            "index-game".to_string(),
            Some("IDXEND".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room should be created");
    let members = |room: Option<Room>| {
        let mut members: Vec<PlayerId> =
            room.expect("room exists").players.keys().copied().collect();
        members.sort();
        members
    };
    let members_before = members(server.database.get_room_by_id(&room.id).await.unwrap());
    server
        .connection_manager
        .set_next_sender_index_for_test(room.id, u64::from(u32::MAX) + 1);

    let (joiner, mut receiver) = register_client(&server, "127.0.0.1:48090".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner,
            "index-game".to_string(),
            Some("IDXEND".to_string()),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("the join should finish")
        .expect("the join should answer");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { reason, error_code } => {
            assert_eq!(*error_code, Some(ErrorCode::RoomFull));
            assert!(reason.contains("sender index"), "{reason}");
        }
        other => panic!("expected RoomJoinFailed, got {other:?}"),
    }
    assert_eq!(
        members(server.database.get_room_by_id(&room.id).await.unwrap()),
        members_before,
        "the refused joiner is not a member"
    );
    assert_eq!(server.get_client_room(&joiner).await, None);
    assert_eq!(
        server.connection_manager.sender_index_owner_count(&room.id),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_only_admission_never_creates_and_preserves_legacy_create_on_join() {
    // Issue #625: a directory-driven join must not silently create a room
    // when its code does not resolve. `join_only` refuses such a join with
    // the non-enumerating `ROOM_NOT_FOUND` and creates nothing; an absent or
    // explicit-false flag keeps the legacy create-on-join contract.
    #[derive(Debug)]
    enum Expect {
        /// Join the fixture room; nothing is created.
        Existing,
        /// Create a room under the requested code (legacy contract).
        Created,
        /// Refused with this code; nothing is created.
        Refused(ErrorCode),
    }
    struct Case {
        name: &'static str,
        join_only: Option<bool>,
        room_code: Option<&'static str>,
        expect: Expect,
    }
    let cases = [
        Case {
            name: "join_only miss refuses an unknown code without creating",
            join_only: Some(true),
            room_code: Some("MISSJ1"),
            expect: Expect::Refused(ErrorCode::RoomNotFound),
        },
        Case {
            name: "join_only hit joins the existing room",
            join_only: Some(true),
            room_code: Some("EXPLJ2"),
            expect: Expect::Existing,
        },
        Case {
            name: "absent join_only keeps legacy create-on-join",
            join_only: None,
            room_code: Some("NEWJM3"),
            expect: Expect::Created,
        },
        Case {
            name: "explicit false keeps legacy create-on-join",
            join_only: Some(false),
            room_code: Some("NEWJM4"),
            expect: Expect::Created,
        },
        Case {
            name: "join_only without a code is a malformed request",
            join_only: Some(true),
            room_code: None,
            expect: Expect::Refused(ErrorCode::InvalidInput),
        },
    ];

    for (index, case) in cases.iter().enumerate() {
        let server = create_test_server().await;
        let fixture = server
            .database
            .create_room(
                "join-only-game".to_string(),
                Some("EXPLJ2".to_string()),
                4,
                true,
                PlayerId::new_v4(),
                "udp".to_string(),
                "region-a".to_string(),
                None,
            )
            .await
            .expect("fixture room should be created");

        let index = u16::try_from(index).expect("case index fits a port offset");
        let port: u16 = 48350 + index;
        let (joiner, mut receiver) =
            register_client(&server, format!("127.0.0.1:{port}").parse().unwrap()).await;
        server
            .handle_join_room(
                &joiner,
                "join-only-game".to_string(),
                case.room_code.map(str::to_string),
                "distinct-joiner".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                case.join_only,
            )
            .await;

        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("case '{}' should finish", case.name))
            .expect("case should return a response");
        match (&case.expect, response.as_ref()) {
            (Expect::Refused(code), ServerMessage::RoomJoinFailed { error_code, .. }) => {
                assert_eq!(
                    error_code,
                    &Some(code.clone()),
                    "case '{}' refused with the wrong code",
                    case.name
                );
            }
            (Expect::Existing, ServerMessage::RoomJoined(payload)) => {
                assert_eq!(
                    payload.room_id, fixture.id,
                    "case '{}' must join the fixture room",
                    case.name
                );
            }
            (Expect::Created, ServerMessage::RoomJoined(payload)) => {
                assert_eq!(
                    payload.room_code,
                    case.room_code.expect("created case names a code"),
                    "case '{}' must create the requested code",
                    case.name
                );
            }
            (expect, other) => panic!("case '{}' expected {expect:?}, got {other:?}", case.name),
        }

        let expected_created = matches!(case.expect, Expect::Created) as u64;
        let expected_joined = matches!(case.expect, Expect::Existing) as u64;
        let metrics = server.metrics.snapshot().await.rooms;
        assert_eq!(
            metrics.rooms_created, expected_created,
            "case '{}' room-creation counter",
            case.name
        );
        assert_eq!(
            metrics.rooms_joined, expected_joined,
            "case '{}' existing-join counter",
            case.name
        );
        // Cases 1-4 carry a `room_code`, so they spend the join bucket both
        // before and after this change; case 5 (join-only, no code) is the
        // new conjunct and must also stay off the creation bucket. Refused
        // joins still consume their attempt (issue #625).
        let rate_stats = server
            .rate_limiter
            .get_player_stats(&joiner)
            .await
            .expect("a join attempt creates rate-limit stats");
        assert_eq!(
            (rate_stats.room_creations, rate_stats.join_attempts),
            (0, 1),
            "case '{}' rate-limit buckets",
            case.name
        );
        if let Expect::Refused(_) = case.expect {
            if let Some(code) = case.room_code {
                assert!(
                    server
                        .database
                        .get_room("join-only-game", code)
                        .await
                        .expect("room lookup succeeds")
                        .is_none(),
                    "case '{}' must not create the refused code",
                    case.name
                );
                assert!(
                    !server
                        .distributed_lock
                        .is_locked(&format!("room_join:join-only-game:{code}"))
                        .await
                        .expect("room join lock check succeeds"),
                    "case '{}' must release the room-join lock",
                    case.name
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_only_admission_while_draining_is_truthful_and_admits_existing_rooms() {
    // While draining, a join-only miss reports its truthful `ROOM_NOT_FOUND`
    // (it can never be a creation), a join-only hit still joins the existing
    // room, and the legacy absent-code join keeps the drain fast-path
    // refusal (issue #625).
    let server = create_test_server().await;
    let fixture = server
        .database
        .create_room(
            "drain-join-game".to_string(),
            Some("EXPLD5".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("fixture room should be created");
    server.begin_shutdown_drain();

    let (miss_player, mut miss_receiver) =
        register_client(&server, "127.0.0.1:48360".parse().unwrap()).await;
    server
        .handle_join_room(
            &miss_player,
            "drain-join-game".to_string(),
            Some("ABSDJ6".to_string()),
            "miss-joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            Some(true),
        )
        .await;
    let miss = timeout(Duration::from_secs(1), miss_receiver.recv())
        .await
        .expect("join-only drain miss should finish")
        .expect("join-only drain miss should return a response");
    let ServerMessage::RoomJoinFailed {
        reason: _,
        error_code,
    } = miss.as_ref()
    else {
        panic!("expected join-only drain miss refusal, got {miss:?}");
    };
    assert_eq!(
        *error_code,
        Some(ErrorCode::RoomNotFound),
        "a join-only miss during drain reports the missing room, not the drain"
    );
    assert!(
        server
            .database
            .get_room("drain-join-game", "ABSDJ6")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "a join-only miss during drain must not create a room"
    );

    let (hit_player, mut hit_receiver) =
        register_client(&server, "127.0.0.1:48361".parse().unwrap()).await;
    server
        .handle_join_room(
            &hit_player,
            "drain-join-game".to_string(),
            Some("EXPLD5".to_string()),
            "hit-joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            Some(true),
        )
        .await;
    let hit = timeout(Duration::from_secs(1), hit_receiver.recv())
        .await
        .expect("join-only drain hit should finish")
        .expect("join-only drain hit should return a response");
    let ServerMessage::RoomJoined(payload) = hit.as_ref() else {
        panic!("expected join-only drain hit to join, got {hit:?}");
    };
    assert_eq!(
        payload.room_id, fixture.id,
        "existing-room joins stay admitted during drain"
    );

    let (legacy_player, mut legacy_receiver) =
        register_client(&server, "127.0.0.1:48362".parse().unwrap()).await;
    server
        .handle_join_room(
            &legacy_player,
            "drain-join-game".to_string(),
            Some("ABSDJ7".to_string()),
            "legacy-joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let legacy = timeout(Duration::from_secs(1), legacy_receiver.recv())
        .await
        .expect("legacy drain join should finish")
        .expect("legacy drain join should return a response");
    let ServerMessage::RoomJoinFailed { error_code, .. } = legacy.as_ref() else {
        panic!("expected legacy drain refusal, got {legacy:?}");
    };
    assert_eq!(
        *error_code,
        Some(ErrorCode::ServerDraining),
        "the legacy absent-code join keeps the drain fast-path refusal"
    );
    assert_eq!(
        server.metrics.snapshot().await.rooms.rooms_created,
        0,
        "no case may create a room during drain"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_only_room_operation_miss_correlates_room_not_found() {
    // The v3 correlated envelope carries the same collision-safe refusal,
    // correlated by operation id (issue #625).
    let server = create_test_server().await;
    let (player, mut receiver) = register_client(&server, "127.0.0.1:48363".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x48363);

    server
        .handle_join_room_operation(
            &player,
            Some(operation_id),
            "join-only-op".to_string(),
            Some("MISSJ8".to_string()),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            Some(true),
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("correlated join-only miss should finish")
        .expect("correlated join-only miss should return a response");
    match response.as_ref() {
        ServerMessage::RoomOperationResult {
            operation_id: received,
            result,
        } => {
            assert_eq!(*received, operation_id, "the refusal must correlate");
            match result.as_ref() {
                crate::protocol::RoomOperationResult::RoomJoinFailed {
                    error_code: Some(ErrorCode::RoomNotFound),
                    ..
                } => {}
                other => panic!("expected correlated ROOM_NOT_FOUND, got {other:?}"),
            }
        }
        other => panic!("expected a correlated operation result, got {other:?}"),
    }
    assert_eq!(server.get_client_room(&player).await, None);
    assert!(
        server
            .database
            .get_room("join-only-op", "MISSJ8")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "the correlated miss must not create a room"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore)]
async fn concurrent_generated_creators_retry_shared_candidate_without_cross_joining() {
    let server = create_test_server().await;
    server.script_room_codes_for_test(["RACE01", "RACE01", "RACE02"]);
    let (first, mut first_rx) = register_client(&server, "127.0.0.1:48035".parse().unwrap()).await;
    let (second, mut second_rx) =
        register_client(&server, "127.0.0.1:48036".parse().unwrap()).await;

    tokio::join!(
        server.handle_join_room(
            &first,
            "concurrent-collision".to_string(),
            None,
            "first".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        ),
        server.handle_join_room(
            &second,
            "concurrent-collision".to_string(),
            None,
            "second".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
    );

    let first_response = timeout(Duration::from_secs(1), first_rx.recv())
        .await
        .expect("first create should finish")
        .expect("first create should respond");
    let second_response = timeout(Duration::from_secs(1), second_rx.recv())
        .await
        .expect("second create should finish")
        .expect("second create should respond");
    let ServerMessage::RoomJoined(first_payload) = first_response.as_ref() else {
        panic!("first creator expected RoomJoined, got {first_response:?}");
    };
    let ServerMessage::RoomJoined(second_payload) = second_response.as_ref() else {
        panic!("second creator expected RoomJoined, got {second_response:?}");
    };
    assert_ne!(first_payload.room_id, second_payload.room_id);
    assert_ne!(first_payload.room_code, second_payload.room_code);
    assert_eq!(
        HashSet::from([
            first_payload.room_code.as_str(),
            second_payload.room_code.as_str()
        ]),
        HashSet::from(["RACE01", "RACE02"])
    );
    assert_eq!(
        server
            .metrics
            .snapshot()
            .await
            .race_conditions
            .room_code_collisions,
        1,
        "exactly one creator should retry the shared candidate"
    );
}

struct DrainOnLockAcquire {
    key: String,
    inner: InMemoryDistributedLock,
    server: StdMutex<Option<Weak<EnhancedGameServer>>>,
    triggered: AtomicBool,
}

impl DrainOnLockAcquire {
    fn new(key: &str) -> Self {
        Self {
            key: key.to_string(),
            inner: InMemoryDistributedLock::new(),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
        }
    }

    fn attach_server(&self, server: &Arc<EnhancedGameServer>) {
        *self
            .server
            .lock()
            .expect("drain trigger server lock poisoned") = Some(Arc::downgrade(server));
    }

    fn begin_drain_after_matching_acquire(&self, key: &str) {
        if key != self.key || self.triggered.swap(true, Ordering::AcqRel) {
            return;
        }
        let server = self
            .server
            .lock()
            .expect("drain trigger server lock poisoned")
            .clone()
            .and_then(|server| server.upgrade())
            .expect("test lock must be attached before triggering drain");
        server.begin_shutdown_drain();
    }
}

#[async_trait::async_trait]
impl DistributedLock for DrainOnLockAcquire {
    async fn acquire(
        &self,
        key: &str,
        ttl: Duration,
    ) -> anyhow::Result<crate::distributed::LockHandle> {
        let handle = self.inner.acquire(key, ttl).await?;
        self.begin_drain_after_matching_acquire(key);
        Ok(handle)
    }

    async fn try_acquire(
        &self,
        key: &str,
        ttl: Duration,
    ) -> anyhow::Result<Option<crate::distributed::LockHandle>> {
        let handle = self.inner.try_acquire(key, ttl).await?;
        if handle.is_some() {
            self.begin_drain_after_matching_acquire(key);
        }
        Ok(handle)
    }

    async fn extend(
        &self,
        handle: &crate::distributed::LockHandle,
        ttl: Duration,
    ) -> anyhow::Result<bool> {
        self.inner.extend(handle, ttl).await
    }

    async fn release(&self, handle: &crate::distributed::LockHandle) -> anyhow::Result<bool> {
        self.inner.release(handle).await
    }

    async fn is_locked(&self, key: &str) -> anyhow::Result<bool> {
        self.inner.is_locked(key).await
    }

    async fn cleanup_expired_locks(&self) -> anyhow::Result<usize> {
        self.inner.cleanup_expired_locks().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[tokio::test]
async fn test_metrics_room_lookup_distinguishes_unavailable_storage_and_read_failure() {
    for track_sessions in [false, true] {
        let mut database = DrainAfterCreateDatabase::new(create_test_database().await);
        database.track_sessions = track_sessions;
        database.fail_room_lookup = true;
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig {
                require_metrics_auth: false,
                ..ServerConfig::default()
            },
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            Arc::new(database),
        )
        .await;
        use axum::body::{to_bytes, Body};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;

        let path = format!(
            "/metrics/rooms/lookup?applicationId={}&gameName=game&roomCode=LOOKUP",
            uuid::Uuid::new_v4()
        );
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = crate::websocket::create_router("*")
            .with_state(server)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if track_sessions {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        );
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["available"], false);
        assert!(
            value.get("room").is_none(),
            "unavailable must not report an absent room: {value}"
        );
        assert_eq!(
            value["reason"],
            if track_sessions {
                "room lookup failed"
            } else {
                "the configured database backend does not track session records"
            }
        );
    }
}

struct DrainAfterCreateDatabase {
    inner: Arc<dyn GameDatabase>,
    track_sessions: bool,
    fail_room_lookup: bool,
    fail_room_exists_for: Option<RoomId>,
    panic_room_exists_once: AtomicBool,
    panic_rollback_once: AtomicBool,
    panic_rollback_always: AtomicBool,
    rollback_authority_fault: std::sync::atomic::AtomicU8,
    drain_after_member_add_once: AtomicBool,
    panic_application_rollback_once: AtomicBool,
    lose_publication_response_once: AtomicBool,
    conforming_pending_creation: bool,
    abandon_fault: std::sync::atomic::AtomicU8,
    server: StdMutex<Option<Weak<EnhancedGameServer>>>,
    triggered: AtomicBool,
    trigger_drain_after_create: bool,
    trigger_drain_after_spectator_add: bool,
    legacy_collision_once: AtomicBool,
    ambiguous_commit_once: AtomicBool,
    pause_after_create_once: AtomicBool,
    create_committed_reached: Notify,
    release_committed_create: Notify,
    close_after_total_room_count: StdMutex<Option<crate::coordination::ConnectionCloseSignal>>,
    pause_empty_cleanup_once: AtomicBool,
    empty_cleanup_reached: Notify,
    release_empty_cleanup: Notify,
    pause_expired_cleanup_once: AtomicBool,
    expired_cleanup_reached: Notify,
    release_expired_cleanup: Notify,
}

impl DrainAfterCreateDatabase {
    fn new(inner: Arc<dyn GameDatabase>) -> Self {
        Self {
            inner,
            track_sessions: false,
            fail_room_lookup: false,
            fail_room_exists_for: None,
            panic_room_exists_once: AtomicBool::new(false),
            panic_rollback_once: AtomicBool::new(false),
            panic_rollback_always: AtomicBool::new(false),
            rollback_authority_fault: std::sync::atomic::AtomicU8::new(0),
            drain_after_member_add_once: AtomicBool::new(false),
            panic_application_rollback_once: AtomicBool::new(false),
            lose_publication_response_once: AtomicBool::new(false),
            conforming_pending_creation: false,
            abandon_fault: std::sync::atomic::AtomicU8::new(0),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            trigger_drain_after_create: true,
            trigger_drain_after_spectator_add: false,
            legacy_collision_once: AtomicBool::new(false),
            ambiguous_commit_once: AtomicBool::new(false),
            pause_after_create_once: AtomicBool::new(false),
            create_committed_reached: Notify::new(),
            release_committed_create: Notify::new(),
            close_after_total_room_count: StdMutex::new(None),
            pause_empty_cleanup_once: AtomicBool::new(false),
            empty_cleanup_reached: Notify::new(),
            release_empty_cleanup: Notify::new(),
            pause_expired_cleanup_once: AtomicBool::new(false),
            expired_cleanup_reached: Notify::new(),
            release_expired_cleanup: Notify::new(),
        }
    }

    fn with_drain_after_spectator_add(inner: Arc<dyn GameDatabase>) -> Self {
        let mut database = Self::new(inner);
        database.trigger_drain_after_create = false;
        database.trigger_drain_after_spectator_add = true;
        database
    }

    fn with_legacy_collision_once(inner: Arc<dyn GameDatabase>) -> Self {
        Self {
            inner,
            track_sessions: false,
            fail_room_lookup: false,
            fail_room_exists_for: None,
            panic_room_exists_once: AtomicBool::new(false),
            panic_rollback_once: AtomicBool::new(false),
            panic_rollback_always: AtomicBool::new(false),
            rollback_authority_fault: std::sync::atomic::AtomicU8::new(0),
            drain_after_member_add_once: AtomicBool::new(false),
            panic_application_rollback_once: AtomicBool::new(false),
            lose_publication_response_once: AtomicBool::new(false),
            conforming_pending_creation: false,
            abandon_fault: std::sync::atomic::AtomicU8::new(0),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            trigger_drain_after_create: false,
            trigger_drain_after_spectator_add: false,
            legacy_collision_once: AtomicBool::new(true),
            ambiguous_commit_once: AtomicBool::new(false),
            pause_after_create_once: AtomicBool::new(false),
            create_committed_reached: Notify::new(),
            release_committed_create: Notify::new(),
            close_after_total_room_count: StdMutex::new(None),
            pause_empty_cleanup_once: AtomicBool::new(false),
            empty_cleanup_reached: Notify::new(),
            release_empty_cleanup: Notify::new(),
            pause_expired_cleanup_once: AtomicBool::new(false),
            expired_cleanup_reached: Notify::new(),
            release_expired_cleanup: Notify::new(),
        }
    }

    fn with_ambiguous_commit_once(inner: Arc<dyn GameDatabase>) -> Self {
        Self {
            inner,
            track_sessions: false,
            fail_room_lookup: false,
            fail_room_exists_for: None,
            panic_room_exists_once: AtomicBool::new(false),
            panic_rollback_once: AtomicBool::new(false),
            panic_rollback_always: AtomicBool::new(false),
            rollback_authority_fault: std::sync::atomic::AtomicU8::new(0),
            drain_after_member_add_once: AtomicBool::new(false),
            panic_application_rollback_once: AtomicBool::new(false),
            lose_publication_response_once: AtomicBool::new(false),
            conforming_pending_creation: false,
            abandon_fault: std::sync::atomic::AtomicU8::new(0),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            trigger_drain_after_create: false,
            trigger_drain_after_spectator_add: false,
            legacy_collision_once: AtomicBool::new(false),
            ambiguous_commit_once: AtomicBool::new(true),
            pause_after_create_once: AtomicBool::new(false),
            create_committed_reached: Notify::new(),
            release_committed_create: Notify::new(),
            close_after_total_room_count: StdMutex::new(None),
            pause_empty_cleanup_once: AtomicBool::new(false),
            empty_cleanup_reached: Notify::new(),
            release_empty_cleanup: Notify::new(),
            pause_expired_cleanup_once: AtomicBool::new(false),
            expired_cleanup_reached: Notify::new(),
            release_expired_cleanup: Notify::new(),
        }
    }

    fn with_paused_empty_cleanup(inner: Arc<dyn GameDatabase>) -> Self {
        Self {
            inner,
            track_sessions: false,
            fail_room_lookup: false,
            fail_room_exists_for: None,
            panic_room_exists_once: AtomicBool::new(false),
            panic_rollback_once: AtomicBool::new(false),
            panic_rollback_always: AtomicBool::new(false),
            rollback_authority_fault: std::sync::atomic::AtomicU8::new(0),
            drain_after_member_add_once: AtomicBool::new(false),
            panic_application_rollback_once: AtomicBool::new(false),
            lose_publication_response_once: AtomicBool::new(false),
            conforming_pending_creation: false,
            abandon_fault: std::sync::atomic::AtomicU8::new(0),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            trigger_drain_after_create: false,
            trigger_drain_after_spectator_add: false,
            legacy_collision_once: AtomicBool::new(false),
            ambiguous_commit_once: AtomicBool::new(false),
            pause_after_create_once: AtomicBool::new(false),
            create_committed_reached: Notify::new(),
            release_committed_create: Notify::new(),
            close_after_total_room_count: StdMutex::new(None),
            pause_empty_cleanup_once: AtomicBool::new(true),
            empty_cleanup_reached: Notify::new(),
            release_empty_cleanup: Notify::new(),
            pause_expired_cleanup_once: AtomicBool::new(false),
            expired_cleanup_reached: Notify::new(),
            release_expired_cleanup: Notify::new(),
        }
    }

    fn with_paused_expired_cleanup(inner: Arc<dyn GameDatabase>) -> Self {
        Self {
            inner,
            track_sessions: false,
            fail_room_lookup: false,
            fail_room_exists_for: None,
            panic_room_exists_once: AtomicBool::new(false),
            panic_rollback_once: AtomicBool::new(false),
            panic_rollback_always: AtomicBool::new(false),
            rollback_authority_fault: std::sync::atomic::AtomicU8::new(0),
            drain_after_member_add_once: AtomicBool::new(false),
            panic_application_rollback_once: AtomicBool::new(false),
            lose_publication_response_once: AtomicBool::new(false),
            conforming_pending_creation: false,
            abandon_fault: std::sync::atomic::AtomicU8::new(0),
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            trigger_drain_after_create: false,
            trigger_drain_after_spectator_add: false,
            legacy_collision_once: AtomicBool::new(false),
            ambiguous_commit_once: AtomicBool::new(false),
            pause_after_create_once: AtomicBool::new(false),
            create_committed_reached: Notify::new(),
            release_committed_create: Notify::new(),
            close_after_total_room_count: StdMutex::new(None),
            pause_empty_cleanup_once: AtomicBool::new(false),
            empty_cleanup_reached: Notify::new(),
            release_empty_cleanup: Notify::new(),
            pause_expired_cleanup_once: AtomicBool::new(true),
            expired_cleanup_reached: Notify::new(),
            release_expired_cleanup: Notify::new(),
        }
    }

    fn with_paused_create(inner: Arc<dyn GameDatabase>) -> Self {
        let mut database = Self::new(inner);
        database.trigger_drain_after_create = false;
        database
            .pause_after_create_once
            .store(true, Ordering::Release);
        database
    }

    async fn wait_for_committed_create(&self) {
        self.create_committed_reached.notified().await;
    }

    fn unblock_create(&self) {
        self.release_committed_create.notify_one();
    }

    async fn wait_for_empty_cleanup(&self) {
        self.empty_cleanup_reached.notified().await;
    }

    fn release_empty_cleanup(&self) {
        self.release_empty_cleanup.notify_one();
    }

    async fn wait_for_expired_cleanup(&self) {
        self.expired_cleanup_reached.notified().await;
    }

    fn release_expired_cleanup(&self) {
        self.release_expired_cleanup.notify_one();
    }

    fn attach_server(&self, server: &Arc<EnhancedGameServer>) {
        *self
            .server
            .lock()
            .expect("drain trigger server lock poisoned") = Some(Arc::downgrade(server));
    }

    fn begin_drain_once(&self) {
        if self.triggered.swap(true, Ordering::AcqRel) {
            return;
        }
        let server = self
            .server
            .lock()
            .expect("drain trigger server lock poisoned")
            .clone()
            .and_then(|server| server.upgrade())
            .expect("test database must be attached before triggering drain");
        server.begin_shutdown_drain();
    }
}

#[async_trait::async_trait]
impl GameDatabase for DrainAfterCreateDatabase {
    fn session_records(&self) -> Option<Arc<crate::session_records::SessionRecords>> {
        self.track_sessions
            .then(|| self.inner.session_records())
            .flatten()
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        self.inner.initialize().await
    }

    // Model an explicitly opted-in legacy adapter. Production backends must
    // instead insert an invisible pending room and implement repair.
    async fn create_pending_room_classified(
        &self,
        game_name: String,
        room_code: Option<String>,
        max_players: u8,
        supports_authority: bool,
        creator_id: PlayerId,
        relay_type: String,
        region_id: String,
        application_id: Option<uuid::Uuid>,
        join_password: Option<crate::protocol::RoomPasswordCredential>,
    ) -> crate::database::CreateRoomResult {
        let mut room = self
            .create_room(
                game_name,
                room_code,
                max_players,
                supports_authority,
                creator_id,
                relay_type,
                region_id,
                application_id,
            )
            .await
            .map_err(crate::database::CreateRoomError::Storage)?;
        if let Some(password) = join_password {
            if let Err(error) = self
                .set_room_password(&room.id, Some(password.clone()))
                .await
            {
                self.delete_room(&room.id)
                    .await
                    .map_err(crate::database::CreateRoomError::Storage)?;
                return Err(crate::database::CreateRoomError::Storage(error));
            }
            room.password = Some(password);
        }
        Ok(room)
    }

    async fn create_pending_room_owned_classified(
        &self,
        game_name: String,
        room_code: Option<String>,
        max_players: u8,
        supports_authority: bool,
        creator_id: PlayerId,
        relay_type: String,
        region_id: String,
        application_id: Option<uuid::Uuid>,
        join_password: Option<crate::protocol::RoomPasswordCredential>,
        creation_owner: crate::database::PendingRoomCreation,
    ) -> crate::database::CreateRoomResult {
        if self.conforming_pending_creation {
            self.inner
                .create_pending_room_owned_classified(
                    game_name,
                    room_code,
                    max_players,
                    supports_authority,
                    creator_id,
                    relay_type,
                    region_id,
                    application_id,
                    join_password,
                    creation_owner,
                )
                .await
        } else {
            self.create_pending_room_classified(
                game_name,
                room_code,
                max_players,
                supports_authority,
                creator_id,
                relay_type,
                region_id,
                application_id,
                join_password,
            )
            .await
        }
    }

    async fn publish_room(&self, room_id: &RoomId) -> anyhow::Result<()> {
        self.inner.publish_room(room_id).await?;
        if self
            .lose_publication_response_once
            .swap(false, Ordering::AcqRel)
        {
            anyhow::bail!("injected lost publication response after commit");
        }
        Ok(())
    }

    async fn abandon_room(&self, room_id: &RoomId, creator_id: &PlayerId) -> anyhow::Result<()> {
        match self.abandon_fault.swap(0, Ordering::AcqRel) {
            1 => anyhow::bail!("injected room abandonment failure"),
            2 => panic!("injected room abandonment panic"),
            _ => {}
        }

        self.inner.abandon_room(room_id, creator_id).await
    }

    async fn pending_room_ids(&self) -> anyhow::Result<Vec<RoomId>> {
        self.inner.pending_room_ids().await
    }

    async fn delete_room_if_pending(&self, room_id: &RoomId) -> anyhow::Result<bool> {
        self.inner.delete_room_if_pending(room_id).await
    }

    async fn is_room_published(&self, room_id: &RoomId) -> anyhow::Result<bool> {
        self.inner.is_room_published(room_id).await
    }

    async fn set_room_password(
        &self,
        room_id: &RoomId,
        password: Option<crate::protocol::RoomPasswordCredential>,
    ) -> anyhow::Result<()> {
        self.inner.set_room_password(room_id, password).await
    }

    async fn create_room(
        &self,
        game_name: String,
        room_code: Option<String>,
        max_players: u8,
        supports_authority: bool,
        creator_id: PlayerId,
        relay_type: String,
        region_id: String,
        application_id: Option<uuid::Uuid>,
    ) -> anyhow::Result<Room> {
        let simulate_competing_winner = self.legacy_collision_once.swap(false, Ordering::AcqRel);
        let simulate_ambiguous_commit = self.ambiguous_commit_once.swap(false, Ordering::AcqRel);
        let room = self
            .inner
            .create_room(
                game_name,
                room_code,
                max_players,
                supports_authority,
                if simulate_competing_winner {
                    PlayerId::new_v4()
                } else {
                    creator_id
                },
                relay_type,
                region_id,
                application_id,
            )
            .await?;
        if self.pause_after_create_once.swap(false, Ordering::AcqRel) {
            self.create_committed_reached.notify_one();
            self.release_committed_create.notified().await;
        }
        if simulate_competing_winner || simulate_ambiguous_commit {
            return Err(anyhow::anyhow!(
                "legacy adapter returned an untyped error after the write"
            ));
        }
        if self.trigger_drain_after_create {
            self.begin_drain_once();
        }
        Ok(room)
    }

    async fn set_room_application_id(
        &self,
        room_id: &RoomId,
        application_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.inner
            .set_room_application_id(room_id, application_id)
            .await
    }

    async fn clear_room_application_id(&self, room_id: &RoomId) -> anyhow::Result<()> {
        self.inner.clear_room_application_id(room_id).await
    }

    async fn clear_room_application_id_if_matches(
        &self,
        room_id: &RoomId,
        application_id: uuid::Uuid,
    ) -> anyhow::Result<bool> {
        assert!(
            !self
                .panic_application_rollback_once
                .swap(false, Ordering::AcqRel),
            "injected application rollback panic"
        );
        self.inner
            .clear_room_application_id_if_matches(room_id, application_id)
            .await
    }

    async fn get_room(&self, game_name: &str, room_code: &str) -> anyhow::Result<Option<Room>> {
        if self.fail_room_lookup {
            anyhow::bail!("injected room lookup failure");
        }
        self.inner.get_room(game_name, room_code).await
    }

    async fn get_room_by_id(&self, room_id: &RoomId) -> anyhow::Result<Option<Room>> {
        self.inner.get_room_by_id(room_id).await
    }

    async fn room_exists(&self, room_id: &RoomId) -> anyhow::Result<bool> {
        if self.fail_room_exists_for == Some(*room_id) {
            anyhow::bail!("injected per-room existence failure");
        }
        assert!(
            !self.panic_room_exists_once.swap(false, Ordering::AcqRel),
            "injected room-existence panic"
        );
        self.inner.room_exists(room_id).await
    }

    async fn set_room_max_spectators(
        &self,
        room_id: &RoomId,
        max_spectators: Option<u8>,
    ) -> anyhow::Result<()> {
        self.inner
            .set_room_max_spectators(room_id, max_spectators)
            .await
    }

    async fn add_player_to_room(
        &self,
        room_id: &RoomId,
        player: PlayerInfo,
    ) -> anyhow::Result<bool> {
        let result = self.inner.add_player_to_room(room_id, player).await;
        if result.as_ref().is_ok_and(|added| *added)
            && self
                .drain_after_member_add_once
                .swap(false, Ordering::AcqRel)
        {
            self.begin_drain_once();
        }
        result
    }

    async fn remove_player_from_room(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<Option<PlayerInfo>> {
        assert!(
            !self.panic_rollback_once.swap(false, Ordering::AcqRel)
                && !self.panic_rollback_always.load(Ordering::Acquire),
            "injected admission rollback panic"
        );
        self.inner.remove_player_from_room(room_id, player_id).await
    }

    async fn update_room_authority(
        &self,
        room_id: &RoomId,
        authority_player: Option<PlayerId>,
    ) -> anyhow::Result<bool> {
        if authority_player.is_none() {
            match self.rollback_authority_fault.load(Ordering::Acquire) {
                1 => anyhow::bail!("injected authority rollback failure"),
                2 => panic!("injected authority rollback panic"),
                _ => {}
            }
        }
        self.inner
            .update_room_authority(room_id, authority_player)
            .await
    }

    async fn request_room_authority(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        become_authority: bool,
    ) -> anyhow::Result<crate::database::AuthorityOutcome> {
        self.inner
            .request_room_authority(room_id, player_id, become_authority)
            .await
    }

    async fn update_player_name(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        name: &str,
    ) -> anyhow::Result<bool> {
        self.inner
            .update_player_name(room_id, player_id, name)
            .await
    }

    async fn update_player_connection_info(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
        connection_info: ConnectionInfo,
    ) -> anyhow::Result<bool> {
        self.inner
            .update_player_connection_info(room_id, player_id, connection_info)
            .await
    }

    async fn clear_player_connection_info(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<bool> {
        self.inner
            .clear_player_connection_info(room_id, player_id)
            .await
    }

    async fn get_room_players(&self, room_id: &RoomId) -> anyhow::Result<Vec<PlayerInfo>> {
        self.inner.get_room_players(room_id).await
    }

    async fn cleanup_empty_rooms(
        &self,
        empty_timeout: jiff::SignedDuration,
        protected: &HashSet<RoomId>,
    ) -> anyhow::Result<Vec<RoomId>> {
        if self.pause_empty_cleanup_once.swap(false, Ordering::AcqRel) {
            self.empty_cleanup_reached.notify_one();
            self.release_empty_cleanup.notified().await;
        }
        self.inner
            .cleanup_empty_rooms(empty_timeout, protected)
            .await
    }

    async fn cleanup_expired_rooms(
        &self,
        empty_timeout: jiff::SignedDuration,
        inactive_timeout: jiff::SignedDuration,
        protected: &HashSet<RoomId>,
    ) -> anyhow::Result<RoomCleanupOutcome> {
        if self
            .pause_expired_cleanup_once
            .swap(false, Ordering::AcqRel)
        {
            self.expired_cleanup_reached.notify_one();
            self.release_expired_cleanup.notified().await;
        }
        self.inner
            .cleanup_expired_rooms(empty_timeout, inactive_timeout, protected)
            .await
    }

    async fn update_room_activity(&self, room_id: &RoomId) -> anyhow::Result<()> {
        self.inner.update_room_activity(room_id).await
    }

    async fn delete_room(&self, room_id: &RoomId) -> anyhow::Result<bool> {
        assert!(
            !self.panic_rollback_once.swap(false, Ordering::AcqRel)
                && !self.panic_rollback_always.load(Ordering::Acquire),
            "injected creation rollback panic"
        );
        self.inner.delete_room(room_id).await
    }

    async fn get_game_room_count(&self, game_name: &str) -> anyhow::Result<usize> {
        self.inner.get_game_room_count(game_name).await
    }

    async fn get_application_room_count(
        &self,
        application_id: &uuid::Uuid,
    ) -> anyhow::Result<usize> {
        self.inner.get_application_room_count(application_id).await
    }

    async fn get_total_room_count(&self) -> anyhow::Result<usize> {
        let count = self.inner.get_total_room_count().await?;
        if let Some(close) = self.close_after_total_room_count.lock().unwrap().take() {
            close.request_close(CloseReason::ActivityTimeout);
        }
        Ok(count)
    }

    async fn health_check(&self) -> bool {
        self.inner.health_check().await
    }

    async fn update_player_last_seen(&self, player_id: &PlayerId) -> anyhow::Result<()> {
        self.inner.update_player_last_seen(player_id).await
    }

    async fn get_rooms_by_game(&self) -> anyhow::Result<HashMap<String, usize>> {
        self.inner.get_rooms_by_game().await
    }

    async fn get_player_count_percentiles(&self) -> anyhow::Result<HashMap<String, f64>> {
        self.inner.get_player_count_percentiles().await
    }

    async fn get_game_player_percentiles(
        &self,
    ) -> anyhow::Result<HashMap<String, HashMap<String, f64>>> {
        self.inner.get_game_player_percentiles().await
    }

    async fn transition_room_to_lobby(&self, room_id: &RoomId) -> anyhow::Result<bool> {
        self.inner.transition_room_to_lobby(room_id).await
    }

    async fn lease_room_readiness(
        &self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
    ) -> anyhow::Result<crate::database::RoomReadinessLease> {
        self.inner
            .lease_room_readiness(room_id, expected_members)
            .await
    }

    async fn toggle_player_ready(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<Option<(LobbyState, Vec<PlayerId>, bool)>> {
        self.inner.toggle_player_ready(room_id, player_id).await
    }

    async fn finalize_room_game(
        &self,
        room_id: &RoomId,
        expected: &crate::database::FinalizeRoomGameExpectation,
    ) -> anyhow::Result<crate::database::FinalizeRoomGameOutcome> {
        self.inner.finalize_room_game(room_id, expected).await
    }

    async fn add_spectator_to_room(
        &self,
        room_id: &RoomId,
        spectator: SpectatorInfo,
    ) -> anyhow::Result<bool> {
        let result = self.inner.add_spectator_to_room(room_id, spectator).await;
        if self.trigger_drain_after_spectator_add && result.as_ref().is_ok_and(|inserted| *inserted)
        {
            self.begin_drain_once();
        }
        result
    }

    async fn remove_spectator_from_room(
        &self,
        room_id: &RoomId,
        spectator_id: &PlayerId,
    ) -> anyhow::Result<Option<SpectatorInfo>> {
        self.inner
            .remove_spectator_from_room(room_id, spectator_id)
            .await
    }

    async fn get_room_spectators(&self, room_id: &RoomId) -> anyhow::Result<Vec<SpectatorInfo>> {
        self.inner.get_room_spectators(room_id).await
    }

    async fn try_claim_room_cleanup(
        &self,
        room_id: &RoomId,
        cleanup_type: &str,
        instance_id: &uuid::Uuid,
    ) -> anyhow::Result<bool> {
        self.inner
            .try_claim_room_cleanup(room_id, cleanup_type, instance_id)
            .await
    }

    async fn cleanup_old_room_cleanup_events(&self) -> anyhow::Result<u64> {
        self.inner.cleanup_old_room_cleanup_events().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self.inner.as_any()
    }
}

/// Model an embedded coordinator that leaves recipient discovery to the database.
pub(super) fn coordinator_without_routing_snapshot() -> Arc<dyn MessageCoordinator> {
    Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnknownRouting))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainTrigger {
    UnknownRouting,
    SpectatorLeftSend,
    RoomlessRegister,
    UnregisterLocal,
    RoomLeftSend,
    PlayerLeftBroadcast,
    FirstFarewellTrySend,
    MissingTerminalTail,
    UnrouteFailure,
    SpectatorRoutingLookupFailure,
    AuthorityBroadcastFailure,
    // Marker only: the transfer-announcement pause arms through the
    // `pause_next_transfer_announcement` latch below; the variant exists
    // because `new()` requires a trigger and the sequencer's post-job hook
    // cannot pause mid-broadcast.
    PauseAuthorityTransferAnnouncement,
}

struct UnregisterPause {
    player: PlayerId,
    reached: Notify,
    release: Notify,
}

struct DrainTriggerCoordinator {
    room_events: Arc<RoomEventSequencer>,
    close_after_next_room_gate: StdMutex<Option<ConnectionCloseSignal>>,
    trigger: DrainTrigger,
    server: StdMutex<Option<Weak<EnhancedGameServer>>>,
    triggered: AtomicBool,
    try_send_calls: AtomicUsize,
    room_left_send_calls: AtomicUsize,
    player_left_broadcast_calls: AtomicUsize,
    fail_next_room_event_completion: AtomicBool,
    fail_snapshot_after_next_join: AtomicBool,
    panic_alias_unregister: StdMutex<Option<(PlayerId, usize)>>,
    unregister_pause: StdMutex<Option<Arc<UnregisterPause>>>,
    operation_failure_pause: StdMutex<Option<Arc<UnregisterPause>>>,
    unroute_panic_once: std::sync::atomic::AtomicU8,
    panic_reconnect_opening_after_delivery: AtomicBool,
    panic_reconnect_exact_after_delivery: AtomicBool,
    panic_reconnect_authority_after_delivery: AtomicBool,
    panic_reconnect_authority_before_commit: AtomicBool,
    panic_authority_release_after_delivery: AtomicBool,
    fail_authority_release_publication: AtomicBool,
    panic_room_exists_after_next_join: StdMutex<Option<Arc<DrainAfterCreateDatabase>>>,
    room_event_guard_released: Arc<Notify>,
    resume_failed_room_event: Arc<Notify>,
    pause_next_player_left_broadcast: AtomicBool,
    player_left_broadcast_started: Arc<Notify>,
    resume_player_left_broadcast: Arc<Notify>,
    pause_next_transfer_announcement: AtomicBool,
    transfer_announcement_started: Arc<Notify>,
    resume_transfer_announcement: Arc<Notify>,
    clients: RwLock<HashMap<PlayerId, ClientDeliveryHandle>>,
    room_players: Arc<RwLock<HashMap<RoomId, HashSet<PlayerId>>>>,
}

impl DrainTriggerCoordinator {
    fn new(trigger: DrainTrigger) -> Self {
        Self {
            room_events: Arc::new(RoomEventSequencer::default()),
            close_after_next_room_gate: StdMutex::new(None),
            trigger,
            server: StdMutex::new(None),
            triggered: AtomicBool::new(false),
            try_send_calls: AtomicUsize::new(0),
            room_left_send_calls: AtomicUsize::new(0),
            player_left_broadcast_calls: AtomicUsize::new(0),
            fail_next_room_event_completion: AtomicBool::new(false),
            fail_snapshot_after_next_join: AtomicBool::new(false),
            panic_alias_unregister: StdMutex::new(None),
            unregister_pause: StdMutex::new(None),
            operation_failure_pause: StdMutex::new(None),
            unroute_panic_once: std::sync::atomic::AtomicU8::new(0),
            panic_reconnect_opening_after_delivery: AtomicBool::new(false),
            panic_reconnect_exact_after_delivery: AtomicBool::new(false),
            panic_reconnect_authority_after_delivery: AtomicBool::new(false),
            panic_reconnect_authority_before_commit: AtomicBool::new(false),
            panic_authority_release_after_delivery: AtomicBool::new(false),
            fail_authority_release_publication: AtomicBool::new(false),
            panic_room_exists_after_next_join: StdMutex::new(None),
            room_event_guard_released: Arc::new(Notify::new()),
            resume_failed_room_event: Arc::new(Notify::new()),
            pause_next_player_left_broadcast: AtomicBool::new(false),
            player_left_broadcast_started: Arc::new(Notify::new()),
            resume_player_left_broadcast: Arc::new(Notify::new()),
            pause_next_transfer_announcement: AtomicBool::new(false),
            transfer_announcement_started: Arc::new(Notify::new()),
            resume_transfer_announcement: Arc::new(Notify::new()),
            clients: RwLock::new(HashMap::new()),
            room_players: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn attach_server(&self, server: &Arc<EnhancedGameServer>) {
        *self
            .server
            .lock()
            .expect("drain trigger server lock poisoned") = Some(Arc::downgrade(server));
    }

    fn begin_drain_once(&self) {
        if self.triggered.swap(true, Ordering::AcqRel) {
            return;
        }
        let server = self
            .server
            .lock()
            .expect("drain trigger server lock poisoned")
            .clone()
            .and_then(|server| server.upgrade())
            .expect("test coordinator must be attached before triggering drain");
        server.begin_shutdown_drain();
    }

    async fn deliver_to(&self, player_id: &PlayerId, message: Arc<ServerMessage>) -> bool {
        self.clients
            .read()
            .await
            .get(player_id)
            .is_some_and(|handle| handle.sender.try_send(message, None).is_ok())
    }

    async fn recipients_for(
        &self,
        room_id: &RoomId,
        except_player: Option<&PlayerId>,
    ) -> Vec<ClientDeliveryHandle> {
        let room_players = self.room_players.read().await;
        let clients = self.clients.read().await;
        room_players
            .get(room_id)
            .map(|players| {
                players
                    .iter()
                    .filter(|player_id| Some(*player_id) != except_player)
                    .filter_map(|player_id| clients.get(player_id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl MessageCoordinator for DrainTriggerCoordinator {
    async fn lock_room_event_mutation(&self, room_id: &RoomId) -> RoomEventMutationGuard {
        let guard = self.room_events.lock(*room_id).await;
        if let Some(close) = self.close_after_next_room_gate.lock().unwrap().take() {
            close.request_close(CloseReason::ActivityTimeout);
        }
        guard
    }

    fn enqueue_room_event(
        &self,
        mutation_guard: RoomEventMutationGuard,
        job: RoomEventJob,
    ) -> RoomEventCompletion {
        if self
            .fail_next_room_event_completion
            .swap(false, Ordering::AcqRel)
        {
            let guard_released = Arc::clone(&self.room_event_guard_released);
            let resume = Arc::clone(&self.resume_failed_room_event);
            return Box::pin(async move {
                drop(mutation_guard);
                guard_released.notify_one();
                resume.notified().await;
                anyhow::bail!("injected room-event completion failure")
            });
        }
        self.room_events.enqueue(mutation_guard, job)
    }

    async fn send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        if matches!(message.as_ref(), ServerMessage::RoomOperationResult { result, .. }
            if matches!(result.as_ref(), crate::protocol::RoomOperationResult::OperationFailed { .. }))
        {
            let pause = self.operation_failure_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                assert_eq!(pause.player, *player_id);
                pause.reached.notify_one();
                pause.release.notified().await;
            }
        }
        if self.trigger == DrainTrigger::SpectatorLeftSend
            && matches!(message.as_ref(), ServerMessage::SpectatorLeft { .. })
        {
            self.begin_drain_once();
        }
        let _ = self.deliver_to(player_id, message).await;
        Ok(())
    }

    async fn send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
    ) -> anyhow::Result<bool> {
        if self.trigger == DrainTrigger::SpectatorLeftSend
            && matches!(message.as_ref(), ServerMessage::SpectatorLeft { .. })
        {
            self.begin_drain_once();
        }
        if self.trigger == DrainTrigger::RoomLeftSend
            && matches!(message.as_ref(), ServerMessage::RoomLeft)
        {
            self.begin_drain_once();
        }
        if *drain.borrow() || !should_send() {
            return Ok(false);
        }
        if matches!(message.as_ref(), ServerMessage::RoomLeft) {
            self.room_left_send_calls.fetch_add(1, Ordering::Relaxed);
        }
        Ok(self.deliver_to(player_id, message).await)
    }

    async fn try_send_to_player(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<bool> {
        self.try_send_calls.fetch_add(1, Ordering::Relaxed);
        if self.trigger == DrainTrigger::FirstFarewellTrySend {
            self.begin_drain_once();
        }
        Ok(self.deliver_to(player_id, message).await)
    }

    async fn try_send_to_player_if(
        &self,
        player_id: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        self.try_send_calls.fetch_add(1, Ordering::Relaxed);
        if self.trigger == DrainTrigger::FirstFarewellTrySend {
            self.begin_drain_once();
        }
        if !should_send() {
            return Ok(false);
        }
        Ok(self.deliver_to(player_id, message).await)
    }

    async fn broadcast_to_room_except_if_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
        should_send: &(dyn Fn() -> bool + Send + Sync),
        drain: watch::Receiver<bool>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        if self
            .fail_authority_release_publication
            .load(Ordering::Acquire)
            && matches!(
                message.as_ref(),
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                }
            )
        {
            anyhow::bail!("injected repeated authority release failure");
        }
        if self.trigger == DrainTrigger::AuthorityBroadcastFailure
            && matches!(message.as_ref(), ServerMessage::AuthorityChanged { .. })
            && !self.triggered.swap(true, Ordering::AcqRel)
        {
            anyhow::bail!("injected authority broadcast failure");
        }
        if self.trigger == DrainTrigger::PlayerLeftBroadcast
            && matches!(message.as_ref(), ServerMessage::PlayerLeft { .. })
        {
            self.begin_drain_once();
        }
        if matches!(message.as_ref(), ServerMessage::PlayerLeft { .. })
            && self
                .pause_next_player_left_broadcast
                .swap(false, Ordering::AcqRel)
        {
            self.player_left_broadcast_started.notify_one();
            self.resume_player_left_broadcast.notified().await;
        }
        if matches!(
            message.as_ref(),
            ServerMessage::AuthorityChanged {
                authority_player: Some(_),
                ..
            }
        ) && self
            .pause_next_transfer_announcement
            .swap(false, Ordering::AcqRel)
        {
            self.transfer_announcement_started.notify_one();
            self.resume_transfer_announcement.notified().await;
        }
        if *drain.borrow() || !should_send() {
            return Ok(false);
        }
        before_send().await;
        if *drain.borrow() || !should_send() {
            return Ok(false);
        }
        if matches!(message.as_ref(), ServerMessage::PlayerLeft { .. }) {
            self.player_left_broadcast_calls
                .fetch_add(1, Ordering::Relaxed);
        }
        for handle in self.recipients_for(room_id, Some(except_player)).await {
            let _ = handle.sender.try_send(Arc::clone(&message), None);
        }
        assert!(
            !(matches!(
                message.as_ref(),
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                }
            ) && self
                .panic_authority_release_after_delivery
                .swap(false, Ordering::AcqRel)),
            "injected panic after authority release delivery"
        );
        assert!(
            !(matches!(message.as_ref(), ServerMessage::PlayerReconnected { .. })
                && self
                    .panic_reconnect_opening_after_delivery
                    .swap(false, Ordering::AcqRel)),
            "injected panic after reconnect opening delivery"
        );
        Ok(true)
    }

    async fn commit_room_messages_if_members_with_hook<'a>(
        &'a self,
        _room_id: &RoomId,
        _expected_members: &[PlayerId],
        recipient_messages: Vec<crate::coordination::RoomRecipientMessages>,
        _spectator_messages: Vec<Arc<ServerMessage>>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>,
                > + Send
                + 'a,
        >,
        after_first_phase: Box<dyn FnOnce(usize) -> bool + Send + 'a>,
    ) -> anyhow::Result<crate::coordination::RoomMessageTransactionOutcome> {
        if !before_send().await? {
            return Ok(crate::coordination::RoomMessageTransactionOutcome::HookRejected);
        }
        let reconnect_publication = recipient_messages.iter().any(|batch| {
            batch
                .messages
                .iter()
                .any(|message| matches!(message.as_ref(), ServerMessage::PlayerReconnected { .. }))
        });
        let max_phases = recipient_messages
            .iter()
            .map(crate::coordination::RoomRecipientMessages::phase_count)
            .max()
            .unwrap_or(0);
        let mut after_first_phase = Some(after_first_phase);
        for phase in 0..max_phases {
            for batch in &recipient_messages {
                if let Some(message) = batch.message_in_phase(phase) {
                    let _ = self.deliver_to(&batch.player_id, Arc::clone(message)).await;
                }
            }
            if phase == 0
                && !after_first_phase
                    .take()
                    .expect("transaction state callback runs once")(0)
            {
                break;
            }
        }
        assert!(
            !(reconnect_publication
                && self
                    .panic_reconnect_exact_after_delivery
                    .swap(false, Ordering::AcqRel)),
            "injected panic after exact reconnect delivery"
        );
        Ok(crate::coordination::RoomMessageTransactionOutcome::Committed)
    }

    async fn broadcast_to_room(
        &self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        for handle in self.recipients_for(room_id, None).await {
            let _ = handle.sender.try_send(Arc::clone(&message), None);
        }
        Ok(())
    }

    async fn broadcast_to_room_except(
        &self,
        room_id: &RoomId,
        except_player: &PlayerId,
        message: Arc<ServerMessage>,
    ) -> anyhow::Result<()> {
        for handle in self.recipients_for(room_id, Some(except_player)).await {
            let _ = handle.sender.try_send(Arc::clone(&message), None);
        }
        Ok(())
    }

    async fn broadcast_to_room_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        if matches!(
            message.as_ref(),
            ServerMessage::AuthorityChanged {
                authority_player: Some(_),
                ..
            }
        ) && self
            .pause_next_transfer_announcement
            .swap(false, Ordering::AcqRel)
        {
            self.transfer_announcement_started.notify_one();
            self.resume_transfer_announcement.notified().await;
        }
        let authority_grant = matches!(
            message.as_ref(),
            ServerMessage::AuthorityChanged {
                authority_player: Some(_),
                ..
            }
        );
        assert!(
            !(authority_grant
                && self
                    .panic_reconnect_authority_before_commit
                    .swap(false, Ordering::AcqRel)),
            "injected panic before reconnect authority commit"
        );
        before_send().await;
        self.broadcast_to_room(room_id, message).await?;
        assert!(
            !(authority_grant
                && self
                    .panic_reconnect_authority_after_delivery
                    .swap(false, Ordering::AcqRel)),
            "injected panic after reconnect authority delivery"
        );
        Ok(true)
    }

    async fn broadcast_to_room_if_members_with_hook<'a>(
        &'a self,
        room_id: &RoomId,
        expected_members: &[PlayerId],
        message: Arc<ServerMessage>,
        before_send: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>
                + Send
                + 'a,
        >,
    ) -> anyhow::Result<bool> {
        let mut routed: Vec<_> = self
            .room_players
            .read()
            .await
            .get(room_id)
            .into_iter()
            .flat_map(|players| players.iter().copied())
            .collect();
        let mut expected = expected_members.to_vec();
        routed.sort_unstable();
        expected.sort_unstable();
        if routed != expected {
            return Ok(false);
        }
        self.broadcast_to_room_with_hook(room_id, message, before_send)
            .await
    }

    async fn register_local_client(
        &self,
        player_id: PlayerId,
        room_id: Option<RoomId>,
        delivery: ClientDeliveryHandle,
    ) -> anyhow::Result<()> {
        let existing_client = self.clients.read().await.contains_key(&player_id);
        if let Some(room_id) = room_id {
            self.room_players
                .write()
                .await
                .entry(room_id)
                .or_default()
                .insert(player_id);
        } else if self.trigger == DrainTrigger::RoomlessRegister && existing_client {
            self.begin_drain_once();
        }
        self.clients.write().await.insert(player_id, delivery);
        Ok(())
    }

    async fn register_local_client_with_initial_message_async<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        commit_gate: Option<&'a StdMutex<()>>,
        _drain: Option<watch::Receiver<bool>>,
        build_message: Box<
            dyn FnOnce(
                    Vec<PlayerId>,
                ) -> std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = anyhow::Result<Arc<ServerMessage>>>
                            + Send
                            + 'a,
                    >,
                > + Send
                + 'a,
        >,
    ) -> anyhow::Result<DeliveryOutcome> {
        // This test coordinator does not model concurrent routing. It does
        // model the drain/commit boundary needed by created-room joins.
        let mut routed: Vec<_> = self
            .room_players
            .read()
            .await
            .get(&room_id)
            .into_iter()
            .flat_map(|players| players.iter().copied())
            .collect();
        if !routed.contains(&player_id) {
            routed.push(player_id);
        }
        let message = build_message(routed).await?;
        let outcome = {
            let _commit_guard = commit_gate
                .map(|gate| gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            if !should_commit() {
                return Ok(DeliveryOutcome::Canceled);
            }
            let Some(result) = delivery
                .close
                .commit_if_open(|| delivery.sender.try_send(message, Some(room_id)))
            else {
                return Ok(DeliveryOutcome::Canceled);
            };
            match result {
                Ok(sent) if sent.enqueued => DeliveryOutcome::Delivered,
                Ok(sent) if sent.losses > 0 => DeliveryOutcome::AccountedDrop,
                Ok(_) => DeliveryOutcome::Canceled,
                Err(DeliveryTrySendError::Closed) => DeliveryOutcome::ChannelClosed,
                Err(
                    DeliveryTrySendError::Full(_, _)
                    | DeliveryTrySendError::AccountabilityUnavailable
                    | DeliveryTrySendError::InvalidMetadata,
                ) => {
                    delivery.close.request_close(CloseReason::SlowConsumer);
                    DeliveryOutcome::SlowConsumer
                }
            }
        };
        if outcome == DeliveryOutcome::Delivered {
            self.register_local_client(player_id, Some(room_id), delivery)
                .await?;
            if self
                .fail_snapshot_after_next_join
                .swap(false, Ordering::AcqRel)
            {
                let server = self
                    .server
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .upgrade()
                    .unwrap();
                server
                    .database
                    .as_any()
                    .downcast_ref::<InMemoryDatabase>()
                    .unwrap()
                    .fail_get_room_by_id_for_test(true);
            }
            if let Some(database) = self
                .panic_room_exists_after_next_join
                .lock()
                .unwrap()
                .take()
            {
                database
                    .panic_room_exists_once
                    .store(true, Ordering::Release);
            }
        }
        Ok(outcome)
    }

    async fn register_local_spectator_with_initial_message_async<'a>(
        &'a self,
        player_id: PlayerId,
        room_id: RoomId,
        _delivery: ClientDeliveryHandle,
        should_commit: &'a (dyn Fn() -> bool + Send + Sync),
        _commit_gate: Option<&'a StdMutex<()>>,
        drain: Option<watch::Receiver<bool>>,
        build_message: crate::coordination::RoomSnapshotBuilder<'a>,
    ) -> anyhow::Result<DeliveryOutcome> {
        // This drain-injection adapter models seated routes only. Exercise its
        // routed-roster fault and conditional delivery without seating observers.
        let routed = self.routed_player_ids(&room_id).await?.unwrap_or_default();
        let message = build_message(routed).await?;
        let (_drain_owner, fallback_drain) = watch::channel(false);
        let delivered = self
            .send_to_player_if(
                &player_id,
                message,
                should_commit,
                drain.unwrap_or(fallback_drain),
            )
            .await?;
        Ok(if delivered {
            DeliveryOutcome::Delivered
        } else {
            DeliveryOutcome::Canceled
        })
    }

    /// Freeze the fixture roster while a room state mutation waits on storage.
    async fn lease_room_routes(
        &self,
        room_id: &RoomId,
    ) -> anyhow::Result<crate::coordination::RoomRoutesLease> {
        if self.trigger == DrainTrigger::UnknownRouting {
            return Ok(crate::coordination::RoomRoutesLease::new(None, ()));
        }
        if self.trigger == DrainTrigger::SpectatorRoutingLookupFailure {
            self.triggered.store(true, Ordering::Release);
            anyhow::bail!("injected spectator routing lookup failure");
        }
        let routes = Arc::clone(&self.room_players).read_owned().await;
        let members = routes
            .get(room_id)
            .into_iter()
            .flat_map(|members| members.iter().copied())
            .collect();
        Ok(crate::coordination::RoomRoutesLease::new(
            Some(members),
            routes,
        ))
    }

    /// Derive one member decision while retaining the fixture roster fence.
    async fn lease_room_member_route(
        &self,
        room_id: &RoomId,
        player_id: &PlayerId,
    ) -> anyhow::Result<crate::coordination::RoomMemberRouteLease> {
        let routes = self.lease_room_routes(room_id).await?;
        let present = routes
            .player_ids
            .as_ref()
            .map(|members| members.contains(player_id));
        Ok(crate::coordination::RoomMemberRouteLease::new(
            present, routes,
        ))
    }

    /// Return unknown routing for the fallback fixture, or its current seated roster.
    async fn routed_player_ids(&self, room_id: &RoomId) -> anyhow::Result<Option<Vec<PlayerId>>> {
        if self.trigger == DrainTrigger::UnknownRouting {
            return Ok(None);
        }
        if self.trigger == DrainTrigger::SpectatorRoutingLookupFailure {
            self.triggered.store(true, Ordering::Release);
            anyhow::bail!("injected spectator routing lookup failure");
        }
        let room_players = self.room_players.read().await;
        Ok(Some(
            room_players
                .get(room_id)
                .map(|players| players.iter().copied().collect())
                .unwrap_or_default(),
        ))
    }

    async fn unroute_local_client_with_tail<'a>(
        &'a self,
        player_id: PlayerId,
        _room_id: RoomId,
        clear_assignment: Box<dyn FnOnce() -> Option<(ClientDeliveryHandle, u32, u64)> + Send + 'a>,
    ) -> anyhow::Result<Option<(u32, u64)>> {
        let fault = self.unroute_panic_once.swap(0, Ordering::AcqRel);
        assert_ne!(
            fault, 1,
            "injected unroute panic before assignment callback"
        );
        let Some((delivery, epoch, final_seq)) = clear_assignment() else {
            return Ok(None);
        };
        assert_ne!(fault, 2, "injected unroute panic after assignment callback");
        self.register_local_client(player_id, None, delivery)
            .await?;
        if self.trigger == DrainTrigger::MissingTerminalTail {
            return Ok(None);
        }
        if self.trigger == DrainTrigger::UnrouteFailure {
            anyhow::bail!("injected terminal unroute failure");
        }
        Ok(Some((epoch, final_seq)))
    }

    async fn unregister_local_client(&self, player_id: &PlayerId) -> anyhow::Result<()> {
        let pause = {
            let mut pending = self.unregister_pause.lock().unwrap();
            if pending
                .as_ref()
                .is_some_and(|pause| pause.player == *player_id)
            {
                pending.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.release.notified().await;
        }

        if self.trigger == DrainTrigger::UnregisterLocal {
            self.begin_drain_once();
        }
        self.room_players.write().await.retain(|_, players| {
            players.remove(player_id);
            !players.is_empty()
        });
        self.clients.write().await.remove(player_id);
        let should_panic = {
            let mut fault = self.panic_alias_unregister.lock().unwrap();
            fault.as_mut().is_some_and(|(alias, remaining)| {
                if *alias == *player_id && *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            })
        };
        assert!(
            !should_panic,
            "injected panic after transient route removal"
        );
        Ok(())
    }

    async fn should_process_message(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn mark_message_processed(
        &self,
        _message: &crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn handle_bus_message(
        &self,
        _message: crate::distributed::SequencedMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn handle_membership_update(
        &self,
        _update: crate::coordination::MembershipUpdate,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn register_client(
    server: &EnhancedGameServer,
    addr: SocketAddr,
) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
    let (sender, receiver) = mpsc::channel(8);
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    (player_id, receiver)
}

/// Issue #647: a legacy storage adapter can expose a room row before the
/// creator applies its configured spectator cap. The room-code lock must keep
/// a spectator from using the temporary unlimited value.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_waits_for_creation_cap_before_admission() {
    let database = Arc::new(DrainAfterCreateDatabase::with_paused_create(
        create_test_database().await,
    ));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(1),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::clone(&database) as Arc<dyn GameDatabase>,
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48301".parse().unwrap()).await;
    let (first, _first_rx) = register_client(&server, "127.0.0.1:48302".parse().unwrap()).await;
    let (second, _second_rx) = register_client(&server, "127.0.0.1:48303".parse().unwrap()).await;

    let creator_server = Arc::clone(&server);
    let creator_join = tokio::spawn(async move {
        creator_server
            .handle_join_room(
                &creator,
                "spectator-birth-cap".to_string(),
                Some("BIRTH1".to_string()),
                "creator".to_string(),
                Some(4),
                Some(false),
                None,
                None,
                None,
            )
            .await;
    });
    database.wait_for_committed_create().await;
    let room = server
        .database
        .get_room("spectator-birth-cap", "BIRTH1")
        .await
        .expect("room lookup succeeds")
        .expect("creation has committed the room row");
    assert_eq!(
        room.max_spectators, None,
        "the adapter exposes an unset cap"
    );

    let spectator_service = server.spectator_service.clone();
    let mut first_join = tokio::spawn(async move {
        spectator_service
            .join(
                &first,
                "spectator-birth-cap".to_string(),
                "BIRTH1".to_string(),
                "first".to_string(),
            )
            .await
    });
    assert!(
        timeout(Duration::from_millis(100), &mut first_join)
            .await
            .is_err(),
        "spectator admission must wait until creation applies its cap"
    );
    let spectator_service = server.spectator_service.clone();
    let mut second_join = tokio::spawn(async move {
        spectator_service
            .join(
                &second,
                "spectator-birth-cap".to_string(),
                "BIRTH1".to_string(),
                "second".to_string(),
            )
            .await
    });
    assert!(
        timeout(Duration::from_millis(100), &mut second_join)
            .await
            .is_err(),
        "both spectators must wait for the creation cap"
    );

    database.unblock_create();
    creator_join.await.expect("creator task completes");
    let response = creator_rx.recv().await.expect("creator gets a response");
    assert!(matches!(response.as_ref(), ServerMessage::RoomJoined(_)));
    let first_result = first_join.await.expect("first spectator task completes");
    let second_result = second_join.await.expect("second spectator task completes");
    let results = [first_result, second_result];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| {
                result
                    .as_ref()
                    .err()
                    .is_some_and(|error| error.code == Some(ErrorCode::TooManySpectators))
            })
            .count(),
        1
    );
    assert_eq!(
        server
            .database
            .get_room_spectators(&room.id)
            .await
            .expect("spectator roster is readable")
            .len(),
        1
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn spectator_code_lock_failures_refuse_without_membership_or_leaked_lock() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48304".parse().unwrap()).await;
    let (spectator, _spectator_rx) =
        register_client(&server, "127.0.0.1:48305".parse().unwrap()).await;
    let game = "spectator-lock";
    let code = "LOCK01";
    let lock_key = format!("room_join:{game}:{code}");

    let missing = server
        .spectator_service
        .join(
            &spectator,
            game.to_string(),
            code.to_string(),
            "guest".to_string(),
        )
        .await
        .expect_err("missing room is refused");
    assert_eq!(missing.code, Some(ErrorCode::RoomNotFound));
    assert!(
        !server
            .distributed_lock
            .is_locked(&lock_key)
            .await
            .expect("lock state is readable"),
        "a missing-room refusal must release the room-code lock"
    );

    server
        .handle_join_room(
            &creator,
            game.to_string(),
            Some(code.to_string()),
            "creator".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        creator_rx.recv().await.expect("creator response").as_ref(),
        ServerMessage::RoomJoined(_)
    ));

    let lock = server
        .distributed_lock
        .as_any()
        .downcast_ref::<InMemoryDistributedLock>()
        .expect("test server uses the in-memory lock");
    lock.fail_acquire_for_test(Some(lock_key.clone())).await;
    let unavailable = server
        .spectator_service
        .join(
            &spectator,
            game.to_string(),
            code.to_string(),
            "guest".to_string(),
        )
        .await
        .expect_err("lock failure must refuse the spectator");
    assert_eq!(unavailable.code, Some(ErrorCode::StorageError));
    assert!(!server.spectator_service.is_spectating(&spectator));
    lock.fail_acquire_for_test(None).await;

    server
        .spectator_service
        .join(
            &spectator,
            game.to_string(),
            code.to_string(),
            "guest".to_string(),
        )
        .await
        .expect("spectator can retry after the lock recovers");
}

struct JoinedPairFixture {
    server: Arc<EnhancedGameServer>,
    database: Arc<InMemoryDatabase>,
    room_id: RoomId,
    leaver: PlayerId,
    survivor: PlayerId,
    leaver_rx: mpsc::Receiver<Arc<ServerMessage>>,
    survivor_rx: mpsc::Receiver<Arc<ServerMessage>>,
    reconnect_token: String,
}

fn drain_queued_messages(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
) -> Vec<Arc<ServerMessage>> {
    let mut messages = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(message) => messages.push(message),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                return messages;
            }
        }
    }
}

async fn setup_joined_pair_with_reconnection() -> JoinedPairFixture {
    setup_joined_pair_with_reconnection_and_config(|_| {}).await
}

async fn setup_joined_pair_with_reconnection_and_config(
    mutate_config: impl FnOnce(&mut ServerConfig),
) -> JoinedPairFixture {
    setup_joined_pair_with_reconnection_config_and_coordinator(
        mutate_config,
        Arc::new(InMemoryMessageCoordinator::new()),
    )
    .await
}

/// Build the joined-room history with a caller-supplied publication fault.
async fn setup_joined_pair_with_reconnection_config_and_coordinator(
    mutate_config: impl FnOnce(&mut ServerConfig),
    coordinator: Arc<dyn MessageCoordinator>,
) -> JoinedPairFixture {
    let database = Arc::new(InMemoryDatabase::new());
    database
        .initialize()
        .await
        .expect("initialize lifecycle test database");
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let mut server_config = ServerConfig {
        enable_reconnection: true,
        ..ServerConfig::default()
    };
    mutate_config(&mut server_config);
    let server = create_test_server_with_message_coordinator_and_lock(
        server_config,
        coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48100".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48101".parse().unwrap()).await;
    server.set_client_protocol(
        &leaver,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );

    server
        .handle_join_room(
            &leaver,
            "leave-convergence".to_string(),
            Some("LVC001".to_string()),
            "leaver".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let initial_messages = drain_queued_messages(&mut leaver_rx);
    let reconnect_token = initial_messages
        .iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::RoomJoined(payload) => payload.reconnection_token.clone(),
            _ => None,
        })
        .expect("v3 join baseline carries a pre-issued reconnect token");
    let room_id = server
        .get_client_room(&leaver)
        .await
        .expect("creator has a room assignment");

    server
        .handle_join_room(
            &survivor,
            "leave-convergence".to_string(),
            Some("LVC001".to_string()),
            "survivor".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let leaver_messages = drain_queued_messages(&mut leaver_rx);
    assert!(
        leaver_messages.iter().any(|message| matches!(
            message.as_ref(),
            ServerMessage::PlayerJoined { player } if player.id == survivor
        )),
        "peer-visible membership exists before testing terminal convergence"
    );
    let survivor_messages = drain_queued_messages(&mut survivor_rx);
    assert!(
        survivor_messages
            .iter()
            .any(|message| matches!(message.as_ref(), ServerMessage::RoomJoined(_))),
        "survivor baseline commits before the leave scenario"
    );

    JoinedPairFixture {
        server,
        database,
        room_id,
        leaver,
        survivor,
        leaver_rx,
        survivor_rx,
        reconnect_token,
    }
}

fn queued_player_join_frame(correlated: bool) -> crate::protocol::ClientMessage {
    use crate::protocol::{ClientMessage, RoomOperationRequest};
    let game_name = "leave-convergence".to_string();
    let room_code = Some("LVC001".to_string());
    let player_name = "Joiner".to_string();
    if correlated {
        ClientMessage::RoomOperation {
            operation_id: uuid::Uuid::from_u128(0x401),
            operation: Box::new(RoomOperationRequest::JoinRoom {
                game_name,
                room_code,
                player_name,
                max_players: None,
                supports_authority: None,
                relay_transport: None,
                password: None,
                join_only: Some(true),
            }),
        }
    } else {
        ClientMessage::JoinRoom {
            game_name,
            room_code,
            player_name,
            max_players: None,
            supports_authority: None,
            relay_transport: None,
            password: None,
            join_only: Some(true),
        }
    }
}

fn queued_spectator_join_frame(correlated: bool) -> crate::protocol::ClientMessage {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    let game_name = "leave-convergence".to_string();
    let room_code = "LVC001".to_string();
    let spectator_name = "Observer".to_string();
    if correlated {
        ClientMessage::RoomOperation {
            operation_id: uuid::Uuid::from_u128(0x402),
            operation: Box::new(RoomOperationRequest::JoinAsSpectator {
                game_name,
                room_code,
                spectator_name,
                password: None,
            }),
        }
    } else {
        ClientMessage::JoinAsSpectator {
            game_name,
            room_code,
            spectator_name,
            password: None,
        }
    }
}

/// #826: a queued spectator join must release the socket and the room code.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_queued_spectator_join() {
    for correlated in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let server = &fixture.server;
        let (joiner, mut joiner_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        server.set_client_protocol(&joiner, server.client_protocol(&fixture.leaver));
        server.set_client_room_operation_ids(&joiner, correlated);
        let lifecycle = server.client_lifecycle(&joiner).unwrap();
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&fixture.room_id)
            .await;
        let attempts = gate.mutation_attempt_count_for_test();
        let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
            &joiner,
            queued_spectator_join_frame(correlated),
            lifecycle,
        ));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        tokio::select! {
            biased;
            () = &mut dispatch => panic!("join returned before admission: {:?}", joiner_rx.try_recv()),
            result = timeout(Duration::from_secs(1), gate.wait_for_mutation_attempt_after_for_test(attempts)) => {
                result.expect("join must queue for room mutation");
            }
        }
        assert!(server
            .connection_manager
            .request_close_for(&joiner, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), dispatch)
            .await
            .expect("close must cancel the join while the room gate is held");
        assert!(
            !server
                .distributed_lock
                .is_locked("room_join:leave-convergence:LVC001")
                .await
                .unwrap(),
            "cancellation must release the room-code lease"
        );
        assert_no_queued_message(&mut joiner_rx, "canceled join sends no reply");
        timeout(Duration::from_millis(10), server.unregister_client(&joiner))
            .await
            .expect("unseated socket teardown must finish while the room gate is held");
        drop(gate);
        assert_no_queued_message(
            &mut fixture.survivor_rx,
            "canceled join sends no room event",
        );
        assert!(fixture
            .database
            .get_room_spectators(&fixture.room_id)
            .await
            .unwrap()
            .is_empty());
        assert!(!server.spectator_service.is_spectating(&joiner));
        assert!(
            !server
                .reconnection_manager()
                .unwrap()
                .has_pending_reconnection(&joiner)
                .await
        );

        let (replacement, mut replacement_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        server.set_client_protocol(&replacement, server.client_protocol(&fixture.leaver));
        server.set_client_room_operation_ids(&replacement, correlated);
        timeout(
            Duration::from_secs(1),
            server.handle_client_message(&replacement, queued_spectator_join_frame(correlated)),
        )
        .await
        .expect("the new socket can join the room");
        assert_next_message_matches(&mut replacement_rx, "fresh spectator baseline", |message| {
            let joined = match message {
                ServerMessage::SpectatorJoined(joined) if !correlated => joined,
                ServerMessage::RoomOperationResult {
                    operation_id,
                    result,
                } if correlated && *operation_id == uuid::Uuid::from_u128(0x402) => {
                    let crate::protocol::RoomOperationResult::SpectatorJoined(joined) =
                        result.as_ref()
                    else {
                        return false;
                    };
                    joined
                }
                _ => return false,
            };
            joined.room_id == fixture.room_id
                && joined.spectator_id == replacement
                && joined.current_spectators.len() == 1
                && joined.current_spectators[0].id == replacement
        });
        assert_next_message_matches(
            &mut fixture.survivor_rx,
            "one new spectator",
            |message| matches!(message, ServerMessage::NewSpectatorJoined { spectator, .. } if spectator.id == replacement),
        );
        assert_no_queued_message(&mut fixture.survivor_rx, "no duplicate roster event");
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_spectator_join_waiting_for_join_budget() {
    let fixture = setup_joined_pair_with_reconnection_and_config(|config| {
        config.rate_limit_config.max_join_attempts = 1;
    })
    .await;
    let server = &fixture.server;
    let (joiner, mut messages) = register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
    let lifecycle = server.client_lifecycle(&joiner).unwrap();
    let entries = server.rate_limiter.hold_player_entries_for_test().await;
    let attempts = lifecycle.lock_attempt_count_for_test();
    let mut dispatch =
        Box::pin(server.handle_client_message(&joiner, queued_spectator_join_frame(false)));
    tokio::select! {
        biased;
        () = &mut dispatch => panic!("join returned before checking its budget"),
        result = timeout(Duration::from_secs(1), lifecycle.wait_for_lock_attempt_after_for_test(attempts)) => {
            result.expect("the owned join attempts to take the lifecycle");
        }
    }
    let mut teardown = Box::pin(lifecycle.lock());
    assert!(futures_util::poll!(&mut teardown).is_pending());
    assert!(server
        .connection_manager
        .request_close_for(&joiner, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close releases the join while the limiter is held");
    assert!(futures_util::poll!(&mut teardown).is_ready());
    drop(entries);
    assert!(server
        .rate_limiter
        .check_join_attempt(&joiner)
        .await
        .is_ok());
    assert!(server
        .rate_limiter
        .check_join_attempt(&joiner)
        .await
        .is_err());
    assert_no_queued_message(&mut messages, "no refusal after close wins");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_rolls_back_admitted_spectator_join_without_a_baseline() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let server = &fixture.server;
    let (sender, mut messages) = mpsc::channel(1);
    let (close, _) = ConnectionCloseSignal::channel();
    sender.try_send(Arc::new(ServerMessage::Pong)).unwrap();
    let joiner = server
        .connection_manager
        .register_client(
            sender,
            close.clone(),
            "127.0.0.1:48102".parse().unwrap(),
            server.instance_id,
        )
        .await
        .unwrap();
    let mut dispatch =
        Box::pin(server.handle_client_message(&joiner, queued_spectator_join_frame(false)));
    let wait_for_stored_row = async {
        while fixture
            .database
            .get_room_spectators(&fixture.room_id)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        biased;
        () = &mut dispatch => panic!("join returned before baseline delivery"),
        result = timeout(Duration::from_secs(1), wait_for_stored_row) => {
            result.expect("the admitted join stores a row before baseline delivery");
        }
    }
    assert_eq!(
        fixture
            .database
            .get_room_spectators(&fixture.room_id)
            .await
            .unwrap()[0]
            .id,
        joiner,
        "the admitted join owns a stored row before baseline delivery"
    );
    close.request_close(CloseReason::ActivityTimeout);
    assert_next_message_matches(&mut messages, "original queue entry", |message| {
        matches!(message, ServerMessage::Pong)
    });
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("the owned join finishes its rollback");
    assert!(fixture
        .database
        .get_room_spectators(&fixture.room_id)
        .await
        .unwrap()
        .is_empty());
    assert!(!server.spectator_service.is_spectating(&joiner));
    assert_no_queued_message(&mut messages, "no baseline after close");
    assert_no_queued_message(&mut fixture.survivor_rx, "no event after rollback");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_during_room_gate_handoff_cancels_queued_spectator_join() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    let server = &fixture.server;
    let (joiner, mut joiner_rx) = register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
    let close = server.connection_manager.close_signal_for(&joiner).unwrap();
    *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
    let records = fixture.database.session_records().unwrap();
    server
        .handle_client_message(&joiner, queued_spectator_join_frame(false))
        .await;
    assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
    assert_eq!(
        records.snapshot().active[0].spectators_joined,
        0,
        "close at the gate handoff must prevent even a later-rolled-back roster write"
    );
    assert_no_queued_message(&mut joiner_rx, "no baseline after close wins");
    assert_no_queued_message(&mut fixture.survivor_rx, "no event after close wins");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_queued_player_join() {
    for correlated in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let server = &fixture.server;
        let (joiner, mut joiner_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        server.set_client_protocol(&joiner, server.client_protocol(&fixture.leaver));
        server.set_client_room_operation_ids(&joiner, correlated);
        let lifecycle = server.client_lifecycle(&joiner).unwrap();
        let gate = server
            .message_coordinator
            .lock_room_event_mutation(&fixture.room_id)
            .await;
        let attempts = gate.mutation_attempt_count_for_test();
        let mut dispatch = Box::pin(server.handle_client_message_from_lifecycle(
            &joiner,
            queued_player_join_frame(correlated),
            lifecycle,
        ));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        tokio::select! {
            biased;
            () = &mut dispatch => panic!("join returned before admission: {:?}", joiner_rx.try_recv()),
            result = timeout(Duration::from_secs(1), gate.wait_for_mutation_attempt_after_for_test(attempts)) => {
                result.expect("join must queue for room mutation");
            }
        }
        assert!(server
            .connection_manager
            .request_close_for(&joiner, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), dispatch)
            .await
            .expect("close must cancel the join while the room gate is held");
        assert!(
            !server
                .distributed_lock
                .is_locked("room_join:leave-convergence:LVC001")
                .await
                .unwrap(),
            "cancellation must release the room-code lease"
        );
        assert_no_queued_message(&mut joiner_rx, "canceled join sends no reply");
        timeout(Duration::from_millis(10), server.unregister_client(&joiner))
            .await
            .expect("unseated socket teardown must finish while the room gate is held");
        drop(gate);
        assert_no_queued_message(
            &mut fixture.survivor_rx,
            "canceled join sends no room event",
        );
        assert!(!fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .unwrap()
            .iter()
            .any(|player| player.id == joiner));
        assert!(
            !server
                .reconnection_manager()
                .unwrap()
                .has_pending_reconnection(&joiner)
                .await
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_during_room_gate_handoff_cancels_queued_player_join() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    let server = &fixture.server;
    let (joiner, mut joiner_rx) = register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
    let close = server.connection_manager.close_signal_for(&joiner).unwrap();
    *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
    let joined_before = server.metrics.players_joined.load(Ordering::Relaxed);
    server
        .handle_client_message(&joiner, queued_player_join_frame(false))
        .await;
    assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
    assert_eq!(
        server.metrics.players_joined.load(Ordering::Relaxed),
        joined_before,
        "close at the gate handoff must prevent even a later-rolled-back seat"
    );
    assert_no_queued_message(&mut joiner_rx, "no baseline after close wins");
    assert_no_queued_message(&mut fixture.survivor_rx, "no event after close wins");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_join_waiting_for_room_code() {
    assert_close_cancels_join_waiting_for_room_code(queued_player_join_frame(false)).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_spectator_join_waiting_for_room_code() {
    assert_close_cancels_join_waiting_for_room_code(queued_spectator_join_frame(false)).await;
}

async fn assert_close_cancels_join_waiting_for_room_code(message: crate::protocol::ClientMessage) {
    let key = "room_join:leave-convergence:LVC001";
    let lock = Arc::new(LockAttemptProbe::new(key));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        create_test_database().await,
    )
    .await;
    let held = lock.acquire(key, Duration::from_secs(10)).await.unwrap();
    let (joiner, mut messages) = register_client(&server, "127.0.0.1:48102".parse().unwrap()).await;
    let mut dispatch = Box::pin(server.handle_client_message(&joiner, message));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    tokio::select! {
        biased;
        () = &mut dispatch => panic!("join returned before the code lease wait: {:?}", messages.try_recv()),
        () = lock.wait_for_attempts(2) => {}
    }
    assert!(server
        .connection_manager
        .request_close_for(&joiner, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close cancels a queued code lease acquisition");
    assert_no_queued_message(
        &mut messages,
        "no refusal after the pending acquisition is canceled",
    );
    assert!(
        lock.release(&held).await.unwrap(),
        "the original owner still owns the lease"
    );
    assert!(!lock.is_locked(key).await.unwrap());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn admitted_player_join_finishes_publication_or_rollback() {
    use crate::protocol::RoomOperationResult;

    for closing in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let server = &fixture.server;
        let (joiner, mut joiner_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        server.set_client_protocol(&joiner, server.client_protocol(&fixture.leaver));
        server.set_client_room_operation_ids(&joiner, true);
        fixture.database.pause_next_add_player_for_test();
        let mut dispatch =
            Box::pin(server.handle_client_message(&joiner, queued_player_join_frame(true)));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        tokio::select! {
            biased;
            () = &mut dispatch => panic!("join returned before the seat write: {:?}", joiner_rx.try_recv()),
            result = timeout(Duration::from_secs(1), fixture.database.wait_for_paused_add_player_for_test()) => {
                result.expect("admitted join must reach the seat write");
            }
        }
        if closing {
            assert!(server
                .connection_manager
                .request_close_for(&joiner, CloseReason::ActivityTimeout));
            assert!(
                futures_util::poll!(&mut dispatch).is_pending(),
                "admitted join retains the transaction"
            );
        }
        fixture.database.release_paused_add_player_for_test();
        timeout(Duration::from_secs(1), dispatch)
            .await
            .expect("owned join must finish");
        let seated = fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .unwrap();
        if closing {
            assert!(!seated.iter().any(|player| player.id == joiner));
            assert_eq!(server.get_client_room(&joiner).await, None);
            // This in-process receiver stays alive after the close request, so it
            // sees the existing terminal refusal when the baseline cannot commit.
            assert_next_message_matches(&mut joiner_rx, "correlated rollback refusal", |frame| {
                matches!(frame, ServerMessage::RoomOperationResult { operation_id, result }
                if *operation_id == uuid::Uuid::from_u128(0x401)
                    && matches!(result.as_ref(), RoomOperationResult::OperationFailed {
                        error_code: Some(ErrorCode::StorageError), ..
                    }))
            });
            assert_no_queued_message(&mut joiner_rx, "no baseline after rollback");
            assert_no_queued_message(
                &mut fixture.survivor_rx,
                "rollback must publish no opening event",
            );
            server.unregister_client(&joiner).await;
            assert!(
                !server
                    .reconnection_manager()
                    .unwrap()
                    .has_pending_reconnection(&joiner)
                    .await
            );
        } else {
            assert!(seated.iter().any(|player| player.id == joiner));
            assert_next_message_matches(&mut joiner_rx, "correlated join baseline", |frame| {
                matches!(frame, ServerMessage::RoomOperationResult { operation_id, result }
                    if *operation_id == uuid::Uuid::from_u128(0x401)
                        && matches!(result.as_ref(), RoomOperationResult::RoomJoined(joined)
                            if joined.room_id == fixture.room_id && joined.player_id == joiner))
            });
            assert_next_message_matches(
                &mut fixture.survivor_rx,
                "peer join event",
                |frame| matches!(frame, ServerMessage::PlayerJoined { player } if player.id == joiner),
            );
            assert_no_queued_message(&mut fixture.survivor_rx, "one opening event");
        }
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_finishes_while_player_join_room_gate_is_held() {
    assert_real_socket_teardown_finishes_while_join_room_gate_is_held(queued_player_join_frame(
        false,
    ))
    .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_finishes_while_spectator_join_room_gate_is_held() {
    assert_real_socket_teardown_finishes_while_join_room_gate_is_held(queued_spectator_join_frame(
        false,
    ))
    .await;
}

/// #826: close must release a queued restore so a replacement socket can claim it.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_close_releases_reconnect_while_room_gate_is_held() {
    for operation_id in [None, Some(uuid::Uuid::from_u128(0x403))] {
        assert_real_socket_close_releases_reconnect(operation_id).await;
    }
}

async fn assert_real_socket_close_releases_reconnect(
    operation_id: Option<crate::protocol::RoomOperationId>,
) {
    use crate::protocol::{
        ClientMessage, RoomOperationRequest, RoomOperationResult, ROOM_OPERATION_IDS_CAPABILITY,
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let server = &fixture.server;
    server.unregister_client(&fixture.leaver).await;
    drain_queued_messages(&mut fixture.survivor_rx);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let app = crate::websocket::create_router("*").with_state(Arc::clone(server));
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let bound = Duration::from_secs(5);
    let connect = || async {
        let (mut socket, _) = timeout(bound, connect_async(&url)).await.unwrap().unwrap();
        if operation_id.is_some() {
            let authenticate = ClientMessage::Authenticate {
                app_id: "reconnect-test".to_string(),
                connect_token: None,
                sdk_version: None,
                platform: None,
                game_data_format: None,
                protocol_version: Some(3),
                supported_transports: None,
                supported_topologies: None,
                requested_capabilities: Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]),
                game_data_codecs: None,
            };
            socket
                .send(Message::text(serde_json::to_string(&authenticate).unwrap()))
                .await
                .unwrap();
            let authenticated = timeout(bound, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let protocol_info = timeout(bound, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(
                serde_json::from_str::<ServerMessage>(authenticated.to_text().unwrap()).unwrap(),
                ServerMessage::Authenticated { .. }
            ));
            assert!(matches!(
                serde_json::from_str::<ServerMessage>(protocol_info.to_text().unwrap()).unwrap(),
                ServerMessage::ProtocolInfo(info)
                    if info.capabilities.iter().any(|capability| capability == ROOM_OPERATION_IDS_CAPABILITY)
            ));
        }
        socket
    };
    let mut socket = connect().await;
    let gate = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room_id)
        .await;
    let attempts = gate.mutation_attempt_count_for_test();
    let frame = serde_json::to_string(&if let Some(operation_id) = operation_id {
        ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::Reconnect {
                player_id: fixture.leaver,
                room_id: fixture.room_id,
                auth_token: fixture.reconnect_token.clone(),
            }),
        }
    } else {
        ClientMessage::Reconnect {
            player_id: fixture.leaver,
            room_id: fixture.room_id,
            auth_token: fixture.reconnect_token.clone(),
        }
    })
    .unwrap();
    socket.send(Message::text(frame.clone())).await.unwrap();
    timeout(
        bound,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("first socket must claim the record and queue for room mutation");
    let claimant = server
        .connection_manager
        .client_ids()
        .into_iter()
        .find(|id| *id != fixture.survivor)
        .expect("first socket has a transient player ID");
    assert!(server
        .connection_manager
        .request_close_for(&claimant, CloseReason::ActivityTimeout));
    let close = timeout(bound, socket.next()).await;
    assert!(
        matches!(close, Ok(Some(Ok(Message::Close(Some(frame))))) if u16::from(frame.code) == 4003),
        "queued reconnect socket receives its close code"
    );
    drop(socket);
    assert_eq!(
        server.wait_for_shutdown_connections(bound).await,
        0,
        "the first socket must tear down before the room gate opens"
    );
    assert!(!server.connection_manager.has_client(&claimant));
    assert!(!server.connection_manager.has_client(&fixture.leaver));
    assert_no_queued_message(&mut fixture.survivor_rx, "no canceled reconnect event");

    let attempts = gate.mutation_attempt_count_for_test();
    let mut retry = connect().await;
    retry.send(Message::text(frame)).await.unwrap();
    timeout(
        bound,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("fresh socket must claim the same token before the room gate opens");
    drop(gate);

    let received = timeout(bound, retry.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let reply: ServerMessage = serde_json::from_str(received.to_text().unwrap()).unwrap();
    let baseline = match (operation_id, reply) {
        (None, ServerMessage::Reconnected(payload)) => payload,
        (
            Some(expected),
            ServerMessage::RoomOperationResult {
                operation_id,
                result,
            },
        ) => {
            assert_eq!(operation_id, expected);
            match *result {
                RoomOperationResult::Reconnected(payload) => payload,
                other => panic!("expected correlated reconnect baseline, got {other:?}"),
            }
        }
        (_, other) => panic!("expected reconnect baseline, got {other:?}"),
    };
    assert_eq!(baseline.player_id, fixture.leaver);
    assert_eq!(baseline.room_id, fixture.room_id);
    let peer_event = timeout(bound, fixture.survivor_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(peer_event.as_ref(), ServerMessage::PlayerReconnected { player_id, .. }
        if *player_id == fixture.leaver)
    );
    let authority = timeout(bound, fixture.survivor_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(authority.as_ref(), ServerMessage::AuthorityChanged {
        authority_player: Some(player),
        you_are_authority: false,
    } if *player == fixture.leaver)
    );
    assert_no_queued_message(&mut fixture.survivor_rx, "exactly one reconnect event");
    drop(retry);
    shutdown.send(()).unwrap();
    assert_eq!(server.wait_for_shutdown_connections(bound).await, 0);
    timeout(bound, serve).await.unwrap().unwrap();
}

/// #826: close at room admission must prevent a write. Close after admission
/// lets the owned restore roll back an in-flight write before releasing the claim.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_room_admission_orders_close_against_storage() {
    for close_at_handoff in [true, false] {
        let coordinator = Arc::new(DrainTriggerCoordinator::new(
            DrainTrigger::PauseAuthorityTransferAnnouncement,
        ));
        let mut fixture =
            setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
                .await;
        let server = &fixture.server;
        server.unregister_client(&fixture.leaver).await;
        drain_queued_messages(&mut fixture.survivor_rx);
        let (claimant, mut claimant_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        let effective = Arc::new(tokio::sync::RwLock::new(claimant));
        let lifecycle = server.client_lifecycle(&claimant).unwrap();
        let close = server
            .connection_manager
            .close_signal_for(&claimant)
            .unwrap();
        fixture.database.pause_next_add_player_for_test();
        if close_at_handoff {
            *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
        }

        let operation_id = uuid::Uuid::from_u128(0x403);
        let mut dispatch = Box::pin(
            server.handle_reconnect_with_identity_operation_from_lifecycle(
                &claimant,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
                Some(Arc::clone(&effective)),
                Some(operation_id),
                lifecycle,
            ),
        );
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        let bound = Duration::from_secs(1);
        if close_at_handoff {
            assert!(!timeout(bound, dispatch)
                .await
                .expect("close at room handoff must skip the paused storage write"));
        } else {
            timeout(
                bound,
                fixture.database.wait_for_paused_add_player_for_test(),
            )
            .await
            .expect("live admission starts the storage write");
            assert!(close.request_close(CloseReason::ActivityTimeout));
            assert!(futures_util::poll!(&mut dispatch).is_pending());
            fixture.database.release_paused_add_player_for_test();
            assert!(!timeout(bound, dispatch)
                .await
                .expect("admitted write rolls back"));
        }
        assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
        assert_eq!(*effective.read().await, claimant);
        assert!(!fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .unwrap()
            .iter()
            .any(|player| player.id == fixture.leaver));
        assert!(!drain_queued_messages(&mut claimant_rx)
            .iter()
            .any(|message| {
                matches!(message.as_ref(), ServerMessage::RoomOperationResult { result, .. }
                if matches!(result.as_ref(), crate::protocol::RoomOperationResult::Reconnected(_)))
            }));
        assert_no_queued_message(
            &mut fixture.survivor_rx,
            "no opening after canceled restore",
        );
        let manager = server.reconnection_manager().unwrap();
        let retry = manager
            .claim_reconnection(
                &PlayerId::new_v4(),
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
            .expect("attempt must release its original claim");
        assert!(manager.release_reconnection_claim(&retry).await);
    }
}

/// #826: close cancels the pre-claim waits even if their owners are still live.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_close_cancels_preclaim_waits() {
    for hold_lifecycle in [true, false] {
        let fixture = setup_joined_pair_with_reconnection_and_config(|config| {
            config.reconnection_window = Duration::from_secs(1);
        })
        .await;
        let server = &fixture.server;
        server.unregister_client(&fixture.leaver).await;
        let (claimant, mut claimant_rx) =
            register_client(server, "127.0.0.1:48102".parse().unwrap()).await;
        let lifecycle = server.client_lifecycle(&claimant).unwrap();
        let manager = server.reconnection_manager().unwrap();
        let mut cleanup = Box::pin(manager.cleanup_expired_membership(
            &fixture.leaver,
            &fixture.room_id,
            std::future::pending(),
        ));
        let lifecycle_guard = if hold_lifecycle {
            Some(lifecycle.lock().await)
        } else {
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(
                futures_util::poll!(&mut cleanup).is_pending(),
                "expiry pins the record"
            );
            None
        };
        let attempts = lifecycle.lock_attempt_count_for_test();
        let mut dispatch = Box::pin(
            server.handle_reconnect_with_identity_operation_from_lifecycle(
                &claimant,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
                Some(Arc::new(tokio::sync::RwLock::new(claimant))),
                None,
                Arc::clone(&lifecycle),
            ),
        );
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        let bound = Duration::from_millis(100);
        timeout(
            bound,
            lifecycle.wait_for_lock_attempt_after_for_test(attempts),
        )
        .await
        .expect("reconnect has reached its first gate");
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        assert!(server
            .connection_manager
            .request_close_for(&claimant, CloseReason::ActivityTimeout));
        assert!(!timeout(bound, dispatch)
            .await
            .expect("close must cancel the pre-claim wait"));
        assert_no_queued_message(&mut claimant_rx, "no reply from the canceled attempt");
        drop(lifecycle_guard);
        drop(cleanup);
    }
}

async fn assert_real_socket_teardown_finishes_while_join_room_gate_is_held(
    message: crate::protocol::ClientMessage,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let server = &fixture.server;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app =
        crate::websocket::create_router("http://localhost:3000").with_state(Arc::clone(server));
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let bound = Duration::from_secs(5);
    let (mut socket, _) = timeout(bound, connect_async(format!("ws://{addr}/ws")))
        .await
        .unwrap()
        .unwrap();
    let gate = server
        .message_coordinator
        .lock_room_event_mutation(&fixture.room_id)
        .await;
    let attempts = gate.mutation_attempt_count_for_test();
    socket
        .send(Message::text(serde_json::to_string(&message).unwrap()))
        .await
        .unwrap();
    timeout(
        bound,
        gate.wait_for_mutation_attempt_after_for_test(attempts),
    )
    .await
    .expect("WebSocket join must queue for room mutation");
    let joiner = server
        .connection_manager
        .client_ids()
        .into_iter()
        .find(|id| *id != fixture.leaver && *id != fixture.survivor)
        .expect("joiner registered before dispatch");
    assert!(server
        .connection_manager
        .request_close_for(&joiner, CloseReason::ActivityTimeout));
    let close = timeout(bound, socket.next()).await;
    // Release the client's transport after the close so a close-handshake
    // timeout cannot hide whether the owned handler is still stuck in a join.
    drop(socket);
    let remaining = server.wait_for_shutdown_connections(bound).await;
    drop(gate);
    shutdown.send(()).unwrap();
    assert_eq!(server.wait_for_shutdown_connections(bound).await, 0);
    timeout(bound, serve).await.unwrap().unwrap();
    assert!(
        matches!(close, Ok(Some(Ok(Message::Close(Some(frame))))) if u16::from(frame.code) == 4003)
    );
    assert_eq!(
        remaining, 0,
        "teardown must finish before the room gate opens"
    );
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "peers must see no ghost admission",
    );
    assert!(fixture
        .database
        .get_room_spectators(&fixture.room_id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .unwrap()
            .len(),
        2
    );
}

/// #826: close before room admission must leave the seat available to reconnect.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_queued_player_leave() {
    for correlated in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let (message, _) = queued_player_leave_frame(&fixture, correlated);
        let lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let gate = fixture
            .server
            .message_coordinator
            .lock_room_event_mutation(&fixture.room_id)
            .await;
        let attempts = gate.mutation_attempt_count_for_test();
        let mut dispatch = Box::pin(fixture.server.handle_client_message_from_lifecycle(
            &fixture.leaver,
            message,
            Arc::clone(&lifecycle),
        ));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(
            Duration::from_secs(1),
            gate.wait_for_mutation_attempt_after_for_test(attempts),
        )
        .await
        .expect("leave must queue for room mutation");

        assert!(fixture
            .server
            .connection_manager
            .request_close_for(&fixture.leaver, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), dispatch)
            .await
            .expect("close must cancel leave while the room gate is held");
        drop(
            timeout(Duration::from_millis(10), lifecycle.lock())
                .await
                .expect("close must release the source lifecycle for teardown"),
        );
        assert_queued_leave_preserves_seat(&mut fixture).await;
        drop(gate);
        restore_joined_pair_authority(&mut fixture).await;
        assert_eq!(
            fixture.server.get_client_room(&fixture.leaver).await,
            Some(fixture.room_id)
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_correlated_leave_waiting_at_router() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let (message, _) = queued_player_leave_frame(&fixture, true);
    let lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
    let mut dispatch = Box::pin(fixture.server.handle_client_message_from_lifecycle(
        &fixture.leaver,
        message,
        Arc::clone(&lifecycle),
    ));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("leave must finish refreshing activity before the lifecycle is held");
    let gate = lifecycle.lock().await;
    let attempts = lifecycle.lock_attempt_count_for_test();
    pause.release.notify_one();
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(attempts),
    )
    .await
    .expect("correlated leave must queue for the router's lifecycle check");

    assert!(fixture
        .server
        .connection_manager
        .request_close_for(&fixture.leaver, CloseReason::ActivityTimeout));
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close must release the router while the lifecycle gate is held");
    assert_queued_leave_preserves_seat(&mut fixture).await;
    drop(gate);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_during_room_gate_handoff_cancels_queued_player_leave() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    let (message, _) = queued_player_leave_frame(&fixture, true);
    let close = fixture
        .server
        .connection_manager
        .close_signal_for(&fixture.leaver)
        .unwrap();
    *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
    fixture
        .server
        .handle_client_message(&fixture.leaver, message)
        .await;
    assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
    assert_queued_leave_preserves_seat(&mut fixture).await;
    restore_joined_pair_authority(&mut fixture).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn queued_player_leave_preserves_admitted_departure_after_close() {
    for close_after_removal in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let (message, operation_id) = queued_player_leave_frame(&fixture, true);
        let stamp = fixture
            .server
            .connection_manager
            .current_relay_stamp_in_room(&fixture.leaver, &fixture.room_id)
            .unwrap();
        fixture.database.pause_next_removed_player_for_test();
        let mut dispatch = Box::pin(
            fixture
                .server
                .handle_client_message(&fixture.leaver, message),
        );
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(
            Duration::from_secs(1),
            fixture.database.wait_for_removed_player_for_test(),
        )
        .await
        .expect("leave reaches durable removal");
        assert_no_queued_message(&mut fixture.survivor_rx, "removal has not published yet");
        if close_after_removal {
            assert!(fixture
                .server
                .connection_manager
                .request_close_for(&fixture.leaver, CloseReason::ActivityTimeout));
        }
        fixture.database.release_removed_player_for_test();
        timeout(Duration::from_secs(1), dispatch)
            .await
            .expect("admitted leave must finish publication");
        assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
        assert_next_message_matches(
            &mut fixture.survivor_rx,
            "terminal player departure",
            |frame| {
                matches!(frame, ServerMessage::PlayerLeft { player_id, epoch: Some(epoch), final_seq: Some(seq) }
                if *player_id == fixture.leaver && *epoch == stamp.epoch && *seq == stamp.seq)
            },
        );
        if !close_after_removal {
            assert_next_message_matches(&mut fixture.leaver_rx, "correlated RoomLeft", |frame| {
                matches!(frame, ServerMessage::RoomOperationResult { operation_id: id, result }
                    if Some(*id) == operation_id && matches!(result.as_ref(), crate::protocol::RoomOperationResult::RoomLeft))
            });
        }
        assert!(!drain_queued_messages(&mut fixture.survivor_rx)
            .iter()
            .any(|frame| matches!(frame.as_ref(), ServerMessage::PlayerLeft { .. })));
        fixture.server.unregister_client(&fixture.leaver).await;
        assert_no_queued_message(
            &mut fixture.survivor_rx,
            "teardown must not publish a second leave",
        );
        assert!(
            !fixture
                .server
                .reconnection_manager()
                .unwrap()
                .has_pending_reconnection(&fixture.leaver)
                .await
        );
    }
}

fn queued_player_leave_frame(
    fixture: &JoinedPairFixture,
    correlated: bool,
) -> (
    crate::protocol::ClientMessage,
    Option<crate::protocol::RoomOperationId>,
) {
    use crate::protocol::{ClientMessage, RoomOperationRequest};
    if correlated {
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let operation_id = uuid::Uuid::from_u128(0x399);
        (
            ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::LeaveRoom),
            },
            Some(operation_id),
        )
    } else {
        (ClientMessage::LeaveRoom, None)
    }
}

async fn assert_queued_leave_preserves_seat(fixture: &mut JoinedPairFixture) {
    assert_eq!(
        fixture.server.get_client_room(&fixture.leaver).await,
        Some(fixture.room_id)
    );
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(room.players.contains_key(&fixture.leaver));
    assert_eq!(room.authority_player, Some(fixture.leaver));
    assert_no_queued_message(&mut fixture.leaver_rx, "a canceled leave sends no reply");
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "a canceled leave sends no departure",
    );
}

async fn restore_joined_pair_authority(
    fixture: &mut JoinedPairFixture,
) -> mpsc::Receiver<Arc<ServerMessage>> {
    fixture.server.unregister_client(&fixture.leaver).await;
    let (replacement, mut replacement_rx) =
        register_client(&fixture.server, "127.0.0.1:48108".parse().unwrap()).await;
    fixture.server.set_client_protocol(
        &replacement,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    assert!(
        fixture
            .server
            .handle_reconnect(
                &replacement,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
        matches!(message, ServerMessage::Reconnected(_))
    });
    drain_queued_messages(&mut replacement_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    replacement_rx
}

/// Old-relay admission (issue #686): the sender-budget and room-budget
/// waits suspend a relay between its source check and its lifecycle-guarded
/// stamp. The source gate must hold across both waits — the reconnect rekey
/// waits for the gate, so the in-flight frame either relays wholly as the
/// incumbent or never charges — and the old frame is charged exactly once,
/// so the replacement's follow-up relay within the same window is never
/// refused.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_relay_budget_admission_serializes_restored_player_reconnect() {
    use super::game_data_tests::{arm_relay_admission_pause, RelayAdmissionStage};
    use crate::protocol::ClientMessage;

    for lane in [
        "text",
        "binary",
        "library-text",
        "library-binary",
        "library-router-text",
    ] {
        for stage in [
            RelayAdmissionStage::BeforeSenderBudget,
            RelayAdmissionStage::BeforeRoomBudget,
        ] {
            let mut fixture = setup_joined_pair_with_reconnection_and_config(|config| {
                config.rate_limit_config.max_relay_bytes = 1000;
            })
            .await;
            let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
            let incumbent_epoch = fixture
                .server
                .connection_manager
                .current_relay_stamp_in_room(&fixture.leaver, &fixture.room_id)
                .expect("incumbent relay stamp")
                .epoch;
            let pause = arm_relay_admission_pause(fixture.leaver, stage);
            let old_frame = {
                let server = Arc::clone(&fixture.server);
                let player_id = fixture.leaver;
                let lifecycle = Arc::clone(&old_lifecycle);
                tokio::spawn(async move {
                    if lane == "library-text" {
                        server
                            .handle_game_data(
                                &player_id,
                                serde_json::Value::String("x".repeat(900)),
                                None,
                                None,
                            )
                            .await;
                    } else if lane == "library-binary" {
                        server
                            .handle_game_data_binary(
                                &player_id,
                                GameDataEncoding::MessagePack,
                                bytes::Bytes::from(vec![0u8; 900]),
                            )
                            .await;
                    } else if lane == "library-router-text" {
                        server
                            .handle_client_message(
                                &player_id,
                                ClientMessage::GameData {
                                    data: serde_json::Value::String("x".repeat(900)),
                                    class: None,
                                    key: None,
                                },
                            )
                            .await;
                    } else if lane.ends_with("text") {
                        server
                            .handle_client_message_from_lifecycle(
                                &player_id,
                                ClientMessage::GameData {
                                    data: serde_json::Value::String("x".repeat(900)),
                                    class: None,
                                    key: None,
                                },
                                lifecycle,
                            )
                            .await;
                    } else {
                        server
                            .handle_game_data_binary_from_lifecycle(
                                &player_id,
                                GameDataEncoding::MessagePack,
                                bytes::Bytes::from(vec![0u8; 900]),
                                lifecycle,
                            )
                            .await;
                    }
                })
            };
            timeout(Duration::from_secs(1), pause.reached.notified())
                .await
                .expect("old relay reaches the budget wait");

            // The reconnect must not rekey while the old relay is paused
            // mid-admission: the source gate holds it back.
            let mut restore = {
                let server = Arc::clone(&fixture.server);
                let room_id = fixture.room_id;
                let token = fixture.reconnect_token.clone();
                let leaver = fixture.leaver;
                tokio::spawn(async move {
                    // Teardown first, mirroring the fixture restore: the
                    // unregister serializes behind the relay's gate too.
                    server.unregister_client(&leaver).await;
                    let (replacement, mut replacement_rx) =
                        register_client(&server, "127.0.0.1:48108".parse().unwrap()).await;
                    server.set_client_protocol(
                        &replacement,
                        NegotiatedProtocol {
                            version: 3,
                            transports: vec![crate::protocol::Transport::Relay],
                            topologies: vec![crate::protocol::Topology::Relay],
                        },
                    );
                    assert!(
                        server
                            .handle_reconnect(&replacement, &leaver, &room_id, &token)
                            .await,
                        "replacement reconnects"
                    );
                    assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |m| {
                        matches!(m, ServerMessage::Reconnected(_))
                    });
                    drain_queued_messages(&mut replacement_rx);
                    replacement_rx
                })
            };
            tokio::time::advance(Duration::from_millis(1)).await;
            let early_restore = timeout(Duration::from_millis(1), &mut restore).await;
            let restore_waited = early_restore.is_err();

            pause.release.notify_one();
            timeout(Duration::from_secs(1), old_frame)
                .await
                .expect("old relay finishes")
                .expect("old relay task lives");
            let mut replacement_rx = match early_restore {
                Ok(outcome) => outcome.expect("early restore task lives"),
                Err(_) => timeout(Duration::from_secs(1), restore)
                    .await
                    .expect("reconnect completes after the gate releases")
                    .expect("restore task lives"),
            };
            assert!(
                drain_queued_messages(&mut replacement_rx).is_empty(),
                "the replacement receives no refusal for the old frame ({lane}, {stage:?})"
            );

            // The in-flight frame relayed as the incumbent, exactly once:
            // charged bytes and room delivery agree.
            let delivered = drain_queued_messages(&mut fixture.survivor_rx);
            assert!(
                delivered.iter().any(|message| if lane.ends_with("text") {
                    matches!(
                        message.as_ref(),
                        ServerMessage::GameData { data, .. }
                            if data == &serde_json::Value::String("x".repeat(900))
                    )
                } else {
                    matches!(
                        message.as_ref(),
                        ServerMessage::GameDataBinary { payload, .. }
                            if payload.as_ref() == &[0u8; 900][..]
                    )
                }),
                "the old frame must relay while its bytes are charged ({lane}, {stage:?}); got {delivered:?}"
            );
            assert_eq!(
                delivered
                    .iter()
                    .filter(|message| matches!(
                        message.as_ref(),
                        ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
                    ))
                    .count(),
                1,
                "old gameplay relays exactly once ({lane}, {stage:?})"
            );
            for message in &delivered {
                if let ServerMessage::GameData { epoch, seq, .. }
                | ServerMessage::GameDataBinary { epoch, seq, .. } = message.as_ref()
                {
                    assert_eq!(
                        *epoch,
                        Some(incumbent_epoch),
                        "old gameplay must retain the incumbent epoch ({lane}, {stage:?})"
                    );
                    assert_eq!(
                        *seq,
                        Some(1),
                        "old gameplay consumes one incumbent sequence ({lane}, {stage:?})"
                    );
                }
            }
            assert!(
                restore_waited,
                "reconnect must wait for the paused old relay admission ({lane}, {stage:?})"
            );
            let expected_bytes = if lane.ends_with("text") { 902 } else { 900 };
            let snapshot = fixture.server.metrics().snapshot().await;
            assert_eq!(
                snapshot.players.relay_bytes_total, expected_bytes,
                "exactly the incumbent frame is charged ({lane}, {stage:?})"
            );

            // The replacement keeps an intact budget: a follow-up frame fits
            // the window's remainder and must reach the survivor.
            if lane.ends_with("text") {
                fixture
                    .server
                    .handle_client_message(
                        &fixture.leaver,
                        ClientMessage::GameData {
                            data: serde_json::Value::String("y".repeat(50)),
                            class: None,
                            key: None,
                        },
                    )
                    .await;
            } else {
                fixture
                    .server
                    .handle_game_data_binary(
                        &fixture.leaver,
                        GameDataEncoding::MessagePack,
                        bytes::Bytes::from(vec![1u8; 50]),
                    )
                    .await;
            }
            let follow_up = timeout(Duration::from_secs(1), async {
                loop {
                    let message = timeout(Duration::from_millis(5), fixture.survivor_rx.recv())
                        .await
                        .expect("survivor receives the follow-up relay")
                        .expect("survivor channel open");
                    if matches!(
                        message.as_ref(),
                        ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
                    ) {
                        break message;
                    }
                }
            })
            .await
            .expect("replacement follow-up relay is admitted");
            assert!(
                drain_queued_messages(&mut replacement_rx).is_empty(),
                "the replacement's follow-up relay must not be refused ({lane}, {stage:?})"
            );
            let (epoch, seq) = match follow_up.as_ref() {
                ServerMessage::GameData { epoch, seq, .. }
                | ServerMessage::GameDataBinary { epoch, seq, .. } => (*epoch, *seq),
                _ => unreachable!("only gameplay leaves the receive loop"),
            };
            assert!(
                epoch.is_some_and(|epoch| epoch > incumbent_epoch),
                "replacement gameplay uses its fresh epoch ({lane}, {stage:?})"
            );
            assert_eq!(
                seq,
                Some(1),
                "old gameplay must not consume the replacement sequence ({lane}, {stage:?})"
            );
            assert!(
                if lane.ends_with("text") {
                    matches!(
                        follow_up.as_ref(),
                        ServerMessage::GameData { data, .. }
                            if data == &serde_json::Value::String("y".repeat(50))
                    )
                } else {
                    matches!(
                        follow_up.as_ref(),
                        ServerMessage::GameDataBinary { payload, .. }
                            if payload.as_ref() == &[1u8; 50][..]
                    )
                },
                "the replacement's own frame must not be throttled by the old frame ({lane}, {stage:?})"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_authority_request_cannot_release_restored_authority() {
    use crate::protocol::ClientMessage;

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
    let old_request = {
        let server = Arc::clone(&fixture.server);
        let player_id = fixture.leaver;
        tokio::spawn(async move {
            server
                .handle_client_message_from_lifecycle(
                    &player_id,
                    ClientMessage::AuthorityRequest {
                        become_authority: false,
                    },
                    old_lifecycle,
                )
                .await;
        })
    };
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("old request reaches dispatch");

    let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;

    pause.release.notify_one();
    timeout(Duration::from_secs(1), old_request)
        .await
        .expect("old request finishes")
        .expect("old request task lives");
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(room.authority_player, Some(fixture.leaver));
    assert!(drain_queued_messages(&mut replacement_rx).is_empty());
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());

    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            ClientMessage::AuthorityRequest {
                become_authority: false,
            },
            fixture.server.client_lifecycle(&fixture.leaver).unwrap(),
        )
        .await;
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(room.authority_player, None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_spectator_leave_cannot_reply_to_restored_player() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    for (message, enable_replacement_operations) in [
        (ClientMessage::LeaveSpectator, false),
        (
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(0x303),
                operation: Box::new(RoomOperationRequest::LeaveSpectator),
            },
            false,
        ),
        (
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(0x304),
                operation: Box::new(RoomOperationRequest::LeaveSpectator),
            },
            true,
        ),
    ] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let old_request = {
            let server = Arc::clone(&fixture.server);
            let player_id = fixture.leaver;
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(&player_id, message, old_lifecycle)
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old leave reaches dispatch");

        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
        if enable_replacement_operations {
            fixture
                .server
                .set_client_room_operation_ids(&fixture.leaver, true);
        }
        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_request)
            .await
            .expect("old leave finishes")
            .expect("old leave task lives");
        let received = drain_queued_messages(&mut replacement_rx);
        assert!(
            received.is_empty(),
            "old leave must not send its failure to the restored socket: {received:?}"
        );
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_join_cannot_reply_to_restored_player() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    for (correlated, replacement_leaves) in [(false, false), (true, false), (false, true)] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let join = RoomOperationRequest::JoinRoom {
            game_name: "stale-join".to_string(),
            room_code: None,
            player_name: "Old socket".to_string(),
            max_players: None,
            supports_authority: None,
            relay_transport: None,
            password: None,
            join_only: None,
        };
        let message = if correlated {
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(0x305),
                operation: Box::new(join),
            }
        } else if let RoomOperationRequest::JoinRoom {
            game_name,
            room_code,
            player_name,
            max_players,
            supports_authority,
            relay_transport,
            password,
            join_only,
        } = join
        {
            ClientMessage::JoinRoom {
                game_name,
                room_code,
                player_name,
                max_players,
                supports_authority,
                relay_transport,
                password,
                join_only,
            }
        } else {
            unreachable!()
        };
        let old_request = {
            let server = Arc::clone(&fixture.server);
            let player_id = fixture.leaver;
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(&player_id, message, old_lifecycle)
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old join reaches dispatch");

        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        if replacement_leaves {
            fixture
                .server
                .leave_room_operation_from_lifecycle(
                    &fixture.leaver,
                    None,
                    fixture.server.client_lifecycle(&fixture.leaver),
                )
                .await;
            assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
            drain_queued_messages(&mut replacement_rx);
            drain_queued_messages(&mut fixture.survivor_rx);
        }
        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_request)
            .await
            .expect("old join finishes")
            .expect("old join task lives");
        assert!(
            drain_queued_messages(&mut replacement_rx).is_empty(),
            "old join must not answer on the restored socket"
        );
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
        if replacement_leaves {
            assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_spectator_join_cannot_reply_to_restored_player() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    for (correlated, replacement_leaves) in [(false, false), (true, false), (false, true)] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let message = if correlated {
            ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(0x306),
                operation: Box::new(RoomOperationRequest::JoinAsSpectator {
                    game_name: "leave-convergence".to_string(),
                    room_code: "LVC001".to_string(),
                    spectator_name: "Old socket".to_string(),
                    password: None,
                }),
            }
        } else {
            ClientMessage::JoinAsSpectator {
                game_name: "leave-convergence".to_string(),
                room_code: "LVC001".to_string(),
                spectator_name: "Old socket".to_string(),
                password: None,
            }
        };
        let old_request = {
            let server = Arc::clone(&fixture.server);
            let player_id = fixture.leaver;
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(&player_id, message, old_lifecycle)
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old spectator join reaches dispatch");

        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        if replacement_leaves {
            fixture
                .server
                .leave_room_operation_from_lifecycle(
                    &fixture.leaver,
                    None,
                    fixture.server.client_lifecycle(&fixture.leaver),
                )
                .await;
            assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
            drain_queued_messages(&mut replacement_rx);
            drain_queued_messages(&mut fixture.survivor_rx);
        }
        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_request)
            .await
            .expect("old spectator join finishes")
            .expect("old spectator join task lives");
        assert!(
            drain_queued_messages(&mut replacement_rx).is_empty(),
            "old spectator join must not answer on the restored socket"
        );
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
        if replacement_leaves {
            assert!(!fixture
                .server
                .spectator_service
                .is_spectating(&fixture.leaver));
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_reconnect_cannot_reply_to_restored_player() {
    for operation_id in [None, Some(uuid::Uuid::from_u128(0x307))] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
        let effective_player_id = Arc::new(tokio::sync::RwLock::new(fixture.leaver));

        assert!(
            !fixture
                .server
                .handle_reconnect_with_identity_operation_from_lifecycle(
                    &fixture.leaver,
                    &fixture.leaver,
                    &fixture.room_id,
                    "old-socket-token",
                    Some(Arc::clone(&effective_player_id)),
                    operation_id,
                    old_lifecycle,
                )
                .await
        );
        assert_eq!(*effective_player_id.read().await, fixture.leaver);
        assert!(
            drain_queued_messages(&mut replacement_rx).is_empty(),
            "old reconnect must not answer on the restored socket"
        );
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_transport_activity_and_refusal_cannot_touch_restored_player() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;

    tokio::time::advance(Duration::from_millis(25)).await;
    assert!(fixture
        .server
        .connection_manager
        .collect_expired_clients(Duration::from_millis(5))
        .contains(&fixture.leaver));

    fixture
        .server
        .record_transport_activity_from_lifecycle(&fixture.leaver, Arc::clone(&old_lifecycle))
        .await;
    fixture
        .server
        .send_error_to_player_from_lifecycle(
            &fixture.leaver,
            "old socket refusal".to_string(),
            Some(crate::protocol::ErrorCode::InvalidInput),
            old_lifecycle,
        )
        .await
        .unwrap();

    assert!(fixture
        .server
        .connection_manager
        .collect_expired_clients(Duration::from_millis(5))
        .contains(&fixture.leaver));
    assert!(drain_queued_messages(&mut replacement_rx).is_empty());

    let current_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    fixture
        .server
        .record_transport_activity_from_lifecycle(&fixture.leaver, Arc::clone(&current_lifecycle))
        .await;
    fixture
        .server
        .send_error_to_player_from_lifecycle(
            &fixture.leaver,
            "current socket refusal".to_string(),
            Some(crate::protocol::ErrorCode::InvalidInput),
            current_lifecycle,
        )
        .await
        .unwrap();
    assert!(!fixture
        .server
        .connection_manager
        .collect_expired_clients(Duration::from_millis(5))
        .contains(&fixture.leaver));
    assert_next_message_matches(
        &mut replacement_rx,
        "current refusal",
        |message| matches!(message, ServerMessage::Error { message, .. } if message == "current socket refusal"),
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_frames_cannot_change_restored_metadata_or_send_pong() {
    use crate::protocol::{ClientMessage, ConnectionInfo};

    for frame in [
        ClientMessage::ProvideConnectionInfo {
            connection_info: ConnectionInfo::Direct {
                host: "127.0.0.1".to_string(),
                port: 7777,
            },
        },
        ClientMessage::Ping,
    ] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let old_frame = {
            let server = Arc::clone(&fixture.server);
            let player_id = fixture.leaver;
            let frame = frame.clone();
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(&player_id, frame, old_lifecycle)
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old frame reaches dispatch");
        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;

        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_frame)
            .await
            .expect("old frame finishes")
            .expect("old frame task lives");
        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        assert!(room.players[&fixture.leaver].connection_info.is_none());
        assert!(drain_queued_messages(&mut replacement_rx).is_empty());
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());

        fixture
            .server
            .handle_client_message_from_lifecycle(
                &fixture.leaver,
                frame.clone(),
                fixture.server.client_lifecycle(&fixture.leaver).unwrap(),
            )
            .await;
        match frame {
            ClientMessage::ProvideConnectionInfo { .. } => {
                let room = fixture
                    .database
                    .get_room_by_id(&fixture.room_id)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(room.players[&fixture.leaver].connection_info.is_some());
            }
            ClientMessage::Ping => {
                assert_next_message_matches(&mut replacement_rx, "current pong", |message| {
                    matches!(message, ServerMessage::Pong)
                });
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_after_room_gate_acquisition_cancels_ready_handoff() {
    check_close_at_lobby_handoff(crate::protocol::ClientMessage::PlayerReady).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_after_room_gate_acquisition_cancels_start_handoff() {
    check_close_at_lobby_handoff(crate::protocol::ClientMessage::StartGame).await;
}

async fn check_close_at_lobby_handoff(message: crate::protocol::ClientMessage) {
    use crate::protocol::ClientMessage;
    use std::collections::BTreeSet;

    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    if matches!(message, ClientMessage::StartGame) {
        fixture.server.handle_player_ready(&fixture.leaver).await;
        fixture.server.handle_player_ready(&fixture.survivor).await;
    }
    let before = fixture
        .server
        .room_coordinator
        .current_ready_players(&fixture.room_id)
        .await
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        before.len(),
        if matches!(message, ClientMessage::StartGame) {
            2
        } else {
            0
        }
    );
    drain_queued_messages(&mut fixture.leaver_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    let close = fixture
        .server
        .connection_manager
        .close_signal_for(&fixture.leaver)
        .unwrap();

    // Close inside the successful room-lock poll, after the initial
    // close check but before the command can start its owned worker.
    *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
    fixture
        .server
        .handle_client_message(&fixture.leaver, message)
        .await;
    assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(room.lobby_state, LobbyState::Lobby);
    let after = fixture
        .server
        .room_coordinator
        .current_ready_players(&fixture.room_id)
        .await
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert_eq!(after, before);
    assert!(fixture
        .server
        .active_session_plan(&fixture.room_id)
        .is_none());
    for messages in [&mut fixture.leaver_rx, &mut fixture.survivor_rx] {
        let queued = messages.try_recv();
        assert!(
            matches!(queued, Err(mpsc::error::TryRecvError::Empty)),
            "{queued:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_lobby_frames_cannot_toggle_ready_or_start_game() {
    use crate::protocol::{ClientMessage, LobbyState};

    for frame in [ClientMessage::PlayerReady, ClientMessage::StartGame] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let old_frame = {
            let server = Arc::clone(&fixture.server);
            let player_id = fixture.leaver;
            let frame = frame.clone();
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(&player_id, frame, old_lifecycle)
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old lobby frame reaches dispatch");
        let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
        if matches!(frame, ClientMessage::StartGame) {
            fixture.server.handle_player_ready(&fixture.leaver).await;
            fixture.server.handle_player_ready(&fixture.survivor).await;
            drain_queued_messages(&mut replacement_rx);
            drain_queued_messages(&mut fixture.survivor_rx);
        }

        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_frame)
            .await
            .expect("old lobby frame finishes")
            .expect("old lobby frame task lives");
        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(room.lobby_state, LobbyState::Lobby);
        let ready = fixture
            .server
            .room_coordinator
            .current_ready_players(&fixture.room_id)
            .await;
        match frame {
            ClientMessage::PlayerReady => assert!(ready.is_empty()),
            ClientMessage::StartGame => assert_eq!(ready.len(), 2),
            _ => unreachable!(),
        }
        assert!(drain_queued_messages(&mut replacement_rx).is_empty());
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());

        fixture
            .server
            .handle_client_message_from_lifecycle(
                &fixture.leaver,
                frame.clone(),
                fixture.server.client_lifecycle(&fixture.leaver).unwrap(),
            )
            .await;
        match frame {
            ClientMessage::PlayerReady => {
                let ready = fixture
                    .server
                    .room_coordinator
                    .current_ready_players(&fixture.room_id)
                    .await;
                assert_eq!(ready, vec![fixture.leaver]);
            }
            ClientMessage::StartGame => {
                let room = fixture
                    .database
                    .get_room_by_id(&fixture.room_id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(room.lobby_state, LobbyState::Finalized);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_transport_status_cannot_publish_as_restored_player() {
    use crate::protocol::{ClientMessage, Transport};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture.server.set_client_protocol(
        &fixture.survivor,
        NegotiatedProtocol {
            version: 3,
            transports: vec![Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
    let frame = ClientMessage::TransportStatus {
        transport: Transport::Relay,
        connected: true,
    };
    let old_frame = {
        let server = Arc::clone(&fixture.server);
        let player_id = fixture.leaver;
        let frame = frame.clone();
        tokio::spawn(async move {
            server
                .handle_client_message_from_lifecycle(&player_id, frame, old_lifecycle)
                .await;
        })
    };
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("old transport report reaches dispatch");
    let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
    pause.release.notify_one();
    timeout(Duration::from_secs(1), old_frame)
        .await
        .expect("old transport report finishes")
        .expect("old transport report task lives");
    assert!(drain_queued_messages(&mut replacement_rx).is_empty());
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());

    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            frame,
            fixture.server.client_lifecycle(&fixture.leaver).unwrap(),
        )
        .await;
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "current transport report",
        |message| matches!(message, ServerMessage::PeerTransportStatus { peer_id, connected: true, .. } if *peer_id == fixture.leaver),
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_signal_cannot_relay_as_restored_player() {
    use crate::protocol::{ClientMessage, SessionGeneration, Transport};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let webrtc_protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![crate::protocol::Topology::Relay],
    };
    fixture
        .server
        .set_client_protocol(&fixture.survivor, webrtc_protocol.clone());
    let old_lifecycle = fixture.server.client_lifecycle(&fixture.leaver).unwrap();
    let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
    let frame = ClientMessage::Signal {
        to: fixture.survivor,
        generation: SessionGeneration::nil(),
        signal: serde_json::json!({"sdp": "old"}),
    };
    let old_frame = {
        let server = Arc::clone(&fixture.server);
        let player_id = fixture.leaver;
        let frame = frame.clone();
        tokio::spawn(async move {
            server
                .handle_client_message_from_lifecycle(&player_id, frame, old_lifecycle)
                .await;
        })
    };
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("old signal reaches dispatch");
    let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
    fixture
        .server
        .set_client_protocol(&fixture.leaver, webrtc_protocol);
    pause.release.notify_one();
    timeout(Duration::from_secs(1), old_frame)
        .await
        .expect("old signal finishes")
        .expect("old signal task lives");
    assert!(drain_queued_messages(&mut replacement_rx).is_empty());
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());

    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            frame,
            fixture.server.client_lifecycle(&fixture.leaver).unwrap(),
        )
        .await;
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "current signal",
        |message| matches!(message, ServerMessage::Signal { from, .. } if *from == fixture.leaver),
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_queued_during_disconnect_cannot_consume_reconnect_or_repeat_departure() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let gate = fixture.server.install_reconnect_teardown_test_gate();
    let disconnect = {
        let server = Arc::clone(&fixture.server);
        let leaver = fixture.leaver;
        tokio::spawn(async move { server.unregister_client(&leaver).await })
    };
    timeout(Duration::from_secs(1), gate.wait_until_armed())
        .await
        .expect("disconnect reaches the armed reconnect boundary");
    let lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("disconnect still owns the physical socket");
    let previous_attempts = lifecycle.lock_attempt_count_for_test();

    let leave = {
        let server = Arc::clone(&fixture.server);
        let leaver = fixture.leaver;
        tokio::spawn(async move { server.leave_room(&leaver).await })
    };
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(previous_attempts),
    )
    .await
    .expect("leave attempts the held lifecycle lock");
    assert!(
        !leave.is_finished(),
        "leave must wait for disconnect's socket lifecycle gate"
    );
    assert!(
        drain_queued_messages(&mut fixture.leaver_rx).is_empty(),
        "a queued leave cannot acknowledge before disconnect finishes"
    );

    gate.release();
    timeout(Duration::from_secs(1), disconnect)
        .await
        .expect("disconnect finishes")
        .expect("disconnect task succeeds");
    timeout(Duration::from_secs(1), leave)
        .await
        .expect("queued leave finishes")
        .expect("leave task succeeds");

    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.leaver));
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    assert!(!fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("room membership is readable")
        .iter()
        .any(|player| player.id == fixture.leaver));
    let survivor_messages = drain_queued_messages(&mut fixture.survivor_rx);
    assert_eq!(
        survivor_messages
            .iter()
            .filter(|message| matches!(message.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == fixture.leaver))
            .count(),
        1,
        "one physical departure produces one terminal event"
    );
    assert!(
        drain_queued_messages(&mut fixture.leaver_rx).is_empty(),
        "the dead socket cannot receive a late RoomLeft"
    );
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "the duplicate leave must not count a second departure"
    );
    let manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection is enabled");
    manager
        .validate_reconnection(&fixture.leaver, &fixture.room_id, &fixture.reconnect_token)
        .await
        .expect("the queued leave must not consume disconnect's reconnect token");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_from_removed_socket_cannot_depart_reconnected_lifecycle() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture.server.unregister_client(&fixture.leaver).await;
    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.leaver));
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    let departure_count = fixture.server.metrics.players_left.load(Ordering::Relaxed);
    drain_queued_messages(&mut fixture.survivor_rx);

    let gate = fixture.server.install_missing_lifecycle_leave_test_gate();
    let operation_id = uuid::Uuid::from_u128(0x48102);
    let stale_leave = {
        let server = Arc::clone(&fixture.server);
        let old_player_id = fixture.leaver;
        tokio::spawn(async move {
            server
                .leave_room_operation(&old_player_id, Some(operation_id))
                .await
        })
    };
    timeout(Duration::from_secs(1), gate.wait_until_checked())
        .await
        .expect("old leave observes the removed lifecycle");

    let (replacement, mut replacement_rx) =
        register_client(&fixture.server, "127.0.0.1:48102".parse().unwrap()).await;
    assert!(
        fixture
            .server
            .handle_reconnect(
                &replacement,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
        matches!(message, ServerMessage::Reconnected(_))
    });
    drain_queued_messages(&mut replacement_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    gate.release();
    timeout(Duration::from_secs(1), stale_leave)
        .await
        .expect("old leave finishes")
        .expect("old leave task lives");

    assert!(fixture
        .server
        .connection_manager
        .has_client(&fixture.leaver));
    assert_eq!(
        fixture.server.get_client_room(&fixture.leaver).await,
        Some(fixture.room_id),
        "old socket's leave must not remove the restored socket's room"
    );
    assert!(fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("room players")
        .iter()
        .any(|player| player.id == fixture.leaver));
    assert!(fixture
        .server
        .message_coordinator
        .routed_player_ids(&fixture.room_id)
        .await
        .expect("routing lookup succeeds")
        .expect("room has routed members")
        .contains(&fixture.leaver));
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        departure_count,
        "stale leave cannot count a second departure"
    );
    assert!(
        drain_queued_messages(&mut fixture.survivor_rx).is_empty(),
        "stale leave cannot send a second PlayerLeft"
    );
    assert!(
        drain_queued_messages(&mut replacement_rx).is_empty(),
        "old socket's operation cannot answer on the restored socket"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_from_old_socket_cannot_use_replacement_lifecycle() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let old_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("old socket lifecycle exists");
    fixture.server.unregister_client(&fixture.leaver).await;
    let (replacement, mut replacement_rx) =
        register_client(&fixture.server, "127.0.0.1:48103".parse().unwrap()).await;
    assert!(
        fixture
            .server
            .handle_reconnect(
                &replacement,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
        matches!(message, ServerMessage::Reconnected(_))
    });
    drain_queued_messages(&mut replacement_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    let departure_count = fixture.server.metrics.players_left.load(Ordering::Relaxed);

    fixture
        .server
        .leave_room_operation_from_lifecycle(
            &fixture.leaver,
            None,
            Some(Arc::clone(&old_lifecycle)),
        )
        .await;
    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            crate::protocol::ClientMessage::LeaveRoom,
            Arc::clone(&old_lifecycle),
        )
        .await;
    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            crate::protocol::ClientMessage::RoomOperation {
                operation_id: uuid::Uuid::from_u128(0x48103),
                operation: Box::new(crate::protocol::RoomOperationRequest::LeaveRoom),
            },
            old_lifecycle,
        )
        .await;

    assert_eq!(
        fixture.server.get_client_room(&fixture.leaver).await,
        Some(fixture.room_id)
    );
    assert!(fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("room players")
        .iter()
        .any(|player| player.id == fixture.leaver));
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        departure_count
    );
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    assert!(drain_queued_messages(&mut replacement_rx).is_empty());

    let restored_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("replacement lifecycle exists");
    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            crate::protocol::ClientMessage::LeaveRoom,
            restored_lifecycle,
        )
        .await;
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        departure_count + 1
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_moderation_cannot_target_peers_after_authority_reconnect() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    for ban in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let old_lifecycle = fixture
            .server
            .client_lifecycle(&fixture.leaver)
            .expect("old authority socket exists");
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let operation = if ban {
            RoomOperationRequest::BanPlayer {
                player_id: fixture.survivor,
            }
        } else {
            RoomOperationRequest::KickPlayer {
                player_id: fixture.survivor,
            }
        };
        let old_request = {
            let server = Arc::clone(&fixture.server);
            let authority = fixture.leaver;
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(
                        &authority,
                        ClientMessage::RoomOperation {
                            operation_id: uuid::Uuid::new_v4(),
                            operation: Box::new(operation),
                        },
                        old_lifecycle,
                    )
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old request passed its socket identity check");

        fixture.server.unregister_client(&fixture.leaver).await;
        let (replacement, mut replacement_rx) =
            register_client(&fixture.server, "127.0.0.1:48104".parse().unwrap()).await;
        fixture.server.set_client_protocol(
            &replacement,
            NegotiatedProtocol {
                version: 3,
                transports: vec![crate::protocol::Transport::Relay],
                topologies: vec![crate::protocol::Topology::Relay],
            },
        );
        fixture
            .server
            .set_client_room_operation_ids(&replacement, true);
        assert!(
            fixture
                .server
                .handle_reconnect(
                    &replacement,
                    &fixture.leaver,
                    &fixture.room_id,
                    &fixture.reconnect_token,
                )
                .await
        );
        assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
            matches!(message, ServerMessage::Reconnected(_))
        });
        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room survives reconnect");
        assert_eq!(room.authority_player, Some(fixture.leaver));
        drain_queued_messages(&mut replacement_rx);
        drain_queued_messages(&mut fixture.survivor_rx);
        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_request)
            .await
            .expect("old moderation finishes")
            .expect("old moderation task lives");

        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains");
        assert!(room.players.contains_key(&fixture.survivor));
        assert!(!room.is_banned(&fixture.survivor));
        assert_eq!(
            fixture.server.get_client_room(&fixture.survivor).await,
            Some(fixture.room_id)
        );
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
        let replacement_messages = drain_queued_messages(&mut replacement_rx);
        assert!(replacement_messages.is_empty(), "{replacement_messages:?}");

        let current_lifecycle = fixture
            .server
            .client_lifecycle(&fixture.leaver)
            .expect("restored authority socket exists");
        let valid_operation = if ban {
            RoomOperationRequest::BanPlayer {
                player_id: fixture.survivor,
            }
        } else {
            RoomOperationRequest::KickPlayer {
                player_id: fixture.survivor,
            }
        };
        fixture
            .server
            .handle_client_message_from_lifecycle(
                &fixture.leaver,
                ClientMessage::RoomOperation {
                    operation_id: uuid::Uuid::new_v4(),
                    operation: Box::new(valid_operation),
                },
                current_lifecycle,
            )
            .await;
        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains");
        assert!(!room.players.contains_key(&fixture.survivor));
        assert_eq!(room.is_banned(&fixture.survivor), ban);
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_cannot_change_room_authority_or_access_after_reconnect() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    #[derive(Clone, Copy, Debug)]
    enum Change {
        Unban,
        Transfer,
        Access,
        Code,
    }

    for change in [
        Change::Unban,
        Change::Transfer,
        Change::Access,
        Change::Code,
    ] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        fixture
            .server
            .set_client_room_operation_ids(&fixture.leaver, true);
        let banned_target = PlayerId::new_v4();
        fixture
            .database
            .set_room_ban(&fixture.room_id, &banned_target, true)
            .await
            .expect("seed room ban");
        let old_lifecycle = fixture
            .server
            .client_lifecycle(&fixture.leaver)
            .expect("old authority socket exists");
        let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
        let operation = match change {
            Change::Unban => RoomOperationRequest::UnbanPlayer {
                player_id: banned_target,
            },
            Change::Transfer => RoomOperationRequest::TransferAuthority {
                player_id: fixture.survivor,
            },
            Change::Access => RoomOperationRequest::SetRoomAccess {
                password: Some("secret".to_string()),
            },
            Change::Code => RoomOperationRequest::RegenerateRoomCode,
        };
        let old_request = {
            let server = Arc::clone(&fixture.server);
            let authority = fixture.leaver;
            tokio::spawn(async move {
                server
                    .handle_client_message_from_lifecycle(
                        &authority,
                        ClientMessage::RoomOperation {
                            operation_id: uuid::Uuid::new_v4(),
                            operation: Box::new(operation),
                        },
                        old_lifecycle,
                    )
                    .await;
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("old request passed its socket identity check");

        fixture.server.unregister_client(&fixture.leaver).await;
        let (replacement, mut replacement_rx) =
            register_client(&fixture.server, "127.0.0.1:48105".parse().unwrap()).await;
        fixture.server.set_client_protocol(
            &replacement,
            NegotiatedProtocol {
                version: 3,
                transports: vec![crate::protocol::Transport::Relay],
                topologies: vec![crate::protocol::Topology::Relay],
            },
        );
        fixture
            .server
            .set_client_room_operation_ids(&replacement, true);
        assert!(
            fixture
                .server
                .handle_reconnect(
                    &replacement,
                    &fixture.leaver,
                    &fixture.room_id,
                    &fixture.reconnect_token,
                )
                .await
        );
        assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
            matches!(message, ServerMessage::Reconnected(_))
        });
        let before = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room survives reconnect");
        assert_eq!(before.authority_player, Some(fixture.leaver));
        assert!(before.is_banned(&banned_target));
        drain_queued_messages(&mut replacement_rx);
        drain_queued_messages(&mut fixture.survivor_rx);

        pause.release.notify_one();
        timeout(Duration::from_secs(1), old_request)
            .await
            .expect("old operation finishes")
            .expect("old operation task lives");

        let after = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains");
        assert_eq!(
            after.authority_player, before.authority_player,
            "{change:?}"
        );
        assert_eq!(after.code, before.code, "{change:?}");
        assert_eq!(
            after.password.is_some(),
            before.password.is_some(),
            "{change:?}"
        );
        assert_eq!(
            after.is_banned(&banned_target),
            before.is_banned(&banned_target),
            "{change:?}"
        );
        assert!(
            drain_queued_messages(&mut fixture.survivor_rx).is_empty(),
            "{change:?}"
        );
        assert!(
            drain_queued_messages(&mut replacement_rx).is_empty(),
            "{change:?}"
        );

        let current_lifecycle = fixture
            .server
            .client_lifecycle(&fixture.leaver)
            .expect("restored authority socket exists");
        let valid_operation = match change {
            Change::Unban => RoomOperationRequest::UnbanPlayer {
                player_id: banned_target,
            },
            Change::Transfer => RoomOperationRequest::TransferAuthority {
                player_id: fixture.survivor,
            },
            Change::Access => RoomOperationRequest::SetRoomAccess {
                password: Some("secret".to_string()),
            },
            Change::Code => RoomOperationRequest::RegenerateRoomCode,
        };
        fixture
            .server
            .handle_client_message_from_lifecycle(
                &fixture.leaver,
                ClientMessage::RoomOperation {
                    operation_id: uuid::Uuid::new_v4(),
                    operation: Box::new(valid_operation),
                },
                current_lifecycle,
            )
            .await;
        let changed = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains after valid operation");
        match change {
            Change::Unban => assert!(!changed.is_banned(&banned_target)),
            Change::Transfer => assert_eq!(changed.authority_player, Some(fixture.survivor)),
            Change::Access => assert!(changed.password.is_some()),
            Change::Code => assert_ne!(changed.code, before.code),
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn old_socket_and_library_game_data_cannot_relay_after_reconnect() {
    for library_router in [false, true] {
        assert_old_game_data_cannot_relay_after_reconnect(library_router).await;
    }
}

async fn assert_old_game_data_cannot_relay_after_reconnect(library_router: bool) {
    use crate::protocol::{ClientMessage, GameDataEncoding};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let old_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("old sender socket exists");
    let pause = super::message_router::arm_socket_dispatch_pause(fixture.leaver);
    let old_text = {
        let server = Arc::clone(&fixture.server);
        let sender = fixture.leaver;
        let lifecycle = Arc::clone(&old_lifecycle);
        tokio::spawn(async move {
            let message = ClientMessage::GameData {
                data: serde_json::json!({"old": true}),
                class: None,
                key: None,
            };
            if library_router {
                server.handle_client_message(&sender, message).await;
            } else {
                server
                    .handle_client_message_from_lifecycle(&sender, message, lifecycle)
                    .await;
            }
        })
    };
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .expect("old text frame passed its socket identity check");

    fixture.server.unregister_client(&fixture.leaver).await;
    let (replacement, mut replacement_rx) =
        register_client(&fixture.server, "127.0.0.1:48105".parse().unwrap()).await;
    assert!(
        fixture
            .server
            .handle_reconnect(
                &replacement,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    assert_next_message_matches(&mut replacement_rx, "reconnect baseline", |message| {
        matches!(message, ServerMessage::Reconnected(_))
    });
    drain_queued_messages(&mut replacement_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    pause.release.notify_one();
    timeout(Duration::from_secs(1), old_text)
        .await
        .expect("old text frame finishes")
        .expect("old text task lives");
    fixture
        .server
        .handle_game_data_binary_from_lifecycle(
            &fixture.leaver,
            GameDataEncoding::MessagePack,
            bytes::Bytes::from_static(b"old socket"),
            old_lifecycle,
        )
        .await;
    let peer_messages = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(
        !peer_messages.iter().any(|message| matches!(
            message.as_ref(),
            ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
        )),
        "old socket data reached the restored sender's peer: {peer_messages:?}"
    );

    let current_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("restored sender socket exists");
    fixture
        .server
        .handle_client_message_from_lifecycle(
            &fixture.leaver,
            ClientMessage::GameData {
                data: serde_json::json!({"current": true}),
                class: None,
                key: None,
            },
            Arc::clone(&current_lifecycle),
        )
        .await;
    fixture
        .server
        .handle_game_data_binary_from_lifecycle(
            &fixture.leaver,
            GameDataEncoding::MessagePack,
            bytes::Bytes::from_static(b"current socket"),
            current_lifecycle,
        )
        .await;
    let peer_messages = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(peer_messages.iter().any(|message| matches!(
        message.as_ref(),
        ServerMessage::GameData { seq: Some(1), .. }
    )));
    assert!(peer_messages.iter().any(|message| matches!(
        message.as_ref(),
        ServerMessage::GameDataBinary { seq: Some(2), .. }
    )));
}

/// #826: a refused codec frame from the replaced socket must not clear the
/// reconnected player's codec stream. Current-socket refusals still clear it.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_codec_refusal_preserves_replacement_stream() {
    use crate::protocol::compact::{
        encode_compact_client_frame, CompactClientFrame, CompactCodecSection, CompactDelivery,
        GameDataCodec, GameDataCodecSet,
    };
    use crate::protocol::{GameDataEncoding, ServerMessage};

    let mut fixture = setup_joined_pair_with_reconnection().await;
    let old_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("old sender lifecycle");
    let survivor_profile = NegotiatedProtocol {
        version: 3,
        transports: vec![crate::protocol::Transport::Relay],
        topologies: vec![crate::protocol::Topology::Relay],
    };
    fixture
        .server
        .set_client_protocol(&fixture.survivor, survivor_profile);
    fixture
        .server
        .set_client_game_data_format(&fixture.survivor, GameDataEncoding::MessagePack);
    fixture
        .server
        .set_client_compact_game_data(&fixture.survivor, true);
    fixture
        .server
        .set_client_game_data_codecs(&fixture.survivor, GameDataCodecSet::all());
    drain_queued_messages(&mut fixture.leaver_rx);
    drain_queued_messages(&mut fixture.survivor_rx);

    fixture.server.unregister_client(&fixture.leaver).await;
    let (replacement, mut replacement_rx) =
        register_client(&fixture.server, "127.0.0.1:48106".parse().unwrap()).await;
    fixture.server.set_client_protocol(
        &replacement,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    fixture
        .server
        .set_client_game_data_format(&replacement, GameDataEncoding::MessagePack);
    fixture
        .server
        .set_client_compact_game_data(&replacement, true);
    fixture
        .server
        .set_client_game_data_codecs(&replacement, GameDataCodecSet::all());
    assert!(
        fixture
            .server
            .handle_reconnect(
                &replacement,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    let baseline = drain_queued_messages(&mut replacement_rx);
    assert!(
        baseline
            .iter()
            .any(|message| matches!(message.as_ref(), ServerMessage::Reconnected(_))),
        "reconnect baseline: {baseline:?}"
    );
    drain_queued_messages(&mut fixture.survivor_rx);
    let current_lifecycle = fixture
        .server
        .client_lifecycle(&fixture.leaver)
        .expect("replacement lifecycle");
    assert!(
        !Arc::ptr_eq(&old_lifecycle, &current_lifecycle),
        "reconnect installs a new lifecycle"
    );
    assert_eq!(
        fixture
            .server
            .connection_manager
            .game_data_codecs(&fixture.leaver),
        GameDataCodecSet::all(),
        "the replacement negotiated codecs"
    );
    let highest = fixture
        .server
        .connection_manager
        .highest_room_index(&fixture.room_id)
        .expect("the room issued a member index");

    let encode_codec_frame = |encoding: GameDataEncoding,
                              section: CompactCodecSection,
                              payload: &[u8]|
     -> bytes::Bytes {
        let mut wire = Vec::new();
        encode_compact_client_frame(
            &CompactClientFrame::Broadcast {
                encoding,
                delivery: CompactDelivery::Reliable,
                codec: Some(section),
                payload,
            },
            &mut wire,
        )
        .expect("compact codec frame encodes");
        bytes::Bytes::from(wire)
    };
    let assert_relay = |receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
                        payload: &'static [u8],
                        context: &str| {
        let messages = drain_queued_messages(receiver);
        assert_eq!(
            messages.len(),
            1,
            "{context}: unexpected recipient messages: {messages:?}"
        );
        match messages[0].as_ref() {
            ServerMessage::GameDataBinary {
                from_player,
                payload: actual,
                codec: Some(_),
                ..
            } => {
                assert_eq!(*from_player, fixture.leaver, "{context}: sender");
                assert_eq!(
                    actual.as_ref(),
                    payload,
                    "{context}: codec body must relay unchanged"
                );
            }
            other => panic!("{context}: expected a codec relay, got {other:?}"),
        }
    };
    let assert_no_error = |receiver: &mut mpsc::Receiver<Arc<ServerMessage>>, context: &str| {
        let messages = drain_queued_messages(receiver);
        assert!(
            messages.is_empty(),
            "{context}: unexpected sender messages: {messages:?}"
        );
    };

    let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, highest);
    fixture
        .server
        .handle_compact_game_data_frame_from_lifecycle(
            &fixture.leaver,
            encode_codec_frame(GameDataEncoding::MessagePack, reset, b"reset"),
            Arc::clone(&current_lifecycle),
        )
        .await;
    assert_relay(&mut fixture.survivor_rx, b"reset", "current reset");
    assert_no_error(&mut replacement_rx, "current reset");

    // Refused compact codec frames from the previous socket must not end the
    // replacement's stream. The decode and format checks both refuse before
    // the binary handler's source check.
    let stale_refusals: [(&str, &str, bytes::Bytes, &'static [u8]); 2] = [
        (
            "stale malformed refusal",
            "follow-on after a stale malformed refusal",
            bytes::Bytes::from_static(&[0x84, 0x40, 0x01]),
            b"after-malformed",
        ),
        (
            "stale format refusal",
            "follow-on after a stale format refusal",
            encode_codec_frame(
                GameDataEncoding::Json,
                CompactCodecSection::new(GameDataCodec::ZstdStream),
                b"mismatched",
            ),
            b"after-mismatch",
        ),
    ];
    for (refusal_context, follow_context, stale_wire, payload) in stale_refusals {
        fixture
            .server
            .handle_compact_game_data_frame_from_lifecycle(
                &fixture.leaver,
                stale_wire,
                Arc::clone(&old_lifecycle),
            )
            .await;
        assert_no_error(&mut replacement_rx, refusal_context);
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
        fixture
            .server
            .handle_compact_game_data_frame_from_lifecycle(
                &fixture.leaver,
                encode_codec_frame(
                    GameDataEncoding::MessagePack,
                    CompactCodecSection::new(GameDataCodec::ZstdStream),
                    payload,
                ),
                Arc::clone(&current_lifecycle),
            )
            .await;
        assert_relay(&mut fixture.survivor_rx, payload, follow_context);
        assert_no_error(&mut replacement_rx, follow_context);
    }

    // A stale oversized codec frame is dropped by the binary handler's source
    // check before its payload cap. It must not end the replacement's stream.
    let oversized_body = vec![0x5a; fixture.server.config().max_message_size + 1];
    fixture
        .server
        .handle_compact_game_data_frame_from_lifecycle(
            &fixture.leaver,
            encode_codec_frame(
                GameDataEncoding::MessagePack,
                CompactCodecSection::new(GameDataCodec::ZstdStream),
                &oversized_body,
            ),
            Arc::clone(&old_lifecycle),
        )
        .await;
    assert_no_error(&mut replacement_rx, "stale oversized refusal");
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    fixture
        .server
        .handle_compact_game_data_frame_from_lifecycle(
            &fixture.leaver,
            encode_codec_frame(
                GameDataEncoding::MessagePack,
                CompactCodecSection::new(GameDataCodec::ZstdStream),
                b"after-oversized",
            ),
            Arc::clone(&current_lifecycle),
        )
        .await;
    assert_relay(
        &mut fixture.survivor_rx,
        b"after-oversized",
        "follow-on after a stale oversized frame",
    );
    assert_no_error(
        &mut replacement_rx,
        "follow-on after a stale oversized frame",
    );

    // Control: the same malformed frame from the current socket must still
    // end its stream and require a reset before the next follow-on relays.
    fixture
        .server
        .handle_compact_game_data_frame_from_lifecycle(
            &fixture.leaver,
            bytes::Bytes::from_static(&[0x84, 0x40, 0x01]),
            Arc::clone(&current_lifecycle),
        )
        .await;
    let refusal = drain_queued_messages(&mut replacement_rx);
    assert!(
        refusal.iter().any(|message| matches!(
            message.as_ref(),
            ServerMessage::Error {
                error_code: Some(ErrorCode::InvalidInput),
                ..
            }
        )),
        "current refusal must reach the current socket: {refusal:?}"
    );
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    fixture
        .server
        .handle_compact_game_data_frame_from_lifecycle(
            &fixture.leaver,
            encode_codec_frame(
                GameDataEncoding::MessagePack,
                CompactCodecSection::new(GameDataCodec::ZstdStream),
                b"after-current-refusal",
            ),
            Arc::clone(&current_lifecycle),
        )
        .await;
    let refusal = drain_queued_messages(&mut replacement_rx);
    assert!(
        refusal.iter().any(|message| matches!(
            message.as_ref(),
            ServerMessage::Error {
                message,
                error_code: Some(ErrorCode::InvalidInput),
            } if message.contains("reset")
        )),
        "current refusal must require a reset: {refusal:?}"
    );
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn disconnect_queued_during_leave_does_not_arm_a_reconnect() {
    let server = create_test_server().await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48150".parse().unwrap()).await;
    let (survivor_sender, mut survivor_rx) = mpsc::channel(1);
    let fill_sender = survivor_sender.clone();
    let survivor = server
        .connection_manager
        .register_client(
            survivor_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48151".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("survivor registration succeeds");
    let room = server
        .database
        .create_room(
            "leave-disconnect-order".to_string(),
            Some("LDC001".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor joins room");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;
    server
        .reconnection_manager()
        .expect("reconnection is enabled")
        .pre_issue_token(leaver, room.id)
        .await;
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill survivor delivery queue");
    let leave = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { server.leave_room(&leaver).await })
    };
    wait_for_backpressure_event(&server).await;
    assert_next_message_matches(&mut leaver_rx, "leave acknowledgement", |message| {
        matches!(message, ServerMessage::RoomLeft)
    });
    let lifecycle = server
        .client_lifecycle(&leaver)
        .expect("leave still owns the physical socket");
    let previous_attempts = lifecycle.lock_attempt_count_for_test();

    let disconnect = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { server.unregister_client(&leaver).await })
    };
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(previous_attempts),
    )
    .await
    .expect("disconnect attempts the held lifecycle lock");
    assert!(
        !disconnect.is_finished(),
        "disconnect must wait while the explicit leave publishes its terminal event"
    );
    assert_next_message_matches(&mut survivor_rx, "queued filler", |message| {
        matches!(message, ServerMessage::Pong)
    });
    let terminal = timeout(Duration::from_secs(1), survivor_rx.recv())
        .await
        .expect("terminal leave arrives")
        .expect("survivor remains connected");
    assert!(
        matches!(terminal.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == leaver)
    );
    let authority = timeout(Duration::from_secs(1), survivor_rx.recv())
        .await
        .expect("authority update arrives")
        .expect("survivor remains connected");
    assert!(matches!(
        authority.as_ref(),
        ServerMessage::AuthorityChanged {
            authority_player: None,
            ..
        }
    ));
    timeout(Duration::from_secs(1), leave)
        .await
        .expect("leave finishes")
        .expect("leave task succeeds");
    timeout(Duration::from_secs(1), disconnect)
        .await
        .expect("disconnect finishes")
        .expect("disconnect task succeeds");

    assert!(!server.connection_manager.has_client(&leaver));
    assert_eq!(server.get_client_room(&leaver).await, None);
    assert!(!server
        .database
        .get_room_players(&room.id)
        .await
        .expect("room membership is readable")
        .iter()
        .any(|player| player.id == leaver));
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "disconnect after leave must not count another departure"
    );
    assert!(
        !server
            .reconnection_manager()
            .expect("reconnection is enabled")
            .has_pending_reconnection(&leaver)
            .await,
        "a departed player cannot receive a reconnect claim"
    );
    assert!(
        drain_queued_messages(&mut leaver_rx).is_empty()
            && drain_queued_messages(&mut survivor_rx).is_empty(),
        "the race cannot duplicate lifecycle messages"
    );
}

async fn wait_for_backpressure_event(server: &EnhancedGameServer) {
    timeout(Duration::from_secs(1), async {
        while server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("delivery should reach the backpressure wait");
}

async fn wait_for_distributed_lock(server: &EnhancedGameServer, lock_key: &str) {
    timeout(Duration::from_secs(1), async {
        loop {
            if server
                .distributed_lock
                .is_locked(lock_key)
                .await
                .expect("distributed lock state can be read")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("operation should reach its distributed lock");
}

fn assert_next_message_matches(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    context: &str,
    matches_expected: impl FnOnce(&ServerMessage) -> bool,
) {
    match receiver.try_recv() {
        Ok(message) if matches_expected(message.as_ref()) => {}
        Ok(message) => panic!("{context}: unexpected message {message:?}"),
        Err(err) => panic!("{context}: expected queued message, got {err:?}"),
    }
}

fn assert_no_queued_message(receiver: &mut mpsc::Receiver<Arc<ServerMessage>>, context: &str) {
    match receiver.try_recv() {
        Ok(message) => panic!("{context}: unexpected queued message {message:?}"),
        Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {}
    }
}

/// A fresh same-room join supersedes the dropped prior membership: the
/// pending reconnection record left behind by that membership must not
/// survive the seat commit. If it does, the next disconnect merges the stale
/// record — keeping its token, deadline, and epoch/sequence view — and
/// destroys the token the join just issued, so the client's only live
/// credential dead-ends with a misleading `TokenMismatch`.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn same_room_rejoin_supersedes_the_pending_reconnection_record() {
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: true,
        ..ServerConfig::default()
    })
    .await;
    let (player, mut player_rx) =
        register_client(&server, "127.0.0.1:48130".parse().unwrap()).await;
    server.set_client_protocol(
        &player,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    server
        .handle_join_room(
            &player,
            "rejoin-supersede".to_string(),
            Some("RSJ001".to_string()),
            "rejoiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let first_token = drain_queued_messages(&mut player_rx)
        .iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::RoomJoined(payload) => payload.reconnection_token.clone(),
            _ => None,
        })
        .expect("v3 join baseline carries a pre-issued reconnect token");
    let room_id = server
        .get_client_room(&player)
        .await
        .expect("first join seated the player");
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection is enabled");

    // The residue this seam targets: a disconnection record armed for the
    // player's membership while the player's connection is still registered —
    // the state an eviction teardown racing an in-flight rejoin produces.
    let player_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup succeeds")
        .expect("room exists")
        .players
        .get(&player)
        .cloned()
        .expect("seated player info");
    let stale_token = reconnection_manager
        .register_disconnection(player, room_id, false, Some(player_info), 0)
        .await;
    assert_eq!(
        stale_token, first_token,
        "the armed record preserves the token the client already holds"
    );
    assert!(reconnection_manager.has_pending_reconnection(&player).await);
    // The teardown window continues: routing and the durable seat are removed
    // while the client stays registered — the window an in-flight rejoin
    // slips through.
    server.leave_room_locked(&player, false).await;

    // The superseding membership: the same player joins the same room again
    // from the still-registered connection.
    server
        .handle_join_room(
            &player,
            "rejoin-supersede".to_string(),
            Some("RSJ001".to_string()),
            "rejoiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let second_token = drain_queued_messages(&mut player_rx)
        .iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::RoomJoined(payload) => payload.reconnection_token.clone(),
            _ => None,
        })
        .expect("rejoin baseline carries a freshly issued reconnect token");
    assert_ne!(second_token, first_token, "every join rotates the token");
    assert!(
        !reconnection_manager.has_pending_reconnection(&player).await,
        "the superseded record must not survive the seat commit"
    );

    // The credential contract, end to end: the next real disconnection arms
    // the record from THIS membership, and its token claims.
    server.unregister_client(&player).await;
    assert!(reconnection_manager.has_pending_reconnection(&player).await);
    reconnection_manager
        .claim_reconnection(&uuid::Uuid::new_v4(), &player, &room_id, &second_token)
        .await
        .expect("the re-issued token claims after the next disconnect");
}

/// A same-room spectator join supersedes the dropped membership's pending
/// reconnection record, exactly as a seated same-room join does. The record
/// must not survive the spectator admission: the player's latest role choice
/// in the room is spectator, so letting the pre-spectator token stay claimable
/// would re-seat the player after the spectator session ends — a superseded
/// membership resurrected through a stale credential.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_supersedes_the_pending_reconnection_record() {
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: true,
        ..ServerConfig::default()
    })
    .await;
    let (player, mut player_rx) =
        register_client(&server, "127.0.0.1:48131".parse().unwrap()).await;
    server.set_client_protocol(
        &player,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    server
        .handle_join_room(
            &player,
            "spectator-supersede".to_string(),
            Some("SJS001".to_string()),
            "spectator-superseder".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    assert!(
        drain_queued_messages(&mut player_rx)
            .iter()
            .any(|message| matches!(message.as_ref(), ServerMessage::RoomJoined(_))),
        "the seated join seats the player"
    );
    let room_id = server
        .get_client_room(&player)
        .await
        .expect("the seated join seats the player");
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection is enabled");

    // The residue this seam targets: a record armed for the player's
    // membership in the teardown window before routing and the durable seat
    // go away — the state an eviction teardown racing a role change produces.
    let player_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup succeeds")
        .expect("room exists")
        .players
        .get(&player)
        .cloned()
        .expect("seated player info");
    reconnection_manager
        .register_disconnection(player, room_id, false, Some(player_info), 0)
        .await;
    assert!(reconnection_manager.has_pending_reconnection(&player).await);
    server.leave_room_locked(&player, false).await;

    // The superseding role choice: the same player rejoins the same room as
    // a spectator from the still-registered connection.
    server
        .spectator_service
        .join(
            &player,
            "spectator-supersede".to_string(),
            "SJS001".to_string(),
            "ReturnedWatcher".to_string(),
        )
        .await
        .expect("the spectator join is admitted");

    assert!(
        !reconnection_manager.has_pending_reconnection(&player).await,
        "the pre-spectator record must not survive the spectator admission"
    );
    let claim = reconnection_manager
        .claim_reconnection(&uuid::Uuid::new_v4(), &player, &room_id, "any-token")
        .await;
    assert!(
        matches!(claim, Err(crate::reconnection::ReconnectionError::NoRecord)),
        "the discarded record must not be claimable, got {claim:?}"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn seated_room_join_rejects_an_existing_spectator_role() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48019".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "role-guard".to_string(),
            Some("ROLE01".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;

    let (spectator, mut spectator_rx) =
        register_client(&server, "127.0.0.1:48020".parse().unwrap()).await;
    server
        .spectator_service
        .join(
            &spectator,
            room.game_name.clone(),
            room.code.clone(),
            "Watcher".to_string(),
        )
        .await
        .expect("spectator join succeeds");
    assert_next_message_matches(&mut spectator_rx, "spectator baseline", |message| {
        matches!(message, ServerMessage::SpectatorJoined(_))
    });
    assert_next_message_matches(&mut creator_rx, "spectator notification", |message| {
        matches!(message, ServerMessage::NewSpectatorJoined { .. })
    });

    server
        .handle_join_room(
            &spectator,
            room.game_name.clone(),
            Some(room.code.clone()),
            "Dual Role".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert_next_message_matches(&mut spectator_rx, "dual-role rejection", |message| {
        matches!(
            message,
            ServerMessage::RoomJoinFailed {
                error_code: Some(ErrorCode::AlreadyInRoom),
                ..
            }
        )
    });
    assert!(server.spectator_service.is_spectating(&spectator));
    assert_eq!(server.get_client_room(&spectator).await, None);
    let players = server
        .database
        .get_room_players(&room.id)
        .await
        .expect("fetch seated players");
    assert!(
        players.iter().all(|player| player.id != spectator),
        "rejected spectator must not be persisted as a seated player"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_waits_for_one_slot_baseline_capacity() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:47990".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "spectator-capacity".to_string(),
            Some("SPCAP1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;

    let (spectator_sender, mut spectator_rx) = mpsc::channel(1);
    let fill_sender = spectator_sender.clone();
    let spectator = server
        .connection_manager
        .register_client(
            spectator_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47991".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("spectator connection registers");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot spectator queue");

    let mut join = {
        let service = server.spectator_service.clone();
        let game_name = room.game_name.clone();
        let room_code = room.code.clone();
        tokio::spawn(async move {
            service
                .join(
                    &spectator,
                    game_name,
                    room_code,
                    "capacity-watcher".to_string(),
                )
                .await
        })
    };
    wait_for_backpressure_event(&server).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut join)
            .await
            .is_err(),
        "spectator admission waits instead of rejecting a momentarily full baseline queue"
    );
    assert!(
        !server.spectator_service.is_spectating(&spectator),
        "spectator membership is not published before its baseline commits"
    );
    join.abort();
    join.await
        .expect_err("test aborts only the caller awaiting the owned spectator join");

    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let join_result = timeout(Duration::from_secs(1), spectator_rx.recv())
        .await
        .expect("owned spectator join finishes after capacity frees");
    assert!(matches!(
        join_result.as_deref(),
        Some(ServerMessage::SpectatorJoined(_))
    ));
    let publication = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("spectator publication follows its baseline");
    assert!(matches!(
        publication.as_deref(),
        Some(ServerMessage::NewSpectatorJoined { .. })
    ));
    assert!(server.spectator_service.is_spectating(&spectator));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn failed_spectator_publication_retries_rollback_and_restores_transport_generation() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::SpectatorRoutingLookupFailure,
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let database = Arc::new(InMemoryDatabase::new());
    database
        .initialize()
        .await
        .expect("initialize spectator rollback database");
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        server_database,
    )
    .await;

    let (creator, _creator_rx) = register_client(&server, "127.0.0.1:47988".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "spectator-rollback".to_string(),
            Some("SPRLBK".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;

    let (spectator, _spectator_rx) =
        register_client(&server, "127.0.0.1:47989".parse().unwrap()).await;
    server.set_client_protocol(
        &spectator,
        NegotiatedProtocol {
            version: 3,
            transports: vec![
                crate::protocol::Transport::Relay,
                crate::protocol::Transport::WebRtc,
            ],
            topologies: vec![
                crate::protocol::Topology::Relay,
                crate::protocol::Topology::Mesh,
            ],
        },
    );
    let status = (crate::protocol::Transport::WebRtc, true);
    assert_eq!(
        server.set_client_transport_status(&spectator, status.0, status.1),
        TransportStatusUpdate::Changed
    );
    database.fail_remove_spectator_from_room_for_test(true);

    let result = server
        .spectator_service
        .join(
            &spectator,
            room.game_name.clone(),
            room.code.clone(),
            "rollback-watcher".to_string(),
        )
        .await;

    assert!(
        result.is_err(),
        "injected routed-member lookup must fail admission"
    );
    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "admission must reach the injected routed-roster failure"
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
    assert!(database
        .get_room_spectators(&room.id)
        .await
        .expect("rollback ghost remains readable during outage")
        .iter()
        .any(|entry| entry.id == spectator));
    database.fail_remove_spectator_from_room_for_test(false);
    assert_eq!(
        server.spectator_service.retry_disconnected_detaches().await,
        1,
        "maintenance must retain and repair an unpublished rollback failure"
    );
    assert!(
        database
            .get_room_spectators(&room.id)
            .await
            .expect("spectator roster remains readable after retry")
            .is_empty(),
        "rollback retry must remove the provisional spectator"
    );
    assert_eq!(
        server.client_transport_status(&spectator),
        Some(status),
        "failed spectator publication restores the prior dedup baseline"
    );
    assert_eq!(
        server.set_client_transport_status(&spectator, status.0, status.1),
        TransportStatusUpdate::Duplicate
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborting_backpressured_spectator_detach_still_publishes_departure() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:47980".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "owned-spectator-detach".to_string(),
            Some("SPDET1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;
    let (spectator_sender, mut spectator_rx) = mpsc::channel(1);
    let fill_sender = spectator_sender.clone();
    let spectator = server
        .connection_manager
        .register_client(
            spectator_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47981".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("spectator registration succeeds");
    server
        .spectator_service
        .join(
            &spectator,
            room.game_name.clone(),
            room.code.clone(),
            "watcher".to_string(),
        )
        .await
        .expect("spectator joins before detach");
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorJoined(_))
    ));
    assert!(matches!(
        creator_rx.recv().await.as_deref(),
        Some(ServerMessage::NewSpectatorJoined { .. })
    ));
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot spectator acknowledgement queue");

    let detach = {
        let service = server.spectator_service.clone();
        tokio::spawn(async move { service.leave(&spectator).await })
    };
    wait_for_backpressure_event(&server).await;
    detach.abort();
    detach
        .await
        .expect_err("test aborts only the caller awaiting owned spectator detach");
    assert!(!server.spectator_service.is_spectating(&spectator));

    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let acknowledgement = timeout(Duration::from_secs(1), spectator_rx.recv())
        .await
        .expect("owned detach acknowledgement should arrive");
    assert!(matches!(
        acknowledgement.as_deref(),
        Some(ServerMessage::SpectatorLeft { .. })
    ));
    assert!(matches!(
        timeout(Duration::from_secs(1), creator_rx.recv())
            .await
            .expect("owned spectator departure should publish")
            .as_deref(),
        Some(ServerMessage::SpectatorDisconnected { spectator_id, .. })
            if *spectator_id == spectator
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborting_join_while_baseline_is_backpressured_still_completes_admission() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(1);
    let fill_sender = sender.clone();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47992".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot join baseline queue");

    let join = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_join_room(
                    &player_id,
                    "owned-join".to_string(),
                    None,
                    "joiner".to_string(),
                    Some(4),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await;
        })
    };
    wait_for_backpressure_event(&server).await;
    join.abort();
    join.await
        .expect_err("test aborts the request future after the owned join committed");

    assert!(matches!(
        receiver.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let baseline = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("owned join should finish after capacity frees")
        .expect("join baseline remains deliverable");
    let room_id = match baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_id,
        other => panic!("expected RoomJoined after abort, got {other:?}"),
    };
    assert_eq!(server.get_client_room(&player_id).await, Some(room_id));
    assert!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup succeeds")
            .is_some_and(|room| room.players.contains_key(&player_id)),
        "owned join publishes one coherent DB and routing membership"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_join_baseline_failure_rolls_back_and_returns_terminal_failure() {
    let database = Arc::new(InMemoryDatabase::new());
    database
        .initialize()
        .await
        .expect("initialize join rollback database");
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:47993".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x47993);
    database.fail_get_room_players_for_test(true);

    server
        .handle_join_room_operation(
            &player_id,
            Some(operation_id),
            "baseline-failure".to_string(),
            None,
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert!(matches!(
        timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("correlated terminal response should arrive")
            .as_deref(),
        Some(ServerMessage::RoomOperationResult { operation_id: received, result })
            if *received == operation_id
                && matches!(
                    result.as_ref(),
                    crate::protocol::RoomOperationResult::OperationFailed {
                        error_code: Some(ErrorCode::StorageError),
                        ..
                    }
                )
    ));
    assert_eq!(server.get_client_room(&player_id).await, None);
    assert_eq!(
        server
            .metrics
            .players_joined
            .load(Ordering::Relaxed)
            .saturating_sub(server.metrics.players_left.load(Ordering::Relaxed)),
        0,
        "failed baseline must balance the provisional admission"
    );
}

/// A seated connection cannot prepare a foreign assignment before baseline admission.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn seated_connection_rejects_foreign_transitions_and_preserves_its_route() {
    for fail_baseline in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection().await;
        let server = &fixture.server;
        let player = fixture.leaver;
        let foreign_room = RoomId::new_v4();
        let stamp = server
            .connection_manager
            .current_relay_stamp_in_room(&player, &fixture.room_id);
        let generation = server
            .connection_manager
            .live_membership_generation_in_room(&player, &fixture.room_id);
        fixture
            .database
            .fail_get_room_players_for_test(fail_baseline);

        server
            .handle_join_room(
                &player,
                "foreign-transition".into(),
                Some("FTR001".into()),
                "already seated".into(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        assert_next_message_matches(&mut fixture.leaver_rx, "seated join rejection", |message| {
            matches!(
                message,
                ServerMessage::RoomJoinFailed {
                    error_code: Some(ErrorCode::AlreadyInRoom),
                    ..
                }
            )
        });
        assert!(
            !server
                .handle_reconnect(&player, &PlayerId::new_v4(), &foreign_room, "unused")
                .await
        );
        assert_next_message_matches(
            &mut fixture.leaver_rx,
            "seated reconnect rejection",
            |message| {
                matches!(message, ServerMessage::ReconnectionFailed { reason, .. }
                if reason == "Reconnect must be attempted from a fresh connection")
            },
        );
        fixture.database.fail_get_room_players_for_test(false);
        assert!(fixture
            .database
            .get_room("foreign-transition", "FTR001")
            .await
            .unwrap()
            .is_none());

        let manager = Arc::clone(&server.connection_manager);
        let tail = server
            .message_coordinator
            .unroute_local_client_with_tail(
                player,
                foreign_room,
                Box::new(move || {
                    manager
                        .clear_room_assignment_with_tail(&player, &foreign_room)
                        .map(|(delivery, stamp)| (delivery, stamp.epoch, stamp.seq))
                }),
            )
            .await
            .unwrap();
        assert_eq!(tail, None);
        assert_eq!(server.get_client_room(&player).await, Some(fixture.room_id));
        assert_eq!(
            server
                .connection_manager
                .current_relay_stamp_in_room(&player, &fixture.room_id),
            stamp
        );
        assert_eq!(
            server
                .connection_manager
                .live_membership_generation_in_room(&player, &fixture.room_id),
            generation
        );
        let routed = server
            .message_coordinator
            .routed_player_ids(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.len(), 2);
        assert!(routed.contains(&player) && routed.contains(&fixture.survivor));
        server
            .message_coordinator
            .broadcast_to_room(&fixture.room_id, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
        for receiver in [&mut fixture.leaver_rx, &mut fixture.survivor_rx] {
            assert_next_message_matches(receiver, "original route remains live", |message| {
                matches!(message, ServerMessage::Pong)
            });
            assert!(drain_queued_messages(receiver).is_empty());
        }
    }
}

async fn expect_correlated_internal_operation_failure(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    operation_id: crate::protocol::RoomOperationId,
    context: &str,
) {
    let result = expect_correlated_terminal_operation_result(receiver, operation_id, context).await;
    assert!(matches!(
        result.as_ref(),
        crate::protocol::RoomOperationResult::OperationFailed {
            error_code: Some(ErrorCode::InternalError),
            ..
        }
    ));
}

async fn expect_correlated_terminal_operation_result(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    operation_id: crate::protocol::RoomOperationId,
    context: &str,
) -> Box<crate::protocol::RoomOperationResult> {
    timeout(Duration::from_secs(1), async {
        loop {
            let message = receiver
                .recv()
                .await
                .unwrap_or_else(|| panic!("{context}: response channel closed"));
            if let ServerMessage::RoomOperationResult {
                operation_id: received,
                result,
            } = message.as_ref()
            {
                if *received == operation_id {
                    return result.clone();
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{context}: correlated terminal response timed out"))
}

async fn assert_no_second_terminal_response(
    receiver: &mut mpsc::Receiver<Arc<ServerMessage>>,
    operation_id: crate::protocol::RoomOperationId,
    context: &str,
) {
    loop {
        match timeout(Duration::from_millis(50), receiver.recv()).await {
            Err(_) | Ok(None) => return,
            Ok(Some(message)) => {
                assert!(
                    !matches!(
                        message.as_ref(),
                        ServerMessage::RoomOperationResult {
                            operation_id: received,
                            ..
                        } if *received == operation_id
                    ),
                    "{context}: received a duplicate terminal response: {message:?}"
                );
            }
        }
    }
}

struct CorrelatedReconnectPanicFixture {
    server: Arc<EnhancedGameServer>,
    current_player_id: PlayerId,
    reconnect_player_id: PlayerId,
    room_id: RoomId,
    token: String,
    effective_player_id: Arc<RwLock<PlayerId>>,
    receiver: mpsc::Receiver<Arc<ServerMessage>>,
    peer_receiver: mpsc::Receiver<Arc<ServerMessage>>,
}

async fn correlated_reconnect_panic_fixture() -> CorrelatedReconnectPanicFixture {
    correlated_reconnect_panic_fixture_with_server(create_test_server().await).await
}

async fn correlated_reconnect_panic_fixture_with_server(
    server: Arc<EnhancedGameServer>,
) -> CorrelatedReconnectPanicFixture {
    let (reconnect_player_id, _old_receiver) =
        register_client(&server, "127.0.0.1:47997".parse().unwrap()).await;
    let (current_player_id, receiver) =
        register_client(&server, "127.0.0.1:47998".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "panic-reconnect".to_string(),
            Some("PNCRC1".to_string()),
            4,
            true,
            reconnect_player_id,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("reconnect fixture room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&reconnect_player_id, room.id)
        .await;
    let (peer_player_id, mut peer_receiver) =
        register_client(&server, "127.0.0.1:48003".parse().unwrap()).await;
    server
        .handle_join_room(
            &peer_player_id,
            "panic-reconnect".to_string(),
            Some("PNCRC1".to_string()),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let peer_baseline = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer join baseline arrives")
        .expect("peer join baseline channel remains open");
    assert!(matches!(
        peer_baseline.as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    let reconnecting_info = room
        .players
        .get(&reconnect_player_id)
        .cloned()
        .expect("room creator is present");
    let token = server
        .reconnection_manager()
        .expect("reconnection is enabled")
        .register_disconnection(
            reconnect_player_id,
            room.id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnect_player_id)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room.id, &reconnect_player_id)
        .await
        .expect("disconnect removes database membership");
    server
        .connection_manager
        .remove_client(&reconnect_player_id);
    server
        .message_coordinator
        .unregister_local_client(&reconnect_player_id)
        .await
        .expect("disconnect removes coordinator route");

    CorrelatedReconnectPanicFixture {
        server,
        current_player_id,
        reconnect_player_id,
        room_id: room.id,
        token,
        effective_player_id: Arc::new(RwLock::new(current_player_id)),
        receiver,
        peer_receiver,
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_join_panic_returns_terminal_internal_failure() {
    let server = create_test_server().await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:47994".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x47994);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinBeforeTerminal);

    server
        .handle_join_room_operation(
            &player_id,
            Some(operation_id),
            "panic-join".to_string(),
            None,
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    expect_correlated_internal_operation_failure(&mut receiver, operation_id, "join panic").await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_join_panic_after_admission_rolls_back_the_prepared_generation() {
    let server = create_test_server().await;
    let (creator_id, mut creator_receiver) =
        register_client(&server, "127.0.0.1:48008".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator_id,
            "panic-join-admission".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let creator_baseline = timeout(Duration::from_secs(1), creator_receiver.recv())
        .await
        .expect("creator baseline arrives")
        .expect("creator channel remains open");
    let (room_id, room_code) = match creator_baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => (payload.room_id, payload.room_code.clone()),
        other => panic!("expected creator RoomJoined, got {other:?}"),
    };

    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48009".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x48009);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterAdmission);
    server
        .handle_join_room_operation(
            &player_id,
            Some(operation_id),
            "panic-join-admission".to_string(),
            Some(room_code),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    expect_correlated_internal_operation_failure(
        &mut receiver,
        operation_id,
        "join admission panic",
    )
    .await;
    assert_eq!(server.get_client_room(&player_id).await, None);
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("rollback room lookup succeeds")
        .expect("incumbent room remains present");
    assert_eq!(room.players.len(), 1);
    assert!(room.players.contains_key(&creator_id));
    assert!(!room.players.contains_key(&player_id));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn created_room_panic_releases_code_lock_after_rollback() {
    let server = create_test_server().await;
    server.script_room_codes_for_test(["PNC001"]);
    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48324".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x48324);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterAdmission);
    server
        .handle_join_room_operation(
            &creator,
            Some(operation_id),
            "panic-new".into(),
            None,
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    expect_correlated_internal_operation_failure(&mut receiver, operation_id, "creator panic")
        .await;
    assert!(server
        .database
        .get_room("panic-new", "PNC001")
        .await
        .unwrap()
        .is_none());
    assert!(!server
        .distributed_lock
        .is_locked("room_join:panic-new:PNC001")
        .await
        .unwrap());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_leave_panic_returns_terminal_internal_failure() {
    let server = create_test_server().await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:47995".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x47995);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::LeaveBeforeTerminal);

    server
        .leave_room_operation(&player_id, Some(operation_id))
        .await;

    expect_correlated_internal_operation_failure(&mut receiver, operation_id, "leave panic").await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_leave_event_panic_with_fallback_failure_has_one_terminal_and_lifecycle() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::AuthorityBroadcastFailure,
    ));
    let server = create_test_server_with_message_coordinator(
        ServerConfig::default(),
        Arc::clone(&coordinator) as Arc<dyn MessageCoordinator>,
    )
    .await;
    coordinator.attach_server(&server);
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48004".parse().unwrap()).await;
    server
        .handle_join_room(
            &player_id,
            "panic-leave-event".to_string(),
            None,
            "leaver".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let join_baseline = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join baseline arrives")
        .expect("join baseline channel remains open");
    let room_code = match join_baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("expected leaver RoomJoined, got {other:?}"),
    };
    let (peer_id, mut peer_receiver) =
        register_client(&server, "127.0.0.1:48006".parse().unwrap()).await;
    server
        .handle_join_room(
            &peer_id,
            "panic-leave-event".to_string(),
            Some(room_code),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let peer_baseline = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer baseline arrives")
        .expect("peer channel remains open");
    assert!(matches!(
        peer_baseline.as_ref(),
        ServerMessage::RoomJoined(_)
    ));

    let operation_id = uuid::Uuid::from_u128(0x48004);
    server
        .panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::LeaveJobBeforeTerminal);
    server
        .leave_room_operation(&player_id, Some(operation_id))
        .await;

    expect_correlated_internal_operation_failure(
        &mut receiver,
        operation_id,
        "leave event-job panic",
    )
    .await;
    let mut saw_left = false;
    let mut saw_authority = false;
    timeout(Duration::from_secs(1), async {
        while !saw_left || !saw_authority {
            let message = peer_receiver
                .recv()
                .await
                .expect("peer channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == player_id => saw_left = true,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                } => {
                    assert!(saw_left, "authority clear must follow PlayerLeft");
                    saw_authority = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("peer observes repaired leave lifecycle");
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Acquire),
        1,
        "outer recovery must resume after the committed PlayerLeft stage"
    );
    assert_no_second_terminal_response(&mut receiver, operation_id, "leave fallback failure").await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_leave_repairs_an_ordinary_authority_publication_failure_in_lane() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::AuthorityBroadcastFailure,
    ));
    let server = create_test_server_with_message_coordinator(
        ServerConfig::default(),
        Arc::clone(&coordinator) as Arc<dyn MessageCoordinator>,
    )
    .await;
    coordinator.attach_server(&server);
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48010".parse().unwrap()).await;
    server
        .handle_join_room(
            &player_id,
            "authority-leave-failure".to_string(),
            None,
            "leaver".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room_code = match timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("leaver baseline arrives")
        .expect("leaver channel remains open")
        .as_ref()
    {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("expected leaver RoomJoined, got {other:?}"),
    };
    let (peer_id, mut peer_receiver) =
        register_client(&server, "127.0.0.1:48011".parse().unwrap()).await;
    server
        .handle_join_room(
            &peer_id,
            "authority-leave-failure".to_string(),
            Some(room_code),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let peer_baseline = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer baseline arrives")
        .expect("peer channel remains open");
    assert!(matches!(
        peer_baseline.as_ref(),
        ServerMessage::RoomJoined(_)
    ));

    let operation_id = uuid::Uuid::from_u128(0x48010);
    server
        .leave_room_operation(&player_id, Some(operation_id))
        .await;
    let result = expect_correlated_terminal_operation_result(
        &mut receiver,
        operation_id,
        "ordinary authority publication failure",
    )
    .await;
    assert!(matches!(
        result.as_ref(),
        crate::protocol::RoomOperationResult::RoomLeft
    ));
    let mut saw_left = false;
    timeout(Duration::from_secs(1), async {
        loop {
            let message = peer_receiver
                .recv()
                .await
                .expect("peer channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == player_id => saw_left = true,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                } => {
                    assert!(saw_left, "authority clear must follow PlayerLeft");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("peer observes recovered authority lifecycle");
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Acquire),
        1
    );
    assert_no_second_terminal_response(&mut receiver, operation_id, "authority recovery").await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_reconnect_panic_returns_terminal_internal_failure() {
    let server = create_test_server().await;
    let (current_player_id, mut receiver) =
        register_client(&server, "127.0.0.1:47996".parse().unwrap()).await;
    let reconnect_player_id = PlayerId::new_v4();
    let room_id = RoomId::new_v4();
    let operation_id = uuid::Uuid::from_u128(0x47996);
    let effective_player_id = Arc::new(RwLock::new(current_player_id));
    server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectBeforeReassignment,
    );

    assert!(
        !server
            .handle_reconnect_with_identity_operation(
                &current_player_id,
                &reconnect_player_id,
                &room_id,
                "unused-test-token",
                effective_player_id,
                Some(operation_id),
            )
            .await
    );

    expect_correlated_internal_operation_failure(&mut receiver, operation_id, "reconnect panic")
        .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_reconnect_panic_after_identity_move_uses_the_still_routed_identity() {
    let mut fixture = correlated_reconnect_panic_fixture().await;
    let operation_id = uuid::Uuid::from_u128(0x47999);
    fixture.server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectAfterReassignment,
    );

    assert!(
        !fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&fixture.effective_player_id),
                Some(operation_id),
            )
            .await
    );
    assert_eq!(
        *fixture.effective_player_id.read().await,
        fixture.current_player_id,
        "panic recovery must restore the websocket's transient identity"
    );
    assert!(fixture
        .server
        .connection_manager
        .has_client(&fixture.current_player_id));
    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.reconnect_player_id));
    let room = fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .expect("rollback room lookup succeeds")
        .expect("rollback room remains present");
    assert!(!room.players.contains_key(&fixture.reconnect_player_id));
    let reconnection_manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection is enabled");
    assert!(
        reconnection_manager
            .has_pending_reconnection(&fixture.reconnect_player_id)
            .await
    );
    let retry_claim = reconnection_manager
        .claim_reconnection(
            &PlayerId::new_v4(),
            &fixture.reconnect_player_id,
            &fixture.room_id,
            &fixture.token,
        )
        .await
        .expect("panic rollback releases the claim for a fresh retry");
    assert!(
        reconnection_manager
            .release_reconnection_claim(&retry_claim)
            .await
    );
    expect_correlated_internal_operation_failure(
        &mut fixture.receiver,
        operation_id,
        "mid-reassignment reconnect panic",
    )
    .await;
}

/// A panic in the in-task unwind supervisor must not strand the reserved
/// reconnect claim: claimed records are exempt from every expiry surface, so
/// a stranded claim would answer `AlreadyInProgress` until restart (#738).
/// The supervisor's own `catch_unwind` fallback releases the claim directly.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn supervisor_panic_still_releases_the_reconnect_claim_for_a_fresh_retry() {
    let fixture = correlated_reconnect_panic_fixture().await;
    let operation_id = uuid::Uuid::from_u128(0x48200);
    fixture.server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectAfterReassignment,
    );
    fixture.server.panic_owned_room_supervisor_for_test();

    assert!(
        !fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&fixture.effective_player_id),
                Some(operation_id),
            )
            .await
    );

    let reconnection_manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection is enabled");
    assert!(
        reconnection_manager
            .has_pending_reconnection(&fixture.reconnect_player_id)
            .await
    );
    let retry_claim = reconnection_manager
        .claim_reconnection(
            &PlayerId::new_v4(),
            &fixture.reconnect_player_id,
            &fixture.room_id,
            &fixture.token,
        )
        .await
        .expect("the supervisor-panic fallback releases the claim for a fresh retry");
    assert!(
        reconnection_manager
            .release_reconnection_claim(&retry_claim)
            .await
    );
}

/// #1590: an uncommitted restored identity must be rolled back before retry.
#[tokio::test(start_paused = true)]
async fn reconnect_supervisor_panic_restores_a_retryable_live_webrtc_identity() {
    assert_reconnect_supervisor_rollback_allows_live_webrtc_retry(false, false, true).await;
}

#[tokio::test(start_paused = true)]
async fn reconnect_route_rollback_panic_preserves_live_webrtc_retry() {
    assert_reconnect_supervisor_rollback_allows_live_webrtc_retry(true, false, true).await;
}

/// #1590: repeated storage panics cannot strand an uncommitted reconnect claim.
#[tokio::test(start_paused = true)]
async fn reconnect_storage_rollback_panics_preserve_live_webrtc_retry() {
    assert_reconnect_supervisor_rollback_allows_live_webrtc_retry(false, true, false).await;
}

/// #1590: the final supervisor also releases claims after repeated storage panics.
#[tokio::test(start_paused = true)]
async fn reconnect_final_supervisor_storage_panics_preserve_live_webrtc_retry() {
    assert_reconnect_supervisor_rollback_allows_live_webrtc_retry(false, true, true).await;
}

/// Require a complete P2P retry after either unwind supervisor encounters rollback failure.
async fn assert_reconnect_supervisor_rollback_allows_live_webrtc_retry(
    route_panics: bool,
    storage_panics: bool,
    supervisor_panics: bool,
) {
    use crate::protocol::{Topology, Transport};
    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnknownRouting));
    let mut wrapper = DrainAfterCreateDatabase::new(create_test_database().await);
    wrapper.trigger_drain_after_create = false;
    let database = Arc::new(wrapper);
    let server = if storage_panics {
        create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await
    } else if route_panics {
        create_test_server_with_message_coordinator(ServerConfig::default(), coordinator.clone())
            .await
    } else {
        create_test_server().await
    };
    let mut fixture = correlated_reconnect_panic_fixture_with_server(server).await;
    let room = fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    let peer = *room.players.keys().next().unwrap();
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    };
    fixture.server.set_client_protocol(&peer, protocol.clone());
    fixture
        .server
        .set_client_protocol(&fixture.current_player_id, protocol);
    fixture.server.handle_player_ready(&peer).await;
    fixture.server.handle_start_game(&peer).await;
    drain_queued_messages(&mut fixture.peer_receiver);
    fixture.server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectAfterReassignment,
    );
    if storage_panics {
        database
            .panic_rollback_always
            .store(true, Ordering::Release);
    }
    if supervisor_panics {
        fixture.server.panic_owned_room_supervisor_for_test();
    }
    if route_panics {
        *coordinator.panic_alias_unregister.lock().unwrap() =
            Some((fixture.reconnect_player_id, 1));
    }

    assert!(
        !fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&fixture.effective_player_id),
                None,
            )
            .await
    );
    if storage_panics {
        database
            .panic_rollback_always
            .store(false, Ordering::Release);
        let manager = fixture.server.reconnection_manager().unwrap();
        let claim = manager
            .claim_reconnection(
                &PlayerId::new_v4(),
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
            )
            .await
            .expect("storage rollback panic must release the claim");
        assert!(manager.release_reconnection_claim(&claim).await);
        assert_eq!(
            fixture
                .server
                .cleanup_pending_durable_player_detaches()
                .await,
            1
        );
    }
    if route_panics {
        assert_eq!(
            coordinator
                .panic_alias_unregister
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .1,
            0,
            "the rollback must reach the injected routing failure"
        );
    }
    assert_eq!(
        *fixture.effective_player_id.read().await,
        fixture.current_player_id,
        "the failed attempt must restore its socket identity before permitting retry"
    );
    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.reconnect_player_id));
    assert!(!fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap()
        .players
        .contains_key(&fixture.reconnect_player_id));
    for message in drain_queued_messages(&mut fixture.receiver) {
        assert!(
            !matches!(
                message.as_ref(),
                ServerMessage::Reconnected(_) | ServerMessage::SessionPlan(_)
            ),
            "an uncommitted attempt cannot publish a baseline or actor plan"
        );
    }
    for message in drain_queued_messages(&mut fixture.peer_receiver) {
        assert!(
            !matches!(
                message.as_ref(),
                ServerMessage::PlayerReconnected { .. } | ServerMessage::SessionPlan(_)
            ),
            "an uncommitted attempt cannot publish membership or peer plans"
        );
    }
    assert!(
        fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&fixture.effective_player_id),
                None,
            )
            .await,
        "a complete reconnect, rather than only a manager claim, must retry"
    );
    let mut saw_baseline = false;
    let mut actor_plan = None;
    for message in drain_queued_messages(&mut fixture.receiver) {
        match message.as_ref() {
            ServerMessage::Reconnected(payload) => {
                assert!(payload
                    .current_players
                    .iter()
                    .any(|player| player.id == peer));
                saw_baseline = true;
            }
            ServerMessage::SessionPlan(plan) => {
                assert!(saw_baseline, "the baseline must precede the restored plan");
                actor_plan = Some(plan.clone());
            }
            _ => {}
        }
    }
    assert!(saw_baseline);
    let actor_plan = actor_plan.expect("the retried actor gets a P2P plan");
    assert_eq!(
        (actor_plan.topology, actor_plan.transport),
        (Topology::Mesh, Transport::WebRtc)
    );
    assert!(actor_plan
        .peers
        .iter()
        .any(|member| member.player_id == peer));
    let mut incumbent_plan = None;
    for message in drain_queued_messages(&mut fixture.peer_receiver) {
        if let ServerMessage::SessionPlan(plan) = message.as_ref() {
            incumbent_plan = Some(plan.clone());
        }
    }
    let incumbent_plan = incumbent_plan.expect("the incumbent gets the repaired P2P plan");
    assert_eq!(incumbent_plan.generation, actor_plan.generation);
    assert!(incumbent_plan
        .peers
        .iter()
        .any(|member| member.player_id == fixture.reconnect_player_id));
    fixture
        .server
        .handle_signal_in_generation(
            &fixture.reconnect_player_id,
            peer,
            actor_plan.generation,
            serde_json::json!({"candidate": "restored-live-peer"}),
        )
        .await;
    let signal = timeout(Duration::from_secs(1), fixture.peer_receiver.recv())
        .await
        .expect("the restored route relays signals before the deadline")
        .expect("the restored route remains open");
    assert!(
        matches!(signal.as_ref(), ServerMessage::Signal { from, generation, .. }
        if *from == fixture.reconnect_player_id && *generation == actor_plan.generation)
    );
}

/// When the terminal response was already committed, the one-time token is
/// spent: the supervisor-panic fallback must complete (consume) the record,
/// not release it — a released record would keep the token valid for a
/// retry that re-restores an already-delivered session (PR #743 review).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn supervisor_panic_after_terminal_consumes_the_delivered_token() {
    let fixture = correlated_reconnect_panic_fixture().await;
    let operation_id = uuid::Uuid::from_u128(0x48201);
    fixture
        .server
        .panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::ReconnectAfterTerminal);
    fixture.server.panic_owned_room_supervisor_for_test();

    assert!(
        !fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&fixture.effective_player_id),
                Some(operation_id),
            )
            .await
    );

    let reconnection_manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection is enabled");
    timeout(Duration::from_secs(1), async {
        while fixture
            .server
            .connection_manager
            .has_client(&fixture.reconnect_player_id)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the incomplete reconnect generation must terminate");
    assert!(
        reconnection_manager
            .validate_reconnection(
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
            )
            .await
            .is_err(),
        "the delivered token must not reopen after a supervisor panic"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_leave_retains_room_gate_across_outer_completion_failure() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::SpectatorLeftSend,
    ));
    let server = create_test_server_with_message_coordinator(
        ServerConfig::default(),
        Arc::clone(&coordinator) as Arc<dyn MessageCoordinator>,
    )
    .await;
    coordinator.attach_server(&server);
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48013".parse().unwrap()).await;
    server
        .handle_join_room(
            &player_id,
            "outer-leave-failure".to_string(),
            None,
            "leaver".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room_code = match timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("leaver baseline arrives")
        .expect("leaver channel remains open")
        .as_ref()
    {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("expected leaver RoomJoined, got {other:?}"),
    };
    let room_id = server
        .get_client_room(&player_id)
        .await
        .expect("leaver is routed to the room");
    let (peer_id, mut peer_receiver) =
        register_client(&server, "127.0.0.1:48014".parse().unwrap()).await;
    server
        .handle_join_room(
            &peer_id,
            "outer-leave-failure".to_string(),
            Some(room_code),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let peer_baseline = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer baseline arrives")
        .expect("peer channel remains open");
    assert!(matches!(
        peer_baseline.as_ref(),
        ServerMessage::RoomJoined(_)
    ));

    coordinator
        .fail_next_room_event_completion
        .store(true, Ordering::Release);
    coordinator
        .pause_next_player_left_broadcast
        .store(true, Ordering::Release);
    let operation_id = uuid::Uuid::from_u128(0x48013);
    let mut leave = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .leave_room_operation(&player_id, Some(operation_id))
                .await;
        }
    });
    timeout(
        Duration::from_secs(1),
        coordinator.room_event_guard_released.notified(),
    )
    .await
    .expect("injected completion drops the FIFO job's guard");

    let sequencer = Arc::clone(&coordinator.room_events);
    let mut waiting_mutation = tokio::spawn(async move { sequencer.lock(room_id).await });
    assert!(
        timeout(Duration::from_millis(25), &mut waiting_mutation)
            .await
            .is_err(),
        "outer leave recovery must retain the exact room gate"
    );

    coordinator.resume_failed_room_event.notify_one();
    timeout(
        Duration::from_secs(1),
        coordinator.player_left_broadcast_started.notified(),
    )
    .await
    .expect("outer recovery reaches the PlayerLeft fallback");
    assert!(
        timeout(Duration::from_millis(25), &mut waiting_mutation)
            .await
            .is_err(),
        "outer leave recovery must retain the room gate through fallback publication"
    );
    coordinator.resume_player_left_broadcast.notify_one();
    let acquired = timeout(Duration::from_secs(1), waiting_mutation)
        .await
        .expect("later mutation acquires after recovery")
        .expect("later mutation task remains healthy");
    drop(acquired);
    timeout(Duration::from_secs(1), &mut leave)
        .await
        .expect("leave recovery completes")
        .expect("leave task remains healthy");

    expect_correlated_internal_operation_failure(
        &mut receiver,
        operation_id,
        "outer leave completion failure",
    )
    .await;
    let mut saw_left = false;
    timeout(Duration::from_secs(1), async {
        loop {
            let message = peer_receiver
                .recv()
                .await
                .expect("peer channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == player_id => saw_left = true,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                } => {
                    assert!(saw_left, "authority clear must follow PlayerLeft");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("peer observes leave recovery before the room gate opens");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_join_panic_after_terminal_does_not_send_a_second_result() {
    let server = create_test_server().await;
    let (creator_id, mut creator_receiver) =
        register_client(&server, "127.0.0.1:48005".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator_id,
            "post-terminal-join".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let creator_baseline = timeout(Duration::from_secs(1), creator_receiver.recv())
        .await
        .expect("creator baseline arrives")
        .expect("creator channel remains open");
    let room_code = match creator_baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("expected creator RoomJoined, got {other:?}"),
    };
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48000".parse().unwrap()).await;
    let operation_id = uuid::Uuid::from_u128(0x48000);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterTerminal);

    server
        .handle_join_room_operation(
            &player_id,
            Some(operation_id),
            "post-terminal-join".to_string(),
            Some(room_code),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let result = expect_correlated_terminal_operation_result(
        &mut receiver,
        operation_id,
        "post-terminal join panic",
    )
    .await;
    let room_id = match result.as_ref() {
        crate::protocol::RoomOperationResult::RoomJoined(payload) => payload.room_id,
        other => panic!("expected RoomJoined, got {other:?}"),
    };
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("repaired join room lookup succeeds")
        .expect("repaired join room remains present");
    assert!(
        !room.players.contains_key(&player_id),
        "a panic before lifecycle publication must terminate the partial generation"
    );
    let mut saw_joined = false;
    let mut saw_left = false;
    timeout(Duration::from_secs(1), async {
        while !saw_joined || !saw_left {
            let message = creator_receiver
                .recv()
                .await
                .expect("creator channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerJoined { player } if player.id == player_id => {
                    assert_eq!(
                        (player.epoch, player.seq),
                        (Some(1), Some(0)),
                        "repaired v3 join must carry its epoch and relay tail"
                    );
                    saw_joined = true;
                }
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == player_id => {
                    assert!(
                        saw_joined,
                        "repair must publish opening before terminal lifecycle"
                    );
                    saw_left = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("incumbent observes repaired join lifecycle");
    assert_no_second_terminal_response(&mut receiver, operation_id, "post-terminal join panic")
        .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_leave_panic_after_terminal_does_not_send_a_second_result() {
    let server = create_test_server().await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48001".parse().unwrap()).await;
    server
        .handle_join_room(
            &player_id,
            "post-terminal-leave".to_string(),
            None,
            "leaver".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let join_baseline = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join baseline arrives")
        .expect("join baseline channel remains open");
    let room_code = match join_baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => payload.room_code.clone(),
        other => panic!("expected leaver RoomJoined, got {other:?}"),
    };
    let (peer_id, mut peer_receiver) =
        register_client(&server, "127.0.0.1:48007".parse().unwrap()).await;
    server
        .handle_join_room(
            &peer_id,
            "post-terminal-leave".to_string(),
            Some(room_code),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let peer_baseline = timeout(Duration::from_secs(1), peer_receiver.recv())
        .await
        .expect("peer baseline arrives")
        .expect("peer channel remains open");
    assert!(matches!(
        peer_baseline.as_ref(),
        ServerMessage::RoomJoined(_)
    ));

    let operation_id = uuid::Uuid::from_u128(0x48001);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::LeaveJobAfterTerminal);
    server
        .leave_room_operation(&player_id, Some(operation_id))
        .await;

    let result = expect_correlated_terminal_operation_result(
        &mut receiver,
        operation_id,
        "post-terminal leave panic",
    )
    .await;
    assert!(matches!(
        result.as_ref(),
        crate::protocol::RoomOperationResult::RoomLeft
    ));
    let mut saw_left = false;
    let mut saw_authority = false;
    timeout(Duration::from_secs(1), async {
        while !saw_left || !saw_authority {
            let message = peer_receiver
                .recv()
                .await
                .expect("peer channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == player_id => saw_left = true,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                } => {
                    assert!(saw_left, "authority clear must follow PlayerLeft");
                    saw_authority = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("peer observes repaired leave lifecycle");
    assert_no_second_terminal_response(&mut receiver, operation_id, "post-terminal leave panic")
        .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn correlated_reconnect_panic_after_terminal_does_not_send_a_second_result() {
    let mut fixture = correlated_reconnect_panic_fixture().await;
    let operation_id = uuid::Uuid::from_u128(0x48002);
    fixture
        .server
        .panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::ReconnectAfterTerminal);

    let effective_player_id = Arc::clone(&fixture.effective_player_id);
    assert!(
        fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                Arc::clone(&effective_player_id),
                Some(operation_id),
            )
            .await
    );
    assert_eq!(
        *effective_player_id.read().await,
        fixture.reconnect_player_id,
        "a delivered reconnect remains the websocket's active identity"
    );
    assert!(
        fixture
            .server
            .reconnection_manager()
            .expect("reconnection is enabled")
            .validate_reconnection(
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
            )
            .await
            .is_err(),
        "a delivered reconnect must consume the token used by its claim"
    );
    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.current_player_id));
    assert!(
        !fixture
            .server
            .connection_manager
            .has_client(&fixture.reconnect_player_id),
        "publication repair terminates the incomplete reconnect generation"
    );
    let room = fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .expect("repaired reconnect room lookup succeeds")
        .expect("repaired reconnect room remains present");
    assert!(
        !room.players.contains_key(&fixture.reconnect_player_id),
        "a panic before peer publication must terminate the partial generation"
    );
    let mut saw_reconnected = false;
    let mut saw_left = false;
    timeout(Duration::from_secs(1), async {
        while !saw_reconnected || !saw_left {
            let message = fixture
                .peer_receiver
                .recv()
                .await
                .expect("peer channel remains open");
            match message.as_ref() {
                ServerMessage::PlayerReconnected { player_id, .. }
                    if *player_id == fixture.reconnect_player_id =>
                {
                    saw_reconnected = true;
                }
                ServerMessage::PlayerLeft {
                    player_id: departed,
                    ..
                } if *departed == fixture.reconnect_player_id => {
                    assert!(
                        saw_reconnected,
                        "repair must publish PlayerReconnected before PlayerLeft"
                    );
                    saw_left = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("peer observes the completed reconnect lifecycle");
    let result = expect_correlated_terminal_operation_result(
        &mut fixture.receiver,
        operation_id,
        "post-terminal reconnect panic",
    )
    .await;
    assert!(matches!(
        result.as_ref(),
        crate::protocol::RoomOperationResult::Reconnected(_)
    ));
    assert_no_second_terminal_response(
        &mut fixture.receiver,
        operation_id,
        "post-terminal reconnect panic",
    )
    .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stalled_incumbent_does_not_hide_fresh_join_or_evict_healthy_peers() {
    const SLOW_CONSUMER_TIMEOUT_MS: u64 = 5_000;
    const SLOW_CONSUMER_TIMEOUT: Duration = Duration::from_millis(SLOW_CONSUMER_TIMEOUT_MS);
    const ROOM_CODE: &str = "STLJ01";
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: false,
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: SLOW_CONSUMER_TIMEOUT_MS,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;

    async fn register_with_close(
        server: &EnhancedGameServer,
        capacity: usize,
        port: u16,
    ) -> (
        PlayerId,
        mpsc::Sender<Arc<ServerMessage>>,
        mpsc::Receiver<Arc<ServerMessage>>,
        crate::coordination::ConnectionCloseListener,
    ) {
        let (sender, receiver) = mpsc::channel(capacity);
        let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
        let player = server
            .register_client_with_close(
                sender.clone(),
                close,
                format!("127.0.0.1:{port}").parse().unwrap(),
            )
            .await
            .expect("client registration succeeds");
        (player, sender, receiver, listener)
    }

    async fn join(
        server: &Arc<EnhancedGameServer>,
        player: &PlayerId,
        name: &str,
        room_code: &str,
    ) {
        server
            .handle_join_room(
                player,
                "stalled-join".to_string(),
                Some(room_code.to_string()),
                name.to_string(),
                Some(8),
                Some(false),
                None,
                None,
                None,
            )
            .await;
    }

    fn assert_player_matches(actual: &PlayerInfo, expected: &PlayerInfo, context: &str) {
        assert_eq!(actual.id, expected.id, "{context}: id");
        assert_eq!(actual.name, expected.name, "{context}: name");
        assert_eq!(
            actual.is_authority, expected.is_authority,
            "{context}: authority"
        );
        assert_eq!(actual.is_ready, expected.is_ready, "{context}: readiness");
        assert_eq!(
            serde_json::to_value(&actual.connection_info).expect("serialize actual metadata"),
            serde_json::to_value(&expected.connection_info).expect("serialize expected metadata"),
            "{context}: connection metadata"
        );
        assert_eq!(actual.region_id, expected.region_id, "{context}: region");
    }

    let (healthy_a, _healthy_a_tx, mut healthy_a_rx, healthy_a_close) =
        register_with_close(&server, 8, 47970).await;
    let (healthy_b, _healthy_b_tx, mut healthy_b_rx, healthy_b_close) =
        register_with_close(&server, 8, 47971).await;
    let (stalled, stalled_tx, mut stalled_rx, stalled_close) =
        register_with_close(&server, 1, 47972).await;

    join(&server, &healthy_a, "healthy-a", ROOM_CODE).await;
    join(&server, &healthy_b, "healthy-b", ROOM_CODE).await;
    join(&server, &stalled, "stalled", ROOM_CODE).await;
    let room_id = server
        .get_client_room(&healthy_a)
        .await
        .expect("creator is routed to the room");
    drain_queued_messages(&mut healthy_a_rx);
    drain_queued_messages(&mut healthy_b_rx);
    drain_queued_messages(&mut stalled_rx);
    stalled_tx
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("the held receiver's only slot is full");
    let delivery_before = (
        server
            .metrics
            .websocket_delivery_attempts
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_messages_dropped
            .load(Ordering::Relaxed),
    );

    let (fresh, _fresh_tx, mut fresh_rx, fresh_close) =
        register_with_close(&server, 8, 47973).await;
    let mut fresh_join = tokio::spawn({
        let server = Arc::clone(&server);
        async move { join(&server, &fresh, "fresh", ROOM_CODE).await }
    });

    for _ in 0..10_000 {
        if server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            > 0
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed),
        1,
        "the fresh join must demonstrably wait on the full incumbent route"
    );
    assert!(
        !fresh_join.is_finished(),
        "the room-wide PlayerJoined publication remains gated before the deadline"
    );

    let baseline = fresh_rx
        .try_recv()
        .expect("fresh RoomJoined baseline commits before incumbent publication");
    let ServerMessage::RoomJoined(payload) = baseline.as_ref() else {
        panic!("fresh client expected RoomJoined, got {baseline:?}");
    };
    let authoritative_room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("read authoritative room")
        .expect("room exists during fresh baseline");
    assert_eq!(payload.room_id, room_id);
    assert_eq!(payload.room_code, authoritative_room.code);
    assert_eq!(payload.player_id, fresh);
    assert_eq!(payload.game_name, authoritative_room.game_name);
    assert_eq!(payload.max_players, authoritative_room.max_players);
    assert_eq!(
        payload.supports_authority,
        authoritative_room.supports_authority
    );
    assert_eq!(
        payload.is_authority,
        authoritative_room.authority_player == Some(fresh)
    );
    assert_eq!(payload.lobby_state, authoritative_room.lobby_state);
    let mut baseline_ready = payload.ready_players.clone();
    baseline_ready.sort_unstable();
    let mut authoritative_ready = authoritative_room.ready_players.clone();
    authoritative_ready.sort_unstable();
    assert_eq!(baseline_ready, authoritative_ready);
    assert_eq!(payload.relay_type, authoritative_room.relay_type);
    assert!(payload.current_spectators.is_empty());
    assert!(payload.ice_servers.is_empty());
    assert_eq!(payload.reconnection_token, None);
    let mut baseline_players: Vec<PlayerId> = payload
        .current_players
        .iter()
        .map(|player| player.id)
        .collect();
    baseline_players.sort_unstable();
    let mut expected_players = vec![healthy_a, healthy_b, stalled, fresh];
    expected_players.sort_unstable();
    assert_eq!(
        baseline_players, expected_players,
        "fresh baseline must name the exact authoritative membership"
    );
    for player in &payload.current_players {
        let stored = authoritative_room
            .players
            .get(&player.id)
            .expect("baseline player exists in authoritative room");
        assert_player_matches(player, stored, "RoomJoined current player");
        assert_eq!(
            player.connected_at, stored.connected_at,
            "RoomJoined current player: connected_at"
        );
        assert_eq!(
            player.epoch, stored.epoch,
            "RoomJoined current player: epoch"
        );
        assert_eq!(
            player.seq, stored.seq,
            "RoomJoined current player: sequence"
        );
    }
    assert_no_queued_message(&mut fresh_rx, "fresh client receives only its baseline");

    let mut database_players: Vec<PlayerId> = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("read authoritative room membership")
        .into_iter()
        .map(|player| player.id)
        .collect();
    database_players.sort_unstable();
    assert_eq!(database_players, expected_players);
    let routed = server
        .message_coordinator
        .routed_player_ids(&room_id)
        .await
        .expect("read local routing membership")
        .expect("in-memory routing returns a membership set");
    assert_eq!(routed, expected_players);
    assert_eq!(server.get_client_room(&fresh).await, Some(room_id));
    assert_no_queued_message(
        &mut healthy_a_rx,
        "healthy-a publication is held by the all-member reservation",
    );
    assert_no_queued_message(
        &mut healthy_b_rx,
        "healthy-b publication is held by the all-member reservation",
    );
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(healthy_a_close.requested_reason(), None);
    assert_eq!(healthy_b_close.requested_reason(), None);
    assert_eq!(stalled_close.requested_reason(), None);
    assert_eq!(fresh_close.requested_reason(), None);

    tokio::time::advance(SLOW_CONSUMER_TIMEOUT - Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0,
        "the stalled incumbent is not evicted before the exact deadline"
    );
    assert!(!fresh_join.is_finished());

    tokio::time::advance(Duration::from_millis(1)).await;
    for _ in 0..10_000 {
        if fresh_join.is_finished()
            && server
                .metrics
                .websocket_slow_consumer_disconnects
                .load(Ordering::Relaxed)
                == 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    timeout(Duration::from_secs(1), &mut fresh_join)
        .await
        .expect("fresh join completes after the stalled route is pruned")
        .expect("fresh join task does not panic");
    assert_eq!(
        stalled_close.requested_reason(),
        Some(crate::coordination::CloseReason::SlowConsumer)
    );
    assert_eq!(healthy_a_close.requested_reason(), None);
    assert_eq!(healthy_b_close.requested_reason(), None);
    assert_eq!(fresh_close.requested_reason(), None);

    let mut published_fresh = Vec::new();
    let expected_fresh = authoritative_room
        .players
        .get(&fresh)
        .expect("fresh player exists in authoritative room");
    for (name, receiver) in [
        ("healthy-a", &mut healthy_a_rx),
        ("healthy-b", &mut healthy_b_rx),
    ] {
        let published = receiver
            .try_recv()
            .unwrap_or_else(|error| panic!("{name}: expected PlayerJoined, got {error:?}"));
        let ServerMessage::PlayerJoined { player } = published.as_ref() else {
            panic!("{name}: expected PlayerJoined, got {published:?}");
        };
        assert_player_matches(player, expected_fresh, &format!("{name} PlayerJoined"));
        assert_eq!(
            player.connected_at, expected_fresh.connected_at,
            "{name} PlayerJoined: connected_at"
        );
        let authoritative_stamp = server
            .connection_manager
            .current_relay_stamp_in_room(&fresh, &room_id)
            .expect("fresh routing stamp remains authoritative");
        assert_eq!(
            player.epoch,
            Some(authoritative_stamp.epoch),
            "{name} PlayerJoined: epoch"
        );
        assert_eq!(
            player.seq,
            Some(authoritative_stamp.seq),
            "{name} PlayerJoined: sequence"
        );
        published_fresh.push(player.clone());
        assert_no_queued_message(
            receiver,
            &format!("{name} receives PlayerJoined exactly once"),
        );
    }
    assert_player_matches(
        published_fresh.first().expect("first healthy publication"),
        published_fresh.get(1).expect("second healthy publication"),
        "healthy incumbents receive identical PlayerJoined",
    );
    assert_eq!(
        serde_json::to_value(published_fresh.first().expect("first healthy publication"))
            .expect("serialize first healthy publication"),
        serde_json::to_value(published_fresh.get(1).expect("second healthy publication"))
            .expect("serialize second healthy publication"),
        "healthy incumbents receive identical PlayerJoined"
    );
    assert_next_message_matches(
        &mut stalled_rx,
        "stalled queue retains its held item",
        |message| matches!(message, ServerMessage::Pong),
    );
    assert_no_queued_message(
        &mut stalled_rx,
        "stalled incumbent never receives the committed PlayerJoined",
    );
    let routed_after_prune = server
        .message_coordinator
        .routed_player_ids(&room_id)
        .await
        .expect("read routing after slow-consumer prune")
        .expect("in-memory routing returns a membership set");
    let mut expected_survivors = vec![healthy_a, healthy_b, fresh];
    expected_survivors.sort_unstable();
    assert_eq!(routed_after_prune, expected_survivors);
    let delivery_after = (
        server
            .metrics
            .websocket_delivery_attempts
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_enqueued
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_canceled
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_deliveries_channel_closed
            .load(Ordering::Relaxed),
        server
            .metrics
            .websocket_messages_dropped
            .load(Ordering::Relaxed),
    );
    let delivery_delta = (
        delivery_after.0 - delivery_before.0,
        delivery_after.1 - delivery_before.1,
        delivery_after.2 - delivery_before.2,
        delivery_after.3 - delivery_before.3,
        delivery_after.4 - delivery_before.4,
    );
    assert_eq!(
        delivery_delta,
        (6, 3, 2, 0, 1),
        "baseline + canceled first reservation + survivor retry have an exact ledger"
    );
    assert_eq!(
        delivery_delta.0,
        delivery_delta.1 + delivery_delta.2 + delivery_delta.3 + delivery_delta.4,
        "every delivery attempt has exactly one terminal outcome"
    );

    server.unregister_client(&stalled).await;
    let mut final_database_players: Vec<PlayerId> = server
        .database
        .get_room_players(&room_id)
        .await
        .expect("read membership after socket teardown")
        .into_iter()
        .map(|player| player.id)
        .collect();
    final_database_players.sort_unstable();
    assert_eq!(final_database_players, expected_survivors);
    assert_eq!(
        server
            .message_coordinator
            .routed_player_ids(&room_id)
            .await
            .expect("read final routing membership")
            .expect("in-memory routing returns a membership set"),
        expected_survivors
    );
    assert_eq!(server.get_client_room(&stalled).await, None);
    assert!(!server.connection_manager.has_client(&stalled));
    assert_eq!(server.metrics.players_joined.load(Ordering::Relaxed), 4);
    assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 1);
    assert_eq!(
        server.metrics.players_joined.load(Ordering::Relaxed)
            - server.metrics.players_left.load(Ordering::Relaxed),
        3,
        "joined-minus-left conserves the exact surviving membership"
    );
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborting_leave_while_ack_is_backpressured_still_publishes_terminal_event() {
    let server = create_test_server().await;
    let (leaver_sender, mut leaver_rx) = mpsc::channel(1);
    let fill_sender = leaver_sender.clone();
    let leaver = server
        .connection_manager
        .register_client(
            leaver_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47993".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("leaver registration succeeds");
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:47994".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "owned-leave".to_string(),
            Some("OWNLV1".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot leave acknowledgement queue");

    let leave = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { server.leave_room(&leaver).await })
    };
    wait_for_backpressure_event(&server).await;
    leave.abort();
    leave
        .await
        .expect_err("test aborts the request future after terminal unroute");

    assert!(matches!(
        leaver_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let acknowledgement = timeout(Duration::from_secs(1), leaver_rx.recv())
        .await
        .expect("owned leave sends acknowledgement after capacity frees");
    assert!(matches!(
        acknowledgement.as_deref(),
        Some(ServerMessage::RoomLeft)
    ));
    match timeout(Duration::from_secs(1), survivor_rx.recv())
        .await
        .expect("owned leave publishes terminal event")
        .expect("survivor channel remains open")
        .as_ref()
    {
        ServerMessage::PlayerLeft {
            player_id,
            epoch: Some(epoch),
            final_seq: Some(final_seq),
        } => {
            assert_eq!(*player_id, leaver);
            assert_eq!((*epoch, *final_seq), (1, 0));
        }
        other => panic!("expected complete terminal PlayerLeft, got {other:?}"),
    }
    assert_eq!(server.get_client_room(&leaver).await, None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn aborting_reconnect_while_baseline_is_backpressured_still_restores_identity() {
    let server = create_test_server().await;
    let (existing, mut existing_rx) =
        register_client(&server, "127.0.0.1:47970".parse().unwrap()).await;
    let (reconnecting, _old_rx) =
        register_client(&server, "127.0.0.1:47971".parse().unwrap()).await;
    let (current_sender, mut current_rx) = mpsc::channel(1);
    let fill_sender = current_sender.clone();
    let current = server
        .connection_manager
        .register_client(
            current_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47972".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("replacement connection registers");
    let room = server
        .database
        .create_room(
            "owned-reconnect".to_string(),
            Some("OWNRC1".to_string()),
            4,
            true,
            existing,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    let reconnecting_info = PlayerInfo {
        id: reconnecting,
        name: "reconnecting".to_string(),
        is_authority: false,
        is_ready: false,
        connected_at: Some(jiff::Timestamp::now()),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        region_id: "region-a".to_string(),
        game_data_codecs: None,
        game_data_format: None,
    };
    server
        .database
        .add_player_to_room(&room.id, reconnecting_info.clone())
        .await
        .expect("reconnecting member insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&existing, room.id)
        .await;
    server
        .connection_manager
        .assign_client_to_room(&reconnecting, room.id)
        .await;
    let token = server
        .reconnection_manager()
        .expect("reconnection is enabled")
        .register_disconnection(
            reconnecting,
            room.id,
            false,
            Some(reconnecting_info),
            server
                .connection_manager
                .game_data_epoch(&reconnecting)
                .unwrap_or(0),
        )
        .await;
    server
        .database
        .remove_player_from_room(&room.id, &reconnecting)
        .await
        .expect("disconnect removes DB membership");
    server.connection_manager.remove_client(&reconnecting);
    server
        .message_coordinator
        .unregister_local_client(&reconnecting)
        .await
        .expect("disconnect removes routing");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill the one-slot reconnect baseline queue");

    let reconnect = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_reconnect(&current, &reconnecting, &room.id, &token)
                .await
        })
    };
    wait_for_backpressure_event(&server).await;
    reconnect.abort();
    reconnect
        .await
        .expect_err("test aborts only the caller awaiting the owned reconnect");

    assert!(matches!(
        current_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    match timeout(Duration::from_secs(1), current_rx.recv())
        .await
        .expect("owned reconnect baseline should arrive")
        .expect("replacement channel remains open")
        .as_ref()
    {
        ServerMessage::Reconnected(payload) => assert_eq!(payload.player_id, reconnecting),
        other => panic!("expected Reconnected after abort, got {other:?}"),
    }
    assert!(matches!(
        timeout(Duration::from_secs(1), existing_rx.recv())
            .await
            .expect("owned reconnect should notify peers")
            .as_deref(),
        Some(ServerMessage::PlayerReconnected { player_id, .. })
            if *player_id == reconnecting
    ));
    assert!(server.connection_manager.has_client(&reconnecting));
    assert!(!server.connection_manager.has_client(&current));
    assert!(server
        .database
        .get_room_players(&room.id)
        .await
        .expect("room players")
        .iter()
        .any(|player| player.id == reconnecting));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn delayed_ready_event_commits_before_a_concurrent_join_mutates_membership() {
    let server = create_test_server().await;
    let (creator_sender, mut creator_rx) = mpsc::channel(1);
    let fill_sender = creator_sender.clone();
    let creator = server
        .connection_manager
        .register_client(
            creator_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47995".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("creator registration succeeds");
    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:47996".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "ready-join-order".to_string(),
            Some("RJOIN1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("delay the ready broadcast on creator capacity");

    let ready = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { server.handle_player_ready(&creator).await })
    };
    wait_for_backpressure_event(&server).await;
    let join = {
        let server = Arc::clone(&server);
        let game_name = room.game_name.clone();
        let room_code = room.code.clone();
        tokio::spawn(async move {
            server
                .handle_join_room(
                    &joiner,
                    game_name,
                    Some(room_code),
                    "joiner".to_string(),
                    Some(4),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
        })
    };
    wait_for_distributed_lock(
        &server,
        &format!("room_join:{}:{}", room.game_name, room.code),
    )
    .await;
    assert!(
        !server
            .database
            .get_room_players(&room.id)
            .await
            .expect("room players")
            .iter()
            .any(|player| player.id == joiner),
        "join DB mutation waits behind the delayed ready lifecycle event"
    );

    assert!(matches!(
        creator_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    match timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("ready event becomes deliverable")
        .expect("creator channel remains open")
        .as_ref()
    {
        ServerMessage::LobbyStateChanged { ready_players, .. } => {
            assert_eq!(ready_players, &vec![creator]);
        }
        other => panic!("expected ready LobbyStateChanged first, got {other:?}"),
    }
    ready.await.expect("ready task should not panic");
    let baseline = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("join baseline should arrive");
    assert!(matches!(
        baseline.as_deref(),
        Some(ServerMessage::RoomJoined(_))
    ));
    assert!(matches!(
        timeout(Duration::from_secs(1), creator_rx.recv())
            .await
            .expect("join event should follow ready event")
            .as_deref(),
        Some(ServerMessage::PlayerJoined { player }) if player.id == joiner
    ));
    join.await.expect("join task should not panic");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn two_concurrent_joins_publish_in_database_mutation_order() {
    let server = create_test_server().await;
    let (creator_sender, mut creator_rx) = mpsc::channel(1);
    let fill_sender = creator_sender.clone();
    let creator = server
        .connection_manager
        .register_client(
            creator_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:47997".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("creator registration succeeds");
    let (first, mut first_rx) = register_client(&server, "127.0.0.1:47998".parse().unwrap()).await;
    let (second, mut second_rx) =
        register_client(&server, "127.0.0.1:47999".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "join-join-order".to_string(),
            Some("JJOIN1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("delay the first PlayerJoined broadcast");

    let spawn_join = |player_id, name: &'static str| {
        let server = Arc::clone(&server);
        let game_name = room.game_name.clone();
        let room_code = room.code.clone();
        tokio::spawn(async move {
            server
                .handle_join_room(
                    &player_id,
                    game_name,
                    Some(room_code),
                    name.to_string(),
                    Some(4),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
        })
    };
    let first_join = spawn_join(first, "first");
    wait_for_backpressure_event(&server).await;
    let second_join = spawn_join(second, "second");
    wait_for_distributed_lock(
        &server,
        &format!("room_join:{}:{}", room.game_name, room.code),
    )
    .await;
    assert!(
        !server
            .database
            .get_room_players(&room.id)
            .await
            .expect("room players")
            .iter()
            .any(|player| player.id == second),
        "second join cannot mutate DB while first event delivery is delayed"
    );

    assert!(matches!(
        creator_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let mut published = Vec::new();
    while published.len() < 2 {
        let message = timeout(Duration::from_secs(1), creator_rx.recv())
            .await
            .expect("ordered join event should arrive")
            .expect("creator channel remains open");
        if let ServerMessage::PlayerJoined { player } = message.as_ref() {
            published.push(player.id);
        }
    }
    assert_eq!(published, vec![first, second]);
    first_join.await.expect("first join task should not panic");
    second_join
        .await
        .expect("second join task should not panic");
    assert!(matches!(
        first_rx.recv().await.as_deref(),
        Some(ServerMessage::RoomJoined(_))
    ));
    assert!(matches!(
        second_rx.recv().await.as_deref(),
        Some(ServerMessage::RoomJoined(_))
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn concurrent_joins_for_last_seat_admit_one_player() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let lock = Arc::new(LockAttemptProbe::new("room_join:last-seat:SEAT01"));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48501".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "last-seat".into(),
            Some("SEAT01".into()),
            "creator".into(),
            Some(2),
            None,
            None,
            None,
            None,
        )
        .await;
    let joined = creator_rx.recv().await.expect("creator response");
    assert!(matches!(joined.as_ref(), ServerMessage::RoomJoined(_)));
    let room = database
        .get_room("last-seat", "SEAT01")
        .await
        .expect("room lookup")
        .expect("room exists");
    let (first, mut first_rx) = register_client(&server, "127.0.0.1:48502".parse().unwrap()).await;
    let (second, mut second_rx) =
        register_client(&server, "127.0.0.1:48503".parse().unwrap()).await;

    database.pause_next_add_player_for_test();
    let spawn_join = |player_id, name: &'static str| {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .handle_join_room(
                    &player_id,
                    "last-seat".into(),
                    Some("SEAT01".into()),
                    name.into(),
                    Some(2),
                    None,
                    None,
                    None,
                    Some(true),
                )
                .await;
        })
    };
    let first_join = spawn_join(first, "first");
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_add_player_for_test(),
    )
    .await
    .expect("first join reaches the paused seat write");
    let second_join = spawn_join(second, "second");
    lock.wait_for_attempts(3).await;
    assert!(!second_join.is_finished(), "second join cannot finish yet");
    database.release_paused_add_player_for_test();
    timeout(Duration::from_secs(1), first_join)
        .await
        .expect("first join finishes")
        .expect("first join task succeeds");
    timeout(Duration::from_secs(1), second_join)
        .await
        .expect("second join finishes")
        .expect("second join task succeeds");

    assert!(matches!(
        first_rx.recv().await.as_deref(),
        Some(ServerMessage::RoomJoined(_))
    ));
    assert!(matches!(
        second_rx.recv().await.as_deref(),
        Some(ServerMessage::RoomJoinFailed {
            error_code: Some(ErrorCode::RoomFull),
            ..
        })
    ));
    let stored = database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup")
        .expect("room remains");
    assert_eq!(stored.players.len(), 2);
    assert!(stored.players.contains_key(&creator));
    assert!(stored.players.contains_key(&first));
    assert!(!stored.players.contains_key(&second));
    assert_eq!(server.get_client_room(&first).await, Some(room.id));
    assert_eq!(server.get_client_room(&second).await, None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn delayed_leave_terminal_event_commits_before_a_concurrent_join() {
    let server = create_test_server().await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48001".parse().unwrap()).await;
    let (survivor_sender, mut survivor_rx) = mpsc::channel(1);
    let fill_sender = survivor_sender.clone();
    let survivor = server
        .connection_manager
        .register_client(
            survivor_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48002".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("survivor registration succeeds");
    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:48003".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "leave-join-order".to_string(),
            Some("LJOIN1".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("delay PlayerLeft on survivor capacity");

    let leave = {
        let server = Arc::clone(&server);
        tokio::spawn(async move { server.leave_room(&leaver).await })
    };
    wait_for_backpressure_event(&server).await;
    assert!(matches!(
        leaver_rx.recv().await.as_deref(),
        Some(ServerMessage::RoomLeft)
    ));
    let join = {
        let server = Arc::clone(&server);
        let game_name = room.game_name.clone();
        let room_code = room.code.clone();
        tokio::spawn(async move {
            server
                .handle_join_room(
                    &joiner,
                    game_name,
                    Some(room_code),
                    "replacement".to_string(),
                    Some(4),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
        })
    };
    wait_for_distributed_lock(
        &server,
        &format!("room_join:{}:{}", room.game_name, room.code),
    )
    .await;
    assert!(
        !server
            .database
            .get_room_players(&room.id)
            .await
            .expect("room players")
            .iter()
            .any(|player| player.id == joiner),
        "replacement join waits until the terminal leave event commits"
    );

    assert!(matches!(
        survivor_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    let terminal = timeout(Duration::from_secs(1), survivor_rx.recv())
        .await
        .expect("terminal leave event should arrive");
    assert!(matches!(
        terminal.as_deref(),
        Some(ServerMessage::PlayerLeft { player_id, .. }) if *player_id == leaver
    ));
    let replacement = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("replacement baseline should arrive");
    assert!(matches!(
        replacement.as_deref(),
        Some(ServerMessage::RoomJoined(_))
    ));
    let cleared_authority = timeout(Duration::from_secs(1), survivor_rx.recv())
        .await
        .expect("the departing authority clears the role");
    assert!(matches!(
        cleared_authority.as_deref(),
        Some(ServerMessage::AuthorityChanged {
            authority_player: None,
            you_are_authority: false
        })
    ));
    assert!(matches!(
        timeout(Duration::from_secs(1), survivor_rx.recv())
            .await
            .expect("replacement event should follow terminal leave")
            .as_deref(),
        Some(ServerMessage::PlayerJoined { player }) if player.id == joiner
    ));
    leave.await.expect("leave task should not panic");
    join.await.expect("join task should not panic");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn room_join_snapshot_baselines_preexisting_relay_tail_before_player_left() {
    let server = create_test_server().await;
    let (existing, _existing_rx) =
        register_client(&server, "127.0.0.1:48004".parse().unwrap()).await;
    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:48005".parse().unwrap()).await;
    server.set_client_protocol(
        &joiner,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    let room = server
        .database
        .create_room(
            "relay-baseline".to_string(),
            Some("BASE01".to_string()),
            4,
            true,
            existing,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&existing, room.id)
        .await;
    for expected in 1..=100 {
        assert_eq!(
            server
                .connection_manager
                .next_relay_stamp_in_room(&existing, &room.id),
            Some(RelayStamp {
                epoch: 1,
                seq: expected,
                sender_index: 0,
            })
        );
    }

    server
        .handle_join_room(
            &joiner,
            room.game_name.clone(),
            Some(room.code.clone()),
            "late-joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let baseline = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("join baseline should arrive")
        .expect("joiner channel remains open");
    let existing_snapshot = match baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => payload
            .current_players
            .iter()
            .find(|player| player.id == existing)
            .expect("baseline includes existing sender"),
        other => panic!("expected RoomJoined, got {other:?}"),
    };
    assert_eq!(
        (existing_snapshot.epoch, existing_snapshot.seq),
        (Some(1), Some(100))
    );

    server.leave_room(&existing).await;
    loop {
        let message = timeout(Duration::from_secs(1), joiner_rx.recv())
            .await
            .expect("terminal event should arrive")
            .expect("joiner channel remains open");
        if let ServerMessage::PlayerLeft {
            player_id,
            epoch,
            final_seq,
        } = message.as_ref()
        {
            assert_eq!(*player_id, existing);
            assert_eq!((*epoch, *final_seq), (Some(1), Some(100)));
            break;
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_room_sends_confirmation_and_clears_membership() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(8);
    let addr: SocketAddr = "127.0.0.1:48000".parse().unwrap();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            addr,
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");

    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("ABCD".to_string()),
            4,
            true,
            player_id,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    server
        .connection_manager
        .assign_client_to_room(&player_id, room.id)
        .await;

    server.leave_room(&player_id).await;

    let confirmation = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("room left message present");
    assert!(
        matches!(*confirmation, ServerMessage::RoomLeft),
        "expected RoomLeft confirmation"
    );

    assert!(
        server.get_client_room(&player_id).await.is_none(),
        "room assignment should be cleared"
    );

    let room_after = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup succeeds")
        .expect("room still exists");
    assert!(
        !room_after.players.contains_key(&player_id),
        "player should be removed from room state"
    );
}

/// #826: a failed leave reply cannot hold healthy peers behind the room fence.
#[tokio::test(start_paused = true)]
async fn failed_leave_releases_room_before_reply_backpressure() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    Arc::get_mut(&mut fixture.server).unwrap().session_config = Arc::new(SessionConfig {
        default_topology: crate::protocol::Topology::Mesh,
        enable_webrtc: true,
        ..SessionConfig::default()
    });
    let server = &fixture.server;
    let (third, mut third_rx) = register_client(server, "127.0.0.1:48408".parse().unwrap()).await;
    server
        .handle_join_room(
            &third,
            "leave-convergence".into(),
            Some("LVC001".into()),
            "third".into(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(server.get_client_room(&third).await, Some(fixture.room_id));
    for receiver in [
        &mut fixture.leaver_rx,
        &mut fixture.survivor_rx,
        &mut third_rx,
    ] {
        let _ = drain_queued_messages(receiver);
    }
    for player in [fixture.leaver, fixture.survivor, third] {
        server.set_client_protocol(
            &player,
            NegotiatedProtocol {
                version: 3,
                transports: vec![crate::protocol::Transport::WebRtc],
                topologies: vec![crate::protocol::Topology::Mesh],
            },
        );
    }
    for player in [fixture.leaver, fixture.survivor, third] {
        server.handle_player_ready(&player).await;
    }
    server.handle_start_game(&fixture.leaver).await;
    let mut generation = None;
    for receiver in [
        &mut fixture.leaver_rx,
        &mut fixture.survivor_rx,
        &mut third_rx,
    ] {
        let messages = drain_queued_messages(receiver);
        let plan = messages
            .iter()
            .find_map(|message| match message.as_ref() {
                ServerMessage::SessionPlan(plan) => Some(plan),
                _ => None,
            })
            .expect("each live peer receives its finalized session plan");
        assert_eq!(plan.topology, crate::protocol::Topology::Mesh);
        assert_eq!(plan.transport, crate::protocol::Transport::WebRtc);
        assert_eq!(plan.peers.len(), 2);
        if let Some(expected) = generation {
            assert_eq!(plan.generation, expected);
        }
        generation = Some(plan.generation);
    }
    let generation = generation.unwrap();
    for _ in 0..8 {
        server
            .message_coordinator
            .send_to_player(&fixture.leaver, Arc::new(ServerMessage::Pong))
            .await
            .unwrap();
    }
    fixture.database.fail_remove_player_from_room_for_test(true);
    let operation_id = uuid::Uuid::new_v4();
    let request = {
        let server = Arc::clone(server);
        let leaver = fixture.leaver;
        tokio::spawn(async move {
            server
                .leave_room_operation(&leaver, Some(operation_id))
                .await
        })
    };
    timeout(Duration::from_secs(1), async {
        while coordinator
            .metrics
            .websocket_backpressure_events
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("failed leave must reach the full reply queue");
    let mut available = Box::pin(
        server
            .message_coordinator
            .lock_room_event_mutation(&fixture.room_id),
    );
    let released = futures_util::poll!(&mut available);
    assert!(
        released.is_ready(),
        "a failed leave must release its room fence before replying"
    );
    drop(released);
    drop(available);
    timeout(
        Duration::from_millis(10),
        server.handle_signal_in_generation(
            &fixture.survivor,
            third,
            generation,
            serde_json::json!({"Offer": "healthy-after-failed-leave"}),
        ),
    )
    .await
    .expect("healthy P2P signaling must continue while the leave reply waits");
    let signal = timeout(Duration::from_secs(1), third_rx.recv())
        .await
        .expect("healthy offer arrives")
        .unwrap();
    assert!(
        matches!(signal.as_ref(), ServerMessage::Signal { from, generation: actual, signal }
        if *from == fixture.survivor && *actual == generation
            && *signal == serde_json::json!({"Offer": "healthy-after-failed-leave"}))
    );
    assert_eq!(
        server.get_client_room(&fixture.leaver).await,
        Some(fixture.room_id)
    );
    assert!(!request.is_finished());
    for _ in 0..8 {
        let queued = timeout(Duration::from_secs(1), fixture.leaver_rx.recv())
            .await
            .expect("queued Pong arrives")
            .unwrap();
        assert!(matches!(queued.as_ref(), ServerMessage::Pong));
    }
    request.await.unwrap();
    let failure = timeout(Duration::from_secs(1), fixture.leaver_rx.recv())
        .await
        .expect("correlated leave failure arrives")
        .unwrap();
    assert!(
        matches!(failure.as_ref(), ServerMessage::RoomOperationResult { operation_id: actual, result }
        if *actual == operation_id && matches!(result.as_ref(), crate::protocol::RoomOperationResult::OperationFailed {
            error_code: Some(ErrorCode::StorageError), ..
        }))
    );
    assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    assert!(drain_queued_messages(&mut third_rx).is_empty());
}

/// An incomplete terminal unroute must release its room before its correlated refusal.
#[tokio::test(start_paused = true)]
async fn failed_leave_unroute_results_release_room_before_reply() {
    for trigger in [
        DrainTrigger::MissingTerminalTail,
        DrainTrigger::UnrouteFailure,
    ] {
        let coordinator = Arc::new(DrainTriggerCoordinator::new(trigger));
        let mut fixture =
            setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
                .await;
        let pause = Arc::new(UnregisterPause {
            player: fixture.leaver,
            reached: Notify::new(),
            release: Notify::new(),
        });
        *coordinator.operation_failure_pause.lock().unwrap() = Some(Arc::clone(&pause));
        let operation_id = uuid::Uuid::new_v4();
        let request = {
            let server = Arc::clone(&fixture.server);
            let leaver = fixture.leaver;
            tokio::spawn(async move {
                server
                    .leave_room_operation(&leaver, Some(operation_id))
                    .await
            })
        };
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .expect("terminal unroute refusal reaches its held response");
        assert!(!request.is_finished());
        let mut available = Box::pin(coordinator.lock_room_event_mutation(&fixture.room_id));
        let released = futures_util::poll!(&mut available);
        assert!(
            released.is_ready(),
            "terminal unroute refusal cannot retain the room fence"
        );
        drop(released);
        drop(available);
        assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
        assert!(fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .unwrap()
            .iter()
            .all(|player| player.id != fixture.leaver));
        assert!(drain_queued_messages(&mut fixture.leaver_rx).is_empty());
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
        pause.release.notify_one();
        timeout(Duration::from_secs(1), request)
            .await
            .expect("released refusal completes")
            .unwrap();
        let failure = timeout(Duration::from_secs(1), fixture.leaver_rx.recv())
            .await
            .expect("terminal refusal arrives")
            .unwrap();
        assert!(
            matches!(failure.as_ref(), ServerMessage::RoomOperationResult { operation_id: actual, result }
            if *actual == operation_id && matches!(result.as_ref(), crate::protocol::RoomOperationResult::OperationFailed {
                error_code: Some(ErrorCode::StorageError), ..
            }))
        );
        assert!(drain_queued_messages(&mut fixture.leaver_rx).is_empty());
        assert!(drain_queued_messages(&mut fixture.survivor_rx).is_empty());
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn leave_storage_error_preserves_membership_routing_and_reconnect_token() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture.database.fail_remove_player_from_room_for_test(true);

    fixture.server.leave_room(&fixture.leaver).await;

    let stored_players = fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("membership remains readable after injected failure");
    assert!(stored_players
        .iter()
        .any(|player| player.id == fixture.leaver));
    assert_eq!(
        fixture.server.get_client_room(&fixture.leaver).await,
        Some(fixture.room_id),
        "an unknown durable outcome must leave the local assignment intact"
    );
    let routed = fixture
        .server
        .message_coordinator
        .routed_player_ids(&fixture.room_id)
        .await
        .expect("routing lookup succeeds")
        .expect("room has routed members");
    assert!(routed.contains(&fixture.leaver));
    assert_next_message_matches(
        &mut fixture.leaver_rx,
        "storage failure must report an error instead of acknowledging the leave",
        |message| {
            matches!(
                message,
                ServerMessage::Error {
                    error_code: Some(ErrorCode::StorageError),
                    ..
                }
            )
        },
    );
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "storage failure must not publish a false PlayerLeft",
    );
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        0,
        "failed persistence is not a completed departure"
    );

    let armed_token = fixture
        .server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(fixture.leaver, fixture.room_id, false, None, 1)
        .await;
    assert_eq!(
        armed_token, fixture.reconnect_token,
        "a retryable storage failure must preserve the token already held by the client"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn unseated_leave_answers_not_in_room_for_legacy_and_correlated_forms() {
    let server = create_test_server().await;
    let (player, mut receiver) = register_client(&server, "127.0.0.1:48104".parse().unwrap()).await;

    server
        .handle_client_message(&player, crate::protocol::ClientMessage::LeaveRoom)
        .await;
    assert_next_message_matches(
        &mut receiver,
        "legacy unseated leave answers NOT_IN_ROOM",
        |message| {
            matches!(
                message,
                ServerMessage::Error {
                    message,
                    error_code: Some(ErrorCode::NotInRoom),
                } if message == "Not currently in a room"
            )
        },
    );

    server.set_client_room_operation_ids(&player, true);
    let operation_id = uuid::Uuid::from_u128(0x48104);
    server
        .handle_client_message(
            &player,
            crate::protocol::ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(crate::protocol::RoomOperationRequest::LeaveRoom),
            },
        )
        .await;
    assert_next_message_matches(
        &mut receiver,
        "correlated unseated leave keeps OperationFailed",
        |message| {
            matches!(
                message,
                ServerMessage::RoomOperationResult {
                    operation_id: received,
                    result,
                } if *received == operation_id
                    && matches!(
                        result.as_ref(),
                        crate::protocol::RoomOperationResult::OperationFailed { .. }
                    )
            )
        },
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn disconnect_storage_error_forces_terminal_teardown_and_keeps_claim_reachable() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture
        .database
        .update_player_connection_info(
            &fixture.room_id,
            &fixture.leaver,
            ConnectionInfo::Direct {
                host: "old-network.example".to_string(),
                port: 7777,
            },
        )
        .await
        .expect("store old endpoint");
    fixture.database.fail_remove_player_from_room_for_test(true);

    fixture.server.unregister_client(&fixture.leaver).await;

    assert!(
        !fixture
            .server
            .connection_manager
            .has_client(&fixture.leaver),
        "a dead room-bound connection must release its client/IP slot even when storage fails"
    );
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    let routed = fixture
        .server
        .message_coordinator
        .routed_player_ids(&fixture.room_id)
        .await
        .expect("routing lookup succeeds")
        .expect("survivor remains routed");
    assert!(!routed.contains(&fixture.leaver));
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "storage-failed disconnect still publishes its terminal epoch",
        |message| matches!(message, ServerMessage::PlayerLeft { player_id, epoch: Some(_), final_seq: Some(_), } if *player_id == fixture.leaver),
    );
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "the forced teardown released authority, so remaining members are told",
        |message| {
            matches!(
                message,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    you_are_authority: false
                }
            )
        },
    );

    let stored_players = fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("failed removal leaves a reconnect-window reservation");
    assert!(stored_players
        .iter()
        .any(|player| player.id == fixture.leaver));
    let reconnection_manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection enabled");
    assert!(
        reconnection_manager
            .has_pending_reconnection(&fixture.leaver)
            .await
    );
    assert!(reconnection_manager
        .validate_reconnection(&fixture.leaver, &fixture.room_id, &fixture.reconnect_token,)
        .await
        .is_ok());
    let joined_before_reconnect = fixture
        .server
        .metrics
        .players_joined
        .load(Ordering::Relaxed);
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "forced local terminal teardown counts as one disconnected player"
    );

    fixture
        .database
        .fail_remove_player_from_room_for_test(false);
    let (current, mut current_rx) =
        register_client(&fixture.server, "127.0.0.1:48102".parse().unwrap()).await;
    fixture.server.set_client_protocol(
        &current,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    assert!(
        fixture
            .server
            .handle_reconnect(
                &current,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await
    );
    assert_next_message_matches(
        &mut current_rx,
        "reconnect baseline after storage recovery",
        |message| matches!(message, ServerMessage::Reconnected(payload) if payload.current_players.iter().find(|player| player.id == fixture.leaver).is_some_and(|player| player.connection_info.is_none())),
    );
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "survivor observes restored membership",
        |message| matches!(message, ServerMessage::PlayerReconnected { player_id, .. } if *player_id == fixture.leaver),
    );
    assert_eq!(
        fixture
            .server
            .metrics
            .players_joined
            .load(Ordering::Relaxed),
        joined_before_reconnect + 1
    );
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "reconnect must not erase or duplicate the prior terminal transition"
    );
    assert_eq!(
        fixture
            .server
            .metrics
            .players_joined
            .load(Ordering::Relaxed)
            .saturating_sub(fixture.server.metrics.players_left.load(Ordering::Relaxed)),
        2,
        "active-player conservation returns to the two live room members"
    );
    assert_eq!(
        fixture
            .server
            .cleanup_pending_durable_player_detaches()
            .await,
        0,
        "successful reconnect clears the stale durable-detach candidate"
    );
    let players = fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("restored membership remains readable");
    let restored = players
        .iter()
        .find(|player| player.id == fixture.leaver)
        .expect("player remains seated");
    assert!(restored.connection_info.is_none());
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn failed_reconnect_returns_the_durable_detach_it_took_over() {
    let fixture = setup_joined_pair_with_reconnection().await;
    fixture.database.fail_remove_player_from_room_for_test(true);
    fixture.server.unregister_client(&fixture.leaver).await;
    fixture
        .database
        .fail_remove_player_from_room_for_test(false);
    assert!(
        fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .expect("membership remains readable after the injected failure")
            .iter()
            .any(|player| player.id == fixture.leaver),
        "the forced teardown leaves the row for the durable-detach retry"
    );

    // The reconnect claims the room-gated membership — taking the queued retry
    // with it — and then fails: dropping the fresh socket's receiver makes the
    // `Reconnected` baseline unqueueable, which is the last rejection point
    // before the claim commits.
    let (current, current_rx) =
        register_client(&fixture.server, "127.0.0.1:48140".parse().unwrap()).await;
    drop(current_rx);
    assert!(
        !fixture
            .server
            .handle_reconnect(
                &current,
                &fixture.leaver,
                &fixture.room_id,
                &fixture.reconnect_token,
            )
            .await,
        "an undeliverable baseline must fail the reconnect"
    );

    assert!(
        fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .expect("membership remains readable after the failed reconnect")
            .iter()
            .any(|player| player.id == fixture.leaver),
        "the failed reconnect restored no membership of its own, so the phantom row survives"
    );
    assert_eq!(
        fixture
            .server
            .cleanup_pending_durable_player_detaches()
            .await,
        1,
        "a rejected reconnect must hand the durable detach back, or the phantom row holds a \
         seat until the reconnection window expires"
    );
    assert!(
        !fixture
            .database
            .get_room_players(&fixture.room_id)
            .await
            .expect("membership remains readable after repair")
            .iter()
            .any(|player| player.id == fixture.leaver),
        "the returned retry removes the seat the failed reconnect could not"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn disconnect_storage_error_retries_without_reconnection_support() {
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: false,
        ..ServerConfig::default()
    })
    .await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48120".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48121".parse().unwrap()).await;

    server
        .handle_join_room(
            &leaver,
            "detach-retry".to_string(),
            Some("DTR001".to_string()),
            "leaver".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    drain_queued_messages(&mut leaver_rx);
    let room_id = server
        .get_client_room(&leaver)
        .await
        .expect("leaver joined retry room");
    server
        .handle_join_room(
            &survivor,
            "detach-retry".to_string(),
            Some("DTR001".to_string()),
            "survivor".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    drain_queued_messages(&mut survivor_rx);
    drain_queued_messages(&mut leaver_rx);

    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.fail_remove_player_from_room_for_test(true);
    server.unregister_client(&leaver).await;

    assert!(!server.connection_manager.has_client(&leaver));
    assert_next_message_matches(
        &mut survivor_rx,
        "storage-failed disconnect still publishes a terminal boundary",
        |message| matches!(message, ServerMessage::PlayerLeft { player_id, .. } if *player_id == leaver),
    );
    assert!(database
        .get_room_players(&room_id)
        .await
        .expect("durable ghost remains visible during outage")
        .iter()
        .any(|player| player.id == leaver));
    assert!(server.reconnection_manager().is_none());

    database.fail_remove_player_from_room_for_test(false);
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert!(!database
        .get_room_players(&room_id)
        .await
        .expect("membership remains readable after recovery")
        .iter()
        .any(|player| player.id == leaver));
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "successful retry accounts the durable removal exactly once"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn unpublished_join_rollback_retries_storage_and_conserves_activity() {
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: false,
        ..ServerConfig::default()
    })
    .await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48130".parse().unwrap()).await;
    server
        .handle_join_room(
            &survivor,
            "join-rollback".to_string(),
            Some("JRB001".to_string()),
            "survivor".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    drain_queued_messages(&mut survivor_rx);
    let room_id = server
        .get_client_room(&survivor)
        .await
        .expect("survivor joined rollback room");

    let (joiner, joiner_rx) = register_client(&server, "127.0.0.1:48131".parse().unwrap()).await;
    drop(joiner_rx);
    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.fail_remove_player_from_room_for_test(true);
    let joined_before = server.metrics.players_joined.load(Ordering::Relaxed);
    let left_before = server.metrics.players_left.load(Ordering::Relaxed);

    server
        .handle_join_room(
            &joiner,
            "join-rollback".to_string(),
            Some("JRB001".to_string()),
            "joiner".to_string(),
            Some(4),
            Some(false),
            None,
            None,
            None,
        )
        .await;

    assert_eq!(server.get_client_room(&joiner).await, None);
    assert_no_queued_message(
        &mut survivor_rx,
        "an undeliverable RoomJoined must not publish PlayerJoined",
    );
    assert_eq!(
        server.metrics.players_joined.load(Ordering::Relaxed),
        joined_before + 1,
        "storage admission occurred before baseline delivery failed"
    );
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1,
        "unpublished admission rollback balances the logical player immediately"
    );
    assert_eq!(
        server
            .metrics
            .players_joined
            .load(Ordering::Relaxed)
            .saturating_sub(server.metrics.players_left.load(Ordering::Relaxed)),
        1,
        "only the survivor remains active"
    );
    assert!(database
        .get_room_players(&room_id)
        .await
        .expect("rollback ghost remains readable during outage")
        .iter()
        .any(|player| player.id == joiner));

    database.fail_remove_player_from_room_for_test(false);
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert!(!database
        .get_room_players(&room_id)
        .await
        .expect("membership remains readable after retry")
        .iter()
        .any(|player| player.id == joiner));
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1,
        "durable repair does not double-count the logical rollback"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_spectator_disconnect_retry_restores_empty_room_gc_issue_241() {
    let database = Arc::new(InMemoryDatabase::new());
    database
        .initialize()
        .await
        .expect("initialize spectator retry database");
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48102".parse().unwrap()).await;
    let (spectator, mut spectator_rx) =
        register_client(&server, "127.0.0.1:48103".parse().unwrap()).await;
    let room = database
        .create_room(
            "spectator-retry".to_string(),
            Some("SPR001".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("create spectator retry room");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;
    server
        .spectator_service
        .join(
            &spectator,
            "spectator-retry".to_string(),
            "SPR001".to_string(),
            "watcher".to_string(),
        )
        .await
        .expect("join spectator");
    drain_queued_messages(&mut creator_rx);
    drain_queued_messages(&mut spectator_rx);

    database.fail_remove_spectator_from_room_for_test(true);
    server.unregister_client(&spectator).await;

    assert!(!server.connection_manager.has_client(&spectator));
    assert!(
        server.spectator_service.is_spectating(&spectator),
        "failed durable detach remains indexed for maintenance retry"
    );
    assert!(database
        .get_room_by_id(&room.id)
        .await
        .expect("read room after failed detach")
        .expect("room remains")
        .get_spectators()
        .iter()
        .any(|entry| entry.id == spectator));

    database.fail_remove_spectator_from_room_for_test(false);
    assert_eq!(
        server.spectator_service.retry_disconnected_detaches().await,
        1
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
    assert!(database
        .get_room_by_id(&room.id)
        .await
        .expect("read converged room")
        .expect("room remains")
        .get_spectators()
        .iter()
        .all(|entry| entry.id != spectator));
    assert_next_message_matches(
        &mut creator_rx,
        "retried detach publishes the peer-visible terminal roster",
        |message| matches!(message, ServerMessage::SpectatorDisconnected { spectator_id, .. } if *spectator_id == spectator),
    );

    database
        .remove_player_from_room(&room.id, &creator)
        .await
        .expect("remove final seated player")
        .expect("creator existed");
    // Age the room past the zero idle floor on the paused clock: the
    // cleanup predicate is strictly `idle > timeout`, and a fresh room's
    // virtual idle is exactly zero.
    tokio::time::advance(Duration::from_millis(1)).await;
    let deleted = database
        .cleanup_empty_rooms(jiff::SignedDuration::ZERO, &HashSet::new())
        .await
        .expect("empty cleanup after disconnected spectator");
    assert_eq!(
        deleted,
        vec![room.id],
        "#241: the last spectator's disconnect must restore empty-room GC eligibility"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn absent_storage_member_converges_local_role_and_peer_roster() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture
        .database
        .remove_player_from_room(&fixture.room_id, &fixture.leaver)
        .await
        .expect("external removal succeeds")
        .expect("test member existed in storage");

    fixture.server.leave_room(&fixture.leaver).await;

    assert!(fixture
        .database
        .get_room_players(&fixture.room_id)
        .await
        .expect("fetch converged roster")
        .iter()
        .all(|player| player.id != fixture.leaver));
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    let routed = fixture
        .server
        .message_coordinator
        .routed_player_ids(&fixture.room_id)
        .await
        .expect("routing lookup succeeds")
        .expect("survivor remains routed");
    assert!(!routed.contains(&fixture.leaver));
    assert!(routed.contains(&fixture.survivor));
    assert_next_message_matches(
        &mut fixture.leaver_rx,
        "authoritative absent-row leave acknowledgement",
        |message| matches!(message, ServerMessage::RoomLeft),
    );
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "peer-visible absent-row convergence",
        |message| matches!(message, ServerMessage::PlayerLeft { player_id, .. } if *player_id == fixture.leaver),
    );
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        1,
        "the converging call published one logical terminal membership transition"
    );

    let fallback_token = fixture
        .server
        .reconnection_manager()
        .expect("reconnection enabled")
        .register_disconnection(fixture.leaver, fixture.room_id, false, None, 1)
        .await;
    assert_ne!(
        fallback_token, fixture.reconnect_token,
        "an authoritative absence must discard the old room token"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn unregister_snapshot_failure_creates_no_broken_reconnect_record() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture.database.fail_get_room_by_id_for_test(true);

    fixture.server.unregister_client(&fixture.leaver).await;

    let reconnection_manager = fixture
        .server
        .reconnection_manager()
        .expect("reconnection enabled");
    assert!(
        !reconnection_manager
            .has_pending_reconnection(&fixture.leaver)
            .await,
        "an incomplete room snapshot must not mint an unrestorable pending record"
    );
    assert!(
        !reconnection_manager
            .has_pre_issued_token(&fixture.leaver)
            .await,
        "an incomplete room snapshot must not leave the pre-issued token claimable past teardown"
    );
    assert!(matches!(
        reconnection_manager
            .validate_reconnection(&fixture.leaver, &fixture.room_id, &fixture.reconnect_token,)
            .await,
        Err(crate::reconnection::ReconnectionError::NoRecord)
    ));
    assert_eq!(
        fixture
            .server
            .metrics
            .reconnection_sessions_active
            .load(Ordering::Relaxed),
        0
    );

    fixture.database.fail_get_room_by_id_for_test(false);
    let stored_room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .expect("room snapshot recovers after injected failure")
        .expect("survivor keeps room alive");
    assert!(!stored_room.players.contains_key(&fixture.leaver));
    assert_eq!(
        stored_room.authority_player, None,
        "the normal leave still clears the departed authority in storage"
    );
    assert_eq!(fixture.server.get_client_room(&fixture.leaver).await, None);
    assert_next_message_matches(
        &mut fixture.survivor_rx,
        "peers still observe the terminal leave",
        |message| matches!(message, ServerMessage::PlayerLeft { player_id, .. } if *player_id == fixture.leaver),
    );
    assert_no_queued_message(
        &mut fixture.leaver_rx,
        "disconnect teardown does not send a voluntary RoomLeft acknowledgement",
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_unregister_removes_membership_without_roomleft_noise() {
    let server = create_test_server().await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48011".parse().unwrap()).await;
    let (survivor_id, mut survivor_receiver) =
        register_client(&server, "127.0.0.1:48012".parse().unwrap()).await;

    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN1".to_string()),
            4,
            true,
            player_id,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    server
        .connection_manager
        .assign_client_to_room(&player_id, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor_id,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor_id, room.id)
        .await;

    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test must transition the server into draining"
    );

    server.unregister_client(&player_id).await;

    match receiver.try_recv() {
        Ok(message) => panic!("shutdown unregister must not enqueue room traffic: {message:?}"),
        Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {}
    }
    match survivor_receiver.try_recv() {
        Ok(message) => panic!("shutdown unregister must not broadcast room traffic: {message:?}"),
        Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {}
    }

    assert!(
        server.get_client_room(&player_id).await.is_none(),
        "room assignment should be cleared"
    );

    let room_after = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("room lookup succeeds")
        .expect("room still exists");
    assert!(
        !room_after.players.contains_key(&player_id),
        "player should be removed from room state"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn max_room_cap_denial_releases_join_coordination_locks() {
    let server = create_test_server_with_config(ServerConfig {
        max_rooms_per_game: 1,
        ..ServerConfig::default()
    })
    .await;
    server
        .database
        .create_room(
            "test-game".to_string(),
            Some("EXISTS".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("fixture room reaches the valid per-game cap");
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48001".parse().unwrap()).await;

    server
        .handle_join_room(
            &player_id,
            "test-game".to_string(),
            Some("ABCDEF".to_string()),
            "player".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("join failure message present");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::MaxRoomsPerGameExceeded),
                "max room cap denial should be reported"
            );
        }
        other => panic!("expected RoomJoinFailed, got {other:?}"),
    }

    assert!(
        !server
            .distributed_lock
            .is_locked("room_join:test-game:ABCDEF")
            .await
            .expect("room join lock check succeeds"),
        "room join lock must be released after max-room-cap denial"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("game_room_cap:test-game")
            .await
            .expect("room cap lock check succeeds"),
        "room cap lock must be released after max-room-cap denial"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn server_room_cap_denial_releases_join_coordination_locks() {
    let server = create_test_server_with_config(ServerConfig {
        max_rooms: 1,
        ..ServerConfig::default()
    })
    .await;
    server
        .database
        .create_room(
            "game-a".to_string(),
            Some("FILLED".to_string()),
            4,
            true,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("fixture room reaches the server-wide cap");
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48011".parse().unwrap()).await;

    server
        .handle_join_room(
            &player_id,
            "game-b".to_string(),
            Some("ABCDEF".to_string()),
            "player".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("join failure message present");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::MaxRoomsPerGameExceeded),
                "server-wide cap denial reuses the v2 room-cap wire code"
            );
        }
        other => panic!("expected RoomJoinFailed, got {other:?}"),
    }

    assert!(
        !server
            .distributed_lock
            .is_locked("room_join:game-b:ABCDEF")
            .await
            .expect("room join lock check succeeds"),
        "room join lock must be released after server-wide cap denial"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("game_room_cap:game-b")
            .await
            .expect("game cap lock check succeeds"),
        "game cap lock must be released after server-wide cap denial"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("server_room_cap")
            .await
            .expect("server cap lock check succeeds"),
        "server-wide cap lock must be released after denial"
    );
}

pub(super) struct LockAttemptProbe {
    inner: InMemoryDistributedLock,
    key: String,
    changed: watch::Sender<usize>,
    try_acquire_gate: Option<Arc<tokio::sync::Notify>>,
}

fn queued_room_creation_frame(room_code: Option<String>) -> crate::protocol::ClientMessage {
    crate::protocol::ClientMessage::JoinRoom {
        game_name: "creation-close".to_string(),
        room_code,
        player_name: "Creator".to_string(),
        max_players: None,
        supports_authority: None,
        relay_transport: None,
        password: None,
        join_only: None,
    }
}

const CREATION_TEST_APP_ID: uuid::Uuid = uuid::Uuid::from_u128(404);

async fn set_room_creation_test_app(server: &EnhancedGameServer, creator: &PlayerId) {
    let mut context = server
        .app_id_allowlist
        .resolve_app_id("creation-close", std::net::Ipv4Addr::LOCALHOST.into())
        .await
        .unwrap();
    context.id = CREATION_TEST_APP_ID;
    context.max_rooms = Some(2);
    server.set_client_app_context(creator, context);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_queued_room_creation() {
    let app_key = format!("application_room_cap:{CREATION_TEST_APP_ID}");
    let keys = [
        app_key.as_str(),
        "game_room_cap:creation-close",
        "server_room_cap",
    ];
    for (index, key) in keys.into_iter().enumerate() {
        let lock = Arc::new(LockAttemptProbe::new(key));
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            Arc::new(InMemoryMessageCoordinator::new()),
            lock.clone(),
            create_test_database().await,
        )
        .await;
        let held = lock.acquire(key, Duration::from_secs(10)).await.unwrap();
        let (creator, mut messages) =
            register_client(&server, "127.0.0.1:48102".parse().unwrap()).await;
        set_room_creation_test_app(&server, &creator).await;
        let mut dispatch = Box::pin(server.handle_client_message(
            &creator,
            queued_room_creation_frame(Some("NEW001".to_string())),
        ));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        tokio::select! {
            biased;
            () = &mut dispatch => panic!("creation returned before waiting for {key}"),
            () = lock.wait_for_attempts(2) => {}
        }
        assert!(server
            .connection_manager
            .request_close_for(&creator, CloseReason::ActivityTimeout));
        let bound = Duration::from_millis(10);
        timeout(bound, dispatch)
            .await
            .unwrap_or_else(|_| panic!("close must cancel creation while {key} is held"));
        timeout(bound, server.unregister_client(&creator))
            .await
            .expect("teardown must finish before the cap lock opens");
        let code_key = "room_join:creation-close:NEW001";
        assert!(!lock.is_locked(code_key).await.unwrap());
        for earlier_key in keys.iter().take(index) {
            assert!(
                !lock.is_locked(earlier_key).await.unwrap(),
                "leaked {earlier_key}"
            );
        }
        assert!(
            lock.release(&held).await.unwrap(),
            "original owner kept {key}"
        );
        assert_no_queued_message(&mut messages, "canceled creation sends no reply");
        assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 0);
        assert_eq!(
            server
                .metrics
                .room_cap_lock_failures
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(server.database.get_total_room_count().await.unwrap(), 0);
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_cancels_room_creation_during_cap_count() {
    assert_close_cancels_room_creation_during_cap_count(CloseDuringRoomCount::Application).await;
    assert_close_cancels_room_creation_during_cap_count(CloseDuringRoomCount::Server).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn close_at_room_creation_cap_handoff_prevents_the_insert() {
    assert_close_cancels_room_creation_during_cap_count(CloseDuringRoomCount::Handoff).await;
}

#[derive(Debug)]
enum CloseDuringRoomCount {
    Application,
    Server,
    Handoff,
}

async fn assert_close_cancels_room_creation_during_cap_count(stage: CloseDuringRoomCount) {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.unwrap();
    let mut database_adapter = DrainAfterCreateDatabase::new(database.clone());
    database_adapter.trigger_drain_after_create = false;
    database_adapter.conforming_pending_creation = true;
    let database_adapter = Arc::new(database_adapter);
    let lock = Arc::new(InMemoryDistributedLock::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database_adapter.clone(),
    )
    .await;
    let (creator, mut messages) =
        register_client(&server, "127.0.0.1:48102".parse().unwrap()).await;
    set_room_creation_test_app(&server, &creator).await;
    let close = server
        .connection_manager
        .close_signal_for(&creator)
        .unwrap();
    match stage {
        CloseDuringRoomCount::Application => {
            database.pause_next_get_application_room_count_for_test()
        }
        CloseDuringRoomCount::Server => database.pause_next_get_total_room_count_for_test(),
        CloseDuringRoomCount::Handoff => {
            *database_adapter
                .close_after_total_room_count
                .lock()
                .unwrap() = Some(close.clone());
        }
    }
    let mut dispatch = Box::pin(server.handle_client_message(
        &creator,
        queued_room_creation_frame(Some("NEW002".to_string())),
    ));
    if !matches!(stage, CloseDuringRoomCount::Handoff) {
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        let count_read = async {
            if matches!(stage, CloseDuringRoomCount::Application) {
                database
                    .wait_for_paused_get_application_room_count_for_test()
                    .await;
            } else {
                database
                    .wait_for_paused_get_total_room_count_for_test()
                    .await;
            }
        };
        tokio::select! {
            biased;
            () = &mut dispatch => panic!("creation finished before the {stage:?} count"),
            result = timeout(Duration::from_secs(1), count_read) => {
                result.expect("creator must reach the count under its leases");
            }
        }
        assert!(close.request_close(CloseReason::ActivityTimeout));
    }
    timeout(Duration::from_millis(10), dispatch)
        .await
        .expect("close must cancel the count without waiting for storage");
    assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
    for key in [
        "server_room_cap",
        "game_room_cap:creation-close",
        "room_join:creation-close:NEW002",
        &format!("application_room_cap:{CREATION_TEST_APP_ID}"),
    ] {
        assert!(!lock.is_locked(key).await.unwrap(), "leaked {key}");
    }
    assert_eq!(database.get_total_room_count().await.unwrap(), 0);
    assert_eq!(
        server.metrics.rooms_created.load(Ordering::Relaxed),
        0,
        "close must prevent even a later-rolled-back insert ({stage:?})"
    );
    assert_no_queued_message(&mut messages, "canceled creation sends no reply");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn room_creation_rolls_back_when_socket_closes_after_storage_admission() {
    let database = Arc::new(DrainAfterCreateDatabase::with_paused_create(
        create_test_database().await,
    ));
    let lock = Arc::new(InMemoryDistributedLock::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database.clone(),
    )
    .await;
    let (creator, mut messages) =
        register_client(&server, "127.0.0.1:48102".parse().unwrap()).await;
    let mut dispatch = Box::pin(server.handle_client_message(
        &creator,
        queued_room_creation_frame(Some("NEW003".to_string())),
    ));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    tokio::select! {
        biased;
        () = &mut dispatch => panic!("creation finished before the write"),
        result = timeout(Duration::from_secs(1), database.wait_for_committed_create()) => {
            result.expect("creator must enter the write before close");
        }
    }
    assert!(server
        .connection_manager
        .request_close_for(&creator, CloseReason::ActivityTimeout));
    assert!(futures_util::poll!(&mut dispatch).is_pending());
    assert!(lock
        .is_locked("room_join:creation-close:NEW003")
        .await
        .unwrap());
    database.unblock_create();
    timeout(Duration::from_secs(1), dispatch)
        .await
        .expect("the admitted creation must finish rollback");
    assert!(!lock
        .is_locked("room_join:creation-close:NEW003")
        .await
        .unwrap());
    server.unregister_client(&creator).await;
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
    assert_eq!(database.get_total_room_count().await.unwrap(), 0);
    assert_no_queued_message(&mut messages, "closed creator gets no baseline");
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn real_socket_teardown_finishes_while_room_creation_cap_is_held() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let key = "game_room_cap:creation-close";
    let lock = Arc::new(LockAttemptProbe::new(key));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        create_test_database().await,
    )
    .await;
    let held = lock.acquire(key, Duration::from_secs(30)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let app = crate::websocket::create_router("*").with_state(Arc::clone(&server));
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stop.await;
        })
        .await
        .unwrap();
    });
    let bound = Duration::from_secs(5);
    let (mut socket, _) = timeout(bound, connect_async(&url)).await.unwrap().unwrap();
    let frame = serde_json::to_string(&queued_room_creation_frame(None)).unwrap();
    socket.send(Message::text(frame.clone())).await.unwrap();
    lock.wait_for_attempts(2).await;
    let [creator] = server.connection_manager.client_ids().try_into().unwrap();
    assert!(server
        .connection_manager
        .request_close_for(&creator, CloseReason::ActivityTimeout));
    let close = timeout(bound, socket.next()).await;
    drop(socket);
    let remaining = server.wait_for_shutdown_connections(bound).await;
    assert!(
        matches!(close, Ok(Some(Ok(Message::Close(Some(frame))))) if u16::from(frame.code) == 4003)
    );
    assert_eq!(
        remaining, 0,
        "teardown must finish before the cap lock opens"
    );
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 0);
    assert!(lock.release(&held).await.unwrap());

    let (mut replacement, _) = timeout(bound, connect_async(&url)).await.unwrap().unwrap();
    replacement.send(Message::text(frame)).await.unwrap();
    let baseline = timeout(bound, replacement.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            serde_json::from_str::<ServerMessage>(baseline.to_text().unwrap()).unwrap(),
            ServerMessage::RoomJoined { .. }
        ),
        "replacement gets its own creation baseline"
    );
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
    drop(replacement);
    shutdown.send(()).unwrap();
    timeout(bound, serve).await.unwrap().unwrap();
}

impl LockAttemptProbe {
    pub(super) fn new(key: &str) -> Self {
        Self {
            inner: InMemoryDistributedLock::new(),
            key: key.to_string(),
            changed: watch::channel(0).0,
            try_acquire_gate: None,
        }
    }

    pub(super) fn with_try_acquire_gate(key: &str, gate: Arc<tokio::sync::Notify>) -> Self {
        Self {
            try_acquire_gate: Some(gate),
            ..Self::new(key)
        }
    }

    pub(super) async fn wait_for_attempts(&self, target: usize) {
        let mut changed = self.changed.subscribe();
        timeout(Duration::from_secs(1), async {
            while *changed.borrow_and_update() < target {
                changed
                    .changed()
                    .await
                    .expect("attempt sender remains open");
            }
        })
        .await
        .expect("contending operation attempts the lock");
    }
}

#[async_trait::async_trait]
impl DistributedLock for LockAttemptProbe {
    async fn acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<LockHandle> {
        if key == self.key {
            self.changed.send_modify(|attempts| *attempts += 1);
        }
        self.inner.acquire(key, ttl).await
    }

    async fn try_acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<Option<LockHandle>> {
        if let Some(gate) = self.try_acquire_gate.as_ref().filter(|_| key == self.key) {
            self.changed.send_modify(|attempts| *attempts += 1);
            gate.notified().await;
        }
        self.inner.try_acquire(key, ttl).await
    }

    async fn extend(&self, handle: &LockHandle, ttl: Duration) -> anyhow::Result<bool> {
        self.inner.extend(handle, ttl).await
    }

    async fn release(&self, handle: &LockHandle) -> anyhow::Result<bool> {
        self.inner.release(handle).await
    }

    async fn is_locked(&self, key: &str) -> anyhow::Result<bool> {
        self.inner.is_locked(key).await
    }

    async fn cleanup_expired_locks(&self) -> anyhow::Result<usize> {
        self.inner.cleanup_expired_locks().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn server_room_cap_is_atomic_across_games() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let lock = Arc::new(LockAttemptProbe::new("server_room_cap"));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            max_rooms: 1,
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database.clone(),
    )
    .await;
    let (first_player, mut first_rx) =
        register_client(&server, "127.0.0.1:48012".parse().unwrap()).await;
    let (second_player, mut second_rx) =
        register_client(&server, "127.0.0.1:48013".parse().unwrap()).await;
    let (third_player, mut third_rx) =
        register_client(&server, "127.0.0.1:48014".parse().unwrap()).await;

    // Park the first creator inside the server-wide count check so the second
    // creator of a *different* game must prove it serializes on the shared
    // `server_room_cap` lock instead of winning a stale-count race.
    database.pause_next_get_total_room_count_for_test();
    let paused_server = Arc::clone(&server);
    let paused_player = first_player;
    let paused_task = tokio::spawn(async move {
        paused_server
            .handle_join_room(
                &paused_player,
                "game-a".to_string(),
                Some("AAAAAA".to_string()),
                "one".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
    });
    database
        .wait_for_paused_get_total_room_count_for_test()
        .await;

    let waiting_server = Arc::clone(&server);
    let waiting_player = second_player;
    let waiting_task = tokio::spawn(async move {
        waiting_server
            .handle_join_room(
                &waiting_player,
                "game-b".to_string(),
                Some("BBBBBB".to_string()),
                "two".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
    });
    lock.wait_for_attempts(2).await;
    assert!(
        !waiting_task.is_finished(),
        "second create in another game must wait on the server-wide cap lock"
    );

    database.release_paused_get_total_room_count_for_test();
    paused_task.await.expect("paused create task completes");
    waiting_task.await.expect("waiting create task completes");
    let first_response = timeout(Duration::from_secs(1), first_rx.recv())
        .await
        .expect("first join answer arrives")
        .expect("first channel open");
    assert!(matches!(
        first_response.as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    let second_response = timeout(Duration::from_secs(1), second_rx.recv())
        .await
        .expect("second join answer arrives")
        .expect("second channel open");
    assert!(matches!(
        second_response.as_ref(),
        ServerMessage::RoomJoinFailed {
            error_code: Some(ErrorCode::MaxRoomsPerGameExceeded),
            ..
        }
    ));

    // A later creation must still be denied after the raced refusal.
    server
        .handle_join_room(
            &third_player,
            "game-c".to_string(),
            Some("CCCCCC".to_string()),
            "three".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let third_response = timeout(Duration::from_secs(1), third_rx.recv())
        .await
        .expect("third join answer arrives")
        .expect("third channel open");
    match third_response.as_ref() {
        ServerMessage::RoomJoinFailed { error_code, .. } => {
            assert_eq!(*error_code, Some(ErrorCode::MaxRoomsPerGameExceeded));
        }
        other => panic!("expected server-wide cap denial, got {other:?}"),
    }

    assert_eq!(
        server.database.get_total_room_count().await.expect("count"),
        1,
        "server-wide ceiling bounds total rooms across games"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_rechecks_drain_after_code_lock() {
    let database = create_test_database().await;
    let room = database
        .create_room(
            "drain-spectator-race".to_string(),
            Some("DRAIN1".to_string()),
            4,
            false,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room fixture is created");
    let lock = Arc::new(DrainOnLockAcquire::new(
        "room_join:drain-spectator-race:DRAIN1",
    ));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::clone(&lock) as Arc<dyn DistributedLock>,
        database,
    )
    .await;
    lock.attach_server(&server);
    let (spectator, mut receiver) =
        register_client(&server, "127.0.0.1:48390".parse().unwrap()).await;
    server
        .handle_join_as_spectator(
            &spectator,
            "drain-spectator-race".to_string(),
            "DRAIN1".to_string(),
            "watcher".to_string(),
            None,
        )
        .await;
    assert!(server.is_draining(), "code-lock acquisition starts drain");
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join produces a terminal response")
        .expect("response channel remains open");
    assert!(matches!(
        response.as_ref(),
        ServerMessage::SpectatorJoinFailed {
            error_code: Some(ErrorCode::ServerDraining),
            ..
        }
    ));
    assert!(
        server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup succeeds")
            .expect("room remains")
            .get_spectators()
            .is_empty(),
        "drain must not leave a spectator in storage"
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_rolls_back_when_drain_starts_after_storage_add() {
    let inner = create_test_database().await;
    let room = inner
        .create_room(
            "drain-spectator-storage".to_string(),
            Some("DRAIN3".to_string()),
            4,
            false,
            PlayerId::new_v4(),
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room fixture is created");
    let database = Arc::new(DrainAfterCreateDatabase::with_drain_after_spectator_add(
        inner,
    ));
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        Arc::clone(&database) as Arc<dyn GameDatabase>,
    )
    .await;
    database.attach_server(&server);
    let (spectator, mut receiver) =
        register_client(&server, "127.0.0.1:48393".parse().unwrap()).await;
    server
        .handle_join_as_spectator(
            &spectator,
            "drain-spectator-storage".to_string(),
            "DRAIN3".to_string(),
            "watcher".to_string(),
            None,
        )
        .await;
    assert!(server.is_draining(), "storage add starts drain");
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("spectator join responds");
    assert!(matches!(
        response.as_deref(),
        Some(ServerMessage::SpectatorJoinFailed {
            error_code: Some(ErrorCode::ServerDraining),
            ..
        })
    ));
    assert!(
        server
            .database
            .get_room_spectators(&room.id)
            .await
            .expect("spectator roster is readable")
            .is_empty(),
        "the committed row is rolled back"
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_cancels_backpressured_baseline_on_drain() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48391".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "drain-spectator-baseline".to_string(),
            Some("DRAIN2".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room = server
        .database
        .get_room("drain-spectator-baseline", "DRAIN2")
        .await
        .expect("room lookup succeeds")
        .expect("creator joins the room");
    drain_queued_messages(&mut creator_rx);
    let (sender, mut spectator_rx) = mpsc::channel(1);
    let fill_sender = sender.clone();
    let spectator = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48392".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("spectator registers");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("fill spectator baseline queue");
    let join_server = Arc::clone(&server);
    let mut join = tokio::spawn(async move {
        join_server
            .handle_join_as_spectator(
                &spectator,
                "drain-spectator-baseline".to_string(),
                "DRAIN2".to_string(),
                "watcher".to_string(),
                None,
            )
            .await;
    });
    wait_for_backpressure_event(&server).await;
    assert!(server.begin_shutdown_drain().started_by_this_call);
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::Pong)
    ));
    timeout(Duration::from_secs(1), &mut join)
        .await
        .expect("draining join completes")
        .expect("join task completes");
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorJoinFailed {
            error_code: Some(ErrorCode::ServerDraining),
            ..
        })
    ));
    assert!(server
        .database
        .get_room_spectators(&room.id)
        .await
        .expect("spectator roster is readable")
        .is_empty());
    assert!(!server.spectator_service.is_spectating(&spectator));
    let peer_message = creator_rx.try_recv();
    assert!(
        matches!(peer_message, Err(mpsc::error::TryRecvError::Empty)),
        "no join event reaches peers"
    );
}

/// Issue #2174: a spectator join paused after its pre-commit check holds the
/// shutdown drain gate, so drain cannot flip between that check and commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(miri, ignore)]
async fn spectator_join_commit_shares_gate_with_drain_between_check_and_commit() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let server = create_test_server_with_message_coordinator(
        ServerConfig::default(),
        Arc::clone(&coordinator) as Arc<dyn MessageCoordinator>,
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48394".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "drain-spectator-commit".to_string(),
            Some("DRNCG1".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room = server
        .database
        .get_room("drain-spectator-commit", "DRNCG1")
        .await
        .expect("room lookup succeeds")
        .expect("creator joins the room");
    drain_queued_messages(&mut creator_rx);
    let (spectator, mut spectator_rx) =
        register_client(&server, "127.0.0.1:48395".parse().unwrap()).await;

    let (reached_rx, release_tx) = coordinator.pause_next_initial_commit_for_test();
    let join_server = Arc::clone(&server);
    let join_task = tokio::spawn(async move {
        join_server
            .handle_join_as_spectator(
                &spectator,
                "drain-spectator-commit".to_string(),
                "DRNCG1".to_string(),
                "watcher".to_string(),
                None,
            )
            .await;
    });
    reached_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("spectator join reaches the pre-commit pause");

    // The join already passed `should_commit()`. Probe whether it holds the
    // shared gate while paused before commit.
    let gate_held = match server.shutdown_drain_commit_gate.try_lock() {
        Ok(_) => false,
        Err(std::sync::TryLockError::WouldBlock) => true,
        Err(std::sync::TryLockError::Poisoned(_)) => panic!("drain commit gate is poisoned"),
    };
    let drain_state = if gate_held {
        let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
        server.notify_next_shutdown_drain_attempt_for_test(attempt_tx);
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let drain_server = Arc::clone(&server);
        let drain_task = tokio::task::spawn_blocking(move || {
            let drain = drain_server.begin_shutdown_drain();
            let _ = completed_tx.send(());
            drain
        });
        attempt_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drain reaches the commit gate while the join is paused");
        assert!(
            !server.is_draining(),
            "drain must wait while the paused join holds the commit gate"
        );
        assert!(
            matches!(
                completed_rx.recv_timeout(Duration::from_millis(500)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "drain completed while the paused join held the commit gate"
        );
        Some((drain_task, completed_rx))
    } else {
        // Before the fix the gate is free. Flip drain inside the race window
        // and let the paused join continue to commit afterward.
        let drain = server.begin_shutdown_drain();
        assert!(drain.started_by_this_call, "test owns the drain window");
        None
    };
    release_tx
        .send(())
        .expect("join is waiting at the pre-commit pause");
    timeout(Duration::from_secs(5), join_task)
        .await
        .expect("spectator join completes")
        .expect("spectator join task succeeds");

    if let Some((drain_task, completed_rx)) = drain_state {
        completed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drain flips after the join commits");
        let drain = timeout(Duration::from_secs(5), drain_task)
            .await
            .expect("drain task completes after the join commits")
            .expect("drain task succeeds");
        assert!(drain.started_by_this_call, "the gated drain owns the flip");
        assert!(
            server.spectator_service.is_spectating(&spectator),
            "the join must finish before the gated drain flips"
        );
        assert!(
            !server
                .database
                .get_room_spectators(&room.id)
                .await
                .expect("spectators are readable")
                .is_empty(),
            "the join commits its durable row before drain"
        );
        let baseline = spectator_rx
            .try_recv()
            .expect("committed join baseline is queued");
        assert!(matches!(
            baseline.as_ref(),
            ServerMessage::SpectatorJoined(_)
        ));
    } else {
        assert!(
            !server.spectator_service.is_spectating(&spectator),
            "a spectator join must not commit after drain flips between the pre-commit check and commit"
        );
        assert!(
            server
                .database
                .get_room_spectators(&room.id)
                .await
                .expect("spectators are readable")
                .is_empty(),
            "drain after the pre-commit check must not leave a durable spectator row"
        );
        let refusal = spectator_rx
            .try_recv()
            .expect("rejected join terminal response is queued");
        assert!(
            matches!(
                refusal.as_ref(),
                ServerMessage::SpectatorJoinFailed {
                    error_code: Some(ErrorCode::ServerDraining),
                    ..
                }
            ),
            "the rejected join returns SERVER_DRAINING"
        );
    }
}

/// #826: the room gate handoff decides which departure the room observes.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_socket_close_respects_room_admission() {
    use crate::protocol::{ClientMessage, RoomOperationRequest, SpectatorStateChangeReason};

    for (close_at_handoff, close_after_removal) in [(true, false), (false, true), (false, false)] {
        let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnknownRouting));
        let fixture =
            setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
                .await;
        let mut peer_messages = fixture.survivor_rx;
        let room = fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        let server = &fixture.server;
        let (spectator, mut spectator_messages) =
            register_client(server, "127.0.0.1:48402".parse().unwrap()).await;
        server.set_client_protocol(
            &spectator,
            NegotiatedProtocol {
                version: 3,
                ..Default::default()
            },
        );
        server.set_client_room_operation_ids(&spectator, true);
        server
            .handle_join_as_spectator(
                &spectator,
                room.game_name,
                room.code,
                "Observer".into(),
                None,
            )
            .await;
        assert_next_message_matches(&mut spectator_messages, "spectator baseline", |frame| {
            matches!(frame, ServerMessage::SpectatorJoined(_))
        });
        assert_next_message_matches(&mut peer_messages, "spectator join event", |frame| {
            matches!(frame, ServerMessage::NewSpectatorJoined { .. })
        });
        let replay = server.reconnection_manager().unwrap();
        replay
            .buffer_event(&fixture.room_id, ServerMessage::Pong)
            .await;

        let close = server
            .connection_manager
            .close_signal_for(&spectator)
            .unwrap();
        if close_at_handoff {
            *coordinator.close_after_next_room_gate.lock().unwrap() = Some(close.clone());
        }
        let routes = if close_after_removal {
            Some(coordinator.clients.write().await)
        } else {
            None
        };
        let operation_id = uuid::Uuid::from_u128(0x400);
        let mut leave = Box::pin(server.handle_client_message(
            &spectator,
            ClientMessage::RoomOperation {
                operation_id,
                operation: Box::new(RoomOperationRequest::LeaveSpectator),
            },
        ));
        assert!(futures_util::poll!(&mut leave).is_pending());
        if close_after_removal {
            // Storage removal precedes route publication. Hold the route so
            // close can win here while the admitted leave still owns the lane.
            timeout(Duration::from_secs(1), async {
                while !fixture
                    .database
                    .get_room_spectators(&fixture.room_id)
                    .await
                    .unwrap()
                    .is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("admitted leave reaches storage removal");
            assert_no_queued_message(&mut peer_messages, "route publication is still held");
            close.request_close(CloseReason::ActivityTimeout);
        }
        drop(routes);
        timeout(Duration::from_secs(1), leave)
            .await
            .expect("leave finishes");

        if close_at_handoff {
            assert_eq!(close.requested_reason(), Some(CloseReason::ActivityTimeout));
            assert_eq!(
                server.spectator_service.spectator_room(&spectator),
                Some(fixture.room_id)
            );
            assert_no_queued_message(&mut spectator_messages, "no reply to the unadmitted leave");
            assert_no_queued_message(&mut peer_messages, "no room event for the unadmitted leave");
        } else if !close_after_removal {
            assert_next_message_matches(
                &mut spectator_messages,
                "correlated spectator leave",
                |frame| {
                    matches!(frame, ServerMessage::RoomOperationResult { operation_id: id, result }
                    if *id == operation_id && matches!(result.as_ref(), crate::protocol::RoomOperationResult::SpectatorLeft {
                        reason: Some(SpectatorStateChangeReason::VoluntaryLeave), ..
                    }))
                },
            );
        }
        server.unregister_client(&spectator).await;
        let expected_reason = if close_at_handoff {
            SpectatorStateChangeReason::Disconnected
        } else {
            SpectatorStateChangeReason::VoluntaryLeave
        };
        assert_next_message_matches(
            &mut peer_messages,
            "exact terminal spectator departure",
            |frame| {
                matches!(frame, ServerMessage::SpectatorDisconnected { spectator_id, reason: Some(reason), current_spectators, .. }
                if *spectator_id == spectator && *reason == expected_reason && current_spectators.is_empty())
            },
        );
        assert_no_queued_message(&mut peer_messages, "teardown publishes only one departure");
        let replayed_reasons: Vec<_> = replay
            .get_missed_events(&fixture.room_id, 0)
            .await
            .events
            .into_iter()
            .filter_map(|event| match event {
                ServerMessage::SpectatorDisconnected {
                    spectator_id,
                    reason,
                    ..
                } if spectator_id == spectator => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(replayed_reasons, [Some(expected_reason)]);
        assert_eq!(server.spectator_service.spectator_room(&spectator), None);
        assert!(fixture
            .database
            .get_room_spectators(&fixture.room_id)
            .await
            .unwrap()
            .is_empty());
    }
}

/// A spectator refusal must let its coordinator finish a started delivery.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_refusal_finishes_started_delivery_after_close() {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnknownRouting));
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), coordinator.clone())
            .await;
    let (player, _messages) = register_client(&server, "127.0.0.1:48402".parse().unwrap()).await;
    server.set_client_protocol(
        &player,
        NegotiatedProtocol {
            version: 3,
            ..Default::default()
        },
    );
    server.set_client_room_operation_ids(&player, true);
    let pause = Arc::new(UnregisterPause {
        player,
        reached: Notify::new(),
        release: Notify::new(),
    });
    *coordinator.operation_failure_pause.lock().unwrap() = Some(Arc::clone(&pause));
    let mut leave = Box::pin(server.handle_client_message(
        &player,
        ClientMessage::RoomOperation {
            operation_id: uuid::Uuid::from_u128(0x400),
            operation: Box::new(RoomOperationRequest::LeaveSpectator),
        },
    ));
    timeout(Duration::from_secs(1), async {
        tokio::select! {
            () = pause.reached.notified() => {},
            () = &mut leave => panic!("leave returned before the refusal reached the coordinator"),
        }
    })
    .await
    .expect("the refusal reaches the coordinator");
    assert!(server
        .connection_manager
        .request_close_for(&player, CloseReason::ActivityTimeout));
    assert!(
        futures_util::poll!(&mut leave).is_pending(),
        "close must let the coordinator finish a started refusal delivery"
    );
    pause.release.notify_one();
    timeout(Duration::from_secs(1), leave)
        .await
        .expect("started refusal finishes");
}

/// Issue #647 identity slice: a voluntary `LeaveSpectator` races the physical
/// disconnect teardown for the same spectator session. The lifecycle gate
/// must serialize the two detaches so exactly one wins, the events carry the
/// winner's reason, the losing operation is inert, and the roster and local
/// role end clean. This order parks the leave's owned detach on the room
/// event gate while it holds the lifecycle gate; the disconnect must wait
/// behind it and detach nothing.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_leave_wins_disconnect_race_with_exactly_one_voluntary_detach() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48401".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "spectator-detach-race".to_string(),
            Some("SDRACE".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room = server
        .database
        .get_room("spectator-detach-race", "SDRACE")
        .await
        .expect("room lookup succeeds")
        .expect("creator joins the room");
    drain_queued_messages(&mut creator_rx);
    let (spectator, mut spectator_rx) =
        register_client(&server, "127.0.0.1:48402".parse().unwrap()).await;
    server
        .handle_join_as_spectator(
            &spectator,
            "spectator-detach-race".to_string(),
            "SDRACE".to_string(),
            "watcher".to_string(),
            None,
        )
        .await;
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorJoined(_))
    ));
    drain_queued_messages(&mut creator_rx);

    let room_gate = server
        .message_coordinator
        .lock_room_event_mutation(&room.id)
        .await;
    let leave_server = Arc::clone(&server);
    let leave_spectator = spectator;
    let mut leave =
        tokio::spawn(async move { leave_server.spectator_service.leave(&leave_spectator).await });
    for _ in 0..64 {
        if leave.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !leave.is_finished(),
        "leave must park on the held room event gate before detaching"
    );

    let disconnect_server = Arc::clone(&server);
    let disconnect_spectator = spectator;
    let mut disconnect = tokio::spawn(async move {
        disconnect_server
            .unregister_client(&disconnect_spectator)
            .await;
    });
    for _ in 0..64 {
        if disconnect.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !disconnect.is_finished(),
        "disconnect must wait on the lifecycle gate the leave's detach holds"
    );

    drop(room_gate);
    let leave_outcome = timeout(Duration::from_secs(1), &mut leave)
        .await
        .expect("leave completes after the room gate drops")
        .expect("leave task joins");
    let Ok(()) = leave_outcome else {
        panic!("the winning leave reports success: {leave_outcome:?}");
    };
    timeout(Duration::from_secs(1), &mut disconnect)
        .await
        .expect("disconnect completes after the leave releases the lifecycle gate")
        .expect("disconnect task joins");

    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorLeft {
            reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
            ..
        })
    ));
    assert!(matches!(
        creator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorDisconnected {
            spectator_id,
            reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
            ..
        }) if *spectator_id == spectator
    ));
    assert_no_queued_message(
        &mut creator_rx,
        "the losing disconnect must not publish a second spectator event",
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
    assert!(server
        .database
        .get_room_spectators(&room.id)
        .await
        .expect("spectator roster is readable")
        .is_empty());
    assert_eq!(
        server.spectator_service.retry_disconnected_detaches().await,
        0,
        "no ghost detach work may remain after the race"
    );
}

/// Issue #647 identity slice: the disconnect-first order of the same race.
/// The disconnect's detach parks on the room event gate while holding the
/// lifecycle gate; a concurrent voluntary leave must wait behind it and end
/// inert (no second detach, no extra event, no resurrected role).
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn spectator_disconnect_wins_race_and_the_late_leave_detaches_nothing() {
    let server = create_test_server().await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48403".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "spectator-detach-race-b".to_string(),
            Some("SDRACB".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room = server
        .database
        .get_room("spectator-detach-race-b", "SDRACB")
        .await
        .expect("room lookup succeeds")
        .expect("creator joins the room");
    drain_queued_messages(&mut creator_rx);
    let (spectator, mut spectator_rx) =
        register_client(&server, "127.0.0.1:48404".parse().unwrap()).await;
    server
        .handle_join_as_spectator(
            &spectator,
            "spectator-detach-race-b".to_string(),
            "SDRACB".to_string(),
            "watcher".to_string(),
            None,
        )
        .await;
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorJoined(_))
    ));
    drain_queued_messages(&mut creator_rx);

    let room_gate = server
        .message_coordinator
        .lock_room_event_mutation(&room.id)
        .await;
    let disconnect_server = Arc::clone(&server);
    let disconnect_spectator = spectator;
    let mut disconnect = tokio::spawn(async move {
        disconnect_server
            .unregister_client(&disconnect_spectator)
            .await;
    });
    for _ in 0..64 {
        if disconnect.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !disconnect.is_finished(),
        "disconnect must park on the held room event gate before detaching"
    );

    // Mechanism pin: the disconnect acquired the lifecycle gate before its
    // detach parked, so the late leave's lock attempt can only block behind
    // the disconnect's hold.
    let lifecycle = server
        .connection_manager
        .client_lifecycle(&spectator)
        .expect("the disconnect has not removed the client yet");
    let attempts_before = lifecycle.lock_attempt_count_for_test();

    let leave_server = Arc::clone(&server);
    let leave_spectator = spectator;
    let mut leave =
        tokio::spawn(async move { leave_server.spectator_service.leave(&leave_spectator).await });
    timeout(
        Duration::from_secs(1),
        lifecycle.wait_for_lock_attempt_after_for_test(attempts_before),
    )
    .await
    .expect("the late leave attempts the lifecycle lock the disconnect holds");
    for _ in 0..64 {
        if leave.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !leave.is_finished(),
        "the late leave must wait on the lifecycle gate the disconnect holds"
    );

    drop(room_gate);
    timeout(Duration::from_secs(1), &mut disconnect)
        .await
        .expect("disconnect completes after the room gate drops")
        .expect("disconnect task joins");

    // The departing spectator's own acknowledgement carries the winner's
    // reason; test 1 pins the leave-side acknowledgement, this pins the
    // disconnect-side one.
    assert!(matches!(
        spectator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorLeft {
            reason: Some(crate::protocol::SpectatorStateChangeReason::Disconnected),
            ..
        })
    ));

    let leave_outcome = timeout(Duration::from_secs(1), &mut leave)
        .await
        .expect("leave completes after the disconnect releases the lifecycle gate")
        .expect("leave task joins");
    let Err(leave_error) = leave_outcome else {
        panic!("the losing leave must not report success: {leave_outcome:?}");
    };
    assert_eq!(
        leave_error.code,
        Some(ErrorCode::StorageError),
        "the losing leave fails closed without touching state: {leave_error:?}"
    );

    assert!(matches!(
        creator_rx.recv().await.as_deref(),
        Some(ServerMessage::SpectatorDisconnected {
            spectator_id,
            reason: Some(crate::protocol::SpectatorStateChangeReason::Disconnected),
            ..
        }) if *spectator_id == spectator
    ));
    assert_no_queued_message(
        &mut creator_rx,
        "the losing leave must not publish a second spectator event",
    );
    assert!(!server.spectator_service.is_spectating(&spectator));
    assert!(
        server
            .connection_manager
            .client_lifecycle(&spectator)
            .is_none(),
        "the disconnect removed the connection before the leave resumed"
    );
    assert!(server
        .database
        .get_room_spectators(&room.id)
        .await
        .expect("spectator roster is readable")
        .is_empty());
    assert_eq!(
        server.spectator_service.retry_disconnected_detaches().await,
        0,
        "no ghost detach work may remain after the race"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_server_rejects_room_creation_without_consuming_join_locks() {
    let server = create_test_server().await;

    // A room that exists before the drain flip: its joins stay admitted in
    // the grace window, so the same window can contrast the charged join
    // path with the budget-free creation refusal.
    let (host_id, mut host_receiver) =
        register_client(&server, "127.0.0.1:48008".parse().unwrap()).await;
    server
        .handle_join_room(
            &host_id,
            "test-game".to_string(),
            Some("DRN100".to_string()),
            "host".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let joined = timeout(Duration::from_secs(1), host_receiver.recv())
        .await
        .expect("channel still open")
        .expect("host join message present");
    assert!(
        matches!(joined.as_ref(), ServerMessage::RoomJoined(_)),
        "host room must exist before the drain flips"
    );

    let drain = server.begin_shutdown_drain();
    assert!(
        drain.started_by_this_call,
        "test must transition the server into draining"
    );

    for (room_code, port) in [(None, 48009), (Some("ABSENT"), 48010)] {
        let (player_id, mut receiver) =
            register_client(&server, format!("127.0.0.1:{port}").parse().unwrap()).await;

        server
            .handle_join_room(
                &player_id,
                "test-game".to_string(),
                room_code.map(str::to_string),
                "player".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;

        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("channel still open")
            .expect("join failure message present");
        match response.as_ref() {
            ServerMessage::RoomJoinFailed { reason, error_code } => {
                assert_eq!(
                    *error_code,
                    Some(ErrorCode::ServerDraining),
                    "room creation during drain should be reported as SERVER_DRAINING"
                );
                assert!(
                    reason.contains("draining"),
                    "rejection reason should mention draining: {reason}"
                );
            }
            other => panic!("expected RoomJoinFailed, got {other:?}"),
        }

        if let Some(code) = room_code {
            assert!(
                server
                    .database
                    .get_room("test-game", code)
                    .await
                    .expect("room lookup succeeds")
                    .is_none(),
                "provided room code must not be created during drain"
            );
            assert!(
                !server
                    .distributed_lock
                    .is_locked(&format!("room_join:test-game:{code}"))
                    .await
                    .expect("room join lock check succeeds"),
                "early drain rejection should happen before room-join lock acquisition"
            );
        }
        assert!(
            !server
                .distributed_lock
                .is_locked("game_room_cap:test-game")
                .await
                .expect("room cap lock check succeeds"),
            "drain rejection should happen before room-cap lock acquisition"
        );
        // The creation fast-path also precedes the join/creation budget
        // charge: a drain-window create flood is bounded by the charged
        // error-reply gate (issue #518), not by the join bucket.
        assert!(
            server
                .rate_limiter
                .get_player_stats(&player_id)
                .await
                .is_none(),
            "a drain-window creation refusal must not spend or create join/creation budget state"
        );
    }

    // The deliberate asymmetry: an existing-room join in the same window is
    // admitted and pays the join budget like every join frame.
    let (joiner_id, mut joiner_receiver) =
        register_client(&server, "127.0.0.1:48011".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner_id,
            "test-game".to_string(),
            Some("DRN100".to_string()),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let admitted = timeout(Duration::from_secs(1), joiner_receiver.recv())
        .await
        .expect("channel still open")
        .expect("drain-window join message present");
    assert!(
        matches!(admitted.as_ref(), ServerMessage::RoomJoined(_)),
        "an existing-room join stays admitted during drain"
    );
    let stats = server
        .rate_limiter
        .get_player_stats(&joiner_id)
        .await
        .expect("an admitted join creates the player's budget entry");
    assert_eq!(
        stats.join_attempts, 1,
        "the admitted drain-window join spends exactly one join attempt"
    );
    assert_eq!(stats.room_creations, 0);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_room_creation_rechecks_after_cap_lock_race() {
    let trigger_lock = Arc::new(DrainOnLockAcquire::new("game_room_cap:test-game"));
    let distributed_lock: Arc<dyn DistributedLock> = trigger_lock.clone();
    let message_coordinator: Arc<dyn MessageCoordinator> =
        Arc::new(InMemoryMessageCoordinator::new());
    let database = create_test_database().await;
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        distributed_lock,
        database,
    )
    .await;
    trigger_lock.attach_server(&server);
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48030".parse().unwrap()).await;

    server
        .handle_join_room(
            &player_id,
            "test-game".to_string(),
            Some("RACE01".to_string()),
            "player".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert!(
        server.is_draining(),
        "test lock should transition the server into draining after cap-lock acquisition"
    );
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("join failure message present");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { reason, error_code } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::ServerDraining),
                "room creation that races with drain should be reported as SERVER_DRAINING"
            );
            assert!(
                reason.contains("draining"),
                "rejection reason should mention draining: {reason}"
            );
        }
        other => panic!("expected RoomJoinFailed, got {other:?}"),
    }

    assert!(
        server
            .database
            .get_room("test-game", "RACE01")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "room must not be created after the server enters drain"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("room_join:test-game:RACE01")
            .await
            .expect("room join lock check succeeds"),
        "room-join lock must be released after late drain rejection"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("game_room_cap:test-game")
            .await
            .expect("room cap lock check succeeds"),
        "room-cap lock must be released after late drain rejection"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_room_creation_rolls_back_after_create_race() {
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let message_coordinator: Arc<dyn MessageCoordinator> =
        Arc::new(InMemoryMessageCoordinator::new());
    let database = Arc::new(DrainAfterCreateDatabase::new(create_test_database().await));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    database.attach_server(&server);
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48031".parse().unwrap()).await;

    server
        .handle_join_room(
            &player_id,
            "test-game".to_string(),
            Some("RACE02".to_string()),
            "player".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert!(
        server.is_draining(),
        "test lock should transition the server into draining after room creation"
    );
    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("channel still open")
        .expect("join failure message present");
    match response.as_ref() {
        ServerMessage::RoomJoinFailed { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::ServerDraining),
                "room creation that finishes during drain should be reported as SERVER_DRAINING"
            );
        }
        other => panic!("expected RoomJoinFailed, got {other:?}"),
    }

    assert!(
        server
            .database
            .get_room("test-game", "RACE02")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "room created during drain must be rolled back before releasing the join lock"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("room_join:test-game:RACE02")
            .await
            .expect("room join lock check succeeds"),
        "room-join lock must be released after rollback"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("game_room_cap:test-game")
            .await
            .expect("room cap lock check succeeds"),
        "room-cap lock must be released after rollback"
    );
    assert_eq!(
        server.metrics.rooms_deleted.load(Ordering::Relaxed),
        1,
        "drain rollback of a just-created room must count exactly one deletion"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_room_creation_cancels_baseline_before_it_is_queued() {
    for (case, requested_code, expected_code) in [
        ("explicit code", Some("DRNBSL"), "DRNBSL"),
        ("generated code", None, "DRNBS2"),
    ] {
        let server = create_test_server().await;
        if requested_code.is_none() {
            server.script_room_codes_for_test([expected_code]);
        }
        let database = server
            .database
            .as_any()
            .downcast_ref::<InMemoryDatabase>()
            .expect("test server uses in-memory storage");
        let (creator, mut receiver) =
            register_client(&server, "127.0.0.1:48032".parse().unwrap()).await;
        database.pause_next_get_room_by_id_for_test();

        let join_task = tokio::spawn({
            let server = Arc::clone(&server);
            async move {
                server
                    .handle_join_room(
                        &creator,
                        "drain-baseline".to_string(),
                        requested_code.map(str::to_string),
                        "creator".to_string(),
                        Some(4),
                        Some(true),
                        None,
                        None,
                        None,
                    )
                    .await;
            }
        });
        timeout(
            Duration::from_secs(1),
            database.wait_for_paused_get_room_by_id_for_test(),
        )
        .await
        .expect("creator baseline reaches room read");
        assert!(
            server
                .database
                .get_room("drain-baseline", expected_code)
                .await
                .expect("room lookup succeeds")
                .is_none(),
            "new room stays hidden before its baseline commits: {case}"
        );
        assert_eq!(database.get_total_room_count().await.unwrap(), 1);
        assert!(server.begin_shutdown_drain().started_by_this_call);
        database.release_paused_get_room_by_id_for_test();
        timeout(Duration::from_secs(1), join_task)
            .await
            .expect("creator join finishes")
            .expect("join task succeeds");

        let response = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("creator gets a response")
            .expect("response exists");
        assert!(
            matches!(
                response.as_ref(),
                ServerMessage::RoomJoinFailed {
                    error_code: Some(ErrorCode::ServerDraining),
                    ..
                }
            ),
            "creation must not publish RoomJoined after drain ({case}): {response:?}"
        );
        assert!(
            server
                .database
                .get_room("drain-baseline", expected_code)
                .await
                .expect("room lookup succeeds")
                .is_none(),
            "unpublished room must be removed: {case}"
        );
        assert_eq!(server.get_client_room(&creator).await, None, "{case}");
        assert_eq!(
            server.metrics.rooms_deleted.load(Ordering::Relaxed),
            1,
            "{case}"
        );
    }
}

/// Issue #658: a baseline canceled after provisional publication must hide
/// the room again when deletion also fails.
#[tokio::test(start_paused = true)]
async fn canceled_creator_baseline_with_failed_delete_is_repaired() {
    let server = create_test_server().await;
    let database = server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage");
    let (creator, mut receiver) =
        register_client(&server, "127.0.0.1:48323".parse().unwrap()).await;
    database.pause_next_get_room_by_id_for_test();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .handle_join_room(
                    &creator,
                    "canceled-baseline".into(),
                    Some("CAN001".into()),
                    "Creator".into(),
                    Some(4),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
        }
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_get_room_by_id_for_test(),
    )
    .await
    .expect("creator reaches baseline read");
    database.fail_next_delete_room_for_test();
    assert!(server.begin_shutdown_drain().started_by_this_call);
    database.release_paused_get_room_by_id_for_test();
    timeout(Duration::from_secs(1), task)
        .await
        .expect("creator finishes")
        .expect("creator task succeeds");
    assert!(matches!(
        receiver.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoinFailed {
            error_code: Some(ErrorCode::ServerDraining),
            ..
        }
    ));
    assert!(database
        .get_room("canceled-baseline", "CAN001")
        .await
        .unwrap()
        .is_none());
    assert_eq!(database.pending_room_ids().await.unwrap().len(), 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_joined.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn unpublished_created_room_rollback_counts_rooms_deleted() {
    let server = create_test_server().await;
    let (creator_id, creator_rx) =
        register_client(&server, "127.0.0.1:48140".parse().unwrap()).await;
    // Dropping the receiver makes the RoomJoined baseline undeliverable, which
    // forces the post-admission rollback of the exclusively-created room.
    drop(creator_rx);

    let deleted_before = server.metrics.rooms_deleted.load(Ordering::Relaxed);
    server
        .handle_join_room(
            &creator_id,
            "rollback-count".to_string(),
            None,
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert_eq!(
        server.get_client_room(&creator_id).await,
        None,
        "rollback of the unpublished creation unroutes the creator"
    );
    assert_eq!(
        server.metrics.rooms_deleted.load(Ordering::Relaxed),
        deleted_before + 1,
        "rolling back an unpublished exclusive room creation must count exactly one deletion"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn empty_room_sweep_counts_rooms_deleted() {
    let server = create_test_server_with_config(ServerConfig {
        room_cleanup_interval: Duration::from_secs(1),
        empty_room_timeout: Duration::ZERO,
        ..ServerConfig::default()
    })
    .await;
    let (player_id, _receiver) = register_client(&server, "127.0.0.1:48141".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "deleted-counting".to_string(),
            Some("DELBTN".to_string()),
            4,
            true,
            player_id,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    // `create_room` seats the creator; the sweep only reaps occupant-free rooms.
    server
        .database
        .remove_player_from_room(&room.id, &player_id)
        .await
        .expect("creator removal succeeds")
        .expect("creator existed");
    server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage")
        .backdate_room_activity_for_test(&room.id, jiff::SignedDuration::from_mins(5))
        .await;

    let deleted_before = server.metrics.rooms_deleted.load(Ordering::Relaxed);
    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    timeout(Duration::from_secs(2), async {
        loop {
            let deleted = server.metrics.rooms_deleted.load(Ordering::Relaxed);
            if deleted == deleted_before + 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the empty-room sweep must count its deletion");
    assert!(
        server
            .database
            .get_room_by_id(&room.id)
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "counted deletion corresponds to a removed room"
    );

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");
}

/// Every completed maintenance sweep must be counted with its wall
/// duration: a silent sweep is invisible occupancy cost (the C3
/// maintenance-complexity signal has no input). Red-proofs the
/// `record_maintenance_sweep` seam — deleting the recording call fails the
/// counter-advance wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn maintenance_sweep_accounting_records_every_completed_sweep() {
    let server = create_test_server_with_config(ServerConfig {
        room_cleanup_interval: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;

    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    timeout(Duration::from_secs(5), async {
        loop {
            if server
                .metrics
                .maintenance_sweeps_total
                .load(Ordering::Relaxed)
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("completed sweeps must advance the sweep counter");

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");

    // The duration stamp exists and flows through the snapshot the
    // Prometheus renderer reads (monotonic elapsed, so any non-negative
    // value is honest; the advance itself is the pinned behavior).
    let cleanup = server.metrics.snapshot().await.cleanup;
    assert!(
        cleanup.maintenance_sweeps_total >= 2,
        "snapshot must carry the sweep count, got {}",
        cleanup.maintenance_sweeps_total
    );
}

/// The live-state gauges must answer exact counts off the same state the
/// players see: rooms, seated occupants, the pending-publication backlog,
/// and pending reconnections. These are the capacity campaign's live-object
/// observables.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_state_sample_counts_rooms_occupants_and_pending_reconnections() {
    let server = create_test_server_with_config(ServerConfig {
        enable_reconnection: true,
        ..ServerConfig::default()
    })
    .await;

    let empty = server.live_state_sample().await;
    assert_eq!(empty.rooms, Some(0), "no rooms yet");
    assert_eq!(empty.occupants, Some(0), "no occupants yet");
    assert_eq!(empty.pending_publications, Some(0), "no backlog yet");
    assert_eq!(empty.pending_reconnections, Some(0), "no pending yet");

    let (player, mut player_rx) =
        register_client(&server, "127.0.0.1:48171".parse().unwrap()).await;
    server.set_client_protocol(
        &player,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    server
        .handle_join_room(
            &player,
            "live-state".to_string(),
            Some("LVST01".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let _ = drain_queued_messages(&mut player_rx);
    let room_id = server
        .get_client_room(&player)
        .await
        .expect("the join seated the creator");

    let occupied = server.live_state_sample().await;
    assert_eq!(occupied.rooms, Some(1), "one live room");
    assert_eq!(occupied.occupants, Some(1), "the seated creator");
    assert_eq!(
        occupied.pending_publications,
        Some(0),
        "a published room is not backlog"
    );

    // Arming a reconnection record (the disconnect window's pending claim)
    // must be visible to the scrape.
    let manager = server
        .reconnection_manager()
        .expect("reconnection is enabled");
    let player_info = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("room lookup succeeds")
        .expect("room exists")
        .players
        .get(&player)
        .cloned()
        .expect("seated player info");
    manager
        .register_disconnection(player, room_id, false, Some(player_info), 0)
        .await;

    let pending = server.live_state_sample().await;
    assert_eq!(
        pending.pending_reconnections,
        Some(1),
        "the armed reconnection record is live state"
    );
    assert_eq!(pending.rooms, Some(1), "rooms unchanged");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_room_creation_rejection_does_not_wait_on_full_queue() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(1);
    let fill_sender = sender.clone();
    let player_id = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48015".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("test setup should fill outbound queue");

    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test must transition the server into draining"
    );

    timeout(
        Duration::from_millis(100),
        server.handle_join_room(
            &player_id,
            "test-game".to_string(),
            None,
            "player".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        ),
    )
    .await
    .expect("drain rejection must not wait for slow-consumer delivery timeout");

    assert_next_message_matches(&mut receiver, "pre-filled queue item", |message| {
        matches!(message, ServerMessage::Pong)
    });
    assert_no_queued_message(
        &mut receiver,
        "full queue should skip the drain rejection instead of waiting",
    );
    assert_eq!(
        server
            .metrics
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        0,
        "best-effort drain rejection must not reclassify the client as slow consumer"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("game_room_cap:test-game")
            .await
            .expect("room cap lock check succeeds"),
        "drain rejection should still happen before room-cap lock acquisition"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_server_rejects_late_client_registration() {
    let server = create_test_server().await;
    let drain = server.begin_shutdown_drain();
    assert!(
        drain.started_by_this_call,
        "test must transition the server into draining"
    );

    let (sender, _receiver) = mpsc::channel(1);
    let result = server
        .register_client_with_close(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48013".parse().unwrap(),
        )
        .await;

    assert!(
        matches!(result, Err(RegisterClientError::ServerDraining)),
        "late WebSocket registration after drain must be rejected before entering the connection manager"
    );
    assert!(
        server.connection_manager.client_ids().is_empty(),
        "drain-rejected registration must not leave a client in the connection manager"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_unregister_upgrades_activity_timeout_close_to_shutdown() {
    let server = create_test_server().await;
    let (sender, _receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48016".parse().unwrap())
        .await
        .expect("client registration succeeds before drain");

    assert!(
        server.connection_manager.request_close_for(
            &player_id,
            crate::coordination::CloseReason::ActivityTimeout
        ),
        "test setup should pin the activity-timeout race loser first"
    );
    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test must transition the server into draining"
    );

    server.unregister_client(&player_id).await;

    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::Shutdown),
        "draining unregister must restore the semantic shutdown close"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_unregister_rechecks_drain_after_mid_unregister_detach() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::SpectatorLeftSend,
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    coordinator.attach_server(&server);

    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48017".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("WATCH1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&creator, room.id)
        .await;

    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let spectator = server
        .register_client_with_close(sender, close, "127.0.0.1:48018".parse().unwrap())
        .await
        .expect("spectator registration succeeds before drain");
    server
        .spectator_service
        .join(
            &spectator,
            "test-game".to_string(),
            "WATCH1".to_string(),
            "watcher".to_string(),
        )
        .await
        .expect("spectator join succeeds");
    assert_next_message_matches(&mut receiver, "spectator join confirmation", |message| {
        matches!(message, ServerMessage::SpectatorJoined(_))
    });
    assert_next_message_matches(
        &mut creator_rx,
        "spectator join room notification",
        |message| matches!(message, ServerMessage::NewSpectatorJoined { .. }),
    );
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection enabled for test server");
    let pending_reconnect = PlayerId::new_v4();
    let _token = reconnection_manager
        .register_disconnection(pending_reconnect, room.id, false, None, 0)
        .await;
    assert!(
        !server.is_draining(),
        "test setup must not enter drain before unregister begins"
    );

    server.unregister_client(&spectator).await;

    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "SpectatorLeft delivery should start drain during unregister"
    );
    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::Shutdown),
        "unregister must re-read drain state after awaited detach work"
    );
    assert_no_queued_message(
        &mut receiver,
        "drain during spectator detach must skip SpectatorLeft",
    );
    assert_no_queued_message(
        &mut creator_rx,
        "drain during spectator detach must skip SpectatorDisconnected",
    );
    let replay = reconnection_manager.get_missed_events(&room.id, 0).await;
    assert!(
        replay
            .events
            .iter()
            .all(|event| !matches!(event, ServerMessage::SpectatorDisconnected { .. })),
        "drain during spectator detach must not replay-record SpectatorDisconnected"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_unregister_discards_reconnect_when_drain_starts_during_leave() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::RoomlessRegister));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    coordinator.attach_server(&server);

    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48020".parse().unwrap())
        .await
        .expect("client registration succeeds before drain");
    let (survivor_id, mut survivor_receiver) =
        register_client(&server, "127.0.0.1:48021".parse().unwrap()).await;

    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN2".to_string()),
            4,
            true,
            player_id,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&player_id, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor_id,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor_id, room.id)
        .await;

    server.unregister_client(&player_id).await;

    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "roomless re-registration in leave_room should start drain"
    );
    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::Shutdown),
        "shutdown drain must win over normal unregister after leave_room awaits"
    );
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection enabled for test server");
    assert!(
        !reconnection_manager
            .has_pending_reconnection(&player_id)
            .await,
        "pending reconnect created before drain must be discarded"
    );
    assert_eq!(
        server
            .metrics
            .reconnection_sessions_active
            .load(Ordering::Relaxed),
        0,
        "discarding the drain-lost reconnect should restore the active gauge"
    );
    assert_no_queued_message(&mut receiver, "drain during leave_room must skip RoomLeft");
    assert_no_queued_message(
        &mut survivor_receiver,
        "drain during leave_room must skip PlayerLeft",
    );
    assert_eq!(
        coordinator.room_left_send_calls.load(Ordering::Relaxed),
        0,
        "RoomLeft delivery path must not run after drain starts"
    );
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Relaxed),
        0,
        "PlayerLeft broadcast path must not run after drain starts"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_unregister_upgrades_close_when_drain_starts_during_coordinator_unregister() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnregisterLocal));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    coordinator.attach_server(&server);

    let (sender, _receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48022".parse().unwrap())
        .await
        .expect("client registration succeeds before drain");

    server.unregister_client(&player_id).await;

    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "coordinator unregister should start drain"
    );
    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::Shutdown),
        "final drain check must upgrade close reason before remove_client"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_leave_room_skips_roomleft_when_drain_starts_inside_send() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::RoomLeftSend));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    coordinator.attach_server(&server);

    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48023".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48024".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN3".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;

    server.leave_room(&leaver).await;

    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "RoomLeft conditional send should start drain"
    );
    assert_eq!(
        coordinator.room_left_send_calls.load(Ordering::Relaxed),
        0,
        "RoomLeft must not be delivered after drain starts inside send"
    );
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Relaxed),
        0,
        "PlayerLeft must not broadcast after drain starts inside RoomLeft send"
    );
    assert_no_queued_message(
        &mut leaver_rx,
        "RoomLeft must not be delivered after drain starts inside send",
    );
    assert_no_queued_message(
        &mut survivor_rx,
        "PlayerLeft must not be delivered after drain starts inside send",
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn missing_terminal_tail_suppresses_incomplete_player_left() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::MissingTerminalTail,
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48025".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48026".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "terminal-tail-test".to_string(),
            Some("TAIL01".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;

    server.leave_room(&leaver).await;

    assert_no_queued_message(
        &mut leaver_rx,
        "tail failure must suppress RoomLeft with its failed transaction",
    );
    assert_no_queued_message(
        &mut survivor_rx,
        "v3 peers must never receive PlayerLeft without a complete terminal watermark",
    );
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_leave_room_cancels_backpressured_roomleft() {
    let server = create_test_server().await;
    let (sender, mut receiver) = mpsc::channel(1);
    let fill_sender = sender.clone();
    let leaver = server
        .connection_manager
        .register_client(
            sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48027".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("client registration succeeds");
    fill_sender
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("test setup should fill leaver queue");
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN5".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;

    let leave_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server.leave_room(&leaver).await;
        }
    });

    wait_for_backpressure_event(&server).await;
    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test should start drain while RoomLeft is waiting for queue capacity"
    );
    timeout(Duration::from_secs(1), leave_task)
        .await
        .expect("leave task should finish after drain cancels delivery")
        .expect("leave task should not panic");

    assert_next_message_matches(&mut receiver, "pre-filled leaver queue item", |message| {
        matches!(message, ServerMessage::Pong)
    });
    assert_no_queued_message(
        &mut receiver,
        "RoomLeft must not be enqueued after drain starts while backpressured",
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_leave_room_skips_playerleft_when_drain_starts_inside_broadcast() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PlayerLeftBroadcast,
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), message_coordinator)
            .await;
    coordinator.attach_server(&server);

    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48025".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48026".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN4".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;
    let pending_reconnect = PlayerId::new_v4();
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection enabled for test server");
    let _token = reconnection_manager
        .register_disconnection(pending_reconnect, room.id, false, None, 0)
        .await;

    server.leave_room(&leaver).await;

    assert!(
        coordinator.triggered.load(Ordering::Acquire),
        "PlayerLeft conditional broadcast should start drain"
    );
    assert_eq!(
        coordinator.room_left_send_calls.load(Ordering::Relaxed),
        1,
        "RoomLeft should be delivered before drain starts in the PlayerLeft boundary test"
    );
    assert_eq!(
        coordinator
            .player_left_broadcast_calls
            .load(Ordering::Relaxed),
        0,
        "PlayerLeft must not broadcast after drain starts inside broadcast"
    );
    assert_next_message_matches(&mut leaver_rx, "leaver RoomLeft", |message| {
        matches!(message, ServerMessage::RoomLeft)
    });
    assert_no_queued_message(
        &mut survivor_rx,
        "PlayerLeft must not be delivered after drain starts inside broadcast",
    );
    assert!(
        server.pending_session_replans.is_empty(),
        "an unpublished departure must not admit a session replan"
    );
    let replay = reconnection_manager.get_missed_events(&room.id, 0).await;
    assert!(
        replay
            .events
            .iter()
            .all(|event| !matches!(event, ServerMessage::PlayerLeft { .. })),
        "PlayerLeft must not be replay-recorded after drain starts inside broadcast"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_leave_room_cancels_backpressured_playerleft_and_replay() {
    let server = create_test_server().await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48028".parse().unwrap()).await;
    let (survivor_sender, mut survivor_rx) = mpsc::channel(1);
    let fill_survivor = survivor_sender.clone();
    let survivor = server
        .connection_manager
        .register_client(
            survivor_sender,
            crate::coordination::ConnectionCloseSignal::detached(),
            "127.0.0.1:48029".parse().unwrap(),
            server.instance_id,
        )
        .await
        .expect("survivor registration succeeds");
    fill_survivor
        .try_send(Arc::new(ServerMessage::Pong))
        .expect("test setup should fill survivor queue");
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("DRAIN6".to_string()),
            4,
            true,
            leaver,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");
    server
        .connection_manager
        .assign_client_to_room(&leaver, room.id)
        .await;
    server
        .database
        .add_player_to_room(
            &room.id,
            PlayerInfo {
                id: survivor,
                name: "survivor".to_string(),
                is_authority: false,
                is_ready: false,
                connected_at: Some(jiff::Timestamp::now()),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                region_id: "region-a".to_string(),
                game_data_codecs: None,
                game_data_format: None,
            },
        )
        .await
        .expect("survivor insert succeeds");
    server
        .connection_manager
        .assign_client_to_room(&survivor, room.id)
        .await;
    let pending_reconnect = PlayerId::new_v4();
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection enabled for test server");
    let _token = reconnection_manager
        .register_disconnection(pending_reconnect, room.id, false, None, 0)
        .await;

    let leave_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server.leave_room(&leaver).await;
        }
    });

    wait_for_backpressure_event(&server).await;
    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test should start drain while PlayerLeft is waiting for queue capacity"
    );
    timeout(Duration::from_secs(1), leave_task)
        .await
        .expect("leave task should finish after drain cancels broadcast")
        .expect("leave task should not panic");

    assert_next_message_matches(&mut leaver_rx, "leaver RoomLeft", |message| {
        matches!(message, ServerMessage::RoomLeft)
    });
    assert_next_message_matches(
        &mut survivor_rx,
        "pre-filled survivor queue item",
        |message| matches!(message, ServerMessage::Pong),
    );
    assert_no_queued_message(
        &mut survivor_rx,
        "PlayerLeft must not be enqueued after drain starts while backpressured",
    );
    let replay = reconnection_manager.get_missed_events(&room.id, 0).await;
    assert!(
        replay
            .events
            .iter()
            .all(|event| !matches!(event, ServerMessage::PlayerLeft { .. })),
        "PlayerLeft must not be replay-recorded when drain cancels the broadcast"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_server_allows_existing_room_join() {
    let server = create_test_server().await;
    let (creator, _creator_rx) = register_client(&server, "127.0.0.1:48011".parse().unwrap()).await;
    let room = server
        .database
        .create_room(
            "test-game".to_string(),
            Some("EXIST1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("room creation succeeds");

    let drain = server.begin_shutdown_drain();
    assert!(
        drain.started_by_this_call,
        "test must transition the server into draining"
    );

    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:48012".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner,
            "test-game".to_string(),
            Some("EXIST1".to_string()),
            "joiner".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    let response = timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("channel still open")
        .expect("join response present");
    match response.as_ref() {
        ServerMessage::RoomJoined(payload) => {
            assert_eq!(payload.room_code, "EXIST1");
            assert_eq!(payload.player_id, joiner);
        }
        other => panic!("expected RoomJoined, got {other:?}"),
    }
    let authoritative = server
        .database
        .get_room_by_id(&room.id)
        .await
        .expect("joined room lookup succeeds")
        .expect("joined room remains present");
    assert!(
        authoritative.players.contains_key(&joiner),
        "drain-canceled peer publication must retain the accepted membership"
    );
    assert_eq!(
        server.get_client_room(&joiner).await,
        Some(room.id),
        "drain-canceled peer publication must retain the accepted route"
    );
    assert_eq!(
        authoritative.lobby_state,
        LobbyState::Lobby,
        "drain-canceled peer publication must still run the join success epilogue"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_into_full_room_classifies_as_room_full_not_creation_failed() {
    // Regression guard for error-code classification (the same class fixed in
    // `ready_state.rs`/`PlayerReadyError`): a join rejected because the room is
    // at capacity is a BUSINESS rejection and MUST surface as `ROOM_FULL` — so a
    // client knows to try a different room — never the catch-all
    // `ROOM_CREATION_FAILED`, which signals a transient/infra fault a client
    // would (wrongly) retry against the same full room. This also keeps the
    // join path consistent with the reconnection path, which already maps a full
    // room to `ROOM_FULL`. See `JoinRoomError`.
    let server = create_test_server().await;

    // Player 1 creates a room capped at a single seat → full once the creator is
    // seated (room creation seats the creator).
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48002".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator,
            "test-game".to_string(),
            Some("FULLRM".to_string()),
            "creator".to_string(),
            Some(1),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    match timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("channel still open")
        .expect("creator join response present")
        .as_ref()
    {
        ServerMessage::RoomJoined(_) => {}
        other => panic!("creator expected RoomJoined, got {other:?}"),
    }

    // Player 2 attempts to join the now-full room by its code.
    let (joiner, mut joiner_rx) =
        register_client(&server, "127.0.0.1:48003".parse().unwrap()).await;
    server
        .handle_join_room(
            &joiner,
            "test-game".to_string(),
            Some("FULLRM".to_string()),
            "joiner".to_string(),
            Some(1),
            Some(false),
            None,
            None,
            None,
        )
        .await;

    match timeout(Duration::from_secs(1), joiner_rx.recv())
        .await
        .expect("channel still open")
        .expect("joiner failure message present")
        .as_ref()
    {
        ServerMessage::RoomJoinFailed { error_code, .. } => {
            assert_eq!(
                *error_code,
                Some(ErrorCode::RoomFull),
                "a full-room join must classify as ROOM_FULL, not ROOM_CREATION_FAILED"
            );
        }
        other => panic!("joiner expected RoomJoinFailed, got {other:?}"),
    }
}

/// Issue #890: a stale maintenance snapshot must not delete a published fresh seat.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_reconnection_expiry_snapshot_preserves_a_fresh_same_room_join() {
    let server = create_test_server_with_config(ServerConfig {
        reconnection_window: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;
    let (player, mut receiver) = register_client(&server, "127.0.0.1:48131".parse().unwrap()).await;
    server.set_client_protocol(
        &player,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    let manager = server.reconnection_manager().unwrap();
    let mut previous_token = None;
    let mut candidates = Vec::new();
    for admission in 0..2 {
        server
            .handle_join_room(
                &player,
                "expiry-rejoin".to_string(),
                Some("EXP001".to_string()),
                "player".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let token = drain_queued_messages(&mut receiver)
            .iter()
            .find_map(|message| match message.as_ref() {
                ServerMessage::RoomJoined(payload) => payload.reconnection_token.clone(),
                _ => None,
            })
            .expect("each successful admission supplies a reconnect token");
        assert_ne!(
            previous_token.as_ref(),
            Some(&token),
            "the fresh membership rotates its token"
        );
        previous_token = Some(token);
        if admission == 0 {
            let room_id = server.get_client_room(&player).await.unwrap();
            server.leave_room_locked(&player, false).await;
            manager
                .register_disconnection(player, room_id, false, None, 0)
                .await;
            tokio::time::advance(Duration::from_secs(1) + Duration::from_nanos(1)).await;
            candidates = manager.expired_cleanup_candidates().await;
            assert_eq!(candidates, vec![(player, room_id)]);
        }
    }
    assert!(!manager.has_pending_reconnection(&player).await);
    server.handle_authority_request(&player, true).await;
    drain_queued_messages(&mut receiver);
    let room_id = server.get_client_room(&player).await.unwrap();
    assert_eq!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        Some(player)
    );
    assert_eq!(
        server
            .cleanup_expired_reconnection_candidates(candidates)
            .await,
        0
    );
    let room_id = server.get_client_room(&player).await.unwrap();
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        room.players.contains_key(&player),
        "stale expiry must preserve the fresh seat"
    );
    assert_eq!(
        room.authority_player,
        Some(player),
        "stale expiry must preserve authority"
    );
    server.handle_player_ready(&player).await;
    drain_queued_messages(&mut receiver);
    server.handle_start_game(&player).await;
    assert!(
        drain_queued_messages(&mut receiver)
            .iter()
            .any(|message| { matches!(message.as_ref(), ServerMessage::GameStarting { .. }) }),
        "the fresh membership must still start gameplay after cleanup"
    );
    server.unregister_client(&player).await;
    let claim = manager
        .claim_reconnection(
            &PlayerId::new_v4(),
            &player,
            &room_id,
            &previous_token.unwrap(),
        )
        .await
        .expect("the fresh token must claim after cleanup and the next disconnect");
    assert!(manager.release_reconnection_claim(&claim).await);
}

/// Issue #890: player identity alone cannot authorize cleanup of a replacement record.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn stale_reconnection_expiry_snapshot_preserves_another_room_record() {
    let server = create_test_server_with_config(ServerConfig {
        reconnection_window: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;
    let manager = server.reconnection_manager().unwrap();
    let player = PlayerId::new_v4();
    let old_room = RoomId::new_v4();
    let new_room = RoomId::new_v4();
    manager
        .register_disconnection(player, old_room, false, None, 0)
        .await;
    tokio::time::advance(Duration::from_secs(2)).await;
    let candidates = manager.expired_cleanup_candidates().await;
    assert_eq!(candidates, vec![(player, old_room)]);
    manager
        .register_disconnection(player, new_room, false, None, 1)
        .await;
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(
        server
            .cleanup_expired_reconnection_candidates(candidates)
            .await,
        0
    );
    assert_eq!(
        manager.pending_reconnection_room(&player).await,
        Some(new_room)
    );
    assert_eq!(server.cleanup_expired_reconnections().await, 1);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn maintenance_cleanup_removes_expired_reconnections() {
    let server = create_test_server_with_config(ServerConfig {
        reconnection_window: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;
    let player_id = PlayerId::new_v4();
    let room_id = uuid::Uuid::new_v4();
    let reconnection_manager = server
        .reconnection_manager()
        .expect("reconnection enabled for test server");

    let _token = reconnection_manager
        .register_disconnection(player_id, room_id, false, None, 0)
        .await;
    assert!(
        reconnection_manager
            .has_pending_reconnection(&player_id)
            .await,
        "test setup should create a pending reconnection"
    );
    assert_eq!(
        server
            .metrics
            .reconnection_sessions_active
            .load(Ordering::Relaxed),
        1
    );

    tokio::time::advance(Duration::from_secs(1) + Duration::from_nanos(1)).await;
    let cleaned = server.cleanup_expired_reconnections().await;

    assert_eq!(cleaned, 1);
    assert!(
        !reconnection_manager
            .has_pending_reconnection(&player_id)
            .await,
        "maintenance cleanup should remove expired reconnection records"
    );
    assert_eq!(
        server
            .metrics
            .reconnection_sessions_active
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn empty_room_cleanup_preserves_reconnect_registered_during_its_snapshot() {
    let database = Arc::new(DrainAfterCreateDatabase::with_paused_empty_cleanup(
        create_test_database().await,
    ));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            ping_timeout: Duration::ZERO,
            room_cleanup_interval: Duration::from_secs(3_600),
            empty_room_timeout: Duration::ZERO,
            inactive_room_timeout: Duration::from_secs(3_600),
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        server_database,
    )
    .await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48037".parse().unwrap()).await;
    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    server
        .handle_join_room(
            &player_id,
            "cleanup-reconnect-race".to_string(),
            Some("GCRACE".to_string()),
            "player".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let joined = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join response should not stall")
        .expect("join response should be delivered");
    let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
        panic!("expected RoomJoined, got {joined:?}");
    };
    let room_id = payload.room_id;
    let reconnect_token = payload
        .reconnection_token
        .clone()
        .expect("v3 join should carry its pre-issued reconnect token");
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("reconnect room lookup should succeed")
        .expect("reconnect room should exist");
    let player_info = room
        .players
        .get(&player_id)
        .cloned()
        .expect("joined player should be present in the reconnect room");
    let was_authority = room.authority_player == Some(player_id);

    let mut cleanup =
        Box::pin(server.cleanup_empty_rooms_protecting_reconnections(jiff::SignedDuration::ZERO));
    assert!(
        futures_util::poll!(cleanup.as_mut()).is_pending(),
        "the database gate must pause cleanup while its reconnect view is pinned"
    );
    timeout(Duration::from_secs(1), database.wait_for_empty_cleanup())
        .await
        .expect("cleanup should pause after capturing its protection snapshot");

    let mut registration = Box::pin(server.register_disconnection_for_reconnect(
        &player_id,
        room_id,
        was_authority,
        player_info,
    ));
    assert!(
        futures_util::poll!(registration.as_mut()).is_pending(),
        "reconnect registration must wait for the pinned cleanup view"
    );

    database.release_empty_cleanup();
    let deleted = timeout(Duration::from_secs(1), &mut cleanup)
        .await
        .expect("empty cleanup should finish after its database gate opens")
        .expect("empty cleanup should succeed");
    assert!(
        deleted.is_empty(),
        "the player must remain seated until cleanup releases replay state"
    );
    assert!(
        timeout(Duration::from_secs(1), &mut registration)
            .await
            .expect("registration should finish after cleanup releases replay state"),
        "registration must remain valid when empty cleanup ran before it"
    );

    timeout(
        Duration::from_secs(1),
        server.unregister_client_locked(&player_id),
    )
    .await
    .expect("client teardown should finish after registration");

    assert!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup should succeed")
            .is_some(),
        "room GC must not delete a room after a live reconnect record appears"
    );

    let (replacement, mut replacement_rx) =
        register_client(&server, "127.0.0.1:48038".parse().unwrap()).await;
    server.set_client_protocol(
        &replacement,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    assert!(
        server
            .handle_reconnect(&replacement, &player_id, &room_id, &reconnect_token)
            .await,
        "the token advertised before disconnect must remain redeemable"
    );
    let response = timeout(Duration::from_secs(1), replacement_rx.recv())
        .await
        .expect("reconnect response should not stall")
        .expect("reconnect response should be delivered");
    assert!(matches!(
        response.as_ref(),
        ServerMessage::Reconnected(payload) if payload.player_id == player_id
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn inactive_cleanup_winner_discards_reconnect_for_deleted_room() {
    let database = Arc::new(DrainAfterCreateDatabase::with_paused_expired_cleanup(
        create_test_database().await,
    ));
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        server_database,
    )
    .await;
    let (player_id, mut receiver) =
        register_client(&server, "127.0.0.1:48039".parse().unwrap()).await;
    server.set_client_protocol(
        &player_id,
        NegotiatedProtocol {
            version: 3,
            transports: vec![crate::protocol::Transport::Relay],
            topologies: vec![crate::protocol::Topology::Relay],
        },
    );
    server
        .handle_join_room(
            &player_id,
            "inactive-cleanup-reconnect-race".to_string(),
            Some("GCRA02".to_string()),
            "player".to_string(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let joined = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join response should not stall")
        .expect("join response should be delivered");
    let ServerMessage::RoomJoined(payload) = joined.as_ref() else {
        panic!("expected RoomJoined, got {joined:?}");
    };
    let room_id = payload.room_id;

    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .expect("inactive room lookup should succeed")
        .expect("inactive room should exist before cleanup");
    let player_info = room
        .players
        .get(&player_id)
        .cloned()
        .expect("joined player should be present in the inactive room");
    let was_authority = room.authority_player == Some(player_id);

    // Age the room past the zero inactive floor on the paused clock: the
    // cleanup predicate is strictly `idle > timeout`, and a fresh room's
    // virtual idle is exactly zero.
    tokio::time::advance(Duration::from_millis(1)).await;

    let mut cleanup = Box::pin(server.cleanup_expired_rooms_protecting_reconnections(
        jiff::SignedDuration::from_hours(1),
        jiff::SignedDuration::ZERO,
    ));
    assert!(
        futures_util::poll!(cleanup.as_mut()).is_pending(),
        "the database gate must pause inactive cleanup while its reconnect view is pinned"
    );
    timeout(Duration::from_secs(1), database.wait_for_expired_cleanup())
        .await
        .expect("inactive cleanup should pause after capturing its protection snapshot");

    let mut registration = Box::pin(server.register_disconnection_for_reconnect(
        &player_id,
        room_id,
        was_authority,
        player_info,
    ));
    assert!(
        futures_util::poll!(registration.as_mut()).is_pending(),
        "reconnect registration must wait for the pinned inactive cleanup view"
    );

    database.release_expired_cleanup();
    let outcome = timeout(Duration::from_secs(1), &mut cleanup)
        .await
        .expect("inactive cleanup should finish after its database gate opens")
        .expect("inactive cleanup should succeed");
    assert_eq!(outcome.inactive_rooms_cleaned, 1);

    assert!(
        server
            .database
            .get_room_by_id(&room_id)
            .await
            .expect("room lookup should succeed")
            .is_none(),
        "inactive cleanup is allowed to delete an occupied stale room"
    );
    assert!(
        !timeout(Duration::from_secs(1), &mut registration)
            .await
            .expect("registration should finish after inactive cleanup releases replay state"),
        "registration must fail after inactive cleanup deletes its room"
    );
    assert!(
        !server
            .reconnection_manager()
            .expect("reconnection should be enabled")
            .has_pending_reconnection(&player_id)
            .await,
        "cleanup-first ordering must not leave a reconnect for a missing room"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn inactive_room_cleanup_terminally_unroutes_seated_players() {
    let server = create_test_server_with_config(ServerConfig {
        ping_timeout: Duration::ZERO,
        room_cleanup_interval: Duration::from_secs(1),
        empty_room_timeout: Duration::from_secs(60),
        inactive_room_timeout: Duration::from_secs(60),
        ..ServerConfig::default()
    })
    .await;

    let (creator_tx, mut creator_rx) = mpsc::channel(16);
    let (creator_close, creator_close_listener) =
        crate::coordination::ConnectionCloseSignal::channel();
    let creator = server
        .register_client_with_close(
            creator_tx,
            creator_close,
            "127.0.0.1:48031".parse().unwrap(),
        )
        .await
        .expect("creator registration succeeds");
    let (peer_tx, mut peer_rx) = mpsc::channel(16);
    let (peer_close, peer_close_listener) = crate::coordination::ConnectionCloseSignal::channel();
    let peer = server
        .register_client_with_close(peer_tx, peer_close, "127.0.0.1:48032".parse().unwrap())
        .await
        .expect("peer registration succeeds");

    server
        .handle_join_room(
            &creator,
            "inactive-cleanup".to_string(),
            Some("INACT1".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &peer,
            "inactive-cleanup".to_string(),
            Some("INACT1".to_string()),
            "peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room_id = server
        .get_client_room(&creator)
        .await
        .expect("creator is assigned before cleanup");
    assert_eq!(server.get_client_room(&peer).await, Some(room_id));
    drain_queued_messages(&mut creator_rx);
    drain_queued_messages(&mut peer_rx);

    let (active_sender, mut active_sender_rx) =
        register_client(&server, "127.0.0.1:48033".parse().unwrap()).await;
    let (active_peer, mut active_peer_rx) =
        register_client(&server, "127.0.0.1:48034".parse().unwrap()).await;
    server
        .handle_join_room(
            &active_sender,
            "active-control".to_string(),
            Some("ACTV01".to_string()),
            "active sender".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    server
        .handle_join_room(
            &active_peer,
            "active-control".to_string(),
            Some("ACTV01".to_string()),
            "active peer".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let active_room_id = server
        .get_client_room(&active_sender)
        .await
        .expect("control sender is assigned before cleanup");
    assert_ne!(active_room_id, room_id);
    drain_queued_messages(&mut active_sender_rx);
    drain_queued_messages(&mut active_peer_rx);

    server
        .database
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory storage")
        .backdate_room_activity_for_test(&room_id, jiff::SignedDuration::from_mins(2))
        .await;

    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    timeout(Duration::from_secs(1), async {
        loop {
            if server
                .database
                .get_room_by_id(&room_id)
                .await
                .expect("room lookup succeeds")
                .is_none()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first maintenance tick should reap the inactive room");
    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");

    for player_id in [creator, peer] {
        assert_eq!(
            server.get_client_room(&player_id).await,
            None,
            "a deleted room must not leave a stale local assignment"
        );
        assert!(
            !server.connection_manager.has_client(&player_id),
            "inactive-room cleanup must terminate the associated connection"
        );
        assert!(
            !server
                .reconnection_manager()
                .expect("reconnection enabled")
                .has_pending_reconnection(&player_id)
                .await,
            "a deleted room must not gain a reconnect reservation"
        );
    }
    assert_eq!(
        server
            .message_coordinator
            .routed_player_ids(&room_id)
            .await
            .expect("routing lookup succeeds"),
        Some(Vec::new()),
        "a deleted room must have no relay recipients"
    );
    assert!(
        server
            .database
            .get_room_by_id(&active_room_id)
            .await
            .expect("control room lookup succeeds")
            .is_some(),
        "cleanup must preserve a fresh room"
    );
    assert_eq!(
        server.get_client_room(&active_sender).await,
        Some(active_room_id)
    );
    assert_eq!(
        server.get_client_room(&active_peer).await,
        Some(active_room_id)
    );
    assert_eq!(
        creator_close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::RoomInactive)
    );
    assert_eq!(
        peer_close_listener.requested_reason(),
        Some(crate::coordination::CloseReason::RoomInactive)
    );
    let creator_messages = drain_queued_messages(&mut creator_rx);
    let peer_messages = drain_queued_messages(&mut peer_rx);
    for messages in [&creator_messages, &peer_messages] {
        assert!(
            messages.iter().any(|message| matches!(
                message.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::RoomNotFound),
                    ..
                }
            )),
            "inactive-room cleanup should enqueue its best-effort farewell"
        );
    }

    server
        .handle_game_data(&creator, serde_json::json!({"ghost": true}), None, None)
        .await;
    assert!(
        drain_queued_messages(&mut peer_rx).iter().all(|message| {
            !matches!(
                message.as_ref(),
                ServerMessage::GameData { from_player, .. } if *from_player == creator
            )
        }),
        "a former member must not relay JSON through the deleted ghost room"
    );

    let control_json = serde_json::json!({"control": true});
    server
        .handle_game_data(&active_sender, control_json.clone(), None, None)
        .await;
    let control_message = timeout(Duration::from_secs(1), active_peer_rx.recv())
        .await
        .expect("fresh-room JSON relay should not stall")
        .expect("fresh-room recipient remains connected");
    assert!(matches!(
        control_message.as_ref(),
        ServerMessage::GameData {
            from_player,
            data,
            ..
        } if *from_player == active_sender && *data == control_json
    ));

    server
        .handle_game_data_binary(
            &creator,
            crate::protocol::GameDataEncoding::MessagePack,
            bytes::Bytes::from_static(b"ghost"),
        )
        .await;
    assert!(
        drain_queued_messages(&mut peer_rx).iter().all(|message| {
            !matches!(
                message.as_ref(),
                ServerMessage::GameDataBinary { from_player, .. } if *from_player == creator
            )
        }),
        "a former member must not relay binary data through the deleted ghost room"
    );

    let control_binary = bytes::Bytes::from_static(b"control-binary");
    server
        .handle_game_data_binary(
            &active_sender,
            crate::protocol::GameDataEncoding::MessagePack,
            control_binary.clone(),
        )
        .await;
    let control_message = timeout(Duration::from_secs(1), active_peer_rx.recv())
        .await
        .expect("fresh-room binary relay should not stall")
        .expect("fresh-room recipient remains connected");
    assert!(matches!(
        control_message.as_ref(),
        ServerMessage::GameDataBinary {
            from_player,
            encoding: crate::protocol::GameDataEncoding::MessagePack,
            payload,
            ..
        } if *from_player == active_sender && *payload == control_binary
    ));
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn zero_ping_timeout_disables_activity_reaper() {
    let server = create_test_server_with_config(ServerConfig {
        ping_timeout: Duration::ZERO,
        ..ServerConfig::default()
    })
    .await;
    let (player_id, _receiver) = register_client(&server, "127.0.0.1:48013".parse().unwrap()).await;
    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    // The cleanup interval fires immediately on startup. Give that first sweep
    // enough time to run, then prove the documented zero value means disabled
    // rather than "expire every client immediately."
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "ping_timeout=0 must disable activity-reaper eviction"
    );

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");
}

/// #1579: A held advisory route must not delay authoritative activity timeout closes.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn activity_timeout_closes_batch_while_farewell_routes_wait() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::new(crate::metrics::ServerMetrics::new()),
    ));
    let ping_timeout = Duration::from_secs(1);
    let server = create_test_server_with_message_coordinator(
        ServerConfig {
            ping_timeout,
            ..ServerConfig::default()
        },
        coordinator.clone(),
    )
    .await;
    let mut clients = Vec::new();
    for port in 48060..48068 {
        let (sender, receiver) = mpsc::channel(8);
        let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
        let player = server
            .register_client_with_close(sender, close, ([127, 0, 0, 1], port).into())
            .await
            .unwrap();
        clients.push((player, listener, receiver));
    }
    tokio::time::advance(ping_timeout + Duration::from_millis(1)).await;
    let coordinator_write = coordinator.local_clients.write().await;
    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move { server.cleanup_task_until(shutdown.notified()).await }
    });
    let closed = timeout(Duration::from_millis(500), async {
        while clients.iter().any(|(_, listener, _)| {
            listener.requested_reason() != Some(CloseReason::ActivityTimeout)
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    drop(coordinator_write);
    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .unwrap()
        .unwrap();
    closed.expect("all expired sockets must close within one shared advisory wait");
    assert_eq!(
        server
            .metrics
            .expired_players_cleaned
            .load(Ordering::Relaxed),
        8
    );
    for (player, _, mut receiver) in clients {
        let farewell = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("owned unregister closes the outbound queue");
        assert!(
            farewell.is_none(),
            "abandoned advisory lookup must not enqueue a late farewell for {player}"
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn activity_refresh_after_cleanup_snapshot_prevents_eviction() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_millis(
            ServerConfig::default()
                .websocket_config
                .slow_consumer_timeout_ms,
        ),
        Arc::new(crate::metrics::ServerMetrics::new()),
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server = create_test_server_with_message_coordinator(
        ServerConfig {
            ping_timeout: Duration::from_millis(100),
            ..ServerConfig::default()
        },
        message_coordinator,
    )
    .await;
    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48012".parse().unwrap())
        .await
        .expect("register client before activity-reaper snapshot");

    tokio::time::sleep(Duration::from_millis(110)).await;
    let coordinator_write = coordinator.local_clients.write().await;
    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    tokio::time::sleep(Duration::from_millis(25)).await;
    server.record_client_activity(&player_id);
    drop(coordinator_write);
    tokio::time::sleep(Duration::from_millis(25)).await;

    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "activity refreshed after collection must rescue the client"
    );
    assert_eq!(
        listener.requested_reason(),
        None,
        "a stale cleanup snapshot must not pin activity_timeout"
    );
    assert_no_queued_message(
        &mut receiver,
        "a stale cleanup snapshot must not enqueue an ActivityTimeout farewell",
    );
    assert_eq!(
        server
            .metrics
            .expired_players_cleaned
            .load(Ordering::Relaxed),
        0,
        "rescued client must not count as evicted"
    );

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn activity_reaper_does_not_override_an_existing_close_owner() {
    let server = create_test_server_with_config(ServerConfig {
        ping_timeout: Duration::from_millis(2),
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 1,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48015".parse().unwrap())
        .await
        .expect("register client before pre-pinning a close");
    assert!(
        server
            .connection_manager
            .request_close_for(&player_id, crate::coordination::CloseReason::SlowConsumer),
        "test setup should pin the delivery owner"
    );

    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;

    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "the activity reaper must not unregister a close owned by another subsystem"
    );
    assert_eq!(
        listener.requested_reason(),
        Some(crate::coordination::CloseReason::SlowConsumer),
        "the original close owner must remain authoritative"
    );
    assert_no_queued_message(
        &mut receiver,
        "the activity reaper must not enqueue a contradictory timeout farewell",
    );
    assert_eq!(
        server
            .metrics
            .expired_players_cleaned
            .load(Ordering::Relaxed),
        0,
        "the activity reaper must not count another close owner's connection",
    );

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_cleanup_task_exits_without_activity_timeout_eviction() {
    let server = create_test_server_with_config(ServerConfig {
        ping_timeout: Duration::from_millis(2),
        websocket_config: WebSocketConfig {
            slow_consumer_timeout_ms: 1,
            ..WebSocketConfig::default()
        },
        ..ServerConfig::default()
    })
    .await;
    let (player_id, _receiver) = register_client(&server, "127.0.0.1:48014".parse().unwrap()).await;

    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test must transition the server into draining"
    );

    timeout(
        Duration::from_secs(1),
        server.cleanup_task_until(std::future::pending::<()>()),
    )
    .await
    .expect("cleanup task should stop after observing shutdown drain");

    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "shutdown drain must stop the activity reaper before it can evict with 4003"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_cleanup_task_stops_when_drain_starts_during_activity_farewell() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::FirstFarewellTrySend,
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server = create_test_server_with_message_coordinator(
        ServerConfig {
            ping_timeout: Duration::from_nanos(1),
            ..ServerConfig::default()
        },
        message_coordinator,
    )
    .await;
    coordinator.attach_server(&server);

    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48019".parse().unwrap())
        .await
        .expect("client registration succeeds before drain");

    // Age the connection past the 1 ns expiry on the paused clock so the
    // first (immediate) cleanup tick deterministically sees it as expired.
    tokio::time::advance(Duration::from_millis(1)).await;

    timeout(
        Duration::from_secs(1),
        server.cleanup_task_until(std::future::pending::<()>()),
    )
    .await
    .expect("cleanup task should stop after drain starts during farewell");

    assert!(
        coordinator.try_send_calls.load(Ordering::Acquire) > 0,
        "test must drive the activity farewell path"
    );
    assert!(server.is_draining(), "farewell path should trigger drain");
    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "drain that starts mid-tick must prevent activity-timeout eviction"
    );
    assert_no_queued_message(
        &mut receiver,
        "activity-timeout farewell must not be enqueued after drain starts",
    );
    assert_eq!(
        listener.requested_reason(),
        None,
        "activity reaper must not pin a 4003 close after drain starts"
    );
    assert_eq!(
        server
            .metrics
            .expired_players_cleaned
            .load(Ordering::Relaxed),
        0,
        "no expired-player metric should be recorded when drain stops eviction"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn draining_cleanup_task_skips_activity_farewell_when_drain_starts_during_inmemory_lookup() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_millis(
            ServerConfig::default()
                .websocket_config
                .slow_consumer_timeout_ms,
        ),
        Arc::new(crate::metrics::ServerMetrics::new()),
    ));
    let message_coordinator: Arc<dyn MessageCoordinator> = coordinator.clone();
    let server = create_test_server_with_message_coordinator(
        ServerConfig {
            ping_timeout: Duration::from_nanos(1),
            ..ServerConfig::default()
        },
        message_coordinator,
    )
    .await;

    let (sender, mut receiver) = mpsc::channel(8);
    let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
    let player_id = server
        .register_client_with_close(sender, close, "127.0.0.1:48030".parse().unwrap())
        .await
        .expect("client registration succeeds before drain");

    // Age the connection past the 1 ns expiry on the paused clock so the
    // first (immediate) cleanup tick deterministically sees it as expired.
    tokio::time::advance(Duration::from_millis(1)).await;

    let coordinator_write = coordinator.local_clients.write().await;
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .cleanup_task_until(std::future::pending::<()>())
                .await;
        }
    });
    tokio::pin!(cleanup_task);

    assert!(
        timeout(Duration::from_millis(50), &mut cleanup_task)
            .await
            .is_err(),
        "cleanup should block on the in-memory coordinator lookup before drain starts"
    );
    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test should start drain while farewell lookup is blocked"
    );
    drop(coordinator_write);

    timeout(Duration::from_secs(1), &mut cleanup_task)
        .await
        .expect("cleanup task should finish after drain cancels farewell")
        .expect("cleanup task should not panic");

    assert!(
        server.connection_manager.client_ids().contains(&player_id),
        "drain must stop activity eviction after the delayed lookup"
    );
    assert_no_queued_message(
        &mut receiver,
        "ActivityTimeout farewell must not be enqueued after drain starts during lookup",
    );
    assert_eq!(
        listener.requested_reason(),
        None,
        "activity reaper must not pin 4003 after drain starts during lookup"
    );
    assert_eq!(
        server
            .metrics
            .expired_players_cleaned
            .load(Ordering::Relaxed),
        0,
        "no expired-player metric should be recorded when drain cancels eviction"
    );
}

/// `docs/concepts/authority.md` promises that a departing authority clears the
/// role and that every remaining member observes `AuthorityChanged` with a null
/// `authority_player`. Without it, clients keep treating the departed member as
/// host and nobody claims the vacant role, while the server already lets any
/// member start the game.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn departing_authority_notifies_remaining_members() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    assert_eq!(
        fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .authority_player,
        Some(fixture.leaver),
        "fixture precondition: the departing member holds authority"
    );
    let _ = drain_queued_messages(&mut fixture.survivor_rx);

    fixture.server.leave_room(&fixture.leaver).await;

    let survivor_messages = drain_queued_messages(&mut fixture.survivor_rx);
    let left_at = survivor_messages
        .iter()
        .position(|message| {
            matches!(message.as_ref(), ServerMessage::PlayerLeft { player_id, .. }
                if *player_id == fixture.leaver)
        })
        .expect("the remaining member observes the departure");
    let authority_at = survivor_messages
        .iter()
        .position(|message| {
            matches!(
                message.as_ref(),
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    you_are_authority: false
                }
            )
        })
        .unwrap_or_else(|| {
            panic!("a departing authority must clear the role for remaining members: {survivor_messages:?}")
        });
    assert!(
        left_at < authority_at,
        "the cleared authority follows the departure it explains: {survivor_messages:?}"
    );
    assert_eq!(
        fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .expect("room lookup")
            .expect("room exists")
            .authority_player,
        None,
        "storage clears authority on departure"
    );
}

/// A room deleted between the join path's lane-held recheck and the membership
/// write (inactive-room GC winning the race) must surface as `ROOM_NOT_FOUND`,
/// not `ROOM_CREATION_FAILED`: the client asked for a room that existed and is
/// now gone, which is exactly what the not-found code means.
async fn assert_join_racing_room_deletion_reports_room_not_found(join_only: Option<bool>) {
    let server = create_test_server().await;
    let creator = PlayerId::new_v4();
    let room = server
        .database
        .create_room(
            "gc-race-game".to_string(),
            Some("GCRAC1".to_string()),
            4,
            true,
            creator,
            "udp".to_string(),
            "region-a".to_string(),
            None,
        )
        .await
        .expect("fixture room should be created");
    let (player, mut receiver) = register_client(&server, "127.0.0.1:48123".parse().unwrap()).await;

    let database = server
        .database()
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .expect("test server uses in-memory database");
    database.pause_next_add_player_for_test();

    let join_server = Arc::clone(&server);
    let join_task = tokio::spawn(async move {
        join_server
            .handle_join_room(
                &player,
                "gc-race-game".to_string(),
                Some("GCRAC1".to_string()),
                "Joiner".to_string(),
                Some(4),
                Some(true),
                None,
                None,
                join_only,
            )
            .await;
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_add_player_for_test(),
    )
    .await
    .expect("the join should reach the parked membership write");

    // The GC sweep deletes the room while the membership write is parked.
    let deleted = server.database.delete_room(&room.id).await.expect("delete");
    assert!(deleted, "the fixture room should be deletable");

    database.release_paused_add_player_for_test();
    timeout(Duration::from_secs(2), join_task)
        .await
        .expect("the join task should finish after release")
        .expect("join task should not panic");

    let response = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("join failure should answer the client")
        .expect("client channel should stay open for the farewell error");
    let ServerMessage::RoomJoinFailed { reason, error_code } = response.as_ref() else {
        panic!("expected a RoomJoinFailed frame for the raced join, got {response:?}");
    };
    assert_eq!(
        *error_code,
        Some(ErrorCode::RoomNotFound),
        "a join racing deletion must classify as ROOM_NOT_FOUND"
    );
    assert_eq!(reason, "Room not found");
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn join_racing_room_deletion_reports_room_not_found() {
    for join_only in [None, Some(true)] {
        assert_join_racing_room_deletion_reports_room_not_found(join_only).await;
    }
}

struct ReleaseErrorLock {
    inner: InMemoryDistributedLock,
}

impl ReleaseErrorLock {
    fn new() -> Self {
        Self {
            inner: InMemoryDistributedLock::new(),
        }
    }
}

#[async_trait::async_trait]
impl DistributedLock for ReleaseErrorLock {
    async fn acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<LockHandle> {
        self.inner.acquire(key, ttl).await
    }

    async fn try_acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<Option<LockHandle>> {
        self.inner.try_acquire(key, ttl).await
    }

    async fn extend(&self, handle: &LockHandle, ttl: Duration) -> anyhow::Result<bool> {
        self.inner.extend(handle, ttl).await
    }

    async fn release(&self, _handle: &LockHandle) -> anyhow::Result<bool> {
        anyhow::bail!("injected distributed-lock release failure")
    }

    async fn is_locked(&self, key: &str) -> anyhow::Result<bool> {
        self.inner.is_locked(key).await
    }

    async fn cleanup_expired_locks(&self) -> anyhow::Result<usize> {
        self.inner.cleanup_expired_locks().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_accounted_release_counts_stale_handles_not_successes() {
    let server = create_test_server().await;
    let handle = server
        .distributed_lock
        .acquire("release-accounting", Duration::from_secs(60))
        .await
        .expect("fresh lock acquisition succeeds");

    server.release_lock_accounted(&handle).await;
    assert_eq!(
        server
            .metrics
            .distributed_lock_release_failures
            .load(Ordering::Relaxed),
        0,
        "a successful release must not count as a release failure"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("release-accounting")
            .await
            .expect("lock state check succeeds"),
        "an accounted successful release must still free the key"
    );

    // The entry is gone, so releasing the same handle again observes staleness.
    server.release_lock_accounted(&handle).await;
    assert_eq!(
        server
            .metrics
            .distributed_lock_release_failures
            .load(Ordering::Relaxed),
        1,
        "a stale-handle release must count exactly one release failure"
    );

    let expired = server
        .distributed_lock
        .acquire("expired-release-accounting", Duration::ZERO)
        .await
        .expect("zero-duration lock acquisition succeeds");
    server.release_lock_accounted(&expired).await;
    assert_eq!(
        server
            .metrics
            .distributed_lock_release_failures
            .load(Ordering::Relaxed),
        2,
        "an expired-handle release must count exactly one additional failure"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("expired-release-accounting")
            .await
            .expect("lock state check succeeds"),
        "releasing an expired matching handle must still reclaim its stale entry"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_join_flow_counts_backend_release_errors() {
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(ReleaseErrorLock::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator,
        distributed_lock,
        create_test_database().await,
    )
    .await;
    let (creator_id, _receiver) =
        register_client(&server, "127.0.0.1:48143".parse().unwrap()).await;

    server
        .handle_join_room(
            &creator_id,
            "failed-release".to_string(),
            Some("FAILR1".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert!(
        server.get_client_room(&creator_id).await.is_some(),
        "release errors must not roll back an otherwise successful admission"
    );
    assert_eq!(
        server
            .metrics
            .distributed_lock_release_failures
            .load(Ordering::Relaxed),
        3,
        "the game-cap, server-cap, and room-join release errors must each count exactly once"
    );
    for key in [
        "game_room_cap:failed-release",
        "server_room_cap",
        "room_join:failed-release:FAILR1",
    ] {
        assert!(
            server
                .distributed_lock
                .is_locked(key)
                .await
                .expect("lock state check succeeds"),
            "an errored release must leave coordination key {key} held"
        );
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_join_flow_releases_do_not_count_as_release_failures() {
    let server = create_test_server().await;
    let (creator_id, _receiver) =
        register_client(&server, "127.0.0.1:48142".parse().unwrap()).await;
    server
        .handle_join_room(
            &creator_id,
            "clean-release".to_string(),
            Some("CLEAN1".to_string()),
            "creator".to_string(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;

    assert!(
        server.get_client_room(&creator_id).await.is_some(),
        "the admission flow under test must actually create and seat a room"
    );
    assert!(
        !server
            .distributed_lock
            .is_locked("room_join:clean-release:CLEAN1")
            .await
            .expect("join lock check succeeds"),
        "the admission flow must release its room-join lock"
    );
    assert_eq!(
        server
            .metrics
            .distributed_lock_release_failures
            .load(Ordering::Relaxed),
        0,
        "successful admission releases must never count as release failures"
    );
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_distributed_lock_cleanup_counters_are_wired() {
    let server = create_test_server_with_config(ServerConfig {
        room_cleanup_interval: Duration::from_secs(1),
        ..ServerConfig::default()
    })
    .await;
    let expired = server
        .distributed_lock
        .try_acquire("cleanup-accounting", Duration::ZERO)
        .await
        .expect("probe acquisition succeeds")
        .expect("probe key is free");
    drop(expired);

    let shutdown = Arc::new(Notify::new());
    let cleanup_task = tokio::spawn({
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        async move {
            server.cleanup_task_until(shutdown.notified()).await;
        }
    });

    timeout(Duration::from_secs(2), async {
        loop {
            if server
                .metrics
                .distributed_lock_cleanup_removed
                .load(Ordering::Relaxed)
                >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the maintenance sweep must account its removed expired locks");
    assert!(
        server
            .metrics
            .distributed_lock_cleanup_runs
            .load(Ordering::Relaxed)
            >= 1,
        "every executed sweep iteration must count one cleanup run"
    );

    shutdown.notify_one();
    timeout(Duration::from_secs(1), cleanup_task)
        .await
        .expect("cleanup task should observe shutdown")
        .expect("cleanup task should not panic");
}

/// Issue #897: Tokio can yield before polling the immediate cleanup tick.
#[tokio::test(start_paused = true)]
async fn oversized_cleanup_period_survives_a_delayed_first_tick() {
    let server = create_test_server_with_config(ServerConfig {
        room_cleanup_interval: Duration::MAX,
        ..ServerConfig::default()
    })
    .await;
    let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
    let resume = Arc::new(Notify::new());
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        let resume = Arc::clone(&resume);
        let shutdown = Arc::clone(&shutdown);
        async move {
            let cleanup = server.cleanup_task_until(shutdown.notified());
            tokio::pin!(cleanup);
            crate::deadline::tests::park_before_first_tick(cleanup.as_mut()).await;
            parked_tx.send(()).unwrap();
            resume.notified().await;
            cleanup.await;
        }
    });

    parked_rx
        .await
        .expect("cleanup must park before its first tick");
    assert_eq!(
        server
            .metrics
            .distributed_lock_cleanup_runs
            .load(Ordering::Relaxed),
        0
    );
    tokio::time::advance(Duration::from_millis(10)).await;
    resume.notify_one();
    tokio::task::yield_now().await;
    shutdown.notify_one();
    task.await.expect("delayed cleanup must not panic");
    assert_eq!(
        server
            .metrics
            .distributed_lock_cleanup_runs
            .load(Ordering::Relaxed),
        1
    );
}

/// A failed creator name write must refuse and roll back the unpublished room.
/// The requested code must be available for a later successful creation.
#[tokio::test(start_paused = true)]
async fn creator_name_failure_refuses_creation_and_allows_retry() {
    assert_creator_name_write_failure_allows_retry(false).await;
}

#[tokio::test(start_paused = true)]
async fn creator_name_missing_row_refuses_creation_and_allows_retry() {
    assert_creator_name_write_failure_allows_retry(true).await;
}

async fn assert_creator_name_write_failure_allows_retry(missing_row: bool) {
    let database = Arc::new(InMemoryDatabase::new());
    database
        .initialize()
        .await
        .expect("rename-integrity test database initializes");
    let coordinator: Arc<dyn MessageCoordinator> = Arc::new(InMemoryMessageCoordinator::new());
    let distributed_lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let server_database: Arc<dyn GameDatabase> = database.clone();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator,
        distributed_lock,
        server_database,
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48310".parse().unwrap()).await;

    if missing_row {
        database.miss_next_update_player_name_for_test();
    } else {
        database.fail_update_player_name_for_test(true);
    }
    server
        .handle_join_room(
            &creator,
            "rename-integrity".to_string(),
            Some("RNM001".to_string()),
            "Display-Name".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    let response = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("creator join must answer")
        .expect("join response present");
    let ServerMessage::RoomJoinFailed { error_code, .. } = response.as_ref() else {
        panic!("expected RoomJoinFailed for a rejected creator name, got {response:?}");
    };
    assert_eq!(*error_code, Some(ErrorCode::RoomCreationFailed));
    assert!(server.get_client_room(&creator).await.is_none());
    assert!(
        database
            .get_room("rename-integrity", "RNM001")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "failed creation must release its room code"
    );

    database.fail_update_player_name_for_test(false);
    server
        .handle_join_room(
            &creator,
            "rename-integrity".to_string(),
            Some("RNM001".to_string()),
            "Display-Name".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    let retry_response = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("retry must answer")
        .expect("retry response present");
    let ServerMessage::RoomJoined(payload) = retry_response.as_ref() else {
        panic!("expected RoomJoined on retry, got {retry_response:?}");
    };
    let room_id = payload.room_id;
    let published_name = payload
        .current_players
        .iter()
        .find(|player| player.id == creator)
        .expect("creator appears in its own snapshot")
        .name
        .clone();
    assert_eq!(published_name, "Display-Name");
    let stored_name = server
        .database()
        .get_room_players(&room_id)
        .await
        .expect("roster readable after retry")
        .iter()
        .find(|player| player.id == creator)
        .expect("creator row exists")
        .name
        .clone();
    assert_eq!(stored_name, "Display-Name");
}

/// A failed default-cap write must not publish a room with unlimited spectators.
#[tokio::test(start_paused = true)]
async fn spectator_cap_write_failure_refuses_creation_and_allows_retry() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(1),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48312".parse().unwrap()).await;

    database.fail_next_set_room_max_spectators_for_test();
    server
        .handle_join_room(
            &creator,
            "cap-write".to_string(),
            Some("CAP001".to_string()),
            "Creator".to_string(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    let response = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("failed creation answers")
        .expect("response present");
    let ServerMessage::RoomJoinFailed { error_code, .. } = response.as_ref() else {
        panic!("expected failed creation, got {response:?}");
    };
    assert_eq!(*error_code, Some(ErrorCode::RoomCreationFailed));
    assert!(server.get_client_room(&creator).await.is_none());
    assert!(
        database
            .get_room("cap-write", "CAP001")
            .await
            .expect("room lookup succeeds")
            .is_none(),
        "failed creation releases the code"
    );

    server
        .handle_join_room(
            &creator,
            "cap-write".to_string(),
            Some("CAP001".to_string()),
            "Creator".to_string(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    let response = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .expect("retry answers")
        .expect("response present");
    assert!(matches!(response.as_ref(), ServerMessage::RoomJoined(_)));
    let room = database
        .get_room("cap-write", "CAP001")
        .await
        .expect("room lookup succeeds")
        .expect("retry created the room");
    assert_eq!(room.max_spectators, Some(1));

    let (first, _first_rx) = register_client(&server, "127.0.0.1:48313".parse().unwrap()).await;
    let (second, _second_rx) = register_client(&server, "127.0.0.1:48314".parse().unwrap()).await;
    server
        .spectator_service
        .join(&first, "cap-write".into(), "CAP001".into(), "First".into())
        .await
        .expect("first spectator fits");
    let refused = server
        .spectator_service
        .join(
            &second,
            "cap-write".into(),
            "CAP001".into(),
            "Second".into(),
        )
        .await
        .expect_err("second spectator exceeds the configured cap");
    assert_eq!(refused.code, Some(ErrorCode::TooManySpectators));
}

/// Issue #658: an interrupted creator leaves a hidden room that repair must reclaim.
#[tokio::test]
async fn direct_pending_room_delete_balances_creator_metrics_once() {
    let database = InMemoryDatabase::new();
    database.initialize().await.expect("database initializes");
    let metrics = Arc::new(crate::metrics::ServerMetrics::default());
    let creation = crate::database::PendingRoomCreation::new(Arc::clone(&metrics));
    let room = database
        .create_pending_room_owned_classified(
            "direct-delete".into(),
            Some("DIRECT1".into()),
            4,
            true,
            PlayerId::new_v4(),
            "relay".into(),
            "local".into(),
            None,
            None,
            creation.clone(),
        )
        .await
        .expect("pending room inserts");
    assert!(database.delete_room(&room.id).await.unwrap());
    assert_eq!(metrics.players_left.load(Ordering::Relaxed), 1);
    creation.record_creator_left();
    assert!(!database.delete_room(&room.id).await.unwrap());
    assert_eq!(metrics.rooms_created.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.players_joined.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.players_left.load(Ordering::Relaxed), 1);
}

/// Issue #658: an interrupted creator leaves a hidden room that repair must reclaim.
#[tokio::test(start_paused = true)]
async fn interrupted_creation_releases_hidden_room_and_reserved_code() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let lock = Arc::new(InMemoryDistributedLock::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database.clone(),
    )
    .await;
    let creator_id = PlayerId::new_v4();
    let creator_lock = lock
        .acquire("room_join:interrupted:RETRY1", Duration::from_secs(10))
        .await
        .expect("creator owns code lock");
    let creation_owner = crate::database::PendingRoomCreation::new(Arc::clone(&server.metrics));
    let pending = database
        .create_pending_room_owned_classified(
            "interrupted".into(),
            Some("RETRY1".into()),
            4,
            true,
            creator_id,
            "relay".into(),
            "local".into(),
            None,
            None,
            creation_owner.clone(),
        )
        .await
        .expect("pending room inserts atomically");
    drop(creation_owner);

    assert!(database
        .get_room("interrupted", "RETRY1")
        .await
        .unwrap()
        .is_none());
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert!(!lock
        .release(&creator_lock)
        .await
        .expect("expired lock release succeeds"));
    assert!(database
        .get_room_by_id(&pending.id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(database.get_total_room_count().await.unwrap(), 0);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
    assert!(database
        .create_pending_room_owned_classified(
            "interrupted".into(),
            Some("RETRY1".into()),
            4,
            true,
            creator_id,
            "relay".into(),
            "local".into(),
            None,
            None,
            crate::database::PendingRoomCreation::new(Arc::clone(&server.metrics)),
        )
        .await
        .is_ok());
}

#[tokio::test(start_paused = true)]
async fn pending_room_repair_preserves_active_creator_after_code_lease_expires() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let lock = Arc::new(InMemoryDistributedLock::new());
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock.clone(),
        database.clone(),
    )
    .await;
    let creator_lock = lock
        .acquire("room_join:active-creation:ACTIVE1", Duration::from_secs(10))
        .await
        .expect("creator owns code lock");
    let creation_owner = crate::database::PendingRoomCreation::new(Arc::clone(&server.metrics));
    let pending = database
        .create_pending_room_owned_classified(
            "active-creation".into(),
            Some("ACTIVE1".into()),
            4,
            true,
            PlayerId::new_v4(),
            "relay".into(),
            "local".into(),
            None,
            None,
            creation_owner.clone(),
        )
        .await
        .expect("creator inserts pending room");

    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database
        .get_room_by_id(&pending.id)
        .await
        .unwrap()
        .is_some());
    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database.pending_room_ids().await.unwrap().is_empty());
    assert!(!database.delete_room_if_pending(&pending.id).await.unwrap());
    assert!(database
        .get_room_by_id(&pending.id)
        .await
        .unwrap()
        .is_some());
    database
        .publish_room(&pending.id)
        .await
        .expect("creator publishes");
    assert!(!lock
        .release(&creator_lock)
        .await
        .expect("expired lock release succeeds"));
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database.is_room_published(&pending.id).await.unwrap());
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn legacy_pending_creation_is_not_reclaimed_without_owner_token() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let pending = database
        .create_pending_room_classified(
            "legacy-pending".into(),
            Some("LEGACY".into()),
            4,
            true,
            PlayerId::new_v4(),
            "relay".into(),
            "local".into(),
            None,
            None,
        )
        .await
        .expect("legacy caller inserts pending room");

    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    database
        .publish_room(&pending.id)
        .await
        .expect("legacy caller publishes");
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database.is_room_published(&pending.id).await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn generic_room_cleanup_keeps_unpublished_rooms_for_repair() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let creator_id = PlayerId::new_v4();
    let creation_owner = crate::database::PendingRoomCreation::new(Arc::clone(&server.metrics));
    let pending = database
        .create_pending_room_owned_classified(
            "pending-expiry".into(),
            Some("EXPIRY".into()),
            4,
            true,
            creator_id,
            "relay".into(),
            "local".into(),
            None,
            None,
            creation_owner.clone(),
        )
        .await
        .expect("pending room inserts");
    tokio::time::advance(Duration::from_secs(11)).await;

    let protected = HashSet::new();
    let expired = database
        .cleanup_expired_rooms(
            jiff::SignedDuration::ZERO,
            jiff::SignedDuration::ZERO,
            &protected,
        )
        .await
        .expect("expiry cleanup succeeds");
    assert_eq!(expired.empty_rooms_cleaned, 0);
    assert_eq!(expired.inactive_rooms_cleaned, 0);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);

    database
        .remove_player_from_room(&pending.id, &creator_id)
        .await
        .expect("remove creator from pending room");
    assert!(database
        .cleanup_empty_rooms(jiff::SignedDuration::ZERO, &protected)
        .await
        .expect("empty-room cleanup succeeds")
        .is_empty());
    assert!(database
        .get_room_by_id(&pending.id)
        .await
        .unwrap()
        .is_some());

    drop(creation_owner);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert!(database
        .get_room_by_id(&pending.id)
        .await
        .unwrap()
        .is_none());
}

/// Issue #658: a second storage fault must not turn a refused creation into
/// a joinable room with the wrong spectator policy.
#[tokio::test(start_paused = true)]
async fn failed_cap_write_and_delete_keep_unpublished_room_closed() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(1),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48316".parse().unwrap()).await;
    database.fail_next_set_room_max_spectators_for_test();
    database.fail_next_delete_room_for_test();
    server
        .handle_join_room(
            &creator,
            "dual-fault".into(),
            Some("DUAL01".into()),
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    let refused = creator_rx.recv().await.expect("creator receives refusal");
    assert!(matches!(
        refused.as_ref(),
        ServerMessage::RoomJoinFailed { .. }
    ));

    let pending_ids = database
        .pending_room_ids()
        .await
        .expect("pending scan succeeds");
    assert_eq!(pending_ids.len(), 1);
    let pending_id = pending_ids[0];
    let pending = database
        .get_room_by_id(&pending_id)
        .await
        .expect("pending room read succeeds")
        .expect("room remains until repair");
    assert!(!database.is_room_published(&pending.id).await.unwrap());
    assert!(database
        .get_room("dual-fault", "DUAL01")
        .await
        .expect("code lookup succeeds")
        .is_none());

    let second_server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(1),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;

    let (joiner, mut joiner_rx) =
        register_client(&second_server, "127.0.0.1:48317".parse().unwrap()).await;
    second_server
        .handle_join_room(
            &joiner,
            "dual-fault".into(),
            Some("DUAL01".into()),
            "Joiner".into(),
            Some(4),
            None,
            None,
            None,
            Some(true),
        )
        .await;
    let join_result = joiner_rx.recv().await.expect("joiner receives response");
    assert!(
        matches!(join_result.as_ref(), ServerMessage::RoomJoinFailed { .. }),
        "unpublished room must refuse joins, got {join_result:?}"
    );

    let (spectator, _spectator_rx) =
        register_client(&second_server, "127.0.0.1:48318".parse().unwrap()).await;
    assert!(second_server
        .spectator_service
        .join(
            &spectator,
            "dual-fault".into(),
            "DUAL01".into(),
            "Viewer".into()
        )
        .await
        .is_err());

    database.fail_next_delete_room_for_test();
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(database.pending_room_ids().await.unwrap(), vec![pending_id]);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database
        .get_room_by_id(&pending_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);

    server
        .handle_join_room(
            &creator,
            "dual-fault".into(),
            Some("DUAL01".into()),
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    let retried = creator_rx
        .recv()
        .await
        .expect("creator retry receives response");
    assert!(matches!(retried.as_ref(), ServerMessage::RoomJoined(_)));
    let new_room = database
        .get_room("dual-fault", "DUAL01")
        .await
        .expect("published room read succeeds")
        .expect("retry creates a room");
    assert_ne!(new_room.id, pending_id);
    assert!(database.is_room_published(&new_room.id).await.unwrap());
    assert_eq!(new_room.max_spectators, Some(1));
    assert!(!database.delete_room_if_pending(&new_room.id).await.unwrap());
    assert!(database
        .get_room_by_id(&new_room.id)
        .await
        .unwrap()
        .is_some());
}

/// Issue #658: name setup failure has the same repair path as cap setup.
#[tokio::test(start_paused = true)]
async fn failed_name_write_and_delete_repair_pending_room() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48319".parse().unwrap()).await;
    database.fail_update_player_name_for_test(true);
    database.fail_next_delete_room_for_test();
    server
        .handle_join_room(
            &creator,
            "name-dual-fault".into(),
            Some("DUAL02".into()),
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        creator_rx.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoinFailed { .. }
    ));
    assert!(database
        .get_room("name-dual-fault", "DUAL02")
        .await
        .unwrap()
        .is_none());
    assert_eq!(database.pending_room_ids().await.unwrap().len(), 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert!(database.pending_room_ids().await.unwrap().is_empty());
}

/// A storage panic after insertion must not leave a pending room outside the
/// abandoned-room repair scan.
#[tokio::test(start_paused = true)]
async fn panic_after_pending_insert_balances_creation_metrics_once() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48420".parse().unwrap()).await;
    database.panic_after_next_pending_insert_for_test();
    let operation_id = uuid::Uuid::from_u128(48420);
    server
        .handle_join_room_operation(
            &creator,
            Some(operation_id),
            "insert-panic".into(),
            Some("PANINS".into()),
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        creator_rx.recv().await.unwrap().as_ref(),
        ServerMessage::RoomOperationResult { operation_id: received, .. }
            if *received == operation_id
    ));
    assert_eq!(database.pending_room_ids().await.unwrap().len(), 1);
    assert!(database
        .get_room("insert-panic", "PANINS")
        .await
        .unwrap()
        .is_none());
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_joined.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 0);

    database.fail_next_delete_room_for_test();
    tokio::time::advance(Duration::from_secs(11)).await;
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 0);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(database.get_total_room_count().await.unwrap(), 0);
    assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_joined.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 1);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
}

/// A storage panic during creator setup must leave the room repairable.
#[tokio::test(start_paused = true)]
async fn creator_setup_panic_keeps_pending_room_repairable() {
    for (index, panic_at_cap) in [true, false].into_iter().enumerate() {
        let database = Arc::new(InMemoryDatabase::new());
        database.initialize().await.expect("database initializes");
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig {
                default_max_spectators: Some(1),
                ..ServerConfig::default()
            },
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await;
        let (creator, mut creator_rx) = register_client(
            &server,
            format!("127.0.0.1:{}", 48400 + index).parse().unwrap(),
        )
        .await;
        if panic_at_cap {
            database.panic_next_set_room_max_spectators_for_test();
        } else {
            database.panic_next_update_player_name_for_test();
        }
        database.fail_next_delete_room_for_test();
        let operation_id = uuid::Uuid::from_u128(48400 + index as u128);
        server
            .handle_join_room_operation(
                &creator,
                Some(operation_id),
                "panic-setup".into(),
                Some("PAN001".into()),
                "Creator".into(),
                Some(4),
                None,
                None,
                None,
                None,
            )
            .await;
        let failure = creator_rx
            .recv()
            .await
            .expect("panic has a terminal response");
        assert!(
            matches!(
                failure.as_ref(),
                ServerMessage::RoomOperationResult { operation_id: received, result }
                    if *received == operation_id && matches!(
                        result.as_ref(),
                    crate::protocol::RoomOperationResult::RoomJoinFailed {
                        error_code: Some(ErrorCode::RoomCreationFailed), ..
                        }
                    )
            ),
            "unexpected failure response: {failure:?}"
        );
        assert!(database
            .get_room("panic-setup", "PAN001")
            .await
            .unwrap()
            .is_none());
        assert_eq!(database.pending_room_ids().await.unwrap().len(), 1);
        assert_eq!(server.metrics.rooms_created.load(Ordering::Relaxed), 1);
        assert_eq!(server.metrics.players_joined.load(Ordering::Relaxed), 1);
        assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 1);
        assert_eq!(server.cleanup_abandoned_rooms().await, 1);
        assert!(database.pending_room_ids().await.unwrap().is_empty());
        assert_eq!(database.get_total_room_count().await.unwrap(), 0);
        assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
        assert_eq!(server.metrics.players_left.load(Ordering::Relaxed), 1);

        server
            .handle_join_room(
                &creator,
                "panic-setup".into(),
                Some("PAN001".into()),
                "Creator".into(),
                Some(4),
                None,
                None,
                None,
                None,
            )
            .await;
        let retried = creator_rx.recv().await.unwrap();
        assert!(
            matches!(retried.as_ref(), ServerMessage::RoomJoined(_)),
            "unexpected retry response: {retried:?}"
        );
    }
}

/// Issue #658: an unreadable newly created room must still be queued for
/// deletion when its creator setup fails.
#[tokio::test(start_paused = true)]
async fn failed_rollback_read_marks_unpublished_room_for_repair() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(1),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48320".parse().unwrap()).await;
    database.fail_next_set_room_max_spectators_for_test();
    database.fail_get_room_by_id_for_test(true);
    server
        .handle_join_room(
            &creator,
            "read-dual-fault".into(),
            Some("DUAL03".into()),
            "Creator".into(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        creator_rx.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoinFailed { .. }
    ));
    assert_eq!(database.pending_room_ids().await.unwrap().len(), 1);
    database.fail_get_room_by_id_for_test(false);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
}

/// Issue #658: publication and the first response remain ordered while a
/// second instance waits on the same room code.
#[tokio::test(start_paused = true)]
async fn creator_response_and_cross_instance_join_wait_for_room_publication() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
    let creator_server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::clone(&lock),
        database.clone(),
    )
    .await;
    let joiner_server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        lock,
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&creator_server, "127.0.0.1:48321".parse().unwrap()).await;
    let (joiner, mut joiner_rx) =
        register_client(&joiner_server, "127.0.0.1:48322".parse().unwrap()).await;

    database.pause_next_publish_room_for_test();
    let creator_task = tokio::spawn({
        let server = Arc::clone(&creator_server);
        async move {
            server
                .handle_join_room(
                    &creator,
                    "publication-order".into(),
                    Some("PUB001".into()),
                    "Creator".into(),
                    Some(4),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
        }
    });
    timeout(
        Duration::from_secs(1),
        database.wait_for_paused_publish_room_for_test(),
    )
    .await
    .expect("creator reaches publication");
    let creator_before_publish = creator_rx.try_recv();
    assert!(matches!(
        creator_before_publish,
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let joiner_task = tokio::spawn({
        let server = Arc::clone(&joiner_server);
        async move {
            server
                .handle_join_room(
                    &joiner,
                    "publication-order".into(),
                    Some("PUB001".into()),
                    "Joiner".into(),
                    Some(4),
                    None,
                    None,
                    None,
                    Some(true),
                )
                .await;
        }
    });
    tokio::task::yield_now().await;
    let joiner_before_publish = joiner_rx.try_recv();
    assert!(matches!(
        joiner_before_publish,
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    database.release_paused_publish_room_for_test();
    timeout(Duration::from_secs(1), creator_task)
        .await
        .expect("creator finishes")
        .expect("creator task succeeds");
    timeout(Duration::from_secs(1), joiner_task)
        .await
        .expect("joiner finishes")
        .expect("joiner task succeeds");
    assert!(matches!(
        creator_rx.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    assert!(matches!(
        joiner_rx.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoined(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn explicitly_unlimited_spectators_need_no_cap_write() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.expect("database initializes");
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            default_max_spectators: Some(0),
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48315".parse().unwrap()).await;
    database.fail_next_set_room_max_spectators_for_test();
    server
        .handle_join_room(
            &creator,
            "unlimited-cap".to_string(),
            Some("CAP002".to_string()),
            "Creator".to_string(),
            Some(4),
            None,
            None,
            None,
            None,
        )
        .await;
    let response = creator_rx.recv().await.expect("creator gets a response");
    assert!(matches!(response.as_ref(), ServerMessage::RoomJoined(_)));
    let room = database
        .get_room("unlimited-cap", "CAP002")
        .await
        .expect("room lookup succeeds")
        .expect("room exists");
    assert_eq!(room.max_spectators, None);
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn transfer_authority_announcement_cannot_be_overtaken_by_a_departure() {
    // The transfer's `AuthorityChanged` must be sequenced with the room's
    // other lifecycle events. If the announcement is delivered outside the
    // room mutation gate, a departure of the freshly granted authority can
    // commit and announce the cleared role between the role write and the
    // announcement, and the member below ends with `Some(successor)` as its
    // final authority view while storage holds `None`. The pause orders the
    // announcement strictly before an independently completed departure
    // would deliver its own view; the sequenced implementation makes that
    // departure wait behind the announcement instead.
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    coordinator
        .pause_next_transfer_announcement
        .store(true, Ordering::Release);
    let server = create_test_server_with_message_coordinator(
        ServerConfig::default(),
        Arc::clone(&coordinator) as Arc<dyn MessageCoordinator>,
    )
    .await;
    coordinator.attach_server(&server);
    let (authority, mut authority_rx) =
        register_client(&server, "127.0.0.1:48060".parse().unwrap()).await;
    let (successor, mut successor_rx) =
        register_client(&server, "127.0.0.1:48061".parse().unwrap()).await;
    let (member, mut member_rx) =
        register_client(&server, "127.0.0.1:48062".parse().unwrap()).await;
    for (player, receiver, name, code) in [
        (&authority, &mut authority_rx, "host", "XRACE1"),
        (&successor, &mut successor_rx, "heir", "XRACE1"),
        (&member, &mut member_rx, "peer", "XRACE1"),
    ] {
        server
            .handle_join_room(
                player,
                "transfer-race-game".to_string(),
                Some(code.to_string()),
                name.to_string(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        let joined = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("join finishes")
            .expect("join responds");
        assert!(
            matches!(joined.as_ref(), ServerMessage::RoomJoined(_)),
            "expected RoomJoined, got {joined:?}"
        );
    }

    let transfer_server = Arc::clone(&server);
    let transfer = tokio::spawn(async move {
        transfer_server
            .handle_transfer_authority_operation(
                &authority,
                crate::protocol::RoomOperationId::new_v4(),
                successor,
            )
            .await;
    });
    timeout(
        Duration::from_secs(1),
        coordinator.transfer_announcement_started.notified(),
    )
    .await
    .expect("the transfer announcement must commit and then pause");

    // Race the new authority's departure against the paused announcement.
    // The timeout below is a branch classifier, not the oracle: a sequenced
    // departure can never complete while the announcement holds the room
    // mutation gate (at any latency), while an unsequenced one completes in
    // microseconds, so a small window classifies reliably. Detection
    // envelope note: an unsequenced regression whose departure is slower
    // than the window misclassifies as Err; that path still asserts the
    // departure joins cleanly, and the durable-state and final-view
    // assertions at the end remain the actual no-leak oracle (issue #512,
    // session 267: the window shrinks 1 s -> 150 ms to cut the last ~0.9 s
    // from every full unit-suite run).
    let teardown_server = Arc::clone(&server);
    let mut teardown =
        tokio::spawn(async move { teardown_server.unregister_client(&successor).await });
    match timeout(Duration::from_millis(150), &mut teardown).await {
        // Independent teardown: the announcement is not sequenced with the
        // room's lifecycle, so the departure can fully complete (and
        // announce the cleared role) while the stale grant is still paused.
        Ok(result) => {
            result.expect("departure task does not panic");
            coordinator.resume_transfer_announcement.notify_one();
        }
        Err(_) => {
            // Sequenced teardown: the departure waits behind the paused
            // announcement job. Release it, then the departure completes.
            coordinator.resume_transfer_announcement.notify_one();
            timeout(Duration::from_secs(1), &mut teardown)
                .await
                .expect("departure completes after the announcement it follows")
                .expect("departure task does not panic");
        }
    }
    timeout(Duration::from_secs(1), transfer)
        .await
        .expect("transfer handler finishes")
        .expect("transfer task does not panic");

    // Durable truth: the successor departed, so the role is vacant.
    let room = server
        .database
        .get_room("transfer-race-game", "XRACE1")
        .await
        .expect("room lookup succeeds")
        .expect("room survives the transfer and departure");
    assert_eq!(
        room.authority_player, None,
        "the departed authority's role must be vacant in storage"
    );

    // The member's final observed authority view must match storage: the
    // cleared-role announcement is the last `AuthorityChanged` it receives.
    let mut last_authority: Option<Option<PlayerId>> = None;
    let mut saw_departure = false;
    let mut authority_views = 0;
    while authority_views < 2 || !saw_departure {
        let message = timeout(Duration::from_secs(1), member_rx.recv())
            .await
            .expect("member frame arrives")
            .expect("member channel stays open");
        match message.as_ref() {
            ServerMessage::PlayerLeft { player_id, .. } if *player_id == successor => {
                saw_departure = true;
            }
            ServerMessage::AuthorityChanged {
                authority_player, ..
            } => {
                authority_views += 1;
                last_authority = Some(*authority_player);
            }
            _ => {}
        }
    }
    assert_eq!(
        last_authority,
        Some(None),
        "the member's final authority view must match storage, not the stale grant"
    );
}

/// Keep default backend projections consistent for missing rows, metadata and errors.
#[tokio::test]
async fn room_player_snapshot_default_preserves_absence_metadata_and_storage_errors() {
    let inner = Arc::new(InMemoryDatabase::new());
    let creator = PlayerId::from_u128(1);
    let room = inner
        .create_room(
            "snapshot-adapter".into(),
            None,
            4,
            true,
            creator,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    let projected = adapter
        .get_room_player_snapshot(&room.id, &creator)
        .await
        .unwrap()
        .unwrap();
    let expected = inner.get_room_by_id(&room.id).await.unwrap().unwrap();
    assert_eq!(projected.authority_player, expected.authority_player);
    assert_eq!(
        serde_json::to_value(projected.player.unwrap()).unwrap(),
        serde_json::to_value(expected.players.get(&creator).unwrap()).unwrap()
    );
    let absent_member = adapter
        .get_room_player_snapshot(&room.id, &PlayerId::nil())
        .await
        .unwrap()
        .unwrap();
    assert!(absent_member.player.is_none());
    assert_eq!(absent_member.authority_player, expected.authority_player);
    inner.fail_get_room_by_id_for_test(true);
    assert!(adapter
        .get_room_player_snapshot(&room.id, &creator)
        .await
        .is_err());
    assert!(inner
        .get_room_player_snapshot(&room.id, &creator)
        .await
        .is_err());
    inner.fail_get_room_by_id_for_test(false);
    assert!(inner.delete_room(&room.id).await.unwrap());
    assert!(adapter
        .get_room_player_snapshot(&room.id, &creator)
        .await
        .unwrap()
        .is_none());
}

/// Keep the default and shipped readiness projections consistent across state and read failures.
#[tokio::test]
async fn finalized_readiness_default_preserves_states_missing_rooms_and_storage_errors() {
    let inner = Arc::new(InMemoryDatabase::new());
    let creator = PlayerId::from_u128(1);
    let room = inner
        .create_room(
            "ready-adapter".into(),
            None,
            4,
            false,
            creator,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    for finalize in [false, true] {
        if finalize {
            inner
                .finalize_room_game(
                    &room.id,
                    &crate::database::FinalizeRoomGameExpectation {
                        members: vec![creator],
                        authority_player: None,
                        lobby_state: LobbyState::Waiting,
                    },
                )
                .await
                .unwrap();
        }
        let start = crate::database::RoomStartSnapshot {
            game_name: room.game_name.clone(),
            relay_type: room.relay_type.clone(),
            authority_player: room.authority_player,
            lobby_state: if finalize {
                LobbyState::Finalized
            } else {
                LobbyState::Waiting
            },
        };
        assert_eq!(
            adapter.get_room_start_snapshot(&room.id).await.unwrap(),
            Some(start.clone())
        );
        assert_eq!(
            inner.get_room_start_snapshot(&room.id).await.unwrap(),
            Some(start)
        );
        let expected = if finalize { vec![creator] } else { vec![] };
        assert_eq!(
            adapter
                .get_finalized_room_ready_players(&room.id)
                .await
                .unwrap(),
            Some(expected.clone())
        );
        assert_eq!(
            inner
                .get_finalized_room_ready_players(&room.id)
                .await
                .unwrap(),
            Some(expected)
        );
    }
    inner.fail_get_room_by_id_for_test(true);
    assert!(adapter.get_room_start_snapshot(&room.id).await.is_err());
    assert!(inner.get_room_start_snapshot(&room.id).await.is_err());
    assert!(adapter
        .get_finalized_room_ready_players(&room.id)
        .await
        .is_err());
    assert!(inner
        .get_finalized_room_ready_players(&room.id)
        .await
        .is_err());
    inner.fail_get_room_by_id_for_test(false);
    inner.delete_room(&room.id).await.unwrap();
    assert_eq!(
        adapter.get_room_start_snapshot(&room.id).await.unwrap(),
        None
    );
    assert_eq!(inner.get_room_start_snapshot(&room.id).await.unwrap(), None);
    assert_eq!(
        adapter
            .get_finalized_room_ready_players(&room.id)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        inner
            .get_finalized_room_ready_players(&room.id)
            .await
            .unwrap(),
        None
    );
}

/// Publish a delayed authority release after the disconnect's storage failures.
#[tokio::test(start_paused = true)]
async fn durable_detach_repair_publishes_authority_cleared_after_double_storage_failure() {
    authority_residue_repair_publishes_committed_release(false).await;
}

/// Preserve the same delayed release when expired reconnection cleanup removes the seat.
#[tokio::test(start_paused = true)]
async fn expired_membership_repair_publishes_authority_cleared_after_double_storage_failure() {
    authority_residue_repair_publishes_committed_release(true).await;
}

/// Exercise either maintenance path against the same departure history.
async fn cleanup_authority_residue(server: &Arc<EnhancedGameServer>, expired: bool) -> usize {
    if expired {
        server.cleanup_expired_reconnections().await
    } else {
        server.cleanup_pending_durable_player_detaches().await
    }
}

/// Check confirmed release, failed repair, exact replay and a subsequent authority claim.
async fn authority_residue_repair_publishes_committed_release(expired: bool) {
    let mut fixture = setup_joined_pair_with_reconnection_and_config(|config| {
        config.reconnection_window = Duration::from_secs(1);
    })
    .await;
    fixture.database.fail_remove_player_from_room_for_test(true);
    fixture.database.fail_next_request_room_authority_for_test();
    fixture.server.unregister_client(&fixture.leaver).await;
    let departure = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(
        matches!(departure.as_slice(), [message] if matches!(message.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == fixture.leaver))
    );
    let manager = fixture.server.reconnection_manager().unwrap();
    if expired {
        tokio::time::advance(Duration::from_secs(2)).await;
        manager
            .register_disconnection(PlayerId::from_u128(99), fixture.room_id, false, None, 0)
            .await;
    }
    let before = manager.get_missed_events(&fixture.room_id, 0).await;
    let before_authority_count = before
        .events
        .iter()
        .filter(|event| matches!(event, ServerMessage::AuthorityChanged { .. }))
        .count();
    assert_eq!(
        fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        Some(fixture.leaver)
    );
    assert_eq!(cleanup_authority_residue(&fixture.server, expired).await, 0);
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "failed repair cannot announce an uncommitted authority release",
    );
    fixture
        .database
        .fail_remove_player_from_room_for_test(false);
    assert_eq!(cleanup_authority_residue(&fixture.server, expired).await, 1);
    assert_eq!(
        fixture
            .database
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        None
    );
    let events = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(
        matches!(events.as_slice(), [message] if matches!(message.as_ref(), ServerMessage::AuthorityChanged { authority_player: None, you_are_authority: false })),
        "repair must announce its committed authority release: {events:?}"
    );
    let after = manager.get_missed_events(&fixture.room_id, 0).await;
    assert_eq!(
        after
            .events
            .iter()
            .filter(|event| matches!(
                event,
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                }
            ))
            .count(),
        before_authority_count + 1
    );
    assert_eq!(cleanup_authority_residue(&fixture.server, expired).await, 0);
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "completed repair must not repeat its event",
    );
    fixture
        .server
        .handle_authority_request(&fixture.survivor, true)
        .await;
    let successor = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(successor.iter().any(|message| matches!(message.as_ref(), ServerMessage::AuthorityChanged { authority_player: Some(player), you_are_authority: true } if *player == fixture.survivor)));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthorityReleaseRetryCase {
    Failed,
    OtherSeat,
    Superseded,
    Draining,
    AlreadyCommitted,
}

/// #1592: a failed event remains retryable after its seat record is gone.
#[tokio::test(start_paused = true)]
async fn durable_detach_retries_authority_release_after_publication_failure() {
    assert_failed_authority_release_retries(false, AuthorityReleaseRetryCase::Failed).await;
}

#[tokio::test(start_paused = true)]
async fn expired_membership_retries_authority_release_after_publication_failure() {
    assert_failed_authority_release_retries(true, AuthorityReleaseRetryCase::Failed).await;
}

#[tokio::test(start_paused = true)]
async fn failed_authority_release_retry_preserves_a_new_successor() {
    for expired in [false, true] {
        assert_failed_authority_release_retries(expired, AuthorityReleaseRetryCase::Superseded)
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_authority_release_retry_suppresses_shutdown_traffic() {
    for expired in [false, true] {
        assert_failed_authority_release_retries(expired, AuthorityReleaseRetryCase::Draining).await;
    }
}

#[tokio::test(start_paused = true)]
async fn committed_authority_release_does_not_repeat_after_publication_panic() {
    for expired in [false, true] {
        assert_failed_authority_release_retries(
            expired,
            AuthorityReleaseRetryCase::AlreadyCommitted,
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_authority_notice_does_not_delay_another_stale_seat() {
    for expired in [false, true] {
        assert_failed_authority_release_retries(expired, AuthorityReleaseRetryCase::OtherSeat)
            .await;
    }
}

/// Exercise delayed authority publication against live room and replay state.
async fn assert_failed_authority_release_retries(expired: bool, case: AuthorityReleaseRetryCase) {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        if case == AuthorityReleaseRetryCase::AlreadyCommitted {
            DrainTrigger::UnknownRouting
        } else {
            DrainTrigger::AuthorityBroadcastFailure
        },
    ));
    let mut fixture = setup_joined_pair_with_reconnection_config_and_coordinator(
        |config| config.reconnection_window = Duration::from_secs(1),
        coordinator.clone(),
    )
    .await;
    for player in [fixture.leaver, fixture.survivor] {
        fixture.server.set_client_protocol(
            &player,
            NegotiatedProtocol {
                version: 3,
                transports: vec![
                    crate::protocol::Transport::Relay,
                    crate::protocol::Transport::WebRtc,
                ],
                topologies: vec![
                    crate::protocol::Topology::Relay,
                    crate::protocol::Topology::Mesh,
                ],
            },
        );
        fixture.server.handle_player_ready(&player).await;
    }
    fixture.server.handle_start_game(&fixture.leaver).await;
    let plans = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(
        plans.iter().any(
            |message| matches!(message.as_ref(), ServerMessage::SessionPlan(plan)
        if plan.transport == crate::protocol::Transport::WebRtc
            && plan.peers.iter().any(|peer| peer.player_id == fixture.leaver))
        ),
        "the departing authority must be a live WebRTC peer before cleanup"
    );
    drain_queued_messages(&mut fixture.leaver_rx);
    fixture.database.fail_remove_player_from_room_for_test(true);
    fixture.database.fail_next_request_room_authority_for_test();
    fixture.server.unregister_client(&fixture.leaver).await;
    drain_queued_messages(&mut fixture.survivor_rx);
    let manager = fixture.server.reconnection_manager().unwrap();
    if expired {
        tokio::time::advance(Duration::from_secs(2)).await;
        manager
            .register_disconnection(PlayerId::from_u128(99), fixture.room_id, false, None, 0)
            .await;
    }
    fixture
        .database
        .fail_remove_player_from_room_for_test(false);
    let before = manager.get_missed_events(&fixture.room_id, 0).await.events;
    coordinator.panic_authority_release_after_delivery.store(
        case == AuthorityReleaseRetryCase::AlreadyCommitted,
        Ordering::Release,
    );
    assert_eq!(cleanup_authority_residue(&fixture.server, expired).await, 1);
    let initial = drain_queued_messages(&mut fixture.survivor_rx);
    let already_committed = case == AuthorityReleaseRetryCase::AlreadyCommitted;
    if already_committed {
        assert!(!coordinator
            .panic_authority_release_after_delivery
            .load(Ordering::Acquire));
        assert!(
            matches!(initial.as_slice(), [message] if matches!(message.as_ref(), ServerMessage::AuthorityChanged { authority_player: None, .. }))
        );
    } else {
        assert!(
            coordinator.triggered.load(Ordering::Acquire),
            "the first publication must fail"
        );
        assert!(initial.is_empty());
    }
    assert_eq!(
        manager
            .get_missed_events(&fixture.room_id, 0)
            .await
            .events
            .len(),
        before.len() + usize::from(already_committed)
    );
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(room.authority_player, None);
    assert!(!room.players.contains_key(&fixture.leaver));
    if case == AuthorityReleaseRetryCase::OtherSeat {
        let (other, mut other_rx) =
            register_client(&fixture.server, "127.0.0.1:48102".parse().unwrap()).await;
        fixture
            .server
            .handle_join_room(
                &other,
                "leave-convergence".into(),
                Some("LVC001".into()),
                "other-stale-seat".into(),
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
        drain_queued_messages(&mut other_rx);
        drain_queued_messages(&mut fixture.survivor_rx);
        fixture.database.fail_remove_player_from_room_for_test(true);
        fixture.server.unregister_client(&other).await;
        drain_queued_messages(&mut fixture.survivor_rx);
        if expired {
            tokio::time::advance(Duration::from_secs(2)).await;
            manager
                .register_disconnection(PlayerId::from_u128(100), fixture.room_id, false, None, 0)
                .await;
        }
        fixture
            .database
            .fail_remove_player_from_room_for_test(false);
        coordinator
            .fail_authority_release_publication
            .store(true, Ordering::Release);
        for _ in 0..3 {
            cleanup_authority_residue(&fixture.server, expired).await;
        }
        assert!(
            !fixture
                .database
                .get_room_by_id(&fixture.room_id)
                .await
                .unwrap()
                .unwrap()
                .players
                .contains_key(&other),
            "a failed advisory cannot retain another disconnected player's seat"
        );
        assert!(
            drain_queued_messages(&mut fixture.survivor_rx).is_empty(),
            "the authority notice still fails"
        );
        coordinator
            .fail_authority_release_publication
            .store(false, Ordering::Release);
    }
    if case == AuthorityReleaseRetryCase::Superseded {
        fixture
            .server
            .handle_authority_request(&fixture.survivor, true)
            .await;
        let granted = drain_queued_messages(&mut fixture.survivor_rx);
        assert!(granted.iter().any(|message| matches!(message.as_ref(),
            ServerMessage::AuthorityChanged { authority_player: Some(id), .. }
                if *id == fixture.survivor)));
    }
    let before_snapshot_retry = manager
        .get_missed_events(&fixture.room_id, 0)
        .await
        .events
        .len();
    if matches!(
        case,
        AuthorityReleaseRetryCase::Failed | AuthorityReleaseRetryCase::OtherSeat
    ) {
        fixture.database.fail_get_room_by_id_for_test(true);
        cleanup_authority_residue(&fixture.server, expired).await;
        assert!(
            drain_queued_messages(&mut fixture.survivor_rx).is_empty(),
            "a failed retry snapshot cannot publish or discard the obligation"
        );
        assert_eq!(
            manager
                .get_missed_events(&fixture.room_id, 0)
                .await
                .events
                .len(),
            before_snapshot_retry
        );
        fixture.database.fail_get_room_by_id_for_test(false);
    }
    let replay_before_retry = manager
        .get_missed_events(&fixture.room_id, 0)
        .await
        .events
        .len();
    if case == AuthorityReleaseRetryCase::Draining {
        fixture.server.begin_shutdown_drain();
    }
    cleanup_authority_residue(&fixture.server, expired).await;
    let messages = drain_queued_messages(&mut fixture.survivor_rx);
    let replay = manager.get_missed_events(&fixture.room_id, 0).await.events;
    if !matches!(
        case,
        AuthorityReleaseRetryCase::Failed | AuthorityReleaseRetryCase::OtherSeat
    ) {
        assert!(
            messages.is_empty(),
            "a delayed clear must not contradict a new authority"
        );
        assert_eq!(replay.len(), replay_before_retry);
    } else {
        assert!(
            matches!(messages.as_slice(), [message] if matches!(message.as_ref(), ServerMessage::AuthorityChanged { authority_player: None, .. })),
            "the lost event must retry after its original cleanup record is consumed: {messages:?}"
        );
        assert_eq!(replay.len(), replay_before_retry + 1);
        assert!(matches!(
            replay.last(),
            Some(ServerMessage::AuthorityChanged {
                authority_player: None,
                ..
            })
        ));
    }
    cleanup_authority_residue(&fixture.server, expired).await;
    assert!(
        drain_queued_messages(&mut fixture.survivor_rx).is_empty(),
        "a completed retry must not repeat"
    );
    if matches!(
        case,
        AuthorityReleaseRetryCase::Failed | AuthorityReleaseRetryCase::OtherSeat
    ) {
        fixture
            .server
            .handle_authority_request(&fixture.survivor, true)
            .await;
        let granted = drain_queued_messages(&mut fixture.survivor_rx);
        assert!(
            granted.iter().any(|message| matches!(message.as_ref(),
            ServerMessage::AuthorityChanged { authority_player: Some(id), .. }
                if *id == fixture.survivor)),
            "the survivor must claim the released role"
        );
    }
}

/// Keep a successor's role and suppress normal authority traffic during shutdown.
#[tokio::test(start_paused = true)]
async fn authority_residue_repair_preserves_a_committed_successor_and_shutdown_drain() {
    for expired in [false, true] {
        for draining in [false, true] {
            let mut fixture = setup_joined_pair_with_reconnection_and_config(|config| {
                config.reconnection_window = Duration::from_secs(1);
            })
            .await;
            fixture.database.fail_remove_player_from_room_for_test(true);
            fixture.database.fail_next_request_room_authority_for_test();
            fixture.server.unregister_client(&fixture.leaver).await;
            drain_queued_messages(&mut fixture.survivor_rx);
            let manager = fixture.server.reconnection_manager().unwrap();
            if expired {
                tokio::time::advance(Duration::from_secs(2)).await;
                manager
                    .register_disconnection(
                        PlayerId::from_u128(99),
                        fixture.room_id,
                        false,
                        None,
                        0,
                    )
                    .await;
            }
            if draining {
                fixture.server.begin_shutdown_drain();
            } else {
                assert!(fixture
                    .database
                    .update_room_authority(&fixture.room_id, Some(fixture.survivor))
                    .await
                    .unwrap());
            }
            let before = manager.get_missed_events(&fixture.room_id, 0).await.events;
            fixture
                .database
                .fail_remove_player_from_room_for_test(false);
            assert_eq!(cleanup_authority_residue(&fixture.server, expired).await, 1);
            let stored = fixture
                .database
                .get_room_by_id(&fixture.room_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stored.authority_player,
                if draining {
                    None
                } else {
                    Some(fixture.survivor)
                }
            );
            assert_no_queued_message(
                &mut fixture.survivor_rx,
                "cleanup must preserve a successor and suppress drain traffic",
            );
            let after = manager.get_missed_events(&fixture.room_id, 0).await.events;
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                serde_json::to_value(before).unwrap()
            );
        }
    }
}

/// Finish committed cleanup after caller cancellation before admitting the next claim.
#[tokio::test(start_paused = true)]
async fn canceled_authority_residue_repair_finishes_before_the_next_claim() {
    for expired in [false, true] {
        let mut fixture = setup_joined_pair_with_reconnection_and_config(|config| {
            config.reconnection_window = Duration::from_secs(1);
        })
        .await;
        fixture.database.fail_remove_player_from_room_for_test(true);
        fixture.database.fail_next_request_room_authority_for_test();
        fixture.server.unregister_client(&fixture.leaver).await;
        drain_queued_messages(&mut fixture.survivor_rx);
        let manager = fixture.server.reconnection_manager().unwrap();
        if expired {
            tokio::time::advance(Duration::from_secs(2)).await;
            manager
                .register_disconnection(PlayerId::from_u128(99), fixture.room_id, false, None, 0)
                .await;
        }
        fixture
            .database
            .fail_remove_player_from_room_for_test(false);
        fixture.database.pause_next_removed_player_for_test();
        let cleanup = {
            let server = fixture.server.clone();
            tokio::spawn(async move { cleanup_authority_residue(&server, expired).await })
        };
        timeout(
            Duration::from_secs(1),
            fixture.database.wait_for_removed_player_for_test(),
        )
        .await
        .unwrap();
        assert_eq!(
            fixture
                .database
                .get_room_by_id(&fixture.room_id)
                .await
                .unwrap()
                .unwrap()
                .authority_player,
            None
        );
        let mut claim = Box::pin(
            fixture
                .server
                .handle_authority_request(&fixture.survivor, true),
        );
        assert!(futures_util::poll!(&mut claim).is_pending());
        cleanup.abort();
        assert!(cleanup.await.unwrap_err().is_cancelled());
        fixture.database.release_removed_player_for_test();
        timeout(Duration::from_secs(1), claim).await.unwrap();
        let messages = drain_queued_messages(&mut fixture.survivor_rx);
        assert!(
            matches!(messages.as_slice(), [cleared, response, claimed]
            if matches!(cleared.as_ref(), ServerMessage::AuthorityChanged { authority_player: None, you_are_authority: false })
            && matches!(response.as_ref(), ServerMessage::AuthorityResponse { granted: true, .. })
            && matches!(claimed.as_ref(), ServerMessage::AuthorityChanged { authority_player: Some(id), you_are_authority: true } if *id == fixture.survivor)),
            "cleanup publication must precede the next claim: {messages:?}"
        );
        let replayed = manager.get_missed_events(&fixture.room_id, 0).await.events;
        let roles: Vec<_> = replayed
            .iter()
            .filter_map(|event| match event {
                ServerMessage::AuthorityChanged {
                    authority_player, ..
                } => Some(*authority_player),
                _ => None,
            })
            .collect();
        assert_eq!(roles, vec![None, Some(fixture.survivor)]);
        let lifecycle: Vec<_> = replayed
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    ServerMessage::PlayerLeft { .. } | ServerMessage::AuthorityChanged { .. }
                )
            })
            .collect();
        assert!(
            matches!(lifecycle.as_slice(), [
                ServerMessage::PlayerLeft { player_id, .. },
                ServerMessage::AuthorityChanged { authority_player: None, you_are_authority: false },
                ServerMessage::AuthorityChanged { authority_player: Some(successor), you_are_authority: false },
            ] if *player_id == fixture.leaver && *successor == fixture.survivor),
            "replay must retain departure before the repaired release and next claim (expired={expired}): {lifecycle:?}"
        );
    }
}

/// Publish a committed role release once even when application-claim rollback must retry.
#[tokio::test(start_paused = true)]
async fn authority_residue_repair_publishes_even_when_application_rollback_fails() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    fixture.database.fail_remove_player_from_room_for_test(true);
    fixture.database.fail_next_request_room_authority_for_test();
    fixture.server.unregister_client(&fixture.leaver).await;
    drain_queued_messages(&mut fixture.survivor_rx);
    fixture.server.pending_durable_player_detaches.insert(
        (fixture.room_id, fixture.leaver),
        Some(PendingApplicationClaimRollback {
            application_id: uuid::Uuid::new_v4(),
        }),
    );
    fixture
        .database
        .fail_remove_player_from_room_for_test(false);
    fixture
        .database
        .fail_clear_room_application_id_for_test(true);
    assert_eq!(
        fixture
            .server
            .cleanup_pending_durable_player_detaches()
            .await,
        0
    );
    let messages = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(
        matches!(messages.as_slice(), [cleared] if matches!(cleared.as_ref(), ServerMessage::AuthorityChanged { authority_player: None, you_are_authority: false })),
        "application rollback failure must not hide a committed authority release: {messages:?}"
    );
    fixture
        .database
        .fail_clear_room_application_id_for_test(false);
    assert_eq!(
        fixture
            .server
            .cleanup_pending_durable_player_detaches()
            .await,
        1
    );
    assert_no_queued_message(
        &mut fixture.survivor_rx,
        "application rollback retry cannot repeat the authority event",
    );
}

/// Legacy adapters retain their code-lookup visibility and error semantics.
#[tokio::test]
async fn room_id_default_preserves_code_lookup_and_storage_errors() {
    let inner = Arc::new(InMemoryDatabase::new());
    let room = inner
        .create_room(
            "id-adapter".into(),
            Some("LOOKID".into()),
            4,
            false,
            PlayerId::new_v4(),
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let mut adapter = DrainAfterCreateDatabase::new(inner.clone());
    for (game, code, expected) in [
        ("id-adapter", "LOOKID", Some(room.id)),
        ("other", "LOOKID", None),
        ("id-adapter", "absent", None),
    ] {
        assert_eq!(adapter.get_room_id(game, code).await.unwrap(), expected);
        assert_eq!(inner.get_room_id(game, code).await.unwrap(), expected);
    }
    adapter.fail_room_lookup = true;
    assert_eq!(
        adapter
            .get_room_id("id-adapter", "LOOKID")
            .await
            .unwrap_err()
            .to_string(),
        "injected room lookup failure"
    );
    adapter.fail_room_lookup = false;
    inner.delete_room(&room.id).await.unwrap();
    assert_eq!(
        adapter.get_room_id("id-adapter", "LOOKID").await.unwrap(),
        None
    );
}

/// #826: custom backends inherit one-snapshot session reads and their errors.
#[tokio::test]
async fn default_session_snapshot_retains_custom_backend_read_semantics() {
    let inner = Arc::new(InMemoryDatabase::new());
    let room = inner
        .create_pending_room_classified(
            "session-adapter".into(),
            Some("ADAPT1".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
            None,
            None,
        )
        .await
        .unwrap();
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    let expected = inner.get_room_by_id(&room.id).await.unwrap().unwrap();
    let actual = adapter
        .get_room_session_snapshot(&room.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.authority_player, expected.authority_player);
    assert_eq!(actual.lobby_state, expected.lobby_state);
    assert_eq!(actual.players.len(), expected.players.len());
    for player in actual.players {
        assert_eq!(
            serde_json::to_value(&player).unwrap(),
            serde_json::to_value(&expected.players[&player.id]).unwrap()
        );
        assert_eq!(player.region_id, expected.players[&player.id].region_id);
    }
    inner.fail_get_room_by_id_for_test(true);
    assert!(adapter.get_room_session_snapshot(&room.id).await.is_err());
    inner.fail_get_room_by_id_for_test(false);
    assert!(inner.delete_room(&room.id).await.unwrap());
    assert!(adapter
        .get_room_session_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// #826: custom backends retain one complete read and the same missing/error results.
#[tokio::test]
async fn default_spectator_snapshot_retains_custom_backend_read_semantics() {
    let inner = Arc::new(InMemoryDatabase::new());
    let room = inner
        .create_pending_room_classified(
            "spectator-adapter".into(),
            Some("ADAPT1".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
            None,
            None,
        )
        .await
        .unwrap();
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    for name in [None, Some("名称\0")] {
        if let Some(name) = name {
            inner
                .add_spectator_to_room(
                    &room.id,
                    crate::protocol::SpectatorInfo {
                        id: PlayerId::from_u128(2),
                        name: name.into(),
                        connected_at: Some(jiff::Timestamp::from_second(1234).unwrap()),
                        sender_index: None,
                        game_data_codecs: None,
                        game_data_format: None,
                    },
                )
                .await
                .unwrap();
        }
        inner.reset_get_room_by_id_calls_for_test();
        let actual = adapter
            .get_room_spectator_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inner.get_room_by_id_calls_for_test(), 1);
        let expected = inner
            .get_room_spectator_snapshot(&room.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.room_code, expected.room_code);
        assert_eq!(
            serde_json::to_value(actual.spectators).unwrap(),
            serde_json::to_value(expected.spectators).unwrap()
        );
    }
    inner.fail_get_room_by_id_for_test(true);
    assert!(adapter.get_room_spectator_snapshot(&room.id).await.is_err());
    inner.fail_get_room_by_id_for_test(false);
    assert!(inner.delete_room(&room.id).await.unwrap());
    assert!(adapter
        .get_room_spectator_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// #826: custom backends inherit one-snapshot session reads and their errors.
#[tokio::test]
async fn default_session_selection_retains_custom_backend_read_semantics() {
    let inner = Arc::new(InMemoryDatabase::new());
    let room = inner
        .create_pending_room_classified(
            "session-adapter".into(),
            Some("ADAPT1".into()),
            4,
            true,
            PlayerId::from_u128(1),
            "relay".into(),
            "region".into(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(inner
        .update_player_connection_info(
            &room.id,
            &PlayerId::from_u128(1),
            ConnectionInfo::Direct {
                host: "127.0.0.1".into(),
                port: 7777
            }
        )
        .await
        .unwrap());
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    let expected = inner.get_room_by_id(&room.id).await.unwrap().unwrap();
    let actual = adapter
        .get_room_session_selection_snapshot(&room.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.authority_player, expected.authority_player);
    assert_eq!(actual.lobby_state, expected.lobby_state);
    assert_eq!(actual.players.len(), expected.players.len());
    for player in actual.players {
        assert_eq!(
            player,
            crate::database::SessionPlayer::from(&expected.players[&player.id])
        );
    }
    for include_direct in [false, true] {
        inner.reset_get_room_by_id_calls_for_test();
        let projected = adapter
            .get_room_session_selection_snapshot_for_transport(&room.id, include_direct)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inner.get_room_by_id_calls_for_test(), 1);
        assert_eq!(projected.authority_player, expected.authority_player);
        assert_eq!(projected.lobby_state, expected.lobby_state);
        for player in projected.players {
            let mut wanted = crate::database::SessionPlayer::from(&expected.players[&player.id]);
            if !include_direct {
                wanted.direct_endpoint = None;
            }
            assert_eq!(player, wanted);
        }
    }
    for include_direct in [false, true] {
        for database in [
            &adapter as &dyn crate::database::GameDatabase,
            inner.as_ref() as &dyn crate::database::GameDatabase,
        ] {
            let host_id = PlayerId::from_u128(1);
            let snapshot = database
                .get_room_session_host_snapshot_for_transport(&room.id, &host_id, include_direct)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(snapshot.lobby_state, expected.lobby_state);
            let mut wanted = crate::database::SessionPlayer::from(&expected.players[&host_id]);
            if !include_direct {
                wanted.direct_endpoint = None;
            }
            assert_eq!(snapshot.host, Some(wanted));
            let missing = database
                .get_room_session_host_snapshot_for_transport(
                    &room.id,
                    &PlayerId::nil(),
                    include_direct,
                )
                .await
                .unwrap()
                .unwrap();
            assert!(missing.host.is_none());
        }
    }
    inner.fail_get_room_by_id_for_test(true);
    assert!(adapter
        .get_room_session_selection_snapshot(&room.id)
        .await
        .is_err());
    for include_direct in [false, true] {
        assert!(adapter
            .get_room_session_selection_snapshot_for_transport(&room.id, include_direct)
            .await
            .is_err());
    }
    for include_direct in [false, true] {
        assert!(adapter
            .get_room_session_host_snapshot_for_transport(
                &room.id,
                &PlayerId::from_u128(1),
                include_direct
            )
            .await
            .is_err());
    }
    inner.fail_get_room_by_id_for_test(false);
    assert!(inner.delete_room(&room.id).await.unwrap());
    for include_direct in [false, true] {
        assert!(adapter
            .get_room_session_selection_snapshot_for_transport(&room.id, include_direct)
            .await
            .unwrap()
            .is_none());
    }
    for include_direct in [false, true] {
        assert!(adapter
            .get_room_session_host_snapshot_for_transport(
                &room.id,
                &PlayerId::from_u128(1),
                include_direct
            )
            .await
            .unwrap()
            .is_none());
    }
    assert!(adapter
        .get_room_session_selection_snapshot(&room.id)
        .await
        .unwrap()
        .is_none());
}

/// Existing database adapters retain candidate order, duplicates and read errors.
#[tokio::test]
async fn default_member_filter_preserves_backend_contract() {
    let inner = Arc::new(InMemoryDatabase::new());
    let member = PlayerId::from_u128(1);
    let absent = PlayerId::from_u128(2);
    let room = inner
        .create_room(
            "filter-default".into(),
            None,
            4,
            false,
            member,
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let adapter = DrainAfterCreateDatabase::new(inner.clone());
    let mut candidates = vec![absent, member, member, absent];
    adapter
        .retain_room_player_ids(&room.id, &mut candidates)
        .await
        .unwrap();
    assert_eq!(candidates, vec![member, member]);
    inner.fail_get_room_players_for_test(true);
    assert!(adapter
        .retain_room_player_ids(&room.id, &mut candidates)
        .await
        .is_err());
    assert_eq!(candidates, vec![member, member]);
    inner.fail_get_room_players_for_test(false);
    adapter
        .retain_room_player_ids(&absent, &mut candidates)
        .await
        .unwrap();
    assert!(candidates.is_empty());
}

/// #1566: delayed abandoned-room deletion must not stop live maintenance.
#[tokio::test(start_paused = true)]
async fn abandoned_room_cleanup_returns_while_storage_is_busy_and_finishes_later() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.unwrap();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let creator = PlayerId::new_v4();
    let pending = database
        .create_pending_room_classified(
            "delayed-abandon".into(),
            Some("ABAN01".into()),
            4,
            false,
            creator,
            "relay".into(),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
    database.abandon_room(&pending.id, &creator).await.unwrap();
    let storage = database.hold_room_writes_for_test().await;
    assert_eq!(
        timeout(Duration::from_secs(1), server.cleanup_abandoned_rooms())
            .await
            .expect("abandoned-room deletion must release the maintenance observer"),
        0,
    );
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 0);
    drop(storage);
    timeout(Duration::from_secs(1), async {
        while server.metrics.rooms_deleted.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("admitted cleanup must finish without a new maintenance sweep");
    assert!(!database.room_exists(&pending.id).await.unwrap());
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
}

/// #1566: canceling a cleanup observer preserves all admitted deletion counts.
#[tokio::test(start_paused = true)]
async fn canceled_abandoned_room_observer_preserves_multi_room_cleanup_counts() {
    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.unwrap();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let mut room_ids = Vec::new();
    for code in ["ABAN11", "ABAN12", "ABAN13"] {
        let creator = PlayerId::new_v4();
        let pending = database
            .create_pending_room_classified(
                "canceled-abandon".into(),
                Some(code.into()),
                4,
                false,
                creator,
                "relay".into(),
                "test".into(),
                None,
                None,
            )
            .await
            .unwrap();
        database.abandon_room(&pending.id, &creator).await.unwrap();
        room_ids.push(pending.id);
    }
    let storage = database.hold_room_writes_for_test().await;
    let mut observer = Box::pin(server.cleanup_abandoned_rooms());
    assert!(futures_util::poll!(&mut observer).is_pending());
    drop(observer);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 0);
    drop(storage);
    timeout(Duration::from_secs(1), async {
        while server.metrics.rooms_deleted.load(Ordering::Relaxed) != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cleanup must finish all rooms after its observer is canceled");
    for room_id in room_ids {
        assert!(!database.room_exists(&room_id).await.unwrap());
    }
    assert_eq!(server.cleanup_abandoned_rooms().await, 3);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(server.metrics.rooms_deleted.load(Ordering::Relaxed), 3);
}

/// #1566: one blocked room must leave other and newly discovered rooms eligible.
#[tokio::test(start_paused = true)]
async fn abandoned_room_cleanup_isolates_blocked_reads_and_admits_new_rooms() {
    async fn abandoned_room(database: &InMemoryDatabase, code: &str) -> RoomId {
        let creator = PlayerId::new_v4();
        let pending = database
            .create_pending_room_classified(
                "isolated-abandon".into(),
                Some(code.into()),
                4,
                false,
                creator,
                "relay".into(),
                "test".into(),
                None,
                None,
            )
            .await
            .unwrap();
        database.abandon_room(&pending.id, &creator).await.unwrap();
        pending.id
    }

    let database = Arc::new(InMemoryDatabase::new());
    database.initialize().await.unwrap();
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let mut rooms = Vec::new();
    for code in ["ABAN21", "ABAN22", "ABAN23"] {
        rooms.push(abandoned_room(&database, code).await);
    }
    database.reset_get_room_by_id_calls_for_test();
    database.pause_next_get_room_by_id_for_test();
    let mut cleaned = server.cleanup_abandoned_rooms().await;
    assert_eq!(
        server.metrics.rooms_deleted.load(Ordering::Relaxed),
        2,
        "a blocked room read must not stop the other abandoned rooms"
    );
    cleaned += server.cleanup_abandoned_rooms().await;
    assert_eq!(database.get_room_by_id_calls_for_test(), 3);

    rooms.push(abandoned_room(&database, "ABAN24").await);
    cleaned += server.cleanup_abandoned_rooms().await;
    assert_eq!(
        server.metrics.rooms_deleted.load(Ordering::Relaxed),
        3,
        "a later sweep must discover and admit a new room while the old read stays blocked"
    );
    assert_eq!(database.get_room_by_id_calls_for_test(), 4);
    database.release_paused_get_room_by_id_for_test();
    timeout(Duration::from_secs(1), async {
        while server.metrics.rooms_deleted.load(Ordering::Relaxed) != 4 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the original admitted read must finish without a new sweep");
    cleaned += server.cleanup_abandoned_rooms().await;
    cleaned += server.cleanup_abandoned_rooms().await;
    assert_eq!(cleaned, 4, "each completed deletion must be counted once");
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    for room in rooms {
        assert!(!database.room_exists(&room).await.unwrap());
    }
}

#[path = "../../tests/support/room_leave_tracing_tests.rs"]
mod room_leave_tracing_tests;

/// A deleted room must close its peers even while advisory routing is unavailable.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn deleted_room_closes_peers_while_farewell_routes_wait() {
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(1),
        Arc::new(crate::metrics::ServerMetrics::new()),
    ));
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), coordinator.clone())
            .await;
    let mut clients = Vec::new();
    let mut room_id = None;
    for (index, port) in (48100..48102).enumerate() {
        let (sender, receiver) = mpsc::channel(32);
        let (close, listener) = crate::coordination::ConnectionCloseSignal::channel();
        let player = server
            .register_client_with_close(sender, close, ([127, 0, 0, 1], port).into())
            .await
            .unwrap();
        server.set_client_protocol(
            &player,
            NegotiatedProtocol {
                version: 3,
                transports: vec![
                    crate::protocol::Transport::Relay,
                    crate::protocol::Transport::WebRtc,
                ],
                topologies: vec![
                    crate::protocol::Topology::Relay,
                    crate::protocol::Topology::Mesh,
                ],
            },
        );
        server
            .handle_join_room(
                &player,
                "deleted-room-routes".into(),
                Some("DELRTE".into()),
                format!("Player{index}"),
                Some(2),
                Some(false),
                None,
                None,
                Some(index != 0),
            )
            .await;
        room_id = server.get_client_room(&player).await;
        server.handle_player_ready(&player).await;
        clients.push((player, listener, receiver));
    }
    server.handle_start_game(&clients[0].0).await;
    let room_id = room_id.unwrap();
    assert_eq!(
        server.active_session_plan(&room_id).unwrap().transport,
        crate::protocol::Transport::WebRtc
    );
    server.database.delete_room(&room_id).await.unwrap();
    let coordinator_write = coordinator.local_clients.write().await;
    let observer = tokio::spawn({
        let server = Arc::clone(&server);
        async move { server.cleanup_clients_in_missing_rooms().await }
    });
    let closed = timeout(Duration::from_millis(500), async {
        while clients
            .iter()
            .any(|(_, listener, _)| listener.requested_reason() != Some(CloseReason::RoomInactive))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    drop(coordinator_write);
    timeout(Duration::from_secs(1), observer)
        .await
        .expect("missing-room observer must finish after routing resumes")
        .unwrap();
    closed.expect("deleted-room sockets must close before the advisory route resumes");
    timeout(Duration::from_secs(1), async {
        while clients
            .iter()
            .any(|(player, _, _)| server.connection_manager.has_client(player))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for (player, _, mut receiver) in clients {
        assert!(
            !std::iter::from_fn(|| receiver.try_recv().ok()).any(|message| matches!(
                message.as_ref(),
                ServerMessage::Error {
                    error_code: Some(ErrorCode::RoomNotFound),
                    ..
                }
            )),
            "canceled lookup must not publish a late farewell"
        );
        assert!(
            !server
                .reconnection_manager()
                .unwrap()
                .has_pending_reconnection(&player)
                .await
        );
    }
}

/// A delivered reconnect cannot stay live without its room publication after recovery fails.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_supervisor_failure_closes_the_unpublished_webrtc_generation() {
    for registration_panics in [false, true] {
        reconnect_recovery_history(true, false, registration_panics, 0, None).await;
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_publication_recovery_ignores_failed_room_reads() {
    reconnect_recovery_history(false, true, false, 0, None).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_snapshot_registration_panic_preserves_one_opening() {
    reconnect_recovery_history(false, false, true, 0, None).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_alias_cleanup_panic_preserves_opening_before_departure() {
    reconnect_recovery_history(false, false, false, 2, None).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReconnectPublicationPanic {
    Opening,
    Authority,
    AuthorityBeforeCommit,
    Exact,
    RetainedAuthority,
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_publication_panic_resumes_only_uncommitted_stages() {
    for phase in [
        ReconnectPublicationPanic::Opening,
        ReconnectPublicationPanic::Authority,
        ReconnectPublicationPanic::AuthorityBeforeCommit,
        ReconnectPublicationPanic::Exact,
    ] {
        reconnect_recovery_history(false, false, false, 0, Some(phase)).await;
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn reconnect_recovery_does_not_regrant_retained_authority() {
    reconnect_recovery_history(
        false,
        false,
        false,
        0,
        Some(ReconnectPublicationPanic::RetainedAuthority),
    )
    .await;
}

async fn reconnect_recovery_history(
    supervisor_panics: bool,
    snapshot_fails: bool,
    registration_panics: bool,
    alias_panic_count: usize,
    publication_panic: Option<ReconnectPublicationPanic>,
) {
    use crate::protocol::{Topology, Transport};
    let mut database = DrainAfterCreateDatabase::new(create_test_database().await);
    database.trigger_drain_after_create = false;
    let database = Arc::new(database);
    let coordinator = Arc::new(DrainTriggerCoordinator::new(DrainTrigger::UnknownRouting));
    let live_coordinator = Arc::new(InMemoryMessageCoordinator::new());
    let (message_coordinator, storage): (Arc<dyn MessageCoordinator>, Arc<dyn GameDatabase>) =
        if snapshot_fails || alias_panic_count > 0 || publication_panic.is_some() {
            (coordinator.clone(), database.inner.clone())
        } else {
            (live_coordinator.clone(), database.clone())
        };
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        message_coordinator,
        Arc::new(InMemoryDistributedLock::new()),
        storage,
    )
    .await;
    coordinator.attach_server(&server);
    let mut fixture = correlated_reconnect_panic_fixture_with_server(server).await;
    let room = fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    let peer = *room.players.keys().next().unwrap();
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    };
    fixture.server.set_client_protocol(&peer, protocol.clone());
    fixture
        .server
        .set_client_protocol(&fixture.current_player_id, protocol);
    fixture.server.handle_player_ready(&peer).await;
    fixture.server.handle_start_game(&peer).await;
    let mut saw_initial_plan = false;
    loop {
        let message = match fixture.peer_receiver.try_recv() {
            Ok(message) => message,
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("the healthy peer must stay connected")
            }
        };
        if let ServerMessage::SessionPlan(plan) = message.as_ref() {
            assert_eq!(
                (plan.topology, plan.transport),
                (Topology::Mesh, Transport::WebRtc)
            );
            assert!(plan.peers.is_empty());
            saw_initial_plan = true;
        }
    }
    assert!(saw_initial_plan);
    let operation_id = uuid::Uuid::from_u128(0x48202);
    if publication_panic != Some(ReconnectPublicationPanic::Exact) {
        fixture.server.panic_owned_room_operation_for_test(
            OwnedRoomOperationPanicPoint::ReconnectAfterTerminal,
        );
    }
    coordinator.panic_reconnect_opening_after_delivery.store(
        publication_panic == Some(ReconnectPublicationPanic::Opening),
        Ordering::Release,
    );
    coordinator.panic_reconnect_exact_after_delivery.store(
        publication_panic == Some(ReconnectPublicationPanic::Exact),
        Ordering::Release,
    );
    coordinator.panic_reconnect_authority_after_delivery.store(
        publication_panic == Some(ReconnectPublicationPanic::Authority),
        Ordering::Release,
    );
    coordinator.panic_reconnect_authority_before_commit.store(
        publication_panic == Some(ReconnectPublicationPanic::AuthorityBeforeCommit),
        Ordering::Release,
    );
    if matches!(
        publication_panic,
        Some(
            ReconnectPublicationPanic::Authority
                | ReconnectPublicationPanic::AuthorityBeforeCommit
                | ReconnectPublicationPanic::RetainedAuthority
        )
    ) {
        let manager = fixture.server.reconnection_manager().unwrap();
        let claim = manager
            .claim_reconnection(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
            )
            .await
            .unwrap();
        let disconnected = claim.disconnected.clone();
        manager.release_reconnection_claim(&claim).await;
        assert!(
            manager
                .discard_pending_reconnection(&fixture.reconnect_player_id)
                .await
        );
        if publication_panic == Some(ReconnectPublicationPanic::RetainedAuthority) {
            fixture
                .server
                .database
                .add_player_to_room(&fixture.room_id, disconnected.player_info.clone().unwrap())
                .await
                .unwrap();
            assert!(fixture
                .server
                .database
                .request_room_authority(&fixture.room_id, &fixture.reconnect_player_id, true)
                .await
                .unwrap()
                .granted());
        }
        fixture.token = manager
            .register_disconnection(
                fixture.reconnect_player_id,
                fixture.room_id,
                true,
                disconnected.player_info,
                disconnected.last_epoch,
            )
            .await;
    }
    if supervisor_panics {
        fixture.server.panic_owned_room_supervisor_for_test();
    }
    coordinator
        .fail_snapshot_after_next_join
        .store(snapshot_fails, Ordering::Release);
    database
        .panic_room_exists_once
        .store(registration_panics, Ordering::Release);
    if alias_panic_count > 0 {
        *coordinator.panic_alias_unregister.lock().unwrap() =
            Some((fixture.current_player_id, alias_panic_count));
    }
    let joined_before = fixture
        .server
        .metrics
        .players_joined
        .load(Ordering::Relaxed);
    let reconnected = fixture
        .server
        .handle_reconnect_with_identity_operation(
            &fixture.current_player_id,
            &fixture.reconnect_player_id,
            &fixture.room_id,
            &fixture.token,
            Arc::clone(&fixture.effective_player_id),
            Some(operation_id),
        )
        .await;
    if !registration_panics && alias_panic_count == 0 && publication_panic.is_none() {
        assert_eq!(reconnected, !supervisor_panics);
    }
    let result = expect_correlated_terminal_operation_result(
        &mut fixture.receiver,
        operation_id,
        "reconnect supervisor failure",
    )
    .await;
    let crate::protocol::RoomOperationResult::Reconnected(payload) = result.as_ref() else {
        panic!("expected delivered reconnect baseline");
    };
    assert!(
        payload
            .current_players
            .iter()
            .any(|member| member.id == peer),
        "the reconnect baseline must retain the incumbent"
    );
    timeout(Duration::from_secs(1), async {
        while fixture
            .server
            .connection_manager
            .has_client(&fixture.reconnect_player_id)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the partially published reconnect must close without maintenance");
    let mut saw_opening = false;
    let mut saw_departure = false;
    let mut authority_grants = 0;
    loop {
        let message = match fixture.peer_receiver.try_recv() {
            Ok(message) => message,
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("the healthy peer must stay connected")
            }
        };
        match message.as_ref() {
            ServerMessage::PlayerReconnected { player_id, .. }
                if *player_id == fixture.reconnect_player_id =>
            {
                assert!(!saw_opening, "recovery publishes one opening");
                saw_opening = true;
            }
            ServerMessage::PlayerLeft { player_id, .. }
                if *player_id == fixture.reconnect_player_id =>
            {
                assert!(
                    saw_opening,
                    "the departure must follow its recovered opening"
                );
                assert!(!saw_departure, "recovery publishes one departure");
                saw_departure = true;
            }
            ServerMessage::AuthorityChanged {
                authority_player: Some(player),
                ..
            } if *player == fixture.reconnect_player_id => {
                assert!(saw_opening && !saw_departure);
                authority_grants += 1;
            }
            ServerMessage::SessionPlan(plan) => assert!(
                (publication_panic == Some(ReconnectPublicationPanic::Exact) && !saw_departure)
                    || !plan
                        .peers
                        .iter()
                        .any(|member| member.player_id == fixture.reconnect_player_id),
                "no plan may retain the failed generation"
            ),
            _ => {}
        }
    }
    assert!(saw_opening && saw_departure);
    assert_eq!(
        authority_grants,
        usize::from(matches!(
            publication_panic,
            Some(
                ReconnectPublicationPanic::Authority
                    | ReconnectPublicationPanic::AuthorityBeforeCommit
            )
        ))
    );
    assert!(!coordinator
        .panic_reconnect_opening_after_delivery
        .load(Ordering::Acquire));
    assert!(!coordinator
        .panic_reconnect_exact_after_delivery
        .load(Ordering::Acquire));
    assert!(!coordinator
        .panic_reconnect_authority_after_delivery
        .load(Ordering::Acquire));
    assert!(!coordinator
        .panic_reconnect_authority_before_commit
        .load(Ordering::Acquire));
    if alias_panic_count > 0 {
        assert_eq!(
            coordinator
                .panic_alias_unregister
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .1,
            alias_panic_count - 1,
            "recovery must isolate the first committed alias-removal panic"
        );
    }
    if snapshot_fails || alias_panic_count > 0 || publication_panic.is_some() {
        let routes = coordinator.clients.read().await;
        assert!(!routes.contains_key(&fixture.current_player_id));
        assert!(!routes.contains_key(&fixture.reconnect_player_id));
    } else {
        let routes = live_coordinator.local_clients.read().await;
        assert!(!routes.contains_key(&fixture.current_player_id));
        assert!(!routes.contains_key(&fixture.reconnect_player_id));
    }
    assert!(
        !database.panic_room_exists_once.load(Ordering::Acquire),
        "the registration fault must be exercised"
    );
    assert_eq!(
        fixture
            .server
            .metrics
            .players_joined
            .load(Ordering::Relaxed),
        joined_before + 1,
        "the recovered opening is counted once"
    );
    database
        .inner
        .as_any()
        .downcast_ref::<InMemoryDatabase>()
        .unwrap()
        .fail_get_room_by_id_for_test(false);
    let room = fixture
        .server
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!room.players.contains_key(&fixture.reconnect_player_id));
    assert!(room.players.contains_key(&peer));
    assert_no_second_terminal_response(
        &mut fixture.receiver,
        operation_id,
        "reconnect supervisor failure",
    )
    .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn joined_actor_closes_after_panic_when_room_snapshot_reads_fail() {
    joined_actor_closes_after_snapshot_fault(false).await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn joined_actor_preserves_lifecycle_when_reconnect_snapshot_panics() {
    joined_actor_closes_after_snapshot_fault(true).await;
}

async fn joined_actor_closes_after_snapshot_fault(panic_exists: bool) {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let inner = create_test_database().await;
    let mut wrapper = DrainAfterCreateDatabase::new(Arc::clone(&inner));
    wrapper.trigger_drain_after_create = false;
    let wrapper = Arc::new(wrapper);
    let database = if panic_exists {
        wrapper.clone() as Arc<dyn GameDatabase>
    } else {
        Arc::clone(&inner)
    };
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        coordinator.clone(),
        Arc::new(InMemoryDistributedLock::new()),
        database,
    )
    .await;
    coordinator.attach_server(&server);
    let (creator, mut creator_receiver) =
        register_client(&server, "127.0.0.1:48210".parse().unwrap()).await;
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![
            crate::protocol::Transport::Relay,
            crate::protocol::Transport::WebRtc,
        ],
        topologies: vec![
            crate::protocol::Topology::Relay,
            crate::protocol::Topology::Mesh,
        ],
    };
    server.set_client_protocol(&creator, protocol.clone());
    server
        .handle_join_room(
            &creator,
            "join-repair-read".into(),
            None,
            "creator".into(),
            Some(4),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let baseline = creator_receiver.recv().await.unwrap();
    let (room_id, room_code) = match baseline.as_ref() {
        ServerMessage::RoomJoined(payload) => (payload.room_id, payload.room_code.clone()),
        other => panic!("expected creator baseline, got {other:?}"),
    };
    server.handle_player_ready(&creator).await;
    server.handle_start_game(&creator).await;
    assert_eq!(
        server.active_session_plan(&room_id).unwrap().transport,
        crate::protocol::Transport::WebRtc
    );
    let (actor, mut actor_receiver) =
        register_client(&server, "127.0.0.1:48211".parse().unwrap()).await;
    server.set_client_protocol(&actor, protocol);
    if panic_exists {
        *coordinator
            .panic_room_exists_after_next_join
            .lock()
            .unwrap() = Some(wrapper);
    } else {
        coordinator
            .fail_snapshot_after_next_join
            .store(true, Ordering::Release);
    }
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterTerminal);
    let operation = uuid::Uuid::from_u128(0x48211);
    server
        .handle_join_room_operation(
            &actor,
            Some(operation),
            "join-repair-read".into(),
            Some(room_code),
            "actor".into(),
            Some(4),
            Some(true),
            None,
            None,
            Some(true),
        )
        .await;
    let terminal = expect_correlated_terminal_operation_result(
        &mut actor_receiver,
        operation,
        "join snapshot failure",
    )
    .await;
    assert!(matches!(
        terminal.as_ref(),
        crate::protocol::RoomOperationResult::RoomJoined(_)
    ));
    timeout(Duration::from_secs(1), async {
        while server.connection_manager.has_client(&actor) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("published actor must close despite failed room snapshot reads");
    let mut saw_opening = false;
    let mut saw_departure = false;
    loop {
        let message = match creator_receiver.try_recv() {
            Ok(message) => message,
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("the healthy creator must remain connected during join recovery")
            }
        };
        match message.as_ref() {
            ServerMessage::PlayerJoined { player } if player.id == actor => {
                assert!(!saw_opening);
                saw_opening = true;
            }
            ServerMessage::PlayerLeft { player_id, .. } if *player_id == actor => {
                assert!(
                    saw_opening,
                    "recovery must publish opening before departure"
                );
                assert!(!saw_departure);
                saw_departure = true;
            }
            ServerMessage::SessionPlan(plan) => assert!(
                !plan.peers.iter().any(|peer| peer.player_id == actor),
                "no plan may retain a failed join generation"
            ),
            _ => {}
        }
    }
    assert!(saw_opening && saw_departure);
    assert!(server.connection_manager.has_client(&creator));
    let database = inner.as_any().downcast_ref::<InMemoryDatabase>().unwrap();
    database.fail_get_room_by_id_for_test(false);
    let room = database.get_room_by_id(&room_id).await.unwrap().unwrap();
    assert!(room.players.contains_key(&creator));
    assert!(!room.players.contains_key(&actor));
    assert_no_second_terminal_response(&mut actor_receiver, operation, "join snapshot failure")
        .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn publication_failure_closes_socket_before_reconnect_snapshot_wait() {
    let server = create_test_server().await;
    let (actor, mut receiver) = register_client(&server, "127.0.0.1:48212".parse().unwrap()).await;
    server
        .handle_join_room(
            &actor,
            "close-before-replay".into(),
            None,
            "actor".into(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    assert!(matches!(
        receiver.recv().await.unwrap().as_ref(),
        ServerMessage::RoomJoined(_)
    ));
    let room_id = server.get_client_room(&actor).await.unwrap();
    let room = server
        .database
        .get_room_by_id(&room_id)
        .await
        .unwrap()
        .unwrap();
    let player = room.players.get(&actor).unwrap().clone();
    let stamp = server
        .connection_manager
        .current_relay_stamp_in_room(&actor, &room_id)
        .unwrap();
    let close = server.connection_manager.close_signal_for(&actor).unwrap();
    let lifecycle = server.connection_manager.client_lifecycle(&actor).unwrap();
    let lifecycle_guard = lifecycle.lock().await;
    let room_guard = server
        .message_coordinator
        .lock_room_event_mutation(&room_id)
        .await;
    let manager = server.reconnection_manager().unwrap();
    let mut replay_writer = Box::pin(manager.hold_replay_write_for_test(std::future::pending()));
    assert!(futures_util::poll!(&mut replay_writer).is_pending());
    let mut terminate = Box::pin(server.terminate_room_generation_after_publication_failure(
        actor,
        room_id,
        stamp.epoch,
        player,
        true,
        "test_replay_wait",
    ));
    assert!(futures_util::poll!(&mut terminate).is_pending());
    assert_eq!(
        close.requested_reason(),
        Some(CloseReason::Unregistered),
        "snapshot storage must not delay the authoritative socket close"
    );
    assert!(
        server.connection_manager.has_client(&actor),
        "teardown must retain the actor until snapshot persistence finishes"
    );
    drop(replay_writer);
    assert!(terminate.await);
    assert_eq!(
        manager.pending_reconnection_room(&actor).await,
        Some(room_id)
    );
    drop(room_guard);
    drop(lifecycle_guard);
    timeout(Duration::from_secs(1), async {
        while server.connection_manager.has_client(&actor) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("owned teardown resumes after lifecycle release");
    assert!(server
        .database
        .get_room_players(&room_id)
        .await
        .unwrap()
        .is_empty());
}

/// #1591: rollback adapter panics must leave a roomless actor that can retry P2P admission.
#[tokio::test(start_paused = true)]
async fn join_rollback_panic_preserves_terminal_failure_and_live_p2p_retry() {
    let inner = create_test_database().await;
    let mut wrapper = DrainAfterCreateDatabase::new(inner);
    wrapper.trigger_drain_after_create = false;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48401".parse().unwrap()).await;
    let (actor, mut actor_rx) = register_client(&server, "127.0.0.1:48402".parse().unwrap()).await;
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![
            crate::protocol::Transport::Relay,
            crate::protocol::Transport::WebRtc,
        ],
        topologies: vec![
            crate::protocol::Topology::Relay,
            crate::protocol::Topology::Mesh,
        ],
    };
    for id in [creator, actor] {
        server.set_client_protocol(&id, protocol.clone());
    }
    server
        .handle_join_room(
            &creator,
            "rollback-p2p".into(),
            Some("RBKP2P".into()),
            "creator".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let room_id = server.get_client_room(&creator).await.unwrap();
    server.handle_player_ready(&creator).await;
    server.handle_start_game(&creator).await;
    let _setup_messages = drain_queued_messages(&mut creator_rx);
    let joined_before = server.metrics.players_joined.load(Ordering::Relaxed);
    let left_before = server.metrics.players_left.load(Ordering::Relaxed);
    let operation_id = uuid::Uuid::new_v4();
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterAdmission);
    database.panic_rollback_once.store(true, Ordering::Release);
    server
        .handle_join_room_operation(
            &actor,
            Some(operation_id),
            "rollback-p2p".into(),
            Some("RBKP2P".into()),
            "actor".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    assert!(
        !database.panic_rollback_once.load(Ordering::Acquire),
        "rollback fault must execute"
    );
    expect_correlated_internal_operation_failure(&mut actor_rx, operation_id, "rollback panic")
        .await;
    assert_eq!(
        server.get_client_room(&actor).await,
        None,
        "a failed baseline must not strand its prepared assignment"
    );
    assert_eq!(
        server.metrics.players_joined.load(Ordering::Relaxed),
        joined_before + 1
    );
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1
    );
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1,
        "durable repair must not count a second departure"
    );
    let pending = creator_rx.try_recv();
    assert!(
        matches!(pending, Err(mpsc::error::TryRecvError::Empty)),
        "an unpublished admission must not emit an opening or plan: {pending:?}"
    );
    let repaired = database.get_room_by_id(&room_id).await.unwrap().unwrap();
    assert_eq!(repaired.players.len(), 1);
    assert!(repaired.players.contains_key(&creator));
    server
        .handle_join_room(
            &actor,
            "rollback-p2p".into(),
            Some("RBKP2P".into()),
            "actor".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
    let baseline = timeout(Duration::from_secs(1), actor_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(baseline.as_ref(), ServerMessage::RoomJoined(payload) if payload.room_id == room_id)
    );
    let plan = timeout(Duration::from_secs(1), actor_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let ServerMessage::SessionPlan(actor_plan) = plan.as_ref() else {
        panic!("expected actor plan: {plan:?}");
    };
    assert_eq!(actor_plan.transport, crate::protocol::Transport::WebRtc);
    assert!(actor_plan
        .peers
        .iter()
        .any(|peer| peer.player_id == creator));
    let mut incumbent_plan = None;
    for message in drain_queued_messages(&mut creator_rx) {
        if let ServerMessage::SessionPlan(plan) = message.as_ref() {
            incumbent_plan = Some(plan.clone());
        }
    }
    let incumbent_plan = incumbent_plan.expect("incumbent must get refreshed P2P plan");
    assert_eq!(incumbent_plan.generation, actor_plan.generation);
    assert!(incumbent_plan
        .peers
        .iter()
        .any(|peer| peer.player_id == actor));
    let signal = serde_json::json!({"sdp": "retry-offer"});
    server
        .handle_signal_in_generation(&actor, creator, actor_plan.generation, signal.clone())
        .await;
    let delivered = timeout(Duration::from_secs(1), creator_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(delivered.as_ref(), ServerMessage::Signal { from, generation, signal: body } if *from == actor && *generation == actor_plan.generation && *body == signal)
    );
}

/// #1591: a failed creator rollback must release its code and local assignment for retry.
#[tokio::test(start_paused = true)]
async fn created_join_rollback_panic_releases_code_and_repairs_the_unpublished_room() {
    let inner = create_test_database().await;
    let mut wrapper = DrainAfterCreateDatabase::new(inner);
    wrapper.trigger_drain_after_create = false;
    wrapper.conforming_pending_creation = true;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (actor, mut receiver) = register_client(&server, "127.0.0.1:48403".parse().unwrap()).await;
    let joined_before = server.metrics.players_joined.load(Ordering::Relaxed);
    let left_before = server.metrics.players_left.load(Ordering::Relaxed);
    let operation_id = uuid::Uuid::new_v4();
    server.script_room_codes_for_test(["RBKNEW"]);
    server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterAdmission);
    database.panic_rollback_once.store(true, Ordering::Release);
    server
        .handle_join_room_operation(
            &actor,
            Some(operation_id),
            "rollback-new".into(),
            None,
            "creator".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    assert!(!database.panic_rollback_once.load(Ordering::Acquire));
    expect_correlated_internal_operation_failure(
        &mut receiver,
        operation_id,
        "creator rollback panic",
    )
    .await;
    assert_eq!(server.get_client_room(&actor).await, None);
    assert!(!server
        .distributed_lock
        .is_locked("room_join:rollback-new:RBKNEW")
        .await
        .unwrap());
    assert_eq!(
        server.metrics.players_joined.load(Ordering::Relaxed),
        joined_before + 1
    );
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1
    );
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    assert_eq!(
        server.metrics.players_left.load(Ordering::Relaxed),
        left_before + 1,
        "durable repair must not count a second departure"
    );
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert!(database
        .get_room("rollback-new", "RBKNEW")
        .await
        .unwrap()
        .is_none());
    server
        .handle_join_room(
            &actor,
            "rollback-new".into(),
            Some("RBKNEW".into()),
            "creator".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let baseline = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(baseline.as_ref(), ServerMessage::RoomJoined(payload) if payload.room_code == "RBKNEW")
    );
}

/// Supported creation remains hidden when both rollback and abandonment fail.
#[tokio::test(start_paused = true)]
async fn hidden_pending_creation_survives_abandonment_errors_and_panics() {
    for abandonment_fault in [1, 2] {
        let mut wrapper = DrainAfterCreateDatabase::new(create_test_database().await);
        wrapper.trigger_drain_after_create = false;
        wrapper.conforming_pending_creation = true;
        wrapper
            .abandon_fault
            .store(abandonment_fault, Ordering::Release);
        let database = Arc::new(wrapper);
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await;
        let (creator, mut creator_rx) =
            register_client(&server, "127.0.0.1:48405".parse().unwrap()).await;
        server.script_room_codes_for_test(["HIDRBK"]);
        let operation_id = uuid::Uuid::new_v4();
        server
            .panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterAdmission);
        database.panic_rollback_once.store(true, Ordering::Release);
        server
            .handle_join_room_operation(
                &creator,
                Some(operation_id),
                "hidden-rollback".into(),
                None,
                "creator".into(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        assert_eq!(
            database.abandon_fault.load(Ordering::Acquire),
            0,
            "the rollback must reach the failed abandonment attempt"
        );
        expect_correlated_internal_operation_failure(
            &mut creator_rx,
            operation_id,
            "hidden creation rollback",
        )
        .await;
        assert_eq!(server.get_client_room(&creator).await, None);
        let pending = database.pending_room_ids().await.unwrap();
        assert_eq!(
            pending.len(),
            1,
            "the dropped creation owner retains repair eligibility"
        );
        let room_id = pending[0];
        assert!(!database.is_room_published(&room_id).await.unwrap());
        assert!(database
            .get_room("hidden-rollback", "HIDRBK")
            .await
            .unwrap()
            .is_none());
        let (other, mut other_rx) =
            register_client(&server, "127.0.0.1:48406".parse().unwrap()).await;
        server
            .handle_join_room(
                &other,
                "hidden-rollback".into(),
                Some("HIDRBK".into()),
                "other".into(),
                Some(2),
                Some(false),
                None,
                None,
                Some(true),
            )
            .await;
        let refused = drain_queued_messages(&mut other_rx);
        assert!(
            matches!(refused.as_slice(), [message] if matches!(message.as_ref(),
            ServerMessage::RoomJoinFailed { error_code: Some(ErrorCode::RoomNotFound), .. })),
            "another socket cannot join the unfinished creation: {refused:?}"
        );
        assert_eq!(server.get_client_room(&other).await, None);
        assert_eq!(
            database
                .get_room_by_id(&room_id)
                .await
                .unwrap()
                .unwrap()
                .players
                .len(),
            1
        );
        assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
        assert_eq!(server.cleanup_abandoned_rooms().await, 1);
        assert!(database.get_room_by_id(&room_id).await.unwrap().is_none());
        server
            .handle_join_room(
                &creator,
                "hidden-rollback".into(),
                Some("HIDRBK".into()),
                "creator".into(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        let retried = drain_queued_messages(&mut creator_rx);
        assert!(
            retried.iter().any(
                |message| matches!(message.as_ref(), ServerMessage::RoomJoined(payload)
            if payload.room_code == "HIDRBK")
            ),
            "maintenance must release the code for a fresh creation"
        );
    }
}

/// #1592: retain the removed authority before application rollback can unwind.
#[tokio::test(start_paused = true)]
async fn authority_release_survives_application_rollback_panic() {
    let inner = Arc::new(InMemoryDatabase::new());
    inner.initialize().await.unwrap();
    let mut wrapper = DrainAfterCreateDatabase::new(inner.clone());
    wrapper.trigger_drain_after_create = false;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (leaver, mut leaver_rx) =
        register_client(&server, "127.0.0.1:48404".parse().unwrap()).await;
    let (survivor, mut survivor_rx) =
        register_client(&server, "127.0.0.1:48405".parse().unwrap()).await;
    for (player, name) in [(leaver, "leaver"), (survivor, "survivor")] {
        server
            .handle_join_room(
                &player,
                "authority-rollback".into(),
                Some("ARBPAN".into()),
                name.into(),
                Some(2),
                Some(true),
                None,
                None,
                None,
            )
            .await;
    }
    let room_id = server.get_client_room(&leaver).await.unwrap();
    let _ = drain_queued_messages(&mut leaver_rx);
    let _ = drain_queued_messages(&mut survivor_rx);
    inner.fail_remove_player_from_room_for_test(true);
    inner.fail_next_request_room_authority_for_test();
    server.unregister_client(&leaver).await;
    let _ = drain_queued_messages(&mut survivor_rx);
    server.pending_durable_player_detaches.insert(
        (room_id, leaver),
        Some(PendingApplicationClaimRollback {
            application_id: uuid::Uuid::new_v4(),
        }),
    );
    inner.fail_remove_player_from_room_for_test(false);
    database
        .panic_application_rollback_once
        .store(true, Ordering::Release);
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 0);
    assert!(!database
        .panic_application_rollback_once
        .load(Ordering::Acquire));
    let stored = inner.get_room_by_id(&room_id).await.unwrap().unwrap();
    assert_eq!(stored.authority_player, None);
    assert!(!stored.players.contains_key(&leaver));
    assert!(server.pending_authority_releases.contains_key(&room_id));
    assert!(drain_queued_messages(&mut survivor_rx).is_empty());
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
    let messages = drain_queued_messages(&mut survivor_rx);
    assert!(
        matches!(messages.as_slice(), [message] if matches!(message.as_ref(),
        ServerMessage::AuthorityChanged { authority_player: None, you_are_authority: false }))
    );
    assert!(!server.pending_authority_releases.contains_key(&room_id));
    assert_eq!(server.cleanup_pending_durable_player_detaches().await, 0);
    assert!(drain_queued_messages(&mut survivor_rx).is_empty());
}

/// #1590: an immediate retry must publish a role restored by an unpublished attempt.
#[tokio::test(start_paused = true)]
async fn reconnect_immediate_retry_republishes_authority_after_rollback_storage_panic() {
    for row_removal_panics in [false, true] {
        for authority_fault in [0, 1, 2] {
            assert_immediate_reconnect_retry_republishes_authority(
                authority_fault,
                row_removal_panics,
            )
            .await;
        }
    }
}

/// Retry before maintenance across failed member and authority rollback combinations.
async fn assert_immediate_reconnect_retry_republishes_authority(
    authority_fault: u8,
    row_removal_panics: bool,
) {
    use crate::protocol::{Topology, Transport};
    let inner = create_test_database().await;
    let mut wrapper = DrainAfterCreateDatabase::new(inner.clone());
    wrapper.trigger_drain_after_create = false;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig {
            enable_reconnection: true,
            ..ServerConfig::default()
        },
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (owner, mut owner_rx) = register_client(&server, "127.0.0.1:48501".parse().unwrap()).await;
    let (peer, mut peer_rx) = register_client(&server, "127.0.0.1:48502".parse().unwrap()).await;
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![Transport::Relay, Transport::WebRtc],
        topologies: vec![Topology::Relay, Topology::Mesh],
    };
    for id in [owner, peer] {
        server.set_client_protocol(&id, protocol.clone());
        server
            .handle_join_room(
                &id,
                "authority-retry".into(),
                Some("AUTRET".into()),
                if id == owner {
                    "owner".into()
                } else {
                    "peer".into()
                },
                Some(4),
                Some(true),
                None,
                None,
                None,
            )
            .await;
    }
    let room_id = server.get_client_room(&owner).await.unwrap();
    let token = drain_queued_messages(&mut owner_rx)
        .into_iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::RoomJoined(payload) => payload.reconnection_token.clone(),
            _ => None,
        })
        .expect("owner has a preissued token");
    server.handle_player_ready(&owner).await;
    server.handle_player_ready(&peer).await;
    server.handle_start_game(&owner).await;
    let _old_owner_messages = drain_queued_messages(&mut owner_rx);
    let _old_peer_messages = drain_queued_messages(&mut peer_rx);
    server.unregister_client(&owner).await;
    let departed = drain_queued_messages(&mut peer_rx);
    assert!(
        departed.iter().any(|message| matches!(
            message.as_ref(),
            ServerMessage::AuthorityChanged {
                authority_player: None,
                ..
            }
        )),
        "the incumbent must observe the real disconnect's authority clear"
    );
    assert_eq!(
        inner
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .authority_player,
        None
    );
    let (transient, mut actor_rx) =
        register_client(&server, "127.0.0.1:48503".parse().unwrap()).await;
    server.set_client_protocol(&transient, protocol);
    let identity = Arc::new(RwLock::new(transient));
    server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectAfterReassignment,
    );
    database
        .panic_rollback_always
        .store(row_removal_panics, Ordering::Release);
    let memory = inner.as_any().downcast_ref::<InMemoryDatabase>().unwrap();
    memory.fail_remove_player_from_room_for_test(!row_removal_panics);
    let operation_id = uuid::Uuid::new_v4();
    database
        .rollback_authority_fault
        .store(authority_fault, Ordering::Release);
    assert!(
        !server
            .handle_reconnect_with_identity_operation(
                &transient,
                &owner,
                &room_id,
                &token,
                identity.clone(),
                Some(operation_id)
            )
            .await
    );
    database
        .panic_rollback_always
        .store(false, Ordering::Release);
    memory.fail_remove_player_from_room_for_test(false);
    database
        .rollback_authority_fault
        .store(0, Ordering::Release);
    expect_correlated_internal_operation_failure(
        &mut actor_rx,
        operation_id,
        "unpublished authority restore",
    )
    .await;
    assert!(
        drain_queued_messages(&mut peer_rx).is_empty(),
        "the failed attempt must not publish its grant"
    );
    let after_rollback = inner.get_room_by_id(&room_id).await.unwrap().unwrap();
    assert!(
        after_rollback.players.contains_key(&owner),
        "the failed row rollback must execute"
    );
    assert_eq!(
        after_rollback.authority_player,
        (authority_fault != 0).then_some(owner),
        "the injected authority rollback outcome must match storage"
    );
    // Retry immediately. No maintenance call may clear the retained row first.
    assert!(
        server
            .handle_reconnect_with_identity_operation(
                &transient, &owner, &room_id, &token, identity, None
            )
            .await
    );
    let incumbent = drain_queued_messages(&mut peer_rx);
    assert!(
        incumbent.iter().any(|message| matches!(message.as_ref(),
        ServerMessage::AuthorityChanged { authority_player: Some(id), .. } if *id == owner)),
        "the immediate successful retry must publish its restored authority: {incumbent:?}"
    );
    let actor = drain_queued_messages(&mut actor_rx);
    assert!(
        matches!(actor.first().map(Arc::as_ref), Some(ServerMessage::Reconnected(payload))
        if payload.player_id == owner && payload.is_authority)
    );
    let actor_plan = actor
        .iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::SessionPlan(plan) => Some(plan),
            _ => None,
        })
        .expect("the actor must receive its retried mesh plan");
    assert_eq!(
        (actor_plan.topology, actor_plan.transport),
        (Topology::Mesh, Transport::WebRtc)
    );
    assert!(actor_plan
        .peers
        .iter()
        .any(|member| member.player_id == peer));
    assert!(incumbent.iter().any(|message| matches!(message.as_ref(),
        ServerMessage::SessionPlan(plan) if plan.generation == actor_plan.generation
            && plan.peers.iter().any(|member| member.player_id == owner))));
}

/// #1590: rollback cannot erase application cleanup debt it never took over.
#[tokio::test(start_paused = true)]
async fn reconnect_shutdown_rollback_preserves_untaken_application_cleanup_debt() {
    for removal_panics in [true, false] {
        let inner = Arc::new(InMemoryDatabase::new());
        inner.initialize().await.unwrap();
        let mut wrapper = DrainAfterCreateDatabase::new(inner.clone());
        wrapper.trigger_drain_after_create = false;
        let database = Arc::new(wrapper);
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await;
        database.attach_server(&server);
        let fixture = correlated_reconnect_panic_fixture_with_server(server).await;
        let application_id = uuid::Uuid::new_v4();
        let key = (fixture.room_id, fixture.reconnect_player_id);
        fixture.server.pending_durable_player_detaches.insert(
            key,
            Some(PendingApplicationClaimRollback { application_id }),
        );
        database
            .drain_after_member_add_once
            .store(true, Ordering::Release);
        database
            .panic_rollback_always
            .store(removal_panics, Ordering::Release);
        inner.fail_remove_player_from_room_for_test(!removal_panics);
        assert!(
            !fixture
                .server
                .handle_reconnect_with_identity_operation(
                    &fixture.current_player_id,
                    &fixture.reconnect_player_id,
                    &fixture.room_id,
                    &fixture.token,
                    fixture.effective_player_id.clone(),
                    None,
                )
                .await
        );
        assert!(fixture.server.is_draining());
        assert!(
            !database.drain_after_member_add_once.load(Ordering::Acquire),
            "the storage add must trigger shutdown"
        );
        assert!(
            inner
                .get_room_by_id(&fixture.room_id)
                .await
                .unwrap()
                .unwrap()
                .players
                .contains_key(&fixture.reconnect_player_id),
            "the rollback storage fault must leave the restored row behind"
        );
        let debt = fixture
            .server
            .pending_durable_player_detaches
            .get(&key)
            .unwrap()
            .value()
            .clone();
        assert_eq!(debt.as_ref().map(|debt| debt.application_id), Some(application_id),
            "rollback must retain application debt that remained in the map (panic={removal_panics})");
        database
            .panic_rollback_always
            .store(false, Ordering::Release);
        inner.fail_remove_player_from_room_for_test(false);
        // Give the owed rollback an observable matching application claim.
        inner
            .set_room_application_id(&fixture.room_id, application_id)
            .await
            .unwrap();
        fixture
            .server
            .room_applications
            .insert(fixture.room_id, application_id);
        assert_eq!(
            fixture
                .server
                .cleanup_pending_durable_player_detaches()
                .await,
            1
        );
        let repaired = inner
            .get_room_by_id(&fixture.room_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!repaired.players.contains_key(&fixture.reconnect_player_id));
        assert_eq!(repaired.application_id, None);
        assert!(!fixture
            .server
            .room_applications
            .contains_key(&fixture.room_id));
        assert!(!fixture
            .server
            .pending_durable_player_detaches
            .contains_key(&key));
    }
}

/// A failed restore must not schedule deletion of a membership it did not add.
#[tokio::test(start_paused = true)]
async fn reconnect_role_rollback_panic_preserves_a_retained_membership() {
    let mut wrapper = DrainAfterCreateDatabase::new(create_test_database().await);
    wrapper.trigger_drain_after_create = false;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let mut fixture = correlated_reconnect_panic_fixture_with_server(server).await;
    let manager = fixture.server.reconnection_manager().unwrap();
    let claim = manager
        .claim_reconnection(
            &fixture.current_player_id,
            &fixture.reconnect_player_id,
            &fixture.room_id,
            &fixture.token,
        )
        .await
        .unwrap();
    let player = claim.disconnected.player_info.clone().unwrap();
    assert!(manager.release_reconnection_claim(&claim).await);
    assert!(
        manager
            .discard_pending_reconnection(&fixture.reconnect_player_id)
            .await
    );
    // The manager API also supports a disconnected member whose row is retained.
    assert!(database
        .add_player_to_room(&fixture.room_id, player.clone())
        .await
        .unwrap());
    fixture.token = manager
        .register_disconnection(
            fixture.reconnect_player_id,
            fixture.room_id,
            true,
            Some(player),
            0,
        )
        .await;
    fixture.server.panic_owned_room_operation_for_test(
        OwnedRoomOperationPanicPoint::ReconnectAfterReassignment,
    );
    database
        .rollback_authority_fault
        .store(2, Ordering::Release);
    assert!(
        !fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                fixture.effective_player_id.clone(),
                None,
            )
            .await
    );
    let key = (fixture.room_id, fixture.reconnect_player_id);
    assert!(
        !fixture
            .server
            .pending_durable_player_detaches
            .contains_key(&key),
        "a role-only rollback must not invent a stale-seat deletion obligation"
    );
    database
        .rollback_authority_fault
        .store(0, Ordering::Release);
    assert_eq!(
        fixture
            .server
            .cleanup_pending_durable_player_detaches()
            .await,
        0
    );
    assert!(database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap()
        .players
        .contains_key(&fixture.reconnect_player_id));
    assert!(
        fixture
            .server
            .handle_reconnect_with_identity_operation(
                &fixture.current_player_id,
                &fixture.reconnect_player_id,
                &fixture.room_id,
                &fixture.token,
                fixture.effective_player_id.clone(),
                None,
            )
            .await,
        "the retained seat remains available to its reconnecting member"
    );
}

/// Publication can commit before its storage response is lost.
#[tokio::test(start_paused = true)]
async fn committed_creation_with_failed_rollback_stays_closed_to_new_joiners() {
    for abandonment_fault in [1, 2] {
        for detach_first in [false, true] {
            assert_failed_published_creation_repair(abandonment_fault, detach_first).await;
        }
    }
}

async fn assert_failed_published_creation_repair(abandonment_fault: u8, detach_first: bool) {
    let mut wrapper = DrainAfterCreateDatabase::new(create_test_database().await);
    wrapper.trigger_drain_after_create = false;
    wrapper.conforming_pending_creation = true;
    let database = Arc::new(wrapper);
    let server = create_test_server_with_message_coordinator_and_lock(
        ServerConfig::default(),
        Arc::new(InMemoryMessageCoordinator::new()),
        Arc::new(InMemoryDistributedLock::new()),
        database.clone(),
    )
    .await;
    let (creator, mut creator_rx) =
        register_client(&server, "127.0.0.1:48418".parse().unwrap()).await;
    server.script_room_codes_for_test(["PUBERR"]);
    database
        .lose_publication_response_once
        .store(true, Ordering::Release);
    database
        .panic_rollback_always
        .store(true, Ordering::Release);
    database
        .abandon_fault
        .store(abandonment_fault, Ordering::Release);
    server
        .handle_join_room(
            &creator,
            "committed-create".into(),
            None,
            "creator".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(server.get_client_room(&creator).await, None);
    assert!(!drain_queued_messages(&mut creator_rx)
        .iter()
        .any(|m| matches!(m.as_ref(), ServerMessage::RoomJoined(_))));
    assert_eq!(database.abandon_fault.load(Ordering::Acquire), 0);
    let (other, mut other_rx) = register_client(&server, "127.0.0.1:48419".parse().unwrap()).await;
    server
        .handle_join_room(
            &other,
            "committed-create".into(),
            Some("PUBERR".into()),
            "other".into(),
            Some(2),
            Some(false),
            None,
            None,
            Some(true),
        )
        .await;
    let messages = drain_queued_messages(&mut other_rx);
    assert!(
        matches!(messages.as_slice(), [message] if matches!(message.as_ref(),
            ServerMessage::RoomJoinFailed { error_code: Some(ErrorCode::RoomNotFound), .. })),
        "an unresolved published creation must not admit another player: {messages:?}"
    );
    assert_eq!(server.get_client_room(&other).await, None);
    server
        .handle_join_as_spectator(
            &other,
            "committed-create".into(),
            "PUBERR".into(),
            "watcher".into(),
            None,
        )
        .await;
    let spectator_reply = drain_queued_messages(&mut other_rx);
    assert!(
        matches!(spectator_reply.as_slice(), [message] if matches!(message.as_ref(),
        ServerMessage::SpectatorJoinFailed { error_code: Some(ErrorCode::RoomNotFound), .. })),
        "failed creator rooms also refuse spectator admission: {spectator_reply:?}"
    );
    let room_id = database
        .get_room_id("committed-create", "PUBERR")
        .await
        .unwrap()
        .unwrap();
    assert!(
        database.is_room_published(&room_id).await.unwrap(),
        "the storage publication committed before its response was lost"
    );
    assert!(
        database.pending_room_ids().await.unwrap().is_empty(),
        "storage alone cannot discover this published residue"
    );
    assert_eq!(
        server
            .pending_creation_rollbacks
            .get(&room_id)
            .map(|entry| *entry.value()),
        Some(creator)
    );
    if detach_first {
        database
            .panic_rollback_always
            .store(false, Ordering::Release);
        assert_eq!(server.cleanup_pending_durable_player_detaches().await, 1);
        assert!(database
            .get_room_by_id(&room_id)
            .await
            .unwrap()
            .unwrap()
            .players
            .is_empty());
        database
            .panic_rollback_always
            .store(true, Ordering::Release);
    }
    // A further deletion panic must preserve discovery and admission refusal.
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(server.pending_creation_rollbacks.contains_key(&room_id));
    database
        .panic_rollback_always
        .store(false, Ordering::Release);
    assert_eq!(server.cleanup_abandoned_rooms().await, 1);
    assert!(!server.pending_creation_rollbacks.contains_key(&room_id));
    assert!(database.get_room_by_id(&room_id).await.unwrap().is_none());
    server.cleanup_pending_durable_player_detaches().await;
    server
        .handle_join_room(
            &creator,
            "committed-create".into(),
            Some("PUBERR".into()),
            "creator".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let retry = drain_queued_messages(&mut creator_rx);
    let replacement_id = retry
        .iter()
        .find_map(|message| match message.as_ref() {
            ServerMessage::RoomJoined(payload) => Some(payload.room_id),
            _ => None,
        })
        .expect("same-code creation retries successfully after cleanup");
    assert_ne!(room_id, replacement_id);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert!(database.is_room_published(&replacement_id).await.unwrap());
    server
        .handle_join_room(
            &other,
            "committed-create".into(),
            Some("PUBERR".into()),
            "other".into(),
            Some(2),
            Some(false),
            None,
            None,
            Some(true),
        )
        .await;
    assert!(drain_queued_messages(&mut other_rx).iter().any(|message|
        matches!(message.as_ref(), ServerMessage::RoomJoined(payload) if payload.room_id == replacement_id)));
    // A retained obligation must never delete another admitted member's room.
    server
        .pending_creation_rollbacks
        .insert(replacement_id, creator);
    assert_eq!(server.cleanup_abandoned_rooms().await, 0);
    assert_eq!(
        database
            .get_room_by_id(&replacement_id)
            .await
            .unwrap()
            .unwrap()
            .players
            .len(),
        2
    );
    server.pending_creation_rollbacks.remove(&replacement_id);
}

/// #1596: a stale missing-ID unregister cannot unroute a later token restore.
#[tokio::test(start_paused = true)]
async fn missing_unregister_preserves_a_connection_restored_while_old_work_waits() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let server =
        create_test_server_with_message_coordinator(ServerConfig::default(), coordinator.clone())
            .await;
    let mut fixture = correlated_reconnect_panic_fixture_with_server(server.clone()).await;
    let pause = Arc::new(UnregisterPause {
        player: fixture.reconnect_player_id,
        reached: Notify::new(),
        release: Notify::new(),
    });
    *coordinator.unregister_pause.lock().unwrap() = Some(pause.clone());
    let mut unregister = Box::pin(server.unregister_client(&fixture.reconnect_player_id));
    let pending = futures_util::poll!(&mut unregister).is_pending();
    if pending {
        timeout(Duration::from_secs(1), pause.reached.notified())
            .await
            .unwrap();
    }
    server
        .handle_reconnect(
            &fixture.current_player_id,
            &fixture.reconnect_player_id,
            &fixture.room_id,
            &fixture.token,
        )
        .await;
    assert!(drain_queued_messages(&mut fixture.receiver)
        .iter()
        .any(|m| matches!(m.as_ref(), ServerMessage::Reconnected(_))));
    pause.release.notify_one();
    if pending {
        unregister.await;
    }
    assert!(
        server
            .connection_manager
            .has_client(&fixture.reconnect_player_id),
        "stale unregister must not remove the restored socket"
    );
    assert_eq!(
        server.get_client_room(&fixture.reconnect_player_id).await,
        Some(fixture.room_id)
    );
    server.handle_ping(&fixture.reconnect_player_id).await;
    let response = fixture
        .receiver
        .try_recv()
        .expect("restored route delivers Pong");
    assert!(matches!(response.as_ref(), ServerMessage::Pong));
}

/// #1594: repeated observers share work and cannot lose completion notifications.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_unregister_observers_share_one_lifecycle_wait() {
    for cancel_observers in [false, true] {
        let server = create_test_server().await;
        let (id, _receiver) = register_client(&server, "127.0.0.1:48501".parse().unwrap()).await;
        let lifecycle = server.client_lifecycle(&id).unwrap();
        let held = lifecycle.lock().await;
        let before = lifecycle.lock_attempt_count_for_test();
        let mut observers = Vec::new();
        for _ in 0..16 {
            let mut observer = Box::pin(server.unregister_client(&id));
            assert!(futures_util::poll!(&mut observer).is_pending());
            observers.push(observer);
        }
        // This is a synchronization contract, independent of host or interpreter speed.
        lifecycle.wait_for_lock_attempt_after_for_test(before).await;
        assert_eq!(
            lifecycle.lock_attempt_count_for_test() - before,
            1,
            "a socket needs one retained teardown, even when many observers arrive"
        );
        if !cancel_observers {
            drop(held);
            futures_util::future::join_all(observers).await;
        } else {
            drop(observers);
            drop(held);
        }
        lifecycle.wait_for_unregister().await;
        assert_eq!(
            lifecycle.lock_attempt_count_for_test() - before,
            1,
            "observers must not admit additional teardown workers after the gate opens"
        );
        assert!(!server.connection_manager.has_client(&id));
        assert_eq!(server.metrics.active_connections.load(Ordering::Relaxed), 0);
    }
}

/// #1595: maintenance must finish a physical disconnect after an adapter panics.
#[tokio::test(start_paused = true)]
async fn maintenance_recovers_panicked_unregister_without_activity_expiry() {
    for (enable_reconnection, after_registration) in [(true, false), (true, true), (false, true)] {
        let inner = create_test_database().await;
        let mut wrapper = DrainAfterCreateDatabase::new(inner);
        wrapper.trigger_drain_after_create = false;
        let database = Arc::new(wrapper);
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig {
                enable_reconnection,
                ping_timeout: Duration::ZERO,
                room_cleanup_interval: Duration::from_secs(1),
                ..ServerConfig::default()
            },
            Arc::new(InMemoryMessageCoordinator::new()),
            Arc::new(InMemoryDistributedLock::new()),
            database.clone(),
        )
        .await;
        let (host, mut host_rx) =
            register_client(&server, "127.0.0.1:48502".parse().unwrap()).await;
        let (peer, mut peer_rx) =
            register_client(&server, "127.0.0.1:48503".parse().unwrap()).await;
        let protocol = NegotiatedProtocol {
            version: 3,
            transports: vec![
                crate::protocol::Transport::Relay,
                crate::protocol::Transport::WebRtc,
            ],
            topologies: vec![
                crate::protocol::Topology::Relay,
                crate::protocol::Topology::Mesh,
            ],
        };
        for (id, name) in [(host, "host"), (peer, "peer")] {
            server.set_client_protocol(&id, protocol.clone());
            server
                .handle_join_room(
                    &id,
                    "unregister-retry".into(),
                    Some("UNREG1".into()),
                    name.into(),
                    Some(2),
                    Some(false),
                    None,
                    None,
                    None,
                )
                .await;
            server.handle_player_ready(&id).await;
        }
        server.handle_start_game(&host).await;
        let room = server.get_client_room(&host).await.unwrap();
        let token = drain_queued_messages(&mut peer_rx)
            .into_iter()
            .find_map(|message| {
                if let ServerMessage::RoomJoined(payload) = message.as_ref() {
                    payload.reconnection_token.clone()
                } else {
                    None
                }
            });
        let _setup = drain_queued_messages(&mut host_rx);
        if after_registration {
            database.panic_rollback_once.store(true, Ordering::Release);
        } else {
            database
                .panic_room_exists_once
                .store(true, Ordering::Release);
        }
        server.unregister_client(&peer).await;
        assert!(server.connection_manager.has_client(&peer));
        let lifecycle = server.client_lifecycle(&peer).unwrap();
        if enable_reconnection && after_registration {
            database
                .panic_rollback_always
                .store(true, Ordering::Release);
        }
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let maintenance = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .cleanup_task_until(async {
                        let _ = stopped.await;
                    })
                    .await;
            }
        });
        if enable_reconnection && after_registration {
            timeout(Duration::from_secs(3), async {
                while lifecycle.lock_attempt_count_for_test() < 3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("maintenance must retain another failed teardown");
            assert!(server.connection_manager.has_client(&peer));
            server.handle_ping(&host).await;
            assert!(drain_queued_messages(&mut host_rx)
                .iter()
                .any(|m| matches!(m.as_ref(), ServerMessage::Pong)));
            database
                .panic_rollback_always
                .store(false, Ordering::Release);
        }
        let recovered = timeout(Duration::from_secs(3), async {
            while server.connection_manager.has_client(&peer) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let _ = stop.send(());
        maintenance.await.unwrap();
        recovered.expect(
            "a physical disconnect must not depend on another socket event or activity timeout",
        );
        assert!(!server
            .database
            .get_room_players(&room)
            .await
            .unwrap()
            .iter()
            .any(|p| p.id == peer));
        let messages = drain_queued_messages(&mut host_rx);
        assert_eq!(messages.iter().filter(|m| matches!(m.as_ref(), ServerMessage::PlayerLeft { player_id, .. } if *player_id == peer)).count(), 1);
        assert_eq!(server.metrics.active_connections.load(Ordering::Relaxed), 1);
        if !enable_reconnection {
            continue;
        }
        let token = token.expect("join advertises the retry credential");
        let (new_id, mut new_rx) =
            register_client(&server, "127.0.0.1:48504".parse().unwrap()).await;
        server.set_client_protocol(&new_id, protocol);
        server.handle_reconnect(&new_id, &peer, &room, &token).await;
        let messages = drain_queued_messages(&mut new_rx);
        assert!(messages
            .iter()
            .any(|m| matches!(m.as_ref(), ServerMessage::Reconnected(_))));
        assert!(messages.iter().any(|m| matches!(m.as_ref(), ServerMessage::SessionPlan(plan) if plan.transport == crate::protocol::Transport::WebRtc && plan.peers.iter().any(|p| p.player_id == host))));
        let generation = messages
            .iter()
            .find_map(|message| match message.as_ref() {
                ServerMessage::SessionPlan(plan) => Some(plan.generation),
                _ => None,
            })
            .unwrap();
        let _opening = drain_queued_messages(&mut host_rx);
        let offer = serde_json::json!({"sdp": "recovered-offer"});
        server
            .handle_signal_in_generation(&peer, host, generation, offer.clone())
            .await;
        let signal = host_rx.try_recv().unwrap();
        assert!(
            matches!(signal.as_ref(), ServerMessage::Signal { from, generation: received, signal } if *from == peer && *received == generation && *signal == offer)
        );
    }
}

/// #1595 review: retain the confirmed authority removal before terminal unroute.
#[tokio::test(start_paused = true)]
async fn unregister_retry_retains_departure_before_unroute_callback() {
    assert_unregister_unroute_panic_recovery(1, false, false, false).await;
}

/// #1595 review: retain the terminal tail after assignment clear has committed.
#[tokio::test(start_paused = true)]
async fn unregister_retry_retains_departure_after_unroute_callback() {
    assert_unregister_unroute_panic_recovery(2, false, false, false).await;
}

/// A repaired departure must not clear an authority granted during the retry wait.
#[tokio::test(start_paused = true)]
async fn unregister_retry_preserves_a_new_authority_after_unroute_panic() {
    for fault in [1, 2] {
        assert_unregister_unroute_panic_recovery(fault, true, false, false).await;
    }
}

/// A physically departing source cannot admit a second room while retry is pending.
#[tokio::test(start_paused = true)]
async fn unregister_retry_cannot_reuse_the_socket_for_a_new_membership() {
    assert_unregister_unroute_panic_recovery(2, false, true, false).await;
}

#[tokio::test(start_paused = true)]
async fn unregister_retry_queued_leave_resumes_the_retained_departure() {
    assert_unregister_unroute_panic_recovery(1, false, false, true).await;
}

async fn assert_unregister_unroute_panic_recovery(
    fault: u8,
    superseded: bool,
    reuse_socket: bool,
    queued_leave: bool,
) {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture = setup_joined_pair_with_reconnection_config_and_coordinator(
        |config| {
            config.ping_timeout = Duration::ZERO;
            config.room_cleanup_interval = Duration::from_secs(1);
        },
        coordinator.clone(),
    )
    .await;
    let protocol = NegotiatedProtocol {
        version: 3,
        transports: vec![
            crate::protocol::Transport::Relay,
            crate::protocol::Transport::WebRtc,
        ],
        topologies: vec![
            crate::protocol::Topology::Relay,
            crate::protocol::Topology::Host,
        ],
    };
    for player in [fixture.leaver, fixture.survivor] {
        fixture
            .server
            .set_client_protocol(&player, protocol.clone());
        fixture.server.handle_player_ready(&player).await;
    }
    fixture.server.handle_start_game(&fixture.leaver).await;
    assert_eq!(
        fixture
            .server
            .active_session_plan(&fixture.room_id)
            .unwrap()
            .host,
        Some(fixture.leaver)
    );
    let tail = fixture
        .server
        .connection_manager
        .current_relay_stamp_in_room(&fixture.leaver, &fixture.room_id)
        .unwrap();
    let _initial = drain_queued_messages(&mut fixture.survivor_rx);
    let left_before = fixture.server.metrics.players_left.load(Ordering::Relaxed);
    coordinator
        .unroute_panic_once
        .store(fault, Ordering::Release);
    fixture.server.unregister_client(&fixture.leaver).await;
    assert_eq!(coordinator.unroute_panic_once.load(Ordering::Acquire), 0);
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        left_before + u64::from(fault == 2),
        "only a captured tail counts before retry"
    );
    if queued_leave {
        fixture.server.leave_room(&fixture.leaver).await;
    }
    if reuse_socket {
        fixture
            .server
            .handle_join_room(
                &fixture.leaver,
                "late-unregister-join".into(),
                Some("LATE01".into()),
                "late actor".into(),
                Some(2),
                Some(false),
                None,
                None,
                None,
            )
            .await;
        assert_eq!(
            fixture.server.get_client_room(&fixture.leaver).await,
            None,
            "a physically departing socket must not publish another membership"
        );
    }
    if superseded {
        fixture
            .server
            .handle_authority_request(&fixture.survivor, true)
            .await;
    }
    let left_before_retry = fixture.server.metrics.players_left.load(Ordering::Relaxed);
    let capture_pending = fixture
        .server
        .get_client_room(&fixture.leaver)
        .await
        .is_some();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let maintenance = tokio::spawn({
        let server = fixture.server.clone();
        async move {
            server
                .cleanup_task_until(async {
                    let _ = stopped.await;
                })
                .await;
        }
    });
    let recovered = timeout(Duration::from_secs(3), async {
        while fixture
            .server
            .connection_manager
            .has_client(&fixture.leaver)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let _ = stop.send(());
    maintenance.await.unwrap();
    recovered.expect("retained departure must finish on maintenance");
    let messages = drain_queued_messages(&mut fixture.survivor_rx);
    let departures: Vec<_> = messages
        .iter()
        .filter_map(|message| match message.as_ref() {
            ServerMessage::PlayerLeft {
                player_id,
                epoch,
                final_seq,
            } if *player_id == fixture.leaver => Some((*epoch, *final_seq)),
            _ => None,
        })
        .collect();
    assert_eq!(
        departures,
        vec![(Some(tail.epoch), Some(tail.seq))],
        "the original terminal watermark must be published exactly once"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| matches!(
                message.as_ref(),
                ServerMessage::AuthorityChanged {
                    authority_player: None,
                    ..
                }
            ))
            .count(),
        usize::from(!superseded),
        "the confirmed role removal must survive without clearing a later authority"
    );
    assert_eq!(
        fixture
            .server
            .active_session_plan(&fixture.room_id)
            .unwrap()
            .host,
        Some(fixture.survivor)
    );
    assert_eq!(
        fixture.server.metrics.players_left.load(Ordering::Relaxed),
        left_before_retry + u64::from(capture_pending),
        "retry counts the old departure only if its callback had not run"
    );
    let (new_id, mut receiver) =
        register_client(&fixture.server, "127.0.0.1:48505".parse().unwrap()).await;
    fixture.server.set_client_protocol(&new_id, protocol);
    fixture
        .server
        .handle_reconnect(
            &new_id,
            &fixture.leaver,
            &fixture.room_id,
            &fixture.reconnect_token,
        )
        .await;
    let messages = drain_queued_messages(&mut receiver);
    assert!(messages
        .iter()
        .any(|message| matches!(message.as_ref(), ServerMessage::Reconnected(_))));
    assert!(messages.iter().any(|message| matches!(message.as_ref(), ServerMessage::SessionPlan(plan) if plan.transport == crate::protocol::Transport::WebRtc)));
}

/// A later drain must discard the credential armed by an interrupted attempt.
#[tokio::test(start_paused = true)]
async fn unregister_retry_drain_discards_the_prior_reconnect_registration() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let mut fixture =
        setup_joined_pair_with_reconnection_config_and_coordinator(|_| {}, coordinator.clone())
            .await;
    coordinator.unroute_panic_once.store(2, Ordering::Release);
    fixture.server.unregister_client(&fixture.leaver).await;
    assert!(
        fixture
            .server
            .reconnection_manager()
            .unwrap()
            .has_pending_reconnection(&fixture.leaver)
            .await
    );
    fixture.server.begin_shutdown_drain();
    fixture.server.unregister_client(&fixture.leaver).await;
    assert!(!fixture
        .server
        .connection_manager
        .has_client(&fixture.leaver));
    assert!(
        !fixture
            .server
            .reconnection_manager()
            .unwrap()
            .has_pending_reconnection(&fixture.leaver)
            .await,
        "drain must discard the credential retained by the earlier attempt"
    );
    let messages = drain_queued_messages(&mut fixture.survivor_rx);
    assert!(!messages.iter().any(|message| matches!(
        message.as_ref(),
        ServerMessage::PlayerLeft { .. } | ServerMessage::AuthorityChanged { .. }
    )));
}

#[tokio::test(start_paused = true)]
async fn missing_room_locked_unregister_retains_an_interrupted_departure() {
    let coordinator = Arc::new(DrainTriggerCoordinator::new(
        DrainTrigger::PauseAuthorityTransferAnnouncement,
    ));
    let server = create_test_server_with_message_coordinator(
        ServerConfig {
            ping_timeout: Duration::ZERO,
            enable_reconnection: false,
            room_cleanup_interval: Duration::from_secs(1),
            ..ServerConfig::default()
        },
        coordinator.clone(),
    )
    .await;
    let (player, _receiver) = register_client(&server, "127.0.0.1:48506".parse().unwrap()).await;
    server
        .handle_join_room(
            &player,
            "missing-retry".into(),
            Some("MISS01".into()),
            "actor".into(),
            Some(2),
            Some(false),
            None,
            None,
            None,
        )
        .await;
    let room = server.get_client_room(&player).await.unwrap();
    let close = server.connection_manager.close_signal_for(&player).unwrap();
    server.database.delete_room(&room).await.unwrap();
    coordinator.unroute_panic_once.store(2, Ordering::Release);
    server.cleanup_clients_in_missing_rooms().await;
    assert!(server.connection_manager.has_client(&player));
    assert_eq!(server.get_client_room(&player).await, None);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let maintenance = tokio::spawn({
        let server = server.clone();
        async move {
            server
                .cleanup_task_until(async {
                    let _ = stopped.await;
                })
                .await;
        }
    });
    let recovered = timeout(Duration::from_secs(3), async {
        while server.connection_manager.has_client(&player) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let _ = stop.send(());
    maintenance.await.unwrap();
    recovered.expect("roomless interrupted cleanup must stay eligible for retry");
    assert_eq!(server.metrics.active_connections.load(Ordering::Relaxed), 0);
    assert_eq!(close.requested_reason(), Some(CloseReason::RoomInactive));
}

/// A refusal from a departed socket must not charge or answer its restored identity.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn delayed_kick_refusal_cannot_reach_a_restored_authority() {
    let mut fixture = setup_joined_pair_with_reconnection().await;
    let authority = fixture.leaver;
    let operation_id = crate::protocol::RoomOperationId::new_v4();
    let pause = super::moderation_tests::arm_kick_refusal_pause(authority);
    let caller = tokio::spawn({
        let server = Arc::clone(&fixture.server);
        async move {
            server
                .handle_kick_player_operation(&authority, operation_id, authority)
                .await
        }
    });
    timeout(Duration::from_secs(1), pause.reached.notified())
        .await
        .unwrap();
    let mut replacement_rx = restore_joined_pair_authority(&mut fixture).await;
    drain_queued_messages(&mut replacement_rx);
    drain_queued_messages(&mut fixture.survivor_rx);
    pause.release.notify_one();
    timeout(Duration::from_secs(1), caller)
        .await
        .unwrap()
        .unwrap();
    let replacement_messages = drain_queued_messages(&mut replacement_rx);
    assert!(
        replacement_messages.is_empty(),
        "old refusal reached restored socket: {replacement_messages:?}"
    );
    let room = fixture
        .database
        .get_room_by_id(&fixture.room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(room.authority_player, Some(authority));
    assert!(room.players.contains_key(&fixture.survivor));
    fixture
        .server
        .handle_kick_player_operation(&authority, operation_id, authority)
        .await;
    let response = timeout(Duration::from_secs(1), replacement_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(response.as_ref(), ServerMessage::RoomOperationResult { operation_id: actual, result } if *actual == operation_id && matches!(result.as_ref(), crate::protocol::RoomOperationResult::OperationFailed { error_code: Some(ErrorCode::InvalidInput), .. }))
    );
}

/// #636/#826: existing storage adapters retain the missing-room filter contract.
#[tokio::test]
async fn missing_room_batch_default_preserves_order_duplicates_and_errors() {
    let inner = Arc::new(InMemoryDatabase::new());
    let live = inner
        .create_room(
            "batch-default".into(),
            Some("BATCH1".into()),
            2,
            false,
            PlayerId::new_v4(),
            "relay".into(),
            "test".into(),
            None,
        )
        .await
        .unwrap();
    let mut adapter = DrainAfterCreateDatabase::new(inner.clone());
    let first = RoomId::new_v4();
    let last = RoomId::new_v4();
    let mut candidates = vec![first, live.id, last, first];
    let pointer = candidates.as_ptr();
    adapter
        .retain_missing_room_ids(&mut candidates)
        .await
        .unwrap();
    assert_eq!(candidates, vec![first, last, first]);
    assert_eq!(candidates.as_ptr(), pointer);
    adapter.fail_room_exists_for = Some(last);
    let after_failure = RoomId::new_v4();
    candidates = vec![first, last, live.id, after_failure];
    adapter
        .retain_missing_room_ids(&mut candidates)
        .await
        .unwrap();
    assert_eq!(
        candidates,
        vec![first, after_failure],
        "a failed ID cannot block unrelated confirmed cleanup"
    );
    inner.fail_get_room_by_id_for_test(true);
    adapter
        .retain_missing_room_ids(&mut candidates)
        .await
        .unwrap();
    assert!(
        candidates.is_empty(),
        "unknown room state cannot authorize cache removal"
    );
    inner.reset_get_room_by_id_calls_for_test();
    adapter
        .retain_missing_room_ids(&mut Vec::new())
        .await
        .unwrap();
    assert_eq!(inner.get_room_by_id_calls_for_test(), 0);
}

/// The three ways that a client gets a room snapshot.
#[derive(Clone, Copy, Debug)]
enum Arrival {
    Join,
    Spectate,
    Reconnect,
}

impl Arrival {
    /// Each arrival with the protocol versions that support it. A v2 client
    /// gets no reconnection token.
    const CASES: [(u16, Self); 5] = [
        (2, Self::Join),
        (2, Self::Spectate),
        (3, Self::Join),
        (3, Self::Spectate),
        (3, Self::Reconnect),
    ];
}

/// Clients of one room that only negotiate a protocol version.
struct ArrivalRoom {
    server: Arc<EnhancedGameServer>,
}

impl ArrivalRoom {
    async fn connect(&self, version: u16) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
        let client = register_client(&self.server, "127.0.0.1:48190".parse().unwrap()).await;
        let protocol = NegotiatedProtocol {
            version,
            ..NegotiatedProtocol::default()
        };
        self.server.set_client_protocol(&client.0, protocol);
        client
    }

    async fn join(&self, player: &PlayerId, name: &str) {
        self.server
            .handle_join_room(
                player,
                "arrivals".into(),
                Some("ARRIVE".into()),
                name.into(),
                Some(8),
                Some(false),
                None,
                None,
                None,
            )
            .await;
    }

    /// Seat a new v3 client and return its join baseline.
    async fn seat(
        &self,
        name: &str,
    ) -> (
        crate::protocol::RoomJoinedPayload,
        mpsc::Receiver<Arc<ServerMessage>>,
    ) {
        let (player, mut receiver) = self.connect(3).await;
        self.join(&player, name).await;
        let baseline = receiver.recv().await.unwrap();
        let ServerMessage::RoomJoined(baseline) = baseline.as_ref() else {
            panic!("{name}: expected RoomJoined, got {baseline:?}");
        };
        (baseline.as_ref().clone(), receiver)
    }

    /// Restore a disconnected seat on a new v3 socket. Return the token for
    /// the next reconnect.
    async fn restore(
        &self,
        seat: &crate::protocol::RoomJoinedPayload,
    ) -> (String, mpsc::Receiver<Arc<ServerMessage>>) {
        let (socket, mut receiver) = self.connect(3).await;
        let token = seat.reconnection_token.as_deref().unwrap();
        assert!(
            self.server
                .handle_reconnect(&socket, &seat.player_id, &seat.room_id, token)
                .await
        );
        let baseline = receiver.recv().await.unwrap();
        let ServerMessage::Reconnected(baseline) = baseline.as_ref() else {
            panic!("expected Reconnected, got {baseline:?}");
        };
        (baseline.reconnection_token.clone().unwrap(), receiver)
    }

    async fn connect_with_codecs(
        &self,
        version: u16,
        codec_capable: bool,
    ) -> (PlayerId, mpsc::Receiver<Arc<ServerMessage>>) {
        let (player, receiver) = self.connect(version).await;
        if codec_capable {
            self.server.set_client_game_data_format(
                &player,
                crate::protocol::GameDataEncoding::MessagePack,
            );
            self.server.set_client_compact_game_data(&player, true);
            self.server.set_client_game_data_codecs(
                &player,
                crate::protocol::compact::GameDataCodecSet::all(),
            );
        }
        (player, receiver)
    }

    /// Bring one more client into the room and return its baseline plus the
    /// arriving socket identity. `returning` is the disconnected seat and the
    /// token that [`Arrival::Reconnect`] restores.
    async fn arrive_baseline(
        &self,
        version: u16,
        arrival: Arrival,
        returning: (&crate::protocol::RoomJoinedPayload, &str),
        codec_capable: bool,
    ) -> (
        Arc<ServerMessage>,
        mpsc::Receiver<Arc<ServerMessage>>,
        PlayerId,
    ) {
        let (arriving, mut receiver) = self.connect_with_codecs(version, codec_capable).await;
        match arrival {
            Arrival::Join => self.join(&arriving, "Arriving").await,
            Arrival::Spectate => {
                self.server
                    .handle_join_as_spectator(
                        &arriving,
                        "arrivals".into(),
                        "ARRIVE".into(),
                        "Arriving".into(),
                        None,
                    )
                    .await;
            }
            Arrival::Reconnect => {
                let (seat, token) = returning;
                assert!(
                    self.server
                        .handle_reconnect(&arriving, &seat.player_id, &seat.room_id, token)
                        .await
                );
            }
        }
        let baseline = receiver.recv().await.unwrap();
        (baseline, receiver, arriving)
    }

    /// Bring one more client into the room and return the players that its
    /// snapshot lists.
    async fn arrive(
        &self,
        version: u16,
        arrival: Arrival,
        returning: (&crate::protocol::RoomJoinedPayload, &str),
    ) -> (Vec<PlayerInfo>, mpsc::Receiver<Arc<ServerMessage>>) {
        let (baseline, receiver, _) = self
            .arrive_baseline(version, arrival, returning, false)
            .await;
        let players = match baseline.as_ref() {
            ServerMessage::RoomJoined(payload) => payload.current_players.clone(),
            ServerMessage::SpectatorJoined(payload) => payload.current_players.clone(),
            ServerMessage::Reconnected(payload) => payload.current_players.clone(),
            other => panic!("v{version} {arrival:?}: expected a baseline, got {other:?}"),
        };
        (players, receiver)
    }
}

fn baseline_roster(message: &ServerMessage) -> &[PlayerInfo] {
    match message {
        ServerMessage::RoomJoined(payload) => &payload.current_players,
        ServerMessage::SpectatorJoined(payload) => &payload.current_players,
        ServerMessage::Reconnected(payload) => &payload.current_players,
        other => panic!("expected a room baseline, got {other:?}"),
    }
}

fn baseline_spectators(message: &ServerMessage) -> &[SpectatorInfo] {
    match message {
        ServerMessage::RoomJoined(payload) => &payload.current_spectators,
        ServerMessage::SpectatorJoined(payload) => &payload.current_spectators,
        ServerMessage::Reconnected(payload) => &payload.current_spectators,
        other => panic!("expected a room baseline, got {other:?}"),
    }
}

#[test]
fn shared_room_snapshot_projection_filters_orders_and_clears_connection_fields() {
    use crate::protocol::compact::GameDataCodecSet;
    use crate::protocol::GameDataEncoding;

    let player = |id: u128| PlayerInfo {
        id: PlayerId::from_u128(id),
        name: format!("Player{id}"),
        is_authority: false,
        is_ready: false,
        connected_at: None,
        connection_info: None,
        epoch: Some(7),
        seq: Some(9),
        sender_index: Some(11),
        region_id: "test".into(),
        game_data_codecs: Some(GameDataCodecSet::all()),
        game_data_format: Some(GameDataEncoding::MessagePack),
    };
    let spectator = |id: u128| SpectatorInfo {
        id: PlayerId::from_u128(id),
        name: format!("Viewer{id}"),
        connected_at: None,
        sender_index: Some(13),
        game_data_codecs: Some(GameDataCodecSet::all()),
        game_data_format: Some(GameDataEncoding::MessagePack),
    };
    let snapshot = super::room_snapshot::project_room_roster(
        vec![player(4), player(1), player(3), player(2)],
        vec![spectator(20), spectator(10)],
        vec![PlayerId::from_u128(3), PlayerId::from_u128(1)],
        &[
            PlayerId::from_u128(1),
            PlayerId::from_u128(3),
            PlayerId::from_u128(4),
        ],
    );
    let listed_players: Vec<_> = snapshot
        .current_players
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(
        listed_players,
        [
            PlayerId::from_u128(1),
            PlayerId::from_u128(3),
            PlayerId::from_u128(4)
        ],
        "seated membership filters the roster and sorts it by id"
    );
    assert_eq!(
        snapshot.ready_players,
        [PlayerId::from_u128(1), PlayerId::from_u128(3)],
        "the ready list is sorted"
    );
    let listed_spectators: Vec<_> = snapshot
        .current_spectators
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(
        listed_spectators,
        [PlayerId::from_u128(10), PlayerId::from_u128(20)],
        "spectators are sorted by id"
    );
    for entry in &snapshot.current_players {
        assert_eq!(
            entry.is_ready,
            snapshot.ready_players.contains(&entry.id),
            "readiness is projected onto the player"
        );
        assert_eq!(entry.epoch, None);
        assert_eq!(entry.seq, None);
        assert_eq!(entry.sender_index, None);
        assert_eq!(entry.game_data_codecs, None);
        assert_eq!(entry.game_data_format, None);
    }
    for entry in &snapshot.current_spectators {
        assert_eq!(entry.sender_index, Some(13));
        assert_eq!(entry.game_data_codecs, Some(GameDataCodecSet::all()));
        assert_eq!(entry.game_data_format, Some(GameDataEncoding::MessagePack));
    }
}

/// A dead recipient loses its delivery route before its own teardown sends
/// `PlayerLeft`. Until then it holds its seat, so each new baseline must list
/// it: a client cannot apply a `PlayerLeft` for a player it never saw. All
/// three baseline paths must project the same roster, order, readiness, and
/// codec fields from the shared snapshot builder.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_new_baseline_lists_a_seated_player_whose_route_was_pruned() {
    use crate::protocol::compact::GameDataCodecSet;
    use crate::protocol::GameDataEncoding;

    for (version, arrival) in Arrival::CASES {
        let case = format!("v{version} {arrival:?}");
        let room = ArrivalRoom {
            server: create_test_server().await,
        };
        let server = &room.server;
        let (host, mut host_rx) = room.seat("Host").await;
        let fixed_spectator_ids = [PlayerId::from_u128(0x20), PlayerId::from_u128(0x10)];
        for (id, name) in [
            (fixed_spectator_ids[0], "WatcherB"),
            (fixed_spectator_ids[1], "WatcherA"),
        ] {
            assert!(
                server
                    .database()
                    .add_spectator_to_room(
                        &host.room_id,
                        SpectatorInfo {
                            id,
                            name: name.to_string(),
                            connected_at: None,
                            sender_index: None,
                            game_data_codecs: None,
                            game_data_format: None,
                        },
                    )
                    .await
                    .unwrap(),
                "{case}: fixed spectator must be admitted"
            );
        }
        let (closing, closing_rx) = room.seat("Closing").await;
        let closing = closing.player_id;
        let (returning, _returning_rx) = room.seat("Returning").await;
        for player in [host.player_id, closing] {
            server.set_client_game_data_format(&player, GameDataEncoding::MessagePack);
            server.set_client_compact_game_data(&player, true);
            server.set_client_game_data_codecs(&player, GameDataCodecSet::all());
        }
        server.handle_player_ready(&host.player_id).await;
        server.handle_player_ready(&closing).await;
        server.unregister_client(&returning.player_id).await;

        // One member's socket dies. The room transaction of a peer's reconnect
        // prunes its route before its own teardown starts.
        drop(closing_rx);
        let (token, _restored_rx) = room.restore(&returning).await;
        server.unregister_client(&returning.player_id).await;
        let routed = server
            .message_coordinator
            .routed_player_ids(&returning.room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            routed,
            [host.player_id],
            "{case}: the dead route must be pruned"
        );
        drain_queued_messages(&mut host_rx);

        let (baseline, mut arriving_rx, arriving_id) = room
            .arrive_baseline(version, arrival, (&returning, &token), version == 3)
            .await;
        let players = baseline_roster(&baseline);

        let mut expected_players = vec![host.player_id, closing];
        match arrival {
            Arrival::Join => expected_players.push(arriving_id),
            Arrival::Spectate => {}
            Arrival::Reconnect => expected_players.push(returning.player_id),
        }
        expected_players.sort_unstable();
        let listed_ids: Vec<_> = players.iter().map(|player| player.id).collect();
        assert_eq!(
            listed_ids, expected_players,
            "{case}: exact roster membership and order"
        );

        let mut expected_ready = vec![host.player_id, closing];
        expected_ready.sort_unstable();
        match (arrival, baseline.as_ref()) {
            (Arrival::Join, ServerMessage::RoomJoined(payload)) => {
                assert_eq!(payload.player_id, arriving_id, "{case}");
                assert_eq!(
                    payload.ready_players, expected_ready,
                    "{case}: sorted ready list"
                );
            }
            (Arrival::Spectate, ServerMessage::SpectatorJoined(payload)) => {
                assert_eq!(payload.spectator_id, arriving_id, "{case}");
            }
            (Arrival::Reconnect, ServerMessage::Reconnected(payload)) => {
                assert_eq!(payload.player_id, returning.player_id, "{case}");
                assert_eq!(
                    payload.ready_players, expected_ready,
                    "{case}: sorted ready list"
                );
            }
            other => panic!("{case}: expected the arrival baseline, got {other:?}"),
        }

        let mut expected_spectators = fixed_spectator_ids.to_vec();
        if matches!(arrival, Arrival::Spectate) {
            expected_spectators.push(arriving_id);
        }
        expected_spectators.sort_unstable();
        let listed_spectators: Vec<_> = baseline_spectators(&baseline)
            .iter()
            .map(|spectator| spectator.id)
            .collect();
        assert_eq!(
            listed_spectators, expected_spectators,
            "{case}: exact spectator roster and order"
        );

        let has_codec_profile = version == 3;
        for player in players {
            assert_eq!(
                player.is_ready,
                expected_ready.contains(&player.id),
                "{case}: readiness for {}",
                player.id
            );
            assert_eq!(player.epoch.is_some(), version == 3, "{case}");
            assert_eq!(player.seq.is_some(), version == 3, "{case}");
            assert_eq!(player.sender_index.is_some(), version == 3, "{case}");
            assert_eq!(
                player.game_data_codecs,
                has_codec_profile.then(GameDataCodecSet::all),
                "{case}: codec ids for {}",
                player.id
            );
            assert_eq!(
                player.game_data_format,
                has_codec_profile.then_some(GameDataEncoding::MessagePack),
                "{case}: codec format for {}",
                player.id
            );
        }
        for spectator in baseline_spectators(&baseline) {
            let live_arriving = matches!(arrival, Arrival::Spectate) && spectator.id == arriving_id;
            let has_spectator_profile = version == 3 && live_arriving;
            assert_eq!(
                spectator.game_data_codecs,
                has_spectator_profile.then(GameDataCodecSet::all),
                "{case}: spectator codec ids for {}",
                spectator.id
            );
            assert_eq!(
                spectator.game_data_format,
                has_spectator_profile.then_some(GameDataEncoding::MessagePack),
                "{case}: spectator codec format for {}",
                spectator.id
            );
            assert_eq!(
                spectator.sender_index.is_some(),
                has_spectator_profile,
                "{case}: spectator index for {}",
                spectator.id
            );
        }

        let listed = players
            .iter()
            .find(|player| player.id == closing)
            .unwrap_or_else(|| panic!("{case}: the baseline omits a seated player: {players:?}"));
        assert_eq!(listed.epoch.is_some(), version == 3, "{case}");
        let closing_epoch = listed.epoch;
        assert!(
            drain_queued_messages(&mut host_rx).iter().any(|message| {
                matches!(
                    (arrival, message.as_ref()),
                    (Arrival::Join, ServerMessage::PlayerJoined { .. })
                        | (Arrival::Spectate, ServerMessage::NewSpectatorJoined { .. })
                        | (Arrival::Reconnect, ServerMessage::PlayerReconnected { .. })
                )
            }),
            "{case}: the live member must see the arrival"
        );

        server.unregister_client(&closing).await;
        let departures: Vec<_> = drain_queued_messages(&mut arriving_rx)
            .iter()
            .filter_map(|message| match message.as_ref() {
                ServerMessage::PlayerLeft {
                    player_id, epoch, ..
                } => Some((*player_id, *epoch)),
                _ => None,
            })
            .collect();
        let [(departed, epoch)] = departures.as_slice() else {
            panic!("{case}: expected one PlayerLeft, got {departures:?}");
        };
        assert_eq!(*departed, closing, "{case}");
        if version == 3 {
            assert_eq!(
                *epoch, closing_epoch,
                "{case}: the baseline names the epoch"
            );
        }
    }
}

fn refused_membership_message(
    correlated: bool,
    leave: bool,
    operation_id: crate::protocol::RoomOperationId,
) -> crate::protocol::ClientMessage {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    match (correlated, leave) {
        (false, false) => ClientMessage::JoinRoom {
            game_name: String::new(),
            room_code: Some("CLOSE1".into()),
            player_name: "Source".into(),
            max_players: Some(4),
            supports_authority: Some(true),
            relay_transport: None,
            password: None,
            join_only: None,
        },
        (true, false) => ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::JoinRoom {
                game_name: String::new(),
                room_code: Some("CLOSE1".into()),
                player_name: "Source".into(),
                max_players: Some(4),
                supports_authority: Some(true),
                relay_transport: None,
                password: None,
                join_only: None,
            }),
        },
        (false, true) => ClientMessage::LeaveRoom,
        (true, true) => ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::LeaveRoom),
        },
    }
}

fn enable_membership_refusal_protocol(
    server: &EnhancedGameServer,
    source: &PlayerId,
    correlated: bool,
    leave: bool,
) {
    if correlated || leave {
        server.set_client_protocol(
            source,
            NegotiatedProtocol {
                version: 3,
                transports: vec![crate::protocol::Transport::Relay],
                topologies: vec![crate::protocol::Topology::Relay],
            },
        );
        server.set_client_room_operation_ids(source, true);
    }
}

/// #826: a refused room join or leave must release its source when close wins
/// the reply wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_membership_reply_wait() {
    use crate::protocol::RoomOperationId;

    for (correlated, leave) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("correlated={correlated} leave={leave}");
        let server = create_test_server().await;
        let (source, mut replies) =
            register_client(&server, "127.0.0.1:48901".parse().unwrap()).await;
        enable_membership_refusal_protocol(&server, &source, correlated, leave);
        let lifecycle = server.client_lifecycle(&source).unwrap();
        drop(lifecycle.lock().await);
        let capacity = replies.max_capacity();
        for _ in 0..capacity {
            server
                .message_coordinator
                .send_to_player(&source, Arc::new(ServerMessage::Pong))
                .await
                .expect("fill reply queue");
        }
        let backpressure = &server.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let dropped = &server.metrics.websocket_messages_dropped;
        let dropped_before = dropped.load(Ordering::Acquire);
        let message = refused_membership_message(correlated, leave, RoomOperationId::new_v4());
        let mut dispatch = Box::pin(server.handle_client_message(&source, message));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refusal must reach the full reply queue"));
        assert!(server
            .connection_manager
            .request_close_for(&source, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases dispatch while the queue is full"));
        let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases lifecycle while the queue is full"));
        let queued = drain_queued_messages(&mut replies);
        timeout(Duration::from_secs(1), async {
            while dropped.load(Ordering::Acquire) == dropped_before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refused delivery finishes after close"));
        let late = drain_queued_messages(&mut replies);
        assert_eq!(
            queued.len(),
            capacity,
            "{case}: source keeps only its earlier queued frames"
        );
        assert!(
            queued
                .iter()
                .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
            "{case}: a closed source must receive no stale refusal"
        );
        assert!(
            late.is_empty(),
            "{case}: no refusal arrives after capacity frees: {late:?}"
        );
    }
}

/// #826: a refused room join or leave waiting for routing must release its
/// source on close.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_membership_route_wait() {
    use crate::protocol::RoomOperationId;

    for (correlated, leave) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("correlated={correlated} leave={leave}");
        let coordinator = Arc::new(InMemoryMessageCoordinator::new());
        let server = create_test_server_with_message_coordinator_and_lock(
            ServerConfig::default(),
            coordinator.clone(),
            Arc::new(InMemoryDistributedLock::new()),
            Arc::new(InMemoryDatabase::new()),
        )
        .await;
        let (source, mut replies) =
            register_client(&server, "127.0.0.1:48902".parse().unwrap()).await;
        enable_membership_refusal_protocol(&server, &source, correlated, leave);
        let lifecycle = server.client_lifecycle(&source).unwrap();
        drop(lifecycle.lock().await);
        let routes = coordinator.local_clients.write().await;
        let message = refused_membership_message(correlated, leave, RoomOperationId::new_v4());
        let mut dispatch = Box::pin(server.handle_client_message(&source, message));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(
            Duration::from_millis(50),
            coordinator.socket_reply_route_wait.notified(),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: refusal must reach route lookup"));
        assert!(server
            .connection_manager
            .request_close_for(&source, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases dispatch while routing is held"));
        let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases lifecycle while routing is held"));
        timeout(
            Duration::from_millis(10),
            coordinator.socket_reply_route_wait.notified(),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: canceled route reply finishes after close"));
        drop(routes);
        let queued = drain_queued_messages(&mut replies);
        assert!(
            queued.is_empty(),
            "{case}: a closed source must receive no stale refusal: {queued:?}"
        );
    }
}

fn refused_spectator_join_message(
    correlated: bool,
    operation_id: crate::protocol::RoomOperationId,
) -> crate::protocol::ClientMessage {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    let game_name = "spectator-close-missing".to_string();
    let room_code = "CLOSE2".to_string();
    let spectator_name = "Source".to_string();
    if correlated {
        ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::JoinAsSpectator {
                game_name,
                room_code,
                spectator_name,
                password: None,
            }),
        }
    } else {
        ClientMessage::JoinAsSpectator {
            game_name,
            room_code,
            spectator_name,
            password: None,
        }
    }
}

fn refused_spectator_leave_message(
    correlated: bool,
    operation_id: crate::protocol::RoomOperationId,
) -> crate::protocol::ClientMessage {
    use crate::protocol::{ClientMessage, RoomOperationRequest};

    if correlated {
        ClientMessage::RoomOperation {
            operation_id,
            operation: Box::new(RoomOperationRequest::LeaveSpectator),
        }
    } else {
        ClientMessage::LeaveSpectator
    }
}

fn enable_spectator_refusal_protocol(
    server: &EnhancedGameServer,
    source: &PlayerId,
    correlated: bool,
) {
    if correlated {
        server.set_client_protocol(
            source,
            NegotiatedProtocol {
                version: 3,
                transports: vec![crate::protocol::Transport::Relay],
                topologies: vec![crate::protocol::Topology::Relay],
            },
        );
        server.set_client_room_operation_ids(source, true);
    }
}

/// #826: a refused spectator join must release its source when close wins the
/// reply wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_spectator_join_reply_wait() {
    use crate::protocol::RoomOperationId;

    for (correlated, draining) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("correlated={correlated} draining={draining}");
        let server = create_test_server().await;
        let (source, mut replies) =
            register_client(&server, "127.0.0.1:48903".parse().unwrap()).await;
        enable_spectator_refusal_protocol(&server, &source, correlated);
        let lifecycle = server.client_lifecycle(&source).unwrap();
        drop(lifecycle.lock().await);
        let capacity = replies.max_capacity();
        for _ in 0..capacity {
            server
                .message_coordinator
                .send_to_player(&source, Arc::new(ServerMessage::Pong))
                .await
                .expect("fill reply queue");
        }
        let backpressure = &server.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let dropped = &server.metrics.websocket_messages_dropped;
        let dropped_before = dropped.load(Ordering::Acquire);
        if draining {
            server.begin_shutdown_drain();
        }
        let message = refused_spectator_join_message(correlated, RoomOperationId::new_v4());
        let dispatch_server = Arc::clone(&server);
        let dispatch = tokio::spawn(async move {
            dispatch_server
                .handle_client_message(&source, message)
                .await;
        });
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == before {
                if dispatch.is_finished() {
                    panic!("{case}: join returned before reaching the full reply queue");
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refusal must reach the full reply queue"));
        assert!(server
            .connection_manager
            .request_close_for(&source, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), dispatch)
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases dispatch while the queue is full"))
            .expect("join dispatch task must not panic");
        let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases lifecycle while the queue is full"));
        let queued = drain_queued_messages(&mut replies);
        timeout(Duration::from_secs(1), async {
            while dropped.load(Ordering::Acquire) == dropped_before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refused delivery finishes after close"));
        let late = drain_queued_messages(&mut replies);
        assert_eq!(
            queued.len(),
            capacity,
            "{case}: source keeps only its earlier queued frames"
        );
        assert!(
            queued
                .iter()
                .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
            "{case}: a closed source must receive no stale refusal"
        );
        assert!(
            late.is_empty(),
            "{case}: no refusal arrives after capacity frees: {late:?}"
        );
    }
}

/// #826: a refused spectator leave must release its source when close wins the
/// reply wait.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn closing_socket_releases_a_refused_spectator_leave_reply_wait() {
    use crate::protocol::RoomOperationId;

    for correlated in [false, true] {
        let case = format!("correlated={correlated}");
        let server = create_test_server().await;
        let (source, mut replies) =
            register_client(&server, "127.0.0.1:48904".parse().unwrap()).await;
        enable_spectator_refusal_protocol(&server, &source, correlated);
        let lifecycle = server.client_lifecycle(&source).unwrap();
        drop(lifecycle.lock().await);
        let capacity = replies.max_capacity();
        for _ in 0..capacity {
            server
                .message_coordinator
                .send_to_player(&source, Arc::new(ServerMessage::Pong))
                .await
                .expect("fill reply queue");
        }
        let backpressure = &server.metrics.websocket_backpressure_events;
        let before = backpressure.load(Ordering::Acquire);
        let dropped = &server.metrics.websocket_messages_dropped;
        let dropped_before = dropped.load(Ordering::Acquire);
        let message = refused_spectator_leave_message(correlated, RoomOperationId::new_v4());
        let mut dispatch = Box::pin(server.handle_client_message(&source, message));
        assert!(futures_util::poll!(&mut dispatch).is_pending());
        timeout(Duration::from_secs(1), async {
            while backpressure.load(Ordering::Acquire) == before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refusal must reach the full reply queue"));
        assert!(server
            .connection_manager
            .request_close_for(&source, CloseReason::ActivityTimeout));
        timeout(Duration::from_millis(10), &mut dispatch)
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases dispatch while the queue is full"));
        let _guard = timeout(Duration::from_millis(10), lifecycle.lock())
            .await
            .unwrap_or_else(|_| panic!("{case}: close releases lifecycle while the queue is full"));
        let queued = drain_queued_messages(&mut replies);
        timeout(Duration::from_secs(1), async {
            while dropped.load(Ordering::Acquire) == dropped_before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: refused delivery finishes after close"));
        let late = drain_queued_messages(&mut replies);
        assert_eq!(
            queued.len(),
            capacity,
            "{case}: source keeps only its earlier queued frames"
        );
        assert!(
            queued
                .iter()
                .all(|message| matches!(message.as_ref(), ServerMessage::Pong)),
            "{case}: a closed source must receive no stale refusal"
        );
        assert!(
            late.is_empty(),
            "{case}: no refusal arrives after capacity frees: {late:?}"
        );
    }
}

/// #2167: a join whose publication fails keeps its opening event as the
/// reconnect record. That event names the codecs of the dead connection. The
/// next reconnect stores the record, and no client without
/// `game_data_codecs` may read those fields in a later snapshot.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn a_failed_join_publication_leaves_no_codec_fields_in_later_snapshots() {
    for (version, arrival) in Arrival::CASES {
        let case = format!("v{version} {arrival:?}");
        let room = ArrivalRoom {
            server: create_test_server().await,
        };
        let server = &room.server;
        let (_host, _host_rx) = room.seat("Host").await;
        let (returning, _returning_rx) = room.seat("Returning").await;
        server.unregister_client(&returning.player_id).await;

        server.panic_owned_room_operation_for_test(OwnedRoomOperationPanicPoint::JoinAfterTerminal);
        let (failed, _failed_rx) = room.seat("Failed").await;
        timeout(Duration::from_secs(1), async {
            while server.connection_manager.has_client(&failed.player_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: the failed publication must close the socket"));
        let (_, _restored_rx) = room.restore(&failed).await;

        let token = returning.reconnection_token.as_deref().unwrap();
        let (players, _arriving_rx) = room.arrive(version, arrival, (&returning, token)).await;
        let listed = players
            .iter()
            .find(|player| player.id == failed.player_id)
            .unwrap_or_else(|| panic!("{case}: the baseline omits the restored player"));
        assert_eq!(
            (&listed.game_data_codecs, &listed.game_data_format),
            (&None, &None),
            "{case}: the recipient did not negotiate codecs"
        );
    }
}
