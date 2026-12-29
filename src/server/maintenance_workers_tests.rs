use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::time::{timeout, Duration};

/// Build stable room/player identities for bounded-worker histories.
fn candidates(count: u128) -> Vec<Candidate> {
    (1..=count)
        .map(|id| (RoomId::from_u128(id), PlayerId::from_u128(id)))
        .collect()
}

/// Retain admitted work when its caller ends and refuse duplicate admission.
#[tokio::test(start_paused = true)]
async fn canceled_observer_retains_bounded_jobs_without_duplicate_admission() {
    let workers = Arc::new(MaintenanceWorkers::default());
    let started = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (drain, draining) = watch::channel(false);
    let observer = {
        let workers = workers.clone();
        let started = started.clone();
        let finished = finished.clone();
        let release = release.clone();
        tokio::spawn(async move {
            workers
                .run(
                    candidates(16),
                    MaintenanceWorkers::deadline(),
                    Some(draining),
                    |_| {
                        let started = started.clone();
                        let finished = finished.clone();
                        let release = release.clone();
                        async move {
                            started.fetch_add(1, Ordering::SeqCst);
                            release.acquire().await.unwrap().forget();
                            finished.fetch_add(1, Ordering::SeqCst);
                            true
                        }
                    },
                )
                .await
        })
    };
    timeout(Duration::from_secs(1), async {
        while started.load(Ordering::SeqCst) < CONCURRENCY {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    observer.abort();
    assert!(observer.await.unwrap_err().is_cancelled());
    let repeated = workers
        .run(
            candidates(16),
            MaintenanceWorkers::deadline(),
            Some(drain.subscribe()),
            |_| async {
                panic!("an observer must not duplicate or exceed the retained worker limit")
            },
        )
        .await;
    assert_eq!(repeated, 0);
    assert_eq!(started.load(Ordering::SeqCst), CONCURRENCY);
    assert_eq!(finished.load(Ordering::SeqCst), 0);
    release.add_permits(CONCURRENCY);
    assert_eq!(
        workers
            .run(
                vec![],
                MaintenanceWorkers::deadline(),
                Some(drain.subscribe()),
                |_| async { panic!("there are no new candidates") }
            )
            .await,
        CONCURRENCY
    );
    assert_eq!(finished.load(Ordering::SeqCst), CONCURRENCY);
    assert!(workers.state.lock().await.candidates.is_empty());
}

/// Give later candidates a turn before early busy rooms repeat.
#[tokio::test(start_paused = true)]
async fn bounded_scans_rotate_past_busy_candidates() {
    let workers = MaintenanceWorkers::default();
    let seen = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let (_drain, draining) = watch::channel(false);
    for _ in 0..2 {
        let seen = seen.clone();
        let cleaned = workers
            .run(
                candidates(40),
                MaintenanceWorkers::deadline(),
                Some(draining.clone()),
                move |candidate| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().insert(candidate);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        false
                    }
                },
            )
            .await;
        assert_eq!(cleaned, 0);
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        40,
        "later rooms must receive an attempt before old busy rooms repeat"
    );
}

/// Release a panicked worker slot without consuming its retry obligation.
#[tokio::test(start_paused = true)]
async fn panic_releases_candidate_for_a_later_retry() {
    let workers = MaintenanceWorkers::default();
    let (_drain, draining) = watch::channel(false);
    let cleaned = workers
        .run(
            candidates(1),
            MaintenanceWorkers::deadline(),
            Some(draining.clone()),
            |_| async { panic!("injected candidate panic") },
        )
        .await;
    assert_eq!(cleaned, 0);
    assert!(workers.state.lock().await.candidates.is_empty());
    assert_eq!(
        workers
            .run(
                candidates(1),
                MaintenanceWorkers::deadline(),
                Some(draining),
                |_| async { true }
            )
            .await,
        1
    );
}

/// Stop new drain admissions while already admitted jobs finish.
#[tokio::test(start_paused = true)]
async fn drain_stops_new_jobs_and_preserves_already_admitted_work() {
    let workers = Arc::new(MaintenanceWorkers::default());
    let release = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let (drain, draining) = watch::channel(false);
    let observer = {
        let workers = workers.clone();
        let release = release.clone();
        let started = started.clone();
        let finished = finished.clone();
        tokio::spawn(async move {
            workers
                .run(
                    candidates(16),
                    MaintenanceWorkers::deadline(),
                    Some(draining),
                    |_| {
                        let release = release.clone();
                        let started = started.clone();
                        let finished = finished.clone();
                        async move {
                            started.fetch_add(1, Ordering::SeqCst);
                            release.acquire().await.unwrap().forget();
                            finished.fetch_add(1, Ordering::SeqCst);
                            true
                        }
                    },
                )
                .await
        })
    };
    timeout(Duration::from_secs(1), async {
        while started.load(Ordering::SeqCst) < CONCURRENCY {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drain.send(true).unwrap();
    assert_eq!(observer.await.unwrap(), 0);
    assert_eq!(started.load(Ordering::SeqCst), CONCURRENCY);
    release.add_permits(CONCURRENCY);
    timeout(Duration::from_secs(1), async {
        while finished.load(Ordering::SeqCst) < CONCURRENCY {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        workers
            .run(
                candidates(16),
                MaintenanceWorkers::deadline(),
                Some(drain.subscribe()),
                |_| async { panic!("drain must not admit new cleanup") }
            )
            .await,
        CONCURRENCY
    );
}
