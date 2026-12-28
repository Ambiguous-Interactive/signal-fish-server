use super::*;

/// One stop on an injected timeline: a request placed `elapsed_ms` after
/// the origin, expected to be admitted or rejected.
struct Stop {
    elapsed_ms: u64,
    admitted: bool,
}

fn window_admission_timeline(limit: u32, stops: &[Stop]) {
    let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
    let origin = Instant::now();
    for stop in stops {
        let now = origin + Duration::from_millis(stop.elapsed_ms);
        let result = limiter.check_rate_limit_at("app", limit, now);
        assert_eq!(
            result.is_ok(),
            stop.admitted,
            "request at +{}ms (limit {limit}) should be {}",
            stop.elapsed_ms,
            if stop.admitted {
                "admitted"
            } else {
                "rejected"
            }
        );
    }
}

#[test]
fn window_admits_up_to_limit_then_expires_at_the_inclusive_boundary() {
    let window_ms = 60_000u64;
    window_admission_timeline(
        3,
        &[
            // Stagger the initial stamps so expiry frees one slot at a time.
            Stop {
                elapsed_ms: 0,
                admitted: true,
            },
            Stop {
                elapsed_ms: 1_000,
                admitted: true,
            },
            Stop {
                elapsed_ms: 2_000,
                admitted: true,
            },
            // Window is full.
            Stop {
                elapsed_ms: 2_100,
                admitted: false,
            },
            Stop {
                elapsed_ms: 30_000,
                admitted: false,
            },
            // One millisecond before the first stamp expires the window is
            // still full.
            Stop {
                elapsed_ms: window_ms - 1,
                admitted: false,
            },
            // At exactly `first + window` the first timestamp expires
            // (trim is `>=`), freeing exactly one slot.
            Stop {
                elapsed_ms: window_ms,
                admitted: true,
            },
            Stop {
                elapsed_ms: window_ms,
                admitted: false,
            },
            // The second stamp expires one tick later.
            Stop {
                elapsed_ms: window_ms + 1_000,
                admitted: true,
            },
            Stop {
                elapsed_ms: window_ms + 1_000,
                admitted: false,
            },
            // The third stamp expires too.
            Stop {
                elapsed_ms: window_ms + 2_000,
                admitted: true,
            },
            Stop {
                elapsed_ms: window_ms + 2_000,
                admitted: false,
            },
        ],
    );
}

#[test]
fn zero_limit_always_rejects() {
    let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
    let result = limiter.check_rate_limit_at("app", 0, Instant::now());
    assert!(matches!(result.unwrap_err(), AuthError::RateLimitExceeded));
}

#[test]
fn limits_are_independent_per_app_on_the_same_timeline() {
    let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
    let now = Instant::now();
    for _ in 0..5 {
        limiter.check_rate_limit_at("app1", 5, now).unwrap();
    }
    // app1 is at limit; app2 shares only the clock, not the budget.
    assert!(limiter.check_rate_limit_at("app1", 5, now).is_err());
    assert!(limiter.check_rate_limit_at("app2", 5, now).is_ok());
}

#[test]
fn cleanup_removes_only_fully_expired_windows() {
    let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
    let window = Duration::from_secs(60);
    // Build the whole timeline by ADDING offsets to an origin: subtracting
    // from `Instant::now()` panics on a host whose monotonic clock is
    // younger than the offsets (fresh VM/container boots).
    let origin = Instant::now();
    let now = origin + 3 * window;

    // Fully expired: single timestamp from two windows ago.
    limiter.check_rate_limit_at("stale", 100, origin).unwrap();
    // Partially expired: one timestamp expired, one stamped exactly now.
    limiter
        .check_rate_limit_at("partial", 100, origin + 2 * window)
        .unwrap();
    limiter.check_rate_limit_at("partial", 100, now).unwrap();
    // Fully live.
    limiter.check_rate_limit_at("live", 100, now).unwrap();

    limiter.cleanup_at(now);

    // DashMap iteration order is hash-based, so compare as a set.
    let mut keys: Vec<_> = limiter
        .windows
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    keys.sort();
    assert_eq!(keys, ["live".to_owned(), "partial".to_owned()]);
    assert!(limiter.windows.get("stale").is_none());
    assert_eq!(limiter.windows.get("partial").unwrap().timestamps.len(), 1);
}

#[test]
fn out_of_order_admissions_release_capacity_at_each_timestamp_boundary() {
    for sourced in [false, true] {
        let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
        let origin = Instant::now();
        let first: IpAddr = "192.0.2.1".parse().unwrap();
        let second: IpAddr = "192.0.2.2".parse().unwrap();
        let admit = |source, now| {
            if sourced {
                limiter.check_source_rate_limit_at("app", source, 2, 1, now)
            } else {
                limiter.check_rate_limit_at("app", 2, now)
            }
        };
        admit(first, origin + Duration::from_secs(1)).unwrap();
        admit(second, origin).unwrap();
        assert!(admit(second, origin + Duration::from_millis(59_999)).is_err());
        admit(second, origin + Duration::from_secs(60))
            .expect("the earlier timestamp expires even when recorded second");
        assert!(admit(first, origin + Duration::from_secs(60)).is_err());
        admit(first, origin + Duration::from_millis(61_001))
            .expect("the later timestamp also expires independently");
        assert_eq!(limiter.window_len("app"), 2);
        if sourced {
            assert_eq!(limiter.source_window_len("app", first), 1);
            assert_eq!(limiter.source_window_len("app", second), 1);
        }
    }
}

