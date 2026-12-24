//! One thread with one current-thread runtime for each CPU (#2021).
//!
//! The shared runtime accepts and serves every connection. These threads run
//! only the rooms that are large enough for a core of their own; see
//! `core_home`.

use std::convert::Infallible;
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use super::core_home::{self, CoreRuntimes};

/// The threads that run the larger rooms when `server.core_runtimes` is on.
#[derive(Debug)]
pub struct CoreThreads {
    runtimes: Arc<CoreRuntimes>,
    /// The runtimes end when this sender drops.
    keep_running: watch::Sender<()>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl CoreThreads {
    /// Start `count` threads. The runtime of the caller is the shared one. A
    /// room gets a core when it has `min_connections`.
    ///
    /// # Errors
    ///
    /// When a thread or its runtime cannot start. The others then end.
    pub async fn start(count: NonZeroUsize, min_connections: NonZeroU16) -> anyhow::Result<Self> {
        let (keep_running, running) = watch::channel(());
        let (polls, all_stopped) = std::sync::mpsc::channel();
        let all_stopped = Arc::new(Mutex::new(all_stopped));
        let mut threads = Vec::with_capacity(count.get());
        let mut handles = Vec::with_capacity(count.get());
        for index in (0_u16..).take(count.get()) {
            let (ready, on_ready) = oneshot::channel();
            let core = CoreThread {
                index,
                ready,
                running: running.clone(),
                polls: polls.clone(),
                all_stopped: Arc::clone(&all_stopped),
            };
            let thread = std::thread::Builder::new()
                .name(format!("sf-core-{index}"))
                .spawn(move || core.run())
                .map_err(|error| anyhow::anyhow!("core {index} has no thread: {error}"))?;
            threads.push(thread);
            handles.push(
                on_ready
                    .await
                    .map_err(|_| anyhow::anyhow!("core {index} ended before it was ready"))?
                    .map_err(|error| anyhow::anyhow!("core {index} has no runtime: {error}"))?,
            );
        }
        Ok(Self {
            runtimes: CoreRuntimes::new(Handle::current(), handles, min_connections),
            keep_running,
            threads,
        })
    }

    pub(crate) fn runtimes(&self) -> &Arc<CoreRuntimes> {
        &self.runtimes
    }

    /// The runtimes of the cores, for example for their metrics.
    #[must_use]
    pub fn handles(&self) -> &[Handle] {
        self.runtimes.cores()
    }

    /// End the runtimes, with every task that is still on them, and wait for
    /// their threads.
    ///
    /// Close the connections first. One that left its core can still have a
    /// timer of that runtime, and its task fails if it uses the timer later.
    pub async fn stop(self) {
        drop(self.keep_running);
        let threads = self.threads;
        let joined = tokio::task::spawn_blocking(move || {
            for thread in threads {
                // The panic hook has already reported a panic.
                let _ = thread.join();
            }
        });
        if let Err(error) = joined.await {
            tracing::warn!(%error, "Could not wait for the core threads");
        }
    }
}

/// What one core's thread needs.
struct CoreThread {
    index: u16,
    ready: oneshot::Sender<std::io::Result<Handle>>,
    running: watch::Receiver<()>,
    /// Every core has a clone, and drops it when it stops polling its tasks.
    polls: std::sync::mpsc::Sender<Infallible>,
    all_stopped: Arc<Mutex<std::sync::mpsc::Receiver<Infallible>>>,
}

impl CoreThread {
    fn run(mut self) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = self.ready.send(Err(error));
                return;
            }
        };
        core_home::enter_core(self.index);
        let _ = self.ready.send(Ok(runtime.handle().clone()));
        // The sender never sends. An error means that it is gone.
        let _ = runtime.block_on(self.running.changed());
        // A task that moved can hold a timer of another core's runtime, and
        // panics if it polls the timer after that runtime ended. So wait until
        // no core polls any more: then the last sender is gone.
        drop(self.polls);
        let all_stopped = self.all_stopped.lock();
        let _ = all_stopped.unwrap_or_else(PoisonError::into_inner).recv();
        drop(runtime);
    }
}

