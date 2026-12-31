use super::*;

fn create_test_config() -> RateLimitConfig {
    RateLimitConfig {
        max_room_creations: 2,
        time_window: Duration::from_millis(100),
        max_join_attempts: 3,
        max_signals: 2,
        max_signal_errors: 2,
        max_inbound_error_replies: 5,
        max_relay_bytes: 1000,
        max_room_relay_bytes: 1000,
    }
}

#[tokio::test(start_paused = true)]
async fn test_room_creation_rate_limit() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    // First two creations should succeed
    assert!(limiter.check_room_creation(&player_id).await.is_ok());
    assert!(limiter.check_room_creation(&player_id).await.is_ok());

    // Third should fail
    assert!(limiter.check_room_creation(&player_id).await.is_err());

    // Wait for window to reset
    tokio::time::advance(Duration::from_millis(150)).await;

    // Should work again
    assert!(limiter.check_room_creation(&player_id).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_join_attempt_rate_limit() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    // First three attempts should succeed
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());

    // Fourth should fail
    assert!(limiter.check_join_attempt(&player_id).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn test_signal_rate_limit() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    // First two signals should succeed (max_signals = 2).
    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_ok());

    // Third should fail.
    assert!(limiter.check_signal(&player_id).await.is_err());

    // Wait for window to reset, then it should work again.
    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(limiter.check_signal(&player_id).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_signal_available_preflight_does_not_consume_signal_budget() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
    let player_id = Uuid::new_v4();

    assert!(limiter.check_signal_available(&player_id).await.is_ok());
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("preflight creates stats entry")
            .signals,
        0,
        "preflight must not consume a valid-signal slot"
    );

    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal_available(&player_id).await.is_err());
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats remain available")
            .signals,
        2,
        "over-budget preflight must still leave consumed count unchanged"
    );
    // The preflight consumes no slot, but a failed preflight IS a drop:
    // the caller returns immediately and its consuming check is never
    // reached, so this gate owns the attribution. Whichever gate fires,
    // each dropped event counts exactly once.
    assert_eq!(
        metrics.snapshot().await.rate_limiting.signal_rejections,
        1,
        "a preflight-dropped fan-out is attributed exactly once"
    );
    assert!(limiter.check_signal(&player_id).await.is_err());
    assert_eq!(
        metrics.snapshot().await.rate_limiting.signal_rejections,
        2,
        "a consuming-check-dropped event adds its own single attribution"
    );
}

#[tokio::test(start_paused = true)]
async fn test_signal_limit_independent_per_player() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player1 = Uuid::new_v4();
    let player2 = Uuid::new_v4();

    // Exhaust player1's signal budget.
    assert!(limiter.check_signal(&player1).await.is_ok());
    assert!(limiter.check_signal(&player1).await.is_ok());
    assert!(limiter.check_signal(&player1).await.is_err());

    // player2 is unaffected.
    assert!(limiter.check_signal(&player2).await.is_ok());
    assert!(limiter.check_signal(&player2).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_signal_limit_independent_of_join_budget() {
    // Signals do not consume the join/creation budget and vice versa.
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_err());

    // Join budget is untouched.
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_signal_error_limit_is_separate_from_valid_signal_budget() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    assert!(limiter.check_signal_error(&player_id).await.is_ok());
    assert!(limiter.check_signal_error(&player_id).await.is_ok());
    assert!(limiter.check_signal_error(&player_id).await.is_err());

    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn relay_byte_budget_rejects_only_over_budget_frames() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
    let player_id = Uuid::new_v4();

    // Fill the 1000-byte window to exactly the cap.
    assert!(limiter
        .check_relay_bytes(&player_id, 600, None)
        .await
        .is_ok());
    assert!(limiter
        .check_relay_bytes(&player_id, 400, None)
        .await
        .is_ok());

    // One more byte is rejected without consuming anything.
    assert!(matches!(
        limiter.check_relay_bytes(&player_id, 1, None).await,
        Err(RateLimitError::RelayLimitExceeded { .. })
    ));
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats entry exists")
            .relay_bytes,
        1000,
        "a rejected charge must be all-or-nothing"
    );

    // The window reset restores the full budget.
    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(limiter
        .check_relay_bytes(&player_id, 1000, None)
        .await
        .is_ok());
    assert_eq!(
        metrics
            .snapshot()
            .await
            .rate_limiting
            .relay_bandwidth_rejections,
        1,
        "only the over-budget frame is attributed"
    );
}

