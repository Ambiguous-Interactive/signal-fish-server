//! One thread with one current-thread runtime for each CPU (#2021).
//!
//! Every thread has its own listener on the same port, and the kernel spreads
//! new connections over the listeners. All threads share one server.

use std::convert::Infallible;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::stream::{FuturesUnordered, TryStreamExt as _};
use futures_util::FutureExt as _;
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

use super::core_home::CoreRuntimes;

/// The threads that serve connections when `server.core_runtimes` is on.
#[derive(Debug)]
pub struct CoreThreads {
    serve_results: Vec<oneshot::Receiver<anyhow::Result<()>>>,
    /// The runtimes end when this sender drops.
    keep_running: watch::Sender<()>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl CoreThreads {
    /// Start one thread for each listener, and run `serve` on each.
    ///
    /// No thread serves before every thread has its runtime. If one cannot
    /// start, this returns its error, and the others end without serving.
    ///
    /// # Errors
    ///
    /// When a thread, its runtime or its listener cannot start.
    pub async fn start<S, F>(
        listeners: Vec<std::net::TcpListener>,
        serve: S,
    ) -> anyhow::Result<Self>
    where
        S: Fn(TcpListener) -> F + Clone + Send + 'static,
        F: Future<Output = anyhow::Result<()>> + 'static,
    {
        let (keep_running, running) = watch::channel(());
        let (polls, all_stopped) = std::sync::mpsc::channel();
        let all_stopped = Arc::new(Mutex::new(all_stopped));
        let mut cores = Self {
            serve_results: Vec::with_capacity(listeners.len()),
            keep_running,
            threads: Vec::with_capacity(listeners.len()),
        };
        let mut handles = Vec::with_capacity(listeners.len());
        let mut starts = Vec::with_capacity(listeners.len());
        for (index, listener) in (0_u16..).zip(listeners) {
            let (ready, on_ready) = oneshot::channel();
            let (start, on_start) = oneshot::channel();
            let (served, on_served) = oneshot::channel();
            let core = CoreThread {
                index,
                listener,
                serve: serve.clone(),
                ready,
                start: on_start,
                served,
                running: running.clone(),
                polls: polls.clone(),
                all_stopped: Arc::clone(&all_stopped),
            };
            let thread = std::thread::Builder::new()
                .name(format!("sf-core-{index}"))
                .spawn(move || core.run())
                .map_err(|error| anyhow::anyhow!("core {index} has no thread: {error}"))?;
            cores.threads.push(thread);
            cores.serve_results.push(on_served);
            starts.push(start);
            handles.push(
                on_ready
                    .await
                    .map_err(|_| anyhow::anyhow!("core {index} ended before it was ready"))?
                    .map_err(|error| anyhow::anyhow!("core {index} has no runtime: {error}"))?,
            );
        }
        let runtimes = CoreRuntimes::new(handles);
        for start in starts {
            // An error means that the core ended; `served` reports that.
            let _ = start.send(Arc::clone(&runtimes));
        }
        Ok(cores)
    }

    /// Wait until every core has stopped serving, or until one fails.
    ///
    /// # Errors
    ///
    /// The first error of a core, or a core whose thread panicked.
    pub async fn served(&mut self) -> anyhow::Result<()> {
        let mut ends = self
            .serve_results
            .drain(..)
            .zip(0_u16..)
            .map(|(served, index)| async move {
                served
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the thread of core {index} ended")))
            })
            .collect::<FuturesUnordered<_>>();
        // In the order in which the cores end, so that no healthy core can
        // hold back the failure of another.
        while ends.try_next().await?.is_some() {}
        Ok(())
    }

    /// End the runtimes, with every task that is still on them, and wait for
    /// their threads.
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
struct CoreThread<S> {
    index: u16,
    listener: std::net::TcpListener,
    serve: S,
    ready: oneshot::Sender<std::io::Result<Handle>>,
    start: oneshot::Receiver<Arc<CoreRuntimes>>,
    served: oneshot::Sender<anyhow::Result<()>>,
    running: watch::Receiver<()>,
    /// Every core has a clone, and drops it when it stops polling its tasks.
    polls: std::sync::mpsc::Sender<Infallible>,
    all_stopped: Arc<Mutex<std::sync::mpsc::Receiver<Infallible>>>,
}

impl<S, F> CoreThread<S>
where
    S: Fn(TcpListener) -> F,
    F: Future<Output = anyhow::Result<()>>,
{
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
        runtime.block_on(async move {
            let listener = match TcpListener::from_std(self.listener) {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = self.ready.send(Err(error));
                    return;
                }
            };
            let _ = self.ready.send(Ok(Handle::current()));
            // Without a start, another core failed.
            let Ok(runtimes) = self.start.await else {
                return;
            };
            if let Some(core) = runtimes.core(self.index) {
                runtimes.enter(core);
            }
            let index = self.index;
            let serve = AssertUnwindSafe(async { (self.serve)(listener).await });
            // A panic must not end this runtime: its connections still need it
            // until the drain has closed them, and so do timers of tasks that
            // moved to other cores. The panic hook has already reported it.
            let result = match serve.catch_unwind().await {
                Ok(result) => result.map_err(|error| error.context(format!("core {index} failed"))),
                Err(_) => Err(anyhow::anyhow!("core {index} panicked")),
            };
            let _ = self.served.send(result);
            // This runtime owns its connections' tasks. A drain closes the
            // connections after the listener, so the tasks must still run.
            let _ = self.running.changed().await;
        });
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
    use super::*;
    use std::time::Duration;

    const PATIENCE: Duration = Duration::from_secs(10);

    fn listeners(count: usize) -> Vec<std::net::TcpListener> {
        (0..count)
            .map(|_| {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
                listener.set_nonblocking(true).expect("non-blocking");
                listener
            })
            .collect()
    }

    fn current_core_index() -> Option<String> {
        super::super::core_home::current_core()
            .and(std::thread::current().name().map(str::to_owned))
    }

    /// A timer belongs to the runtime that made it, and tokio panics when a
    /// task polls one of a runtime that has ended.
    #[tokio::test]
    async fn the_end_does_not_break_the_timers_of_moved_children() {
        for (stops, serve_panics) in [(true, false), (false, false), (true, true)] {
            check_timers_of_moved_children(stops, serve_panics).await;
        }
    }

    async fn check_timers_of_moved_children(stops: bool, serve_panics: bool) {
        use super::super::core_home::{current_core, ChildError, ConnectionHome};
        use super::super::socket_child::Child;

        const CORES: usize = 4;
        let (seen, mut cores_seen) = tokio::sync::mpsc::unbounded_channel();
        let cores = CoreThreads::start(listeners(CORES), move |_listener| {
            let home = ConnectionHome::here().expect("a home");
            let (polled, on_poll) = oneshot::channel();
            let child = home.spawn(Child::Ping, async move {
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
            let _ = seen.send((current_core().expect("a core"), home, on_poll, child));
            async move {
                if serve_panics {
                    std::panic::resume_unwind(Box::new("injected panic"));
                }
                Ok(())
            }
        })
        .await
        .expect("the cores start");
        let mut children = Vec::new();
        for _ in 0..CORES {
            children.push(cores_seen.recv().await.expect("a core"));
        }
        let ids = children.iter().map(|child| child.0).collect::<Vec<_>>();
        let mut tasks = Vec::new();
        for ((_, home, on_poll, task), next) in children.into_iter().zip(ids.iter().cycle().skip(1))
        {
            on_poll.await.expect("the child has its timer");
            home.move_to(*next);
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

    /// A failed start drops the threads without a stop, on an async thread,
    /// where tokio panics when a runtime drops.
    #[tokio::test]
    async fn ended_threads_can_drop_without_a_stop() {
        let mut cores = CoreThreads::start(listeners(2), |_listener| async { Ok(()) })
            .await
            .expect("the cores start");
        cores.served().await.expect("every core serves");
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

    #[tokio::test]
    async fn each_listener_gets_its_own_core() {
        let (seen, mut cores_seen) = tokio::sync::mpsc::unbounded_channel();
        let mut cores = CoreThreads::start(listeners(3), move |_listener| {
            let seen = seen.clone();
            async move {
                let _ = seen.send(current_core_index());
                Ok(())
            }
        })
        .await
        .expect("the cores start");
        cores.served().await.expect("every core serves");
        let mut names = Vec::new();
        for _ in 0..3 {
            names.push(cores_seen.recv().await.expect("a core").expect("its name"));
        }
        names.sort();
        assert_eq!(names, ["sf-core-0", "sf-core-1", "sf-core-2"]);
        cores.stop().await;
    }

    #[tokio::test]
    async fn one_failed_core_ends_the_wait_while_the_others_still_serve() {
        // `try_join_all` can hide a failure when it waits for more than 30.
        for (count, panics) in [(3, false), (3, true), (40, false), (40, true)] {
            let mut cores = CoreThreads::start(listeners(count), move |_listener| async move {
                match (current_core_index().as_deref(), panics) {
                    (Some("sf-core-2"), false) => anyhow::bail!("injected failure"),
                    (Some("sf-core-2"), true) => {
                        std::panic::resume_unwind(Box::new("injected panic"))
                    }
                    _ => std::future::pending().await,
                }
            })
            .await
            .expect("the cores start");
            let error = tokio::time::timeout(PATIENCE, cores.served())
                .await
                .unwrap_or_else(|_| panic!("one of {count} cores failed, and the wait goes on"))
                .expect_err("a core failed");
            let expected = if panics {
                "core 2 panicked"
            } else {
                "core 2 failed: injected failure"
            };
            assert_eq!(format!("{error:#}"), expected);
        }
    }

    #[tokio::test]
    async fn a_runtime_runs_its_tasks_after_the_serve_loop_until_the_stop() {
        let (go, gone) = watch::channel(false);
        let (reply, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let mut cores = CoreThreads::start(listeners(2), move |_listener| {
            let (mut gone, reply) = (gone.clone(), reply.clone());
            async move {
                // A connection task that outlives the serve loop.
                tokio::spawn(async move {
                    let _ = gone.wait_for(|go| *go).await;
                    let _ = reply.send("after the serve loop");
                    std::future::pending::<()>().await;
                });
                Ok(())
            }
        })
        .await
        .expect("the cores start");
        cores.served().await.expect("every core serves");
        go.send_replace(true);
        for _ in 0..2 {
            let reply = tokio::time::timeout(PATIENCE, replies.recv())
                .await
                .expect("a task runs after the serve loop");
            assert_eq!(reply, Some("after the serve loop"));
        }
        tokio::time::timeout(PATIENCE, cores.stop())
            .await
            .expect("the threads end, although a task is still pending");
        assert_eq!(replies.recv().await, None, "the stop dropped every task");
    }
}
