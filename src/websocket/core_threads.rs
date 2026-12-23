//! One thread with one current-thread runtime for each CPU (#2021).
//!
//! Every thread has its own listener on the same port, and the kernel spreads
//! new connections over the listeners. All threads share one server.

use std::future::Future;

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
            let _ = start.send(std::sync::Arc::clone(&runtimes));
        }
        Ok(cores)
    }

    /// Wait until every core has stopped serving, or until one fails.
    ///
    /// # Errors
    ///
    /// The first error of a core, or a core whose thread panicked.
    pub async fn served(&mut self) -> anyhow::Result<()> {
        futures_util::future::try_join_all(self.serve_results.drain(..).zip(0_u16..).map(
            |(served, index)| async move {
                served
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the thread of core {index} ended")))
            },
        ))
        .await?;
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
    start: oneshot::Receiver<std::sync::Arc<CoreRuntimes>>,
    served: oneshot::Sender<anyhow::Result<()>>,
    running: watch::Receiver<()>,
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
            let result = (self.serve)(listener).await;
            let index = self.index;
            let result = result.map_err(|error| error.context(format!("core {index} failed")));
            let _ = self.served.send(result);
            // This runtime owns its connections' tasks. A drain closes the
            // connections after the listener, so the tasks must still run.
            let _ = self.running.changed().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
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
        for panics in [false, true] {
            let turn = Arc::new(AtomicUsize::new(0));
            let failed_core = Arc::new(AtomicUsize::new(usize::MAX));
            let failing_core = Arc::clone(&failed_core);
            let mut cores = CoreThreads::start(listeners(3), move |_listener| {
                let turn = turn.fetch_add(1, Ordering::Relaxed);
                if turn == 2 {
                    let name = current_core_index().expect("a core");
                    let index = name.trim_start_matches("sf-core-").parse();
                    failing_core.store(index.expect("its index"), Ordering::Relaxed);
                }
                async move {
                    match (turn, panics) {
                        (2, false) => anyhow::bail!("injected failure"),
                        (2, true) => std::panic::resume_unwind(Box::new("injected panic")),
                        _ => std::future::pending().await,
                    }
                }
            })
            .await
            .expect("the cores start");
            let error = tokio::time::timeout(PATIENCE, cores.served())
                .await
                .expect("the wait ends")
                .expect_err("a core failed");
            let failed = failed_core.load(Ordering::Relaxed);
            let expected = if panics {
                format!("the thread of core {failed} ended")
            } else {
                format!("core {failed} failed: injected failure")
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
