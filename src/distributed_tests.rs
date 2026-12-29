use super::{DistributedLock, InMemoryDistributedLock};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn test_metrics() -> Arc<crate::metrics::ServerMetrics> {
    Arc::new(crate::metrics::ServerMetrics::new())
}

/// Give freshly spawned tasks their polls before advancing the paused
/// clock, so the renewal interval registers its ticks at the intended
/// instants (a task spawned and immediately advanced would first be polled
/// *during* the advance, shifting every tick one boundary late).
async fn settle_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// Issue #550: while a critical section holds the guard, the renewal task
/// must keep extending the lease — the lease must still be held many times
/// the TTL later — and expiry must resume once renewal stops.
///
/// Time advances one renewal interval per step with yields in between, so
/// every tick is processed deterministically regardless of how the runtime
/// interleaves the spawned task.
#[tokio::test(start_paused = true)]
async fn lease_renewal_keeps_the_lease_alive_across_the_original_ttl() {
    let lock = Arc::new(InMemoryDistributedLock::new());
    let metrics = test_metrics();
    let key = "room_join:game:RENEW";
    let ttl = Duration::from_secs(1);
    let handle = lock
        .try_acquire(key, ttl)
        .await
        .expect("acquisition should not fail")
        .expect("free key should be acquired");
    let mut guard = super::keep_lease_renewed(lock.clone(), handle, ttl, metrics.clone());
    settle_tasks().await;

    // Twelve intervals = four TTLs. Without renewal the lease would die
    // after the first one.
    for _ in 0..12 {
        tokio::time::advance(ttl / 3).await;
        settle_tasks().await;
    }
    assert!(
        lock.is_locked(key)
            .await
            .expect("is_locked should not fail"),
        "a renewed lease must stay held far beyond its original TTL"
    );

    guard.stop_renewal();
    tokio::time::advance(ttl * 2).await;
    settle_tasks().await;
    assert!(
        !lock
            .is_locked(key)
            .await
            .expect("is_locked should not fail"),
        "the lease must expire once renewal stops"
    );
    assert_eq!(
        metrics.snapshot().await.distributed_lock.renewal_failures,
        0,
        "a healthy renewal must never report a lost lease"
    );
}

/// A test double whose first `extend` succeeds and every later one reports
/// the lease as lost (`Ok(false)`), the way a stolen or expired lease looks.
struct LeasesStolenAfterFirstExtension {
    inner: InMemoryDistributedLock,
    extend_calls: AtomicUsize,
}