#[tokio::test(start_paused = true)]
async fn relay_byte_budget_is_independent_per_player_and_of_other_budgets() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let sender = Uuid::new_v4();
    let other = Uuid::new_v4();

    assert!(limiter.check_relay_bytes(&sender, 1000, None).await.is_ok());
    assert!(limiter.check_relay_bytes(&sender, 1, None).await.is_err());

    // Another sender's budget is untouched, and neither counting budget
    // moved for either player.
    assert!(limiter.check_relay_bytes(&other, 1, None).await.is_ok());
    assert!(limiter.check_signal(&sender).await.is_ok());
    let stats = limiter
        .get_player_stats(&other)
        .await
        .expect("stats entry exists");
    assert_eq!((stats.signals, stats.relay_bytes), (0, 1));
}

#[tokio::test(start_paused = true)]
async fn relay_byte_budget_zero_is_an_explicit_total_rejection_policy() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_relay_bytes: 0,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();

    assert!(matches!(
        limiter.check_relay_bytes(&player_id, 1, None).await,
        Err(RateLimitError::RelayLimitExceeded { .. })
    ));
    assert!(!RateLimitError::RelayLimitExceeded {
        retry_after: Duration::from_secs(1)
    }
    .to_string()
    .is_empty());
}

/// A per-app override (#530) replaces the server-wide budget value for
/// that app's senders: a tighter override rejects under the global cap,
/// a looser one admits past it, and senders without an override keep the
/// global budget.
#[tokio::test(start_paused = true)]
async fn per_app_relay_budget_override_replaces_the_global_budget_value() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let tiered = Uuid::new_v4();
    let premium = Uuid::new_v4();
    let default = Uuid::new_v4();
    let trial_policy = AppRelayPolicy {
        app_id: Uuid::new_v4(),
        max_relay_bytes: Some(300),
    };
    let premium_policy = AppRelayPolicy {
        app_id: Uuid::new_v4(),
        max_relay_bytes: Some(5000),
    };

    // The trial tier's tighter override rejects at 300 of the global 1000.
    assert!(limiter
        .check_relay_bytes(&tiered, 300, Some(trial_policy))
        .await
        .is_ok());
    assert!(matches!(
        limiter
            .check_relay_bytes(&tiered, 1, Some(trial_policy))
            .await,
        Err(RateLimitError::RelayLimitExceeded { .. })
    ));

    // The premium tier's looser override admits past the global 1000.
    assert!(limiter
        .check_relay_bytes(&premium, 5000, Some(premium_policy))
        .await
        .is_ok());
    assert!(matches!(
        limiter
            .check_relay_bytes(&premium, 1, Some(premium_policy))
            .await,
        Err(RateLimitError::RelayLimitExceeded { .. })
    ));

    // No override keeps the global budget.
    assert!(limiter
        .check_relay_bytes(&default, 1000, None)
        .await
        .is_ok());
    assert!(limiter.check_relay_bytes(&default, 1, None).await.is_err());
}

