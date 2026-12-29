use std::collections::BTreeMap;
use std::future::Future;

use tokio::sync::{watch, Mutex};
use tokio::task::{Id, JoinError, JoinSet};

use crate::protocol::{PlayerId, RoomId};

type Candidate = (RoomId, PlayerId);

pub(super) const CONCURRENCY: usize = 8;
const SWEEP_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Keep admitted cleanup jobs alive across observation timeouts and caller cancellation.
#[derive(Default)]
pub(super) struct MaintenanceWorkers {
    state: Mutex<WorkerState>,
}

#[derive(Default)]
struct WorkerState {
    tasks: JoinSet<usize>,
    candidates: BTreeMap<Id, Candidate>,
    cursor: Option<Candidate>,
}

impl WorkerState {
    /// Retire one finished worker and count only confirmed cleanup.
    fn complete(&mut self, result: Result<(Id, usize), JoinError>) -> usize {
        match result {
            Ok((id, cleaned)) => {
                self.candidates.remove(&id);
                cleaned
            }
            Err(error) => {
                let candidate = self.candidates.remove(&error.id());
                tracing::error!(?candidate, %error, "Maintenance candidate failed; retaining it for retry");
                0
            }
        }
    }
}

impl MaintenanceWorkers {
    /// Observe drain only for queues that stop new admissions during shutdown.
    async fn wait_for_drain(draining: &mut Option<watch::Receiver<bool>>) {
        match draining {
            Some(receiver) => {
                let _ = receiver.changed().await;
            }
            None => std::future::pending().await,
        }
    }

    /// Give candidate discovery and all worker waits one shared deadline.
    pub(super) fn deadline() -> Option<tokio::time::Instant> {
        crate::deadline::after(tokio::time::Instant::now(), SWEEP_WAIT)
    }

    /// Stop a read-only candidate scan when the shared observation budget expires.
    pub(super) async fn observe<T>(
        deadline: Option<tokio::time::Instant>,
        read: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            _ = crate::deadline::wait_until(deadline) => None,
            result = read => Some(result),
        }
    }

    /// Count one confirmed cleanup per successful candidate.
    pub(super) async fn run<F, Fut>(
        &self,
        candidates: Vec<Candidate>,
        deadline: Option<tokio::time::Instant>,
        draining: Option<watch::Receiver<bool>>,
        start: F,
    ) -> usize
    where
        F: Fn(Candidate) -> Fut,
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.run_counted(candidates, deadline, draining, |candidate| {
            let work = start(candidate);
            async move { usize::from(work.await) }
        })
        .await
    }

    /// Rotate scans, bound concurrency, and share one wait across the entire batch.
    /// Completed counts include previously admitted jobs observed by this sweep.
    pub(super) async fn run_counted<F, Fut>(
        &self,
        mut candidates: Vec<Candidate>,
        deadline: Option<tokio::time::Instant>,
        mut draining: Option<watch::Receiver<bool>>,
        start: F,
    ) -> usize
    where
        F: Fn(Candidate) -> Fut,
        Fut: Future<Output = usize> + Send + 'static,
    {
        let mut state = tokio::select! {
            biased;
            _ = Self::wait_for_drain(&mut draining) => return 0,
            state = self.state.lock() => state,
            _ = crate::deadline::wait_until(deadline) => return 0,
        };
        candidates.sort_unstable();
        candidates.dedup();
        if let Some(cursor) = state.cursor {
            let offset = candidates.partition_point(|candidate| *candidate <= cursor);
            candidates.rotate_left(offset);
        }
        let mut candidates = candidates.into_iter();
        let mut cleaned = 0_usize;
        loop {
            while let Some(result) = state.tasks.try_join_next_with_id() {
                cleaned = cleaned.saturating_add(state.complete(result));
            }
            if draining.as_ref().is_some_and(|receiver| *receiver.borrow())
                || deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
            {
                return cleaned;
            }
            while state.tasks.len() < CONCURRENCY {
                let Some(candidate) = candidates.next() else {
                    break;
                };
                if state
                    .candidates
                    .values()
                    .any(|running| *running == candidate)
                {
                    continue;
                }
                let task = state.tasks.spawn(start(candidate));
                state.candidates.insert(task.id(), candidate);
                state.cursor = Some(candidate);
            }
            if state.tasks.is_empty() {
                return cleaned;
            }
            tokio::select! {
                biased;
                _ = Self::wait_for_drain(&mut draining) => return cleaned,
                result = state.tasks.join_next_with_id() => {
                    if let Some(result) = result {
                        cleaned = cleaned.saturating_add(state.complete(result));
                    }
                }
                _ = crate::deadline::wait_until(deadline) => return cleaned,
            }
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "maintenance_workers_tests.rs"]
mod tests;