#[cfg(test)]
mod tests {
    use super::super::core_home::{ChildError, ConnectionHome, CoreId};
    use super::super::socket_child::Child;
    use super::*;
    use std::time::Duration;

    const PATIENCE: Duration = Duration::from_secs(10);

    async fn start(count: usize) -> (CoreThreads, Vec<CoreId>) {
        let count = NonZeroUsize::new(count).expect("a core");
        let cores = CoreThreads::start(count, NonZeroU16::MIN).await;
        let cores = cores.expect("the cores start");
        let ids = (0..).map_while(|index| cores.runtimes().core(index));
        let ids = ids.collect();
        (cores, ids)
    }

    /// A timer belongs to the runtime that made it, and tokio panics when a
    /// task polls one of a runtime that has ended.
    #[tokio::test]
    async fn the_end_does_not_break_the_timers_of_moved_children() {
        for stops in [true, false] {
            let (cores, ids) = start(4).await;
            let mut tasks = Vec::new();
            for (index, core) in ids.iter().enumerate() {
                let home = ConnectionHome::new(Arc::clone(cores.runtimes()), *core);
                let (polled, on_poll) = oneshot::channel();
                let task = home.spawn(Child::Ping, async move {
                    let mut timer = Box::pin(tokio::time::sleep(Duration::from_secs(5)));
                    let mut polled = Some(polled);
                    while futures_util::poll!(&mut timer).is_pending() {
                        if let Some(polled) = polled.take() {
                            let _ = polled.send(());
                        }
                        // Many polls run between two looks at the stop signal.
                        std::thread::sleep(Duration::from_millis(1));
                        tokio::task::yield_now().await;
                    }
                });
                on_poll.await.expect("the child has its timer");
                home.move_to(ids[(index + 1) % ids.len()]);
                tasks.push(task);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            for task in &mut tasks {
                let end = futures_util::poll!(task);
                assert!(end.is_pending(), "a child must not end before its cores");
            }
            if stops {
                cores.stop().await;
            } else {
                drop(cores);
            }
            for task in tasks {
                let end = tokio::time::timeout(PATIENCE, task).await;
                assert_eq!(end, Ok(Err(ChildError::Cancelled)), "stops: {stops}");
            }
        }
    }

    /// A failed start drops the threads without a stop, on an async thread,
    /// where tokio panics when a runtime drops.
    #[tokio::test]
    async fn ended_threads_can_drop_without_a_stop() {
        let (mut cores, _) = start(2).await;
        drop(std::mem::replace(
            &mut cores.keep_running,
            watch::channel(()).0,
        ));
        let ended = async {
            while !cores
                .threads
                .iter()
                .all(std::thread::JoinHandle::is_finished)
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ended = tokio::time::timeout(PATIENCE, ended).await;
        ended.expect("the threads end");
        drop(cores);
    }

    /// Each core has its own thread, which knows its core and runs its tasks
    /// until the stop.
    #[tokio::test]
    async fn every_core_runs_its_tasks_on_its_own_thread_until_the_stop() {
        let (cores, ids) = start(3).await;
        assert_eq!(core_home::current_core(), CoreId::SHARED);
        let mut tasks = Vec::new();
        for (index, core) in ids.into_iter().enumerate() {
            let home = ConnectionHome::new(Arc::clone(cores.runtimes()), core);
            let (seen, on_seen) = oneshot::channel();
            tasks.push(home.spawn(Child::Send, async move {
                let thread = std::thread::current().name().map(str::to_owned);
                let _ = seen.send((thread, core_home::current_core()));
                std::future::pending::<()>().await;
            }));
            let seen = tokio::time::timeout(PATIENCE, on_seen).await;
            let seen = seen.expect("the task runs").expect("its thread");
            assert_eq!(seen, (Some(format!("sf-core-{index}")), core));
        }
        tokio::time::timeout(PATIENCE, cores.stop())
            .await
            .expect("the threads end, although their tasks are pending");
        for task in tasks {
            assert_eq!(task.await, Err(ChildError::Cancelled));
        }
    }
}