/// The override changes only the budget value: the fixed window stays
/// anchored to the player, so switching to a looser app identity cannot
/// reset or fork a sender's already-charged window.
#[tokio::test(start_paused = true)]
async fn per_app_override_never_resets_or_forks_the_sender_window() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();
    let tight = AppRelayPolicy {
        app_id: Uuid::new_v4(),
        max_relay_bytes: Some(300),
    };
    let loose = AppRelayPolicy {
        app_id: Uuid::new_v4(),
        max_relay_bytes: Some(5000),
    };

    assert!(limiter
        .check_relay_bytes(&player_id, 300, Some(tight))
        .await
        .is_ok());

    // The same player under a looser app identity still owns the 300
    // already charged: the window admits 4700 more (to the loose
    // override's 5000), not a fresh 5000-byte window.
    assert!(limiter
        .check_relay_bytes(&player_id, 4700, Some(loose))
        .await
        .is_ok());
    assert!(limiter
        .check_relay_bytes(&player_id, 1, Some(loose))
        .await
        .is_err());
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats entry exists")
            .relay_bytes,
        5000
    );
}

#[tokio::test(start_paused = true)]
async fn relay_byte_budget_saturates_without_overflow() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_relay_bytes: u64::MAX,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();

    assert!(limiter
        .check_relay_bytes(&player_id, u64::MAX, None)
        .await
        .is_ok());
    assert!(limiter
        .check_relay_bytes(&player_id, 1, None)
        .await
        .is_err());
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats entry exists")
            .relay_bytes,
        u64::MAX
    );
}

/// The room ceiling (#530) aggregates the whole room's submit volume:
/// successive charges jointly exhaust the room's window, the over-budget
/// charge is rejected all-or-nothing, and the window reset restores the
/// ceiling. In production each charge comes from a possibly different
/// sender routed into the same room.
#[tokio::test(start_paused = true)]
async fn room_relay_byte_budget_rejects_only_over_budget_frames() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let limiter = RoomRateLimiter::with_metrics(create_test_config(), Arc::clone(&metrics));
    let room_id = Uuid::new_v4();

    // Two senders jointly fill the 1000-byte room window.
    assert!(limiter.check_room_relay_bytes(&room_id, 600).await.is_ok());
    assert!(limiter.check_room_relay_bytes(&room_id, 400).await.is_ok());

    // One more byte is rejected without consuming anything.
    assert!(matches!(
        limiter.check_room_relay_bytes(&room_id, 1).await,
        Err(RateLimitError::RoomRelayLimitExceeded { .. })
    ));

    // The window reset restores the full ceiling.
    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok());
    assert_eq!(
        metrics
            .snapshot()
            .await
            .rate_limiting
            .relay_room_bandwidth_rejections,
        1,
        "only the over-budget frame is attributed"
    );
}

#[tokio::test(start_paused = true)]
async fn room_relay_byte_budget_is_independent_per_room_and_of_sender_budgets() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let (room_a, room_b, sender) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    assert!(limiter.check_room_relay_bytes(&room_a, 1000).await.is_ok());
    assert!(limiter.check_room_relay_bytes(&room_a, 1).await.is_err());

    // Another room's ceiling is untouched, and the sender's own byte
    // budget did not move.
    assert!(limiter.check_room_relay_bytes(&room_b, 1).await.is_ok());
    assert!(limiter.check_relay_bytes(&sender, 1000, None).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn room_relay_byte_budget_zero_is_an_explicit_total_rejection_policy() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_relay_bytes: 0,
        ..create_test_config()
    });
    let room_id = Uuid::new_v4();

    assert!(matches!(
        limiter.check_room_relay_bytes(&room_id, 1).await,
        Err(RateLimitError::RoomRelayLimitExceeded { .. })
    ));
    assert!(!RateLimitError::RoomRelayLimitExceeded {
        retry_after: Duration::from_secs(1)
    }
    .to_string()
    .is_empty());
}