#[test]
fn source_window_cleanup_removes_expired_counters_and_preserves_live_apps() {
    let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
    let origin = Instant::now();
    let first: IpAddr = "192.0.2.1".parse().unwrap();
    let second: IpAddr = "192.0.2.2".parse().unwrap();
    for (app, source, elapsed) in [("app", first, 0), ("app", second, 1), ("other", first, 2)] {
        limiter
            .check_source_rate_limit_at(app, source, 2, 1, origin + Duration::from_secs(elapsed))
            .unwrap();
    }
    limiter.cleanup_at(origin + Duration::from_secs(60));
    assert_eq!(limiter.window_len("app"), 1);
    assert_eq!(limiter.source_window_len("app", first), 0);
    assert_eq!(limiter.source_window_len("app", second), 1);
    assert_eq!(limiter.source_window_len("other", first), 1);
    limiter.cleanup_at(origin + Duration::from_secs(61));
    assert!(!limiter.windows.contains_key("app"));
    assert_eq!(limiter.source_window_len("other", first), 1);
    limiter.cleanup_at(origin + Duration::from_secs(62));
    assert!(limiter.windows.is_empty());
}

#[test]
fn zero_source_or_app_limit_rejects_without_a_charge() {
    for (app_limit, source_limit) in [(0, 1), (1, 0)] {
        let limiter = InMemoryRateLimiter::new(Duration::from_secs(60));
        let source: IpAddr = "192.0.2.1".parse().unwrap();
        assert!(matches!(
            limiter.check_source_rate_limit_at(
                "app",
                source,
                app_limit,
                source_limit,
                Instant::now()
            ),
            Err(AuthError::RateLimitExceeded)
        ));
        assert_eq!(limiter.window_len("app"), 0);
        assert_eq!(limiter.source_window_len("app", source), 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_rate_limit_enforcement() {
    let limiter = Arc::new(InMemoryRateLimiter::new(Duration::from_secs(60)));
    let limit: u32 = 30;
    let num_tasks: usize = 60;

    let mut handles = Vec::with_capacity(num_tasks);
    for _ in 0..num_tasks {
        let limiter = limiter.clone();
        handles.push(tokio::spawn(async move {
            limiter.check_rate_limit("contended-app", limit).is_ok()
        }));
    }

    let mut accepted = 0u32;
    for handle in handles {
        if handle.await.unwrap() {
            accepted += 1;
        }
    }

    assert_eq!(
        accepted, limit,
        "exactly {limit} requests should have been accepted, but {accepted} were"
    );
}

#[tokio::test(start_paused = true)]
async fn zero_cleanup_interval_does_not_kill_the_background_task() {
    let limiter = Arc::new(InMemoryRateLimiter::new(Duration::ZERO));
    let handle = Arc::clone(&limiter)
        .start_cleanup_task()
        .unwrap_or_else(|error| panic!("test runtime must be available: {error}"));

    tokio::task::yield_now().await;
    assert!(
        !handle.is_finished(),
        "a public zero cleanup interval must be clamped instead of panicking its task"
    );

    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn oversized_cleanup_period_survives_a_delayed_first_tick() {
    use std::future::Future;
    let limiter = Arc::new(InMemoryRateLimiter::new(Duration::MAX));
    limiter
        .check_rate_limit_at("expired", 1, Instant::now() - Duration::from_secs(61))
        .unwrap();
    let cleanup = InMemoryRateLimiter::cleanup_task(Arc::downgrade(&limiter), Duration::MAX);
    tokio::pin!(cleanup);
    crate::deadline::tests::park_before_first_tick(cleanup.as_mut()).await;
    assert_eq!(limiter.window_len("expired"), 1);
    tokio::time::advance(Duration::from_millis(10)).await;
    std::future::poll_fn(|cx| {
        assert!(cleanup.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(limiter.window_len("expired"), 0);
}

#[tokio::test(start_paused = true)]
async fn cleanup_task_does_not_keep_limiter_alive() {
    let limiter = Arc::new(InMemoryRateLimiter::new(Duration::from_secs(1)));
    let weak = Arc::downgrade(&limiter);
    let handle = Arc::clone(&limiter)
        .start_cleanup_task()
        .unwrap_or_else(|error| panic!("test runtime must be available: {error}"));

    drop(limiter);
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;

    assert!(weak.upgrade().is_none());
    assert!(handle.is_finished());
}

#[test]
fn cleanup_task_without_runtime_returns_error_instead_of_panicking() {
    let limiter = Arc::new(InMemoryRateLimiter::new(Duration::from_secs(1)));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        limiter.start_cleanup_task()
    }));
    assert!(result.is_ok());
    assert!(result.ok().is_some_and(|task| task.is_err()));
}