impl LeasesStolenAfterFirstExtension {
    fn new() -> Self {
        Self {
            inner: InMemoryDistributedLock::new(),
            extend_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl DistributedLock for LeasesStolenAfterFirstExtension {
    async fn acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<super::LockHandle> {
        self.inner.acquire(key, ttl).await
    }

    async fn try_acquire(
        &self,
        key: &str,
        ttl: Duration,
    ) -> anyhow::Result<Option<super::LockHandle>> {
        self.inner.try_acquire(key, ttl).await
    }

    async fn extend(&self, _handle: &super::LockHandle, _ttl: Duration) -> anyhow::Result<bool> {
        let call = self.extend_calls.fetch_add(1, Ordering::SeqCst);
        Ok(call == 0)
    }

    async fn release(&self, handle: &super::LockHandle) -> anyhow::Result<bool> {
        self.inner.release(handle).await
    }

    async fn is_locked(&self, key: &str) -> anyhow::Result<bool> {
        self.inner.is_locked(key).await
    }

    async fn cleanup_expired_locks(&self) -> anyhow::Result<usize> {
        self.inner.cleanup_expired_locks().await
    }

    #[cfg(test)]
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Issue #550: a lost lease must be fail-visible (one counted renewal
/// failure) and the renewal task must stop instead of spinning forever.
#[tokio::test(start_paused = true)]
async fn lease_renewal_stops_and_counts_after_the_lease_is_lost() {
    let lock = Arc::new(LeasesStolenAfterFirstExtension::new());
    let metrics = test_metrics();
    let ttl = Duration::from_millis(300);
    let handle = lock
        .try_acquire("server_room_cap", ttl)
        .await
        .expect("acquisition should not fail")
        .expect("free key should be acquired");
    let _guard = super::keep_lease_renewed(lock.clone(), handle, ttl, metrics.clone());
    settle_tasks().await;

    // Tick one: the first extension succeeds. Tick two: the lease is
    // reported lost, which must count once and end the task. Advance one
    // interval per step until both calls have happened.
    for _ in 0..8 {
        if lock.extend_calls.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::advance(ttl / 3).await;
        settle_tasks().await;
    }
    assert_eq!(
        lock.extend_calls.load(Ordering::SeqCst),
        2,
        "the first extension succeeds and the second reports the loss"
    );
    assert_eq!(
        metrics.snapshot().await.distributed_lock.renewal_failures,
        1,
        "a lost lease must be fail-visible through the renewal-failure metric"
    );

    // The ended task must not keep extending.
    tokio::time::advance(Duration::from_secs(5)).await;
    settle_tasks().await;
    assert_eq!(
        lock.extend_calls.load(Ordering::SeqCst),
        2,
        "renewal must stop after the lease is reported lost"
    );
}

/// A failing (`Err`) renewal must not end the task: the lease may still be
/// alive, so the next tick retries and can extend again.
#[tokio::test(start_paused = true)]
async fn lease_renewal_retries_through_extension_errors() {
    struct FailsOnceThenExtends {
        inner: InMemoryDistributedLock,
        extend_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl DistributedLock for FailsOnceThenExtends {
        async fn acquire(&self, key: &str, ttl: Duration) -> anyhow::Result<super::LockHandle> {
            self.inner.acquire(key, ttl).await
        }

        async fn try_acquire(
            &self,
            key: &str,
            ttl: Duration,
        ) -> anyhow::Result<Option<super::LockHandle>> {
            self.inner.try_acquire(key, ttl).await
        }

        async fn extend(
            &self,
            _handle: &super::LockHandle,
            _ttl: Duration,
        ) -> anyhow::Result<bool> {
            let call = self.extend_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                anyhow::bail!("injected extension failure");
            }
            Ok(true)
        }

        async fn release(&self, handle: &super::LockHandle) -> anyhow::Result<bool> {
            self.inner.release(handle).await
        }

        async fn is_locked(&self, key: &str) -> anyhow::Result<bool> {
            self.inner.is_locked(key).await
        }

        async fn cleanup_expired_locks(&self) -> anyhow::Result<usize> {
            self.inner.cleanup_expired_locks().await
        }

        #[cfg(test)]
        fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
            self
        }
    }

    let lock = Arc::new(FailsOnceThenExtends {
        inner: InMemoryDistributedLock::new(),
        extend_calls: AtomicUsize::new(0),
    });
    let metrics = test_metrics();
    let key = "game_room_cap:game";
    let ttl = Duration::from_secs(1);
    let handle = lock
        .try_acquire(key, ttl)
        .await
        .expect("acquisition should not fail")
        .expect("free key should be acquired");
    let mut guard = super::keep_lease_renewed(lock.clone(), handle, ttl, metrics.clone());
    settle_tasks().await;

    // Tick one fails; the following ticks must still run and succeed.
    for _ in 0..8 {
        if lock.extend_calls.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::advance(ttl / 3).await;
        settle_tasks().await;
    }
    assert!(
        lock.extend_calls.load(Ordering::SeqCst) >= 3,
        "an Err extension must not end the renewal task"
    );
    assert_eq!(
        metrics.snapshot().await.distributed_lock.renewal_failures,
        0,
        "an Err extension is not a lost lease and must not count as one"
    );

    guard.stop_renewal();
    let calls_before = lock.extend_calls.load(Ordering::SeqCst);
    tokio::time::advance(ttl * 2).await;
    settle_tasks().await;
    assert_eq!(
        lock.extend_calls.load(Ordering::SeqCst),
        calls_before,
        "stopping the guard must end the renewal task"
    );
}

/// Issue #414: `acquire` retries while the key it wants is held, and its
/// whole scheduled backoff must fit strictly inside the lease TTL itself
/// (the join-path locks use 10 s): a waiter still backing off *after* its
/// key may have expired would give up on — or race — an already-free or
/// re-taken resource.
#[test]
fn lock_acquire_backoff_cannot_outlive_the_lease_it_waits_for() {
    const SHORTEST_PRODUCTION_LOCK_TTL: Duration = Duration::from_secs(10);

    let effective = crate::retry::RetryConfig::persistent()
        .clamped_to_total_backoff(SHORTEST_PRODUCTION_LOCK_TTL);
    assert!(
        effective.worst_case_total_backoff() < SHORTEST_PRODUCTION_LOCK_TTL,
        "acquire backoff ({:?}) must stay below the shortest production lock TTL \
         ({SHORTEST_PRODUCTION_LOCK_TTL:?})",
        effective.worst_case_total_backoff()
    );
    assert!(
        effective.max_attempts >= 2,
        "trimming must keep meaningful retries instead of a single probe"
    );
    assert_eq!(
        effective.initial_delay,
        crate::retry::RetryConfig::persistent().initial_delay
    );
    assert_eq!(
        effective.max_delay,
        crate::retry::RetryConfig::persistent().max_delay
    );
}

#[tokio::test(start_paused = true)]
async fn lock_lease_expiry_runs_on_the_monotonic_clock() {
    let lock = InMemoryDistributedLock::new();
    let key = "room_join:game:CODE1";
    let first = lock
        .try_acquire(key, Duration::from_secs(10))
        .await
        .expect("acquisition should not fail")
        .expect("free key should be acquired");

    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(
        !lock
            .is_locked(key)
            .await
            .expect("is_locked should not fail"),
        "the lease must expire with elapsed monotonic time, not wall-clock time"
    );
    let second = lock
        .try_acquire(key, Duration::from_secs(10))
        .await
        .expect("re-acquisition should not fail")
        .expect("expired lease must be reclaimable");
    assert_ne!(first.token, second.token);
}

/// The contention window runs on the paused clock: `biased` polls the
/// blocked acquisition first, so a wrongly-ready future is always caught
/// by the panic arm, and `advance` proves no timer can complete the
/// acquisition while the internal lock is held. The TTL-start property is
/// asserted on the monotonic domain (`expires_at`), the same clock the
/// lease decisions use; the wall-clock `acquired_at` stamp is
/// informational only.
#[tokio::test(start_paused = true)]
async fn try_acquire_starts_ttl_after_internal_lock_contention() {
    let lock = InMemoryDistributedLock::new();
    let guard = lock.locks.write().await;
    let ttl = Duration::from_secs(1);
    let mut acquisition = Box::pin(lock.try_acquire("contended-acquire", ttl));

    tokio::select! {
        biased;
        result = &mut acquisition => {
            panic!("acquisition unexpectedly completed while the internal lock was held: {result:?}");
        }
        () = tokio::time::advance(Duration::from_millis(20)) => {}
    }

    let lease_must_start_at = tokio::time::Instant::now();
    drop(guard);
    let handle = acquisition
        .await
        .expect("contended acquisition should not fail")
        .expect("contended acquisition should obtain the free key");

    let expires_at = lock
        .locks
        .read()
        .await
        .get(&handle.key)
        .expect("acquired lease should be stored")
        .expires_at;
    let expected_not_before = lease_must_start_at
        .checked_add(ttl)
        .expect("test deadline remains representable");
    assert!(
        expires_at >= expected_not_before,
        "a successful acquisition must start its TTL after internal contention ends"
    );
}

#[tokio::test]
async fn canceled_try_acquire_leaves_no_lease() {
    let lock = InMemoryDistributedLock::new();
    let guard = lock.locks.write().await;
    let key = "canceled-acquisition";
    let ttl = Duration::from_secs(1);
    let mut pending = Box::pin(lock.try_acquire(key, ttl));
    assert!(futures_util::poll!(&mut pending).is_pending());
    drop(pending);
    drop(guard);

    assert!(!lock.is_locked(key).await.unwrap());
    let handle = lock.try_acquire(key, ttl).await.unwrap().unwrap();
    assert!(lock.release(&handle).await.unwrap());
}

/// Same paused-clock contention window as the acquisition test above: the
/// extension must not complete while the internal lock is held, and its
/// new expiry must start after the contention ends (monotonic domain).
#[tokio::test(start_paused = true)]
async fn extend_starts_ttl_after_internal_lock_contention() {
    let lock = InMemoryDistributedLock::new();
    let handle = lock
        .try_acquire("contended-extension", Duration::from_secs(60))
        .await
        .expect("initial acquisition should not fail")
        .expect("initial acquisition should obtain the free key");
    let guard = lock.locks.write().await;
    let ttl = Duration::from_secs(1);
    let mut extension = Box::pin(lock.extend(&handle, ttl));

    tokio::select! {
        biased;
        result = &mut extension => {
            panic!("extension unexpectedly completed while the internal lock was held: {result:?}");
        }
        () = tokio::time::advance(Duration::from_millis(20)) => {}
    }

    let extension_must_start_at = tokio::time::Instant::now();
    drop(guard);
    assert!(
        extension
            .await
            .expect("contended extension should not fail"),
        "the current owner should retain the lock while extending"
    );
    let expires_at = lock
        .locks
        .read()
        .await
        .get(&handle.key)
        .expect("extended lock should remain stored")
        .expires_at;
    let expected_not_before = extension_must_start_at
        .checked_add(ttl)
        .expect("test deadline remains representable");
    assert!(
        expires_at >= expected_not_before,
        "a successful extension must start after internal contention ends"
    );
}