#[tokio::test(start_paused = true)]
async fn room_relay_byte_budget_saturates_without_overflow() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_relay_bytes: u64::MAX,
        ..create_test_config()
    });
    let room_id = Uuid::new_v4();

    assert!(limiter
        .check_room_relay_bytes(&room_id, u64::MAX)
        .await
        .is_ok());
    assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn room_relay_budget_entries_are_cleaned_up_when_idle() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        time_window: Duration::from_millis(50),
        ..create_test_config()
    });
    let room_id = Uuid::new_v4();
    assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_ok());
    assert!(
        !limiter.room_entries.is_empty(),
        "the charge creates the room's window entry"
    );

    // The cleanup sweep (2x window idle threshold) removes the idle room
    // window so deleted rooms do not leak their entries.
    tokio::time::advance(Duration::from_millis(150)).await;
    limiter.cleanup_old_entries().await;
    assert!(
        limiter.room_entries.is_empty(),
        "idle room windows must be swept"
    );
    assert!(
        limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok(),
        "a swept room starts a fresh full window"
    );
}

#[tokio::test(start_paused = true)]
async fn test_different_players_independent_limits() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player1 = Uuid::new_v4();
    let player2 = Uuid::new_v4();

    // Exhaust player1's limit
    assert!(limiter.check_room_creation(&player1).await.is_ok());
    assert!(limiter.check_room_creation(&player1).await.is_ok());
    assert!(limiter.check_room_creation(&player1).await.is_err());

    // Player2 should still be able to create rooms
    assert!(limiter.check_room_creation(&player2).await.is_ok());
    assert!(limiter.check_room_creation(&player2).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn test_room_creation_counts_as_join_attempt() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    // Create 2 rooms (which also count as join attempts)
    assert!(limiter.check_room_creation(&player_id).await.is_ok());
    assert!(limiter.check_room_creation(&player_id).await.is_ok());

    // Should have 1 more join attempt available
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());

    // Now join attempts should be exhausted
    assert!(limiter.check_join_attempt(&player_id).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn room_creation_respects_creation_and_join_budgets_atomically() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_creations: 3,
        max_join_attempts: 1,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();

    assert!(limiter.check_room_creation(&player_id).await.is_ok());
    assert!(matches!(
        limiter.check_room_creation(&player_id).await,
        Err(RateLimitError::JoinLimitExceeded { .. })
    ));

    let stats = limiter
        .get_player_stats(&player_id)
        .await
        .expect("the accepted creation creates one stats entry");
    assert_eq!(
        (stats.room_creations, stats.join_attempts),
        (1, 1),
        "a rejected compound operation must not partially advance either budget"
    );
}

#[tokio::test(start_paused = true)]
async fn room_creation_cannot_overflow_an_exhausted_join_counter() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_creations: u32::MAX,
        max_join_attempts: u32::MAX,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();
    limiter.entries.insert(
        player_id,
        RateLimitEntry {
            room_creations: 0,
            join_attempts: u32::MAX,
            window_start: Instant::now(),
            ..RateLimitEntry::new()
        },
    );

    assert!(matches!(
        limiter.check_room_creation(&player_id).await,
        Err(RateLimitError::JoinLimitExceeded { .. })
    ));
    let stats = limiter
        .get_player_stats(&player_id)
        .await
        .expect("the preloaded stats entry remains present");
    assert_eq!(
        (stats.room_creations, stats.join_attempts),
        (0, u32::MAX),
        "an exhausted counter must reject instead of wrapping or partially advancing"
    );
}

