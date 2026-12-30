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
            let task = home.spawn(Child::Send, async move {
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