#[tokio::test(start_paused = true)]
async fn zero_window_does_not_disable_enforcement_for_library_callers() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_creations: 1,
        max_join_attempts: 1,
        time_window: Duration::ZERO,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();

    assert!(limiter.check_room_creation(&player_id).await.is_ok());
    assert!(matches!(
        limiter.check_room_creation(&player_id).await,
        Err(RateLimitError::RoomCreationLimitExceeded { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn rejected_budgets_are_reported_by_actual_source() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let player_id = Uuid::new_v4();

    let room_creation = RoomRateLimiter::with_metrics(
        RateLimitConfig {
            max_room_creations: 0,
            ..create_test_config()
        },
        metrics.clone(),
    );
    assert!(room_creation.check_room_creation(&player_id).await.is_err());

    let join_attempt = RoomRateLimiter::with_metrics(
        RateLimitConfig {
            max_room_creations: 1,
            max_join_attempts: 0,
            ..create_test_config()
        },
        metrics.clone(),
    );
    assert!(matches!(
        join_attempt.check_room_creation(&player_id).await,
        Err(RateLimitError::JoinLimitExceeded { .. })
    ));

    let signal = RoomRateLimiter::with_metrics(
        RateLimitConfig {
            max_signals: 0,
            max_signal_errors: 0,
            ..create_test_config()
        },
        metrics.clone(),
    );
    assert!(signal.check_signal(&player_id).await.is_err());
    assert!(signal.check_signal_error(&player_id).await.is_err());

    let snapshot = metrics.snapshot().await.rate_limiting;
    assert_eq!(snapshot.rate_limit_rejections, 4);
    assert_eq!(snapshot.room_creation_rejections, 1);
    assert_eq!(snapshot.join_attempt_rejections, 1);
    assert_eq!(snapshot.signal_rejections, 1);
    assert_eq!(snapshot.signal_error_rejections, 1);
    assert_eq!(snapshot.auth_rejections, 0);
}

#[tokio::test(start_paused = true)]
async fn test_cleanup_old_entries() {
    let config = RateLimitConfig {
        max_room_creations: 1,
        time_window: Duration::from_millis(50),
        max_join_attempts: 1,
        max_signals: 1,
        max_signal_errors: 1,
        ..create_test_config()
    };
    let limiter = RoomRateLimiter::new(config);
    let player_id = Uuid::new_v4();

    // Create an entry
    let _ = limiter.check_room_creation(&player_id).await;

    // Entry should exist
    assert!(limiter.get_player_stats(&player_id).await.is_some());

    // Wait for cleanup threshold (2x time window)
    tokio::time::advance(Duration::from_millis(150)).await;

    // Run cleanup
    limiter.cleanup_old_entries().await;

    // Entry should be cleaned up
    assert!(limiter.get_player_stats(&player_id).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn cleanup_threshold_saturates_for_maximum_window() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        time_window: Duration::MAX,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();
    assert!(limiter.check_room_creation(&player_id).await.is_ok());

    limiter.cleanup_old_entries().await;

    assert!(limiter.get_player_stats(&player_id).await.is_some());
}

#[test]
fn cleanup_interval_clamps_zero_window_to_nonzero() {
    let config = RateLimitConfig {
        time_window: Duration::ZERO,
        ..create_test_config()
    };
    let limiter = RoomRateLimiter::new(config);
    assert!(
        !limiter.cleanup_interval().is_zero(),
        "a zero rate-limit window must clamp to a non-zero cleanup interval"
    );
}

#[test]
fn cleanup_task_without_runtime_returns_error_instead_of_panicking() {
    let limiter = Arc::new(RoomRateLimiter::new(create_test_config()));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        limiter.start_cleanup_task()
    }));
    assert!(result.is_ok());
    assert!(result.ok().is_some_and(|task| task.is_err()));
}

#[tokio::test(start_paused = true)]
async fn oversized_cleanup_period_survives_a_delayed_first_tick() {
    use std::future::Future;
    let limiter = Arc::new(RoomRateLimiter::new(RateLimitConfig {
        time_window: Duration::MAX,
        ..create_test_config()
    }));
    let player = Uuid::new_v4();
    assert!(limiter.check_room_creation(&player).await.is_ok());
    let cleanup =
        RoomRateLimiter::cleanup_task(Arc::downgrade(&limiter), limiter.cleanup_interval());
    tokio::pin!(cleanup);
    let entries = limiter.hold_player_entries_for_test().await;
    crate::deadline::tests::park_before_first_tick(cleanup.as_mut()).await;
    tokio::time::advance(Duration::from_millis(10)).await;
    std::future::poll_fn(|cx| {
        assert!(cleanup.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(
        Arc::strong_count(&limiter),
        2,
        "first tick must reach the blocked sweep"
    );
    drop(entries);
    std::future::poll_fn(|cx| {
        assert!(cleanup.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(
        Arc::strong_count(&limiter),
        1,
        "completed sweep must release its owner"
    );
    assert!(limiter.get_player_stats(&player).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn cleanup_task_does_not_keep_limiter_alive() {
    let limiter = Arc::new(RoomRateLimiter::new(RateLimitConfig {
        time_window: Duration::from_secs(1),
        ..create_test_config()
    }));
    let weak = Arc::downgrade(&limiter);
    let handle = Arc::clone(&limiter)
        .start_cleanup_task()
        .expect("runtime exists");
    tokio::task::yield_now().await;
    drop(limiter);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("owner loss must stop cleanup")
        .expect("cleanup must not panic");
    assert!(weak.upgrade().is_none());
}

#[tokio::test(start_paused = true)]
async fn test_player_stats() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();

    // Initially no stats
    assert!(limiter.get_player_stats(&player_id).await.is_none());

    // After some activity, stats should be available
    let _ = limiter.check_room_creation(&player_id).await;
    let _ = limiter.check_join_attempt(&player_id).await;
    let _ = limiter.check_signal(&player_id).await;
    let _ = limiter.check_signal_error(&player_id).await;

    let stats = limiter.get_player_stats(&player_id).await.unwrap();
    assert_eq!(stats.room_creations, 1);
    assert_eq!(stats.join_attempts, 2); // Room creation counts as join attempt too
    assert_eq!(stats.signals, 1);
    assert_eq!(stats.signal_errors, 1);
}

#[tokio::test(start_paused = true)]
async fn player_stats_reset_when_the_window_expires() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let player_id = Uuid::new_v4();
    assert!(limiter.check_room_creation(&player_id).await.is_ok());

    tokio::time::advance(Duration::from_millis(101)).await;
    let stats = limiter
        .get_player_stats(&player_id)
        .await
        .expect("the entry remains until cleanup");

    assert_eq!(stats.room_creations, 0);
    assert_eq!(stats.join_attempts, 0);
    assert_eq!(stats.time_until_reset, Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn player_stats_observation_does_not_move_the_enforcement_window() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_room_creations: 1,
        max_join_attempts: 2,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();
    assert!(limiter.check_room_creation(&player_id).await.is_ok());

    tokio::time::advance(Duration::from_millis(101)).await;
    assert_eq!(
        limiter
            .get_player_stats(&player_id)
            .await
            .expect("stats entry remains")
            .room_creations,
        0
    );

    tokio::time::advance(Duration::from_millis(49)).await;
    assert!(limiter.check_room_creation(&player_id).await.is_ok());
    tokio::time::advance(Duration::from_millis(52)).await;
    assert!(
        limiter.check_room_creation(&player_id).await.is_err(),
        "the accepted request, not the earlier stats read, must anchor the new window"
    );
}

#[test]
fn signal_error_budget_guidance_is_truthful_about_detail_suppression() {
    // #454: the error budget suppresses only the *detail* of rejection
    // responses. A player whose peers flap burns this budget on routine
    // validation failures, so the guidance must not borrow the
    // valid-signal-budget wording ("Signaling rate limit exceeded") that
    // would tell a healthy client to back off its trickle-ICE.
    let error = RateLimitError::SignalErrorLimitExceeded {
        retry_after: Duration::from_secs(30),
    };
    let text = error.to_string();

    assert!(
        text.contains("rejected signaling messages"),
        "guidance must describe suppression of rejected-signal details, got: {text}"
    );
    assert!(
        text.contains("Valid signals are still relayed"),
        "guidance must state that valid signaling is unaffected, got: {text}"
    );
    assert!(
        text.contains("Try again in 30 seconds"),
        "guidance must keep the retry-after advice, got: {text}"
    );
    assert!(
        !text.contains("Signaling rate limit exceeded"),
        "guidance must not borrow the valid-signal-budget wording, got: {text}"
    );
}

#[test]
fn retry_after_display_rounds_a_live_subsecond_window_up() {
    let error = RateLimitError::JoinLimitExceeded {
        retry_after: Duration::from_millis(1),
    };

    assert_eq!(
        error.to_string(),
        "Join attempt rate limit exceeded. Try again in 1 seconds."
    );
}

#[test]
fn error_reply_gate_stays_compact() {
    assert!(
        std::mem::size_of::<ErrorReplyGate>() <= 32,
        "error reply gate grew past 32 bytes"
    );
}

#[test]
fn error_reply_gate_charges_exactly_the_budget_per_window() {
    let mut gate = ErrorReplyGate::new(3, Duration::from_secs(60));
    let start = tokio::time::Instant::now();

    assert!(gate.charge(start));
    assert!(gate.charge(start));
    assert!(gate.charge(start));
    assert!(
        !gate.charge(start),
        "the fourth reply in one window must be refused"
    );
}

#[test]
fn error_reply_gate_refuses_everything_when_the_budget_is_zero() {
    let mut gate = ErrorReplyGate::new(0, Duration::from_secs(60));
    let start = tokio::time::Instant::now();

    assert!(
        !gate.charge(start),
        "a zero budget is a total-rejection policy"
    );
}

#[tokio::test(start_paused = true)]
async fn error_reply_gate_reanchors_the_window_after_it_elapses() {
    let mut gate = ErrorReplyGate::new(2, Duration::from_secs(60));
    let start = tokio::time::Instant::now();

    assert!(gate.charge(start));
    assert!(gate.charge(start));
    assert!(!gate.charge(start));

    tokio::time::advance(Duration::from_secs(60)).await;
    let later = tokio::time::Instant::now();
    assert!(
        gate.charge(later),
        "the window must re-anchor once it has elapsed"
    );
    assert!(gate.charge(later));
    assert!(!gate.charge(later));
}

#[tokio::test(start_paused = true)]
async fn error_reply_gate_reports_exhaustion_once_per_window() {
    let mut gate = ErrorReplyGate::new(1, Duration::from_secs(60));
    let start = tokio::time::Instant::now();

    assert!(gate.charge(start));
    assert!(!gate.charge(start));
    assert!(
        gate.report_exhaustion(),
        "the first exhausted observation reports"
    );
    assert!(
        !gate.report_exhaustion(),
        "later withheld replies in the same window must not re-report"
    );

    tokio::time::advance(Duration::from_secs(60)).await;
    let later = tokio::time::Instant::now();
    assert!(gate.charge(later));
    assert!(!gate.charge(later));
    assert!(
        gate.report_exhaustion(),
        "a new exhaustion event after the window roll must report again"
    );
}

/// Forensics tallies (issue #526) count every rejection per budget kind
/// in the player's window, survive repeats, and are consumed — with the
/// window-summary log decision — by the first enforcement call after the
/// window rolls over. The stats surface exposes the same tally.
#[tokio::test(start_paused = true)]
async fn rejection_tallies_count_per_kind_and_reset_with_the_window() {
    let limiter = RoomRateLimiter::new(RateLimitConfig {
        max_signals: 1,
        max_signal_errors: 1,
        max_join_attempts: 1,
        ..create_test_config()
    });
    let player_id = Uuid::new_v4();

    // Admit one of each kind, then reject one of each.
    assert!(limiter.check_signal(&player_id).await.is_ok());
    assert!(limiter.check_signal_error(&player_id).await.is_ok());
    assert!(limiter.check_join_attempt(&player_id).await.is_ok());
    assert!(limiter.check_signal(&player_id).await.is_err());
    assert!(limiter.check_signal(&player_id).await.is_err());
    assert!(limiter.check_signal_error(&player_id).await.is_err());
    assert!(limiter.check_join_attempt(&player_id).await.is_err());

    let stats = limiter
        .get_player_stats(&player_id)
        .await
        .expect("the enforced player has a stats entry");
    assert_eq!(
        stats.rejections.signals, 2,
        "every signal rejection is tallied, not only the first"
    );
    assert_eq!(stats.rejections.signal_errors, 1);
    assert_eq!(stats.rejections.join_attempts, 1);
    assert_eq!(
        (
            stats.rejections.room_creations,
            stats.rejections.relay_bandwidth
        ),
        (0, 0),
        "untouched budgets stay zero"
    );

    // The window rollover consumes the tally (the caller logs its
    // summary): a post-reset player starts forensics from zero.
    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(limiter.check_signal(&player_id).await.is_ok());
    let stats = limiter
        .get_player_stats(&player_id)
        .await
        .expect("stats entry remains");
    assert!(
        stats.rejections.is_empty(),
        "the rollover must discard the elapsed window's tallies, got {:?}",
        stats.rejections
    );
}

/// The room ceiling tallies its own rejections against the room (issue
/// #526), consumed the same way at the window rollover.
#[tokio::test(start_paused = true)]
async fn room_ceiling_rejections_tally_and_reset_with_the_window() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let room_id = Uuid::new_v4();

    assert!(limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok());
    assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
    assert!(limiter.check_room_relay_bytes(&room_id, 1).await.is_err());
    assert_eq!(
        limiter
            .room_entries
            .get(&room_id)
            .map(|window| window.rejections),
        Some(2),
        "every ceiling rejection is tallied against the room"
    );

    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(
        limiter.check_room_relay_bytes(&room_id, 1000).await.is_ok(),
        "the restored ceiling proves the window rolled over"
    );
    assert_eq!(
        limiter
            .room_entries
            .get(&room_id)
            .map(|window| window.rejections),
        Some(0),
        "the rollover must discard the elapsed window's tally"
    );
}

/// Issue #2017: a check locks only its own shard, so a held player
/// window does not stall another player's relay check. Before #2017 a
/// window could only be touched through the whole map's write lock, so
/// every other player's check waited.
#[tokio::test]
async fn a_held_player_window_does_not_stall_another_players_relay_check() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let held = Uuid::new_v4();
    let guard = limiter
        .entries
        .entry(held)
        .or_insert_with(RateLimitEntry::new);
    // A player whose shard is free: `try_get` reports a locked shard
    // without blocking.
    let other = loop {
        let candidate = Uuid::new_v4();
        if !limiter.entries.try_get(&candidate).is_locked() {
            break candidate;
        }
    };
    let check = limiter.check_relay_bytes(&other, 100, None);
    tokio::pin!(check);
    assert!(
        matches!(
            futures_util::poll!(&mut check),
            std::task::Poll::Ready(Ok(()))
        ),
        "another player's check must not wait for the held window"
    );
    drop(guard);
}

/// Issue #2017: the same for room windows.
#[tokio::test]
async fn a_held_room_window_does_not_stall_another_rooms_relay_check() {
    let limiter = RoomRateLimiter::new(create_test_config());
    let held = Uuid::new_v4();
    let guard = limiter
        .room_entries
        .entry(held)
        .or_insert_with(RoomRelayWindow::new);
    let other = loop {
        let candidate = Uuid::new_v4();
        if !limiter.room_entries.try_get(&candidate).is_locked() {
            break candidate;
        }
    };
    let check = limiter.check_room_relay_bytes(&other, 100);
    tokio::pin!(check);
    assert!(
        matches!(
            futures_util::poll!(&mut check),
            std::task::Poll::Ready(Ok(()))
        ),
        "another room's check must not wait for the held window"
    );
    drop(guard);
}

/// The summary formatting keeps stable `kind=count` labels and omits
/// zero kinds, so operators can alert on the log field's shape.
#[test]
fn rejection_summary_lists_only_nonzero_budgets_with_stable_labels() {
    let empty = PlayerRejectionStats::default();
    assert!(empty.is_empty());
    assert_eq!(empty.summary(), "", "an empty tally summarizes to nothing");

    let tally = PlayerRejectionStats {
        signals: 12,
        relay_bandwidth: 1,
        ..PlayerRejectionStats::default()
    };
    assert_eq!(tally.summary(), "signal=12, relay_bandwidth=1");
}
