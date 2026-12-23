//! Runs a connection's tasks on one core, and moves them to another (#2021).
//!
//! With one current-thread runtime per core, a relayed message is cheapest when
//! the whole room is on one core. A connection learns its room only after it
//! is accepted, so it must be able to move while it is live.
//!
//! - Each child task of a connection runs inside a [`ChildRunner`]. An `async`
//!   task is plain data between two polls, so the runner can hand it to
//!   another runtime at any time. The task does not take part in the move.
//! - [`ConnectionHome::move_to`] stores the new core and wakes every runner.
//!   Each runner then hands its task over instead of polling it.
//! - The socket follows on its own: see `CountingIo::follow_core`.
//! - [`RoomHome`] is the core of one room. A connection moves there when it
//!   enters the room.
//!
//! **Why no wakeup is lost.** When the socket registers with a new I/O driver,
//! the wakers in its old registration are gone. The move wakes every runner, so
//! every child is polled at least once on the new core, and that poll leaves a
//! new waker. This needs children that poll their I/O again on every poll, as
//! plain awaits and `select!` do. A poll that a move overtakes still runs on an
//! older core, so it must leave the socket where it is: another child may
//! already have left its waker on the new core.
//!
//! **Correctness does not depend on the core.** Locks, channels, timers and
//! wakers work between runtimes. A task on another core is slower, not wrong.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use futures_util::task::AtomicWaker;
use tokio::runtime::Handle;

use super::socket_child::Child;

/// One of the process's per-core runtimes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoreId(u16);

thread_local! {
    /// The core whose runtime this thread runs.
    static CURRENT_CORE: Cell<Option<CoreId>> = const { Cell::new(None) };
    /// All cores of the process, on the threads that run one.
    static RUNTIMES: RefCell<Option<Arc<CoreRuntimes>>> = const { RefCell::new(None) };
    /// The home of the connection whose child task this thread is polling.
    static POLLED_CHILD_HOME: RefCell<Option<Arc<ConnectionHome>>> =
        const { RefCell::new(None) };
}

/// The core that is polling a connection's child task, while that core is the
/// connection's home. A move can end that during the poll.
pub(super) fn home_core_of_this_poll() -> Option<CoreId> {
    let here = CURRENT_CORE.get()?;
    POLLED_CHILD_HOME.with_borrow(|home| {
        let home = home.as_ref()?.core();
        (home == here).then_some(here)
    })
}

/// The core whose runtime the current thread runs.
pub(super) fn current_core() -> Option<CoreId> {
    CURRENT_CORE.get()
}

/// The per-core runtimes of this process.
#[derive(Debug)]
pub(crate) struct CoreRuntimes {
    handles: Box<[Handle]>,
    /// For each core, the sum of [`RoomHome::relay_load`] over its rooms.
    relay_loads: Mutex<Box<[u64]>>,
}

impl CoreRuntimes {
    /// The runtimes in core order.
    pub(crate) fn new(handles: impl IntoIterator<Item = Handle>) -> Arc<Self> {
        let handles = handles.into_iter().collect::<Box<[_]>>();
        Arc::new(Self {
            relay_loads: Mutex::new(vec![0; handles.len()].into_boxed_slice()),
            handles,
        })
    }

    /// The core with this index, if the process has it.
    pub(crate) fn core(&self, index: u16) -> Option<CoreId> {
        self.handles.get(usize::from(index)).map(|_| CoreId(index))
    }

    /// Mark the current thread as the one that runs this core's runtime.
    pub(crate) fn enter(self: &Arc<Self>, core: CoreId) {
        CURRENT_CORE.set(Some(core));
        RUNTIMES.set(Some(Arc::clone(self)));
    }

    fn handle(&self, core: CoreId) -> Option<&Handle> {
        self.handles.get(usize::from(core.0))
    }

    fn relay_loads(&self) -> MutexGuard<'_, Box<[u64]>> {
        self.relay_loads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn relay_load(&self, core: CoreId) -> Option<u64> {
        self.relay_loads().get(usize::from(core.0)).copied()
    }
}

/// The core with the least relay work, and `near` if several have it.
fn least_loaded(relay_loads: &[u64], near: CoreId) -> CoreId {
    (0..)
        .map(CoreId)
        .zip(relay_loads)
        .min_by_key(|(core, load)| (**load, *core != near))
        .map_or(near, |(core, _)| core)
}

/// The core on which one room's connections run.
#[derive(Debug)]
pub(crate) struct RoomHome {
    runtimes: Arc<CoreRuntimes>,
    core: CoreId,
    // These change only under the lock of `relay_loads`, so all always agree.
    seats: AtomicU64,
    spectators: AtomicU64,
}

/// What a connection does in its room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoomRole {
    /// Sends messages to all others, and receives.
    Seat,
    /// Only receives.
    Spectator,
}

/// What one connection costs besides its messages, as a number of messages.
///
/// A message from each seat goes to each connection, but one write carries
/// several of them in a large room. Per tick of play, a server on two cores
/// used 1 : 6.8 : 45 as much CPU time for a room of 2, 8 and 32 players
/// (#2021). This value gives 1 : 5.7 : 50; without it, the ratio is 1 : 16 :
/// 256, and one large room keeps far too many small ones off its core.
const CONNECTION_COST: u64 = 12;

impl RoomHome {
    /// The CPU time that the room needs, in messages for each round of play.
    fn relay_load(&self) -> u64 {
        let seats = self.seats.load(Ordering::Relaxed);
        let connections = seats.saturating_add(self.spectators.load(Ordering::Relaxed));
        connections.saturating_mul(seats.saturating_add(CONNECTION_COST))
    }

    fn count(&self, role: RoomRole) -> &AtomicU64 {
        match role {
            RoomRole::Seat => &self.seats,
            RoomRole::Spectator => &self.spectators,
        }
    }

    /// Change the room's connections, and its core's load with them.
    fn change(&self, relay_loads: &mut [u64], change: impl FnOnce(&Self)) {
        let before = self.relay_load();
        change(self);
        if let Some(load) = relay_loads.get_mut(usize::from(self.core.0)) {
            *load = load
                .saturating_sub(before)
                .saturating_add(self.relay_load());
        }
    }
}

/// One connection's part of its room's load, which ends when this drops.
#[derive(Debug)]
struct RoomPlace {
    room: Arc<RoomHome>,
    role: RoomRole,
}

impl RoomPlace {
    fn take(room: &Arc<RoomHome>, role: RoomRole, relay_loads: &mut [u64]) -> Self {
        room.change(relay_loads, |room| {
            room.count(role).fetch_add(1, Ordering::Relaxed);
        });
        Self {
            room: Arc::clone(room),
            role,
        }
    }
}

impl Drop for RoomPlace {
    fn drop(&mut self) {
        let mut relay_loads = self.room.runtimes.relay_loads();
        self.room.change(&mut relay_loads, |room| {
            room.count(self.role).fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// What one child's runner and its [`ChildTask`] tell each other.
#[derive(Debug, Default)]
struct ChildSignal {
    /// Wakes the runner.
    waker: AtomicWaker,
    /// How the child ended: 0 while it runs, else an [`end_code`].
    end: AtomicU8,
    /// Wakes the task that waits for the end.
    waiter: AtomicWaker,
    /// The server never aborts a child, but tests do.
    #[cfg(test)]
    aborted: AtomicBool,
}

fn end_code(end: Result<(), ChildError>) -> u8 {
    match end {
        Ok(()) => 1,
        Err(ChildError::Panicked) => 2,
        Err(ChildError::Cancelled) => 3,
    }
}

impl ChildSignal {
    fn report(&self, end: Result<(), ChildError>) {
        self.end.store(end_code(end), Ordering::Release);
        self.waiter.wake();
    }

    fn end(&self) -> Option<Result<(), ChildError>> {
        match self.end.load(Ordering::Acquire) {
            0 => None,
            1 => Some(Ok(())),
            2 => Some(Err(ChildError::Panicked)),
            _ => Some(Err(ChildError::Cancelled)),
        }
    }
}

/// One signal for each [`Child`].
#[derive(Debug, Default)]
struct ChildSignals {
    send: ChildSignal,
    receive: ChildSignal,
    ping: ChildSignal,
    stats: ChildSignal,
}

/// The core on which one connection's child tasks run.
#[derive(Debug)]
pub(crate) struct ConnectionHome {
    runtimes: Arc<CoreRuntimes>,
    core: AtomicU16,
    children: ChildSignals,
    /// The connection's place in the room that it is in.
    place: Mutex<Option<RoomPlace>>,
}

impl ConnectionHome {
    /// A home on the current core, if this thread runs one.
    pub(crate) fn here() -> Option<Arc<Self>> {
        let core = CURRENT_CORE.get()?;
        let runtimes = RUNTIMES.with_borrow(Option::clone)?;
        Some(Self::new(runtimes, core))
    }

    pub(crate) fn new(runtimes: Arc<CoreRuntimes>, core: CoreId) -> Arc<Self> {
        Arc::new(Self {
            runtimes,
            core: AtomicU16::new(core.0),
            children: ChildSignals::default(),
            place: Mutex::new(None),
        })
    }

    /// Move to the core of the room that the connection enters. The first
    /// connection of a room gives it the core with the least relay work.
    pub(crate) fn enter_room(&self, room: &mut Option<Arc<RoomHome>>, role: RoomRole) {
        let mut place = self.place.lock().unwrap_or_else(PoisonError::into_inner);
        let same_place = |place: &RoomPlace| {
            place.role == role && room.as_ref().is_some_and(|r| Arc::ptr_eq(r, &place.room))
        };
        if place.as_ref().is_some_and(same_place) {
            return;
        }
        // Leave the old room first, so that it does not count below.
        drop(place.take());
        // One lock for the choice and the claim: rooms that start together
        // must not all choose the same core.
        let mut relay_loads = self.runtimes.relay_loads();
        let room = room.get_or_insert_with(|| {
            Arc::new(RoomHome {
                core: least_loaded(&relay_loads, self.core()),
                runtimes: Arc::clone(&self.runtimes),
                seats: AtomicU64::new(0),
                spectators: AtomicU64::new(0),
            })
        });
        *place = Some(RoomPlace::take(room, role, &mut relay_loads));
        drop(relay_loads);
        drop(place);
        self.move_to(room.core);
    }

    /// Stay on this core, without a room.
    pub(crate) fn leave_room(&self) {
        let mut place = self.place.lock().unwrap_or_else(PoisonError::into_inner);
        drop(place.take());
    }

    /// The core of the room that the connection is in.
    #[cfg(test)]
    pub(crate) fn room_core(&self) -> Option<CoreId> {
        let place = self.place.lock().unwrap_or_else(PoisonError::into_inner);
        place.as_ref().map(|place| place.room.core)
    }

    /// The connection's home core.
    pub(crate) fn core(&self) -> CoreId {
        CoreId(self.core.load(Ordering::Acquire))
    }

    /// Move the connection's child tasks to `core`.
    ///
    /// Each child moves on its own, before its next poll. A child that runs now
    /// finishes its current poll first.
    pub(crate) fn move_to(&self, core: CoreId) {
        if self.core.swap(core.0, Ordering::AcqRel) == core.0 {
            return;
        }
        // Every child, also an idle one: see the module's note on wakeups.
        for child in [Child::Send, Child::Receive, Child::Ping, Child::Stats] {
            self.signal(child).waker.wake();
        }
    }

    /// Run one child task on the connection's home core. A connection starts
    /// each kind of child once.
    pub(super) fn spawn<F>(self: &Arc<Self>, child: Child, task: F) -> ChildTask
    where
        F: Future<Output = ()> + Send + 'static,
    {
        ChildRunner {
            task: Some(Box::pin(task)),
            home: Arc::clone(self),
            child,
        }
        .run_on(self.core());
        ChildTask {
            home: Arc::clone(self),
            child,
        }
    }

    fn signal(&self, child: Child) -> &ChildSignal {
        match child {
            Child::Send => &self.children.send,
            Child::Receive => &self.children.receive,
            Child::Ping => &self.children.ping,
            Child::Stats => &self.children.stats,
        }
    }
}

/// Why a child task ended without finishing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildError {
    Panicked,
    /// Aborted, or its runtime shut down.
    Cancelled,
}

impl ChildError {
    pub(super) fn is_panic(self) -> bool {
        self == Self::Panicked
    }

    pub(super) fn is_cancelled(self) -> bool {
        self == Self::Cancelled
    }
}

impl From<tokio::task::JoinError> for ChildError {
    fn from(error: tokio::task::JoinError) -> Self {
        if error.is_panic() {
            Self::Panicked
        } else {
            Self::Cancelled
        }
    }
}

/// Waits for a child task, wherever it runs. Dropping it detaches the child,
/// as with a tokio `JoinHandle`.
#[derive(Debug)]
pub(crate) struct ChildTask {
    home: Arc<ConnectionHome>,
    child: Child,
}

#[cfg(test)]
impl ChildTask {
    /// End the child at its next await.
    pub(crate) fn abort(&self) {
        let signal = self.home.signal(self.child);
        signal.aborted.store(true, Ordering::Release);
        signal.waker.wake();
    }
}

impl Future for ChildTask {
    type Output = Result<(), ChildError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let signal = self.home.signal(self.child);
        // Register first: an end after this line wakes this task, and one
        // before it is visible below.
        signal.waiter.register(cx.waker());
        signal.end().map_or(Poll::Pending, Poll::Ready)
    }
}

/// Polls one child task on its connection's home core.
///
/// Every idle connection has three runners. A tokio task takes a multiple of
/// 128 bytes, and one with a future of at most 24 bytes takes only 128.
struct ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    /// Boxed, so a move hands over one pointer.
    task: Option<Pin<Box<F>>>,
    home: Arc<ConnectionHome>,
    child: Child,
}

/// A runner that still has its task was cancelled: its runtime shut down.
impl<F> Drop for ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    fn drop(&mut self) {
        if self.task.is_some() {
            self.finish(Err(ChildError::Cancelled));
        }
    }
}

impl<F> ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    /// Continue on `core`'s runtime. If it has shut down, the runner is dropped
    /// there, and its [`ChildTask`] reports a cancelled child.
    fn run_on(self, core: CoreId) {
        let runtimes = Arc::clone(&self.home.runtimes);
        if let Some(runtime) = runtimes.handle(core) {
            drop(runtime.spawn(self));
        }
    }

    /// Drop the task, then report how it ended. The order matters: whoever
    /// waits for the child may rely on its resources being free.
    fn finish(&mut self, end: Result<(), ChildError>) {
        let task = self.task.take();
        let dropped = std::panic::catch_unwind(AssertUnwindSafe(|| drop(task)));
        let end = match dropped {
            Ok(()) => end,
            Err(_) => Err(ChildError::Panicked),
        };
        self.home.signal(self.child).report(end);
    }
}

impl<F> Future for ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        let signal = this.home.signal(this.child);
        // Register first: a move after this line wakes this runner, and one
        // before it is visible below.
        signal.waker.register(cx.waker());
        #[cfg(test)]
        if signal.aborted.load(Ordering::Acquire) {
            this.finish(Err(ChildError::Cancelled));
            return Poll::Ready(());
        }
        let home = this.home.core();
        if CURRENT_CORE.get() != Some(home) {
            let moved = ChildRunner {
                task: this.task.take(),
                home: Arc::clone(&this.home),
                child: this.child,
            };
            moved.run_on(home);
            return Poll::Ready(());
        }
        let Some(task) = this.task.as_mut() else {
            return Poll::Ready(());
        };
        let outer = POLLED_CHILD_HOME.replace(Some(Arc::clone(&this.home)));
        let polled = std::panic::catch_unwind(AssertUnwindSafe(|| task.as_mut().poll(cx)));
        POLLED_CHILD_HOME.set(outer);
        match polled {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(())) => this.finish(Ok(())),
            Err(_) => this.finish(Err(ChildError::Panicked)),
        }
        Poll::Ready(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::socket_io::CountingIo;
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc as std_mpsc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{mpsc, watch};

    const PATIENCE: Duration = Duration::from_secs(10);

    /// Per-core runtimes on their own threads, which end with this value.
    struct TestCores {
        runtimes: Arc<CoreRuntimes>,
        stop: watch::Sender<bool>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl TestCores {
        fn start(count: u16) -> Self {
            let (stop, _) = watch::channel(false);
            let built = (0..count)
                .map(|_| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime")
                })
                .collect::<Vec<_>>();
            let runtimes = CoreRuntimes::new(built.iter().map(|runtime| runtime.handle().clone()));
            let threads = built
                .into_iter()
                .zip(0..)
                .map(|(runtime, index)| {
                    let runtimes = Arc::clone(&runtimes);
                    let mut stopped = stop.subscribe();
                    std::thread::spawn(move || {
                        runtimes.enter(runtimes.core(index).expect("its own core"));
                        runtime.block_on(async move {
                            let _ = stopped.wait_for(|stop| *stop).await;
                        });
                    })
                })
                .collect();
            Self {
                runtimes,
                stop,
                threads,
            }
        }

        fn core(&self, index: u16) -> CoreId {
            self.runtimes.core(index).expect("a core")
        }

        fn home(&self, index: u16) -> Arc<ConnectionHome> {
            ConnectionHome::new(Arc::clone(&self.runtimes), self.core(index))
        }

        /// Run `future` on a core and wait for it here.
        fn run<T: Send + 'static>(
            &self,
            index: u16,
            future: impl Future<Output = T> + Send + 'static,
        ) -> T {
            let (done, result) = std_mpsc::channel();
            self.runtimes
                .handle(self.core(index))
                .expect("a runtime")
                .spawn(async move {
                    let _ = done.send(future.await);
                });
            result.recv_timeout(PATIENCE).expect("the future ends")
        }

        fn tasks(&self) -> usize {
            self.runtimes
                .handles
                .iter()
                .map(|handle| handle.metrics().num_alive_tasks())
                .sum()
        }
    }

    impl Drop for TestCores {
        fn drop(&mut self) {
            self.stop.send_replace(true);
            for thread in self.threads.drain(..) {
                let _ = thread.join();
            }
        }
    }

    /// Wait for `future` on this thread, so that a blocked core cannot hide the
    /// order of events from it.
    fn wait_off_the_cores<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime")
            .block_on(async { tokio::time::timeout(PATIENCE, future).await })
            .expect("the future ends")
    }

    /// A child that reports the core of each of its polls and then waits.
    fn report_core(
        polls: std_mpsc::Sender<Option<CoreId>>,
    ) -> impl Future<Output = ()> + Send + 'static {
        std::future::poll_fn(move |_| {
            let _ = polls.send(home_core_of_this_poll());
            Poll::Pending
        })
    }

    #[test]
    fn a_move_takes_every_idle_child_to_the_new_core() {
        let cores = TestCores::start(3);
        let home = cores.home(0);
        let (seen, polls) = std_mpsc::channel();
        let children = [Child::Send, Child::Receive, Child::Ping, Child::Stats]
            .map(|child| home.spawn(child, report_core(seen.clone())));
        for target in [0, 2, 1, 0] {
            home.move_to(cores.core(target));
            assert_eq!(home.core(), cores.core(target));
            for _ in &children {
                assert_eq!(
                    polls.recv_timeout(PATIENCE),
                    Ok(Some(cores.core(target))),
                    "an idle child must follow the move at once"
                );
            }
        }
        home.move_to(cores.core(0));
        assert!(
            polls.recv_timeout(Duration::from_millis(50)).is_err(),
            "a move to the same core wakes nobody"
        );
    }

    #[test]
    fn moves_add_no_tasks() {
        let cores = TestCores::start(2);
        let home = cores.home(0);
        let (seen, polls) = std_mpsc::channel();
        let children =
            [Child::Send, Child::Receive].map(|child| home.spawn(child, report_core(seen.clone())));
        for _ in &children {
            polls.recv_timeout(PATIENCE).expect("a first poll");
        }
        for turn in 1..=50 {
            home.move_to(cores.core(turn % 2));
            for _ in &children {
                polls.recv_timeout(PATIENCE).expect("a poll after the move");
            }
        }
        // A runner's old task ends just after its new one starts.
        for _ in 0..5_000 {
            if cores.tasks() == children.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(cores.tasks(), children.len());
    }

    /// Sets its flag when it is dropped.
    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn a_child_reports_its_end_after_moves_and_after_its_state_is_free() {
        #[derive(Clone, Copy, Debug)]
        enum End {
            Return,
            Panic,
            Abort,
        }
        for (end, expected) in [
            (End::Return, Ok(())),
            (End::Panic, Err(ChildError::Panicked)),
            (End::Abort, Err(ChildError::Cancelled)),
        ] {
            for moves in 0..3 {
                let cores = TestCores::start(3);
                let home = cores.home(0);
                let (go, mut gone) = watch::channel(false);
                let dropped = Arc::new(AtomicBool::new(false));
                let state = SetOnDrop(Arc::clone(&dropped));
                let child = home.spawn(Child::Receive, async move {
                    let _state = state;
                    let _ = gone.wait_for(|go| *go).await;
                    if matches!(end, End::Panic) {
                        std::panic::resume_unwind(Box::new("injected"));
                    }
                });
                for step in 1..=moves {
                    home.move_to(cores.core(step));
                }
                if matches!(end, End::Abort) {
                    child.abort();
                } else {
                    go.send_replace(true);
                }
                let (result, freed) = wait_off_the_cores(async move {
                    let result = child.await;
                    (result, dropped.load(Ordering::Acquire))
                });
                assert_eq!(result, expected, "{end:?} after {moves} moves");
                assert!(
                    freed,
                    "{end:?} after {moves} moves: the state is free first"
                );
            }
        }
    }

    #[test]
    fn a_child_of_a_stopped_runtime_reports_that_it_was_cancelled() {
        let cores = TestCores::start(1);
        let child = cores
            .home(0)
            .spawn(Child::Ping, std::future::pending::<()>());
        drop(cores);
        assert_eq!(wait_off_the_cores(child), Err(ChildError::Cancelled));
    }

    /// Serve one accepted stream: echo it with one child for each direction.
    fn echo(home: &Arc<ConnectionHome>, stream: TcpStream) -> [ChildTask; 2] {
        let (mut reader, mut writer) = tokio::io::split(CountingIo::following_core(stream));
        let (queue, mut queued) = mpsc::channel::<Vec<u8>>(4);
        let receive = home.spawn(Child::Receive, async move {
            let mut buffer = vec![0; 3_000];
            while let Ok(read @ 1..) = reader.read(&mut buffer).await {
                if queue.send(buffer[..read].to_vec()).await.is_err() {
                    return;
                }
            }
        });
        let send = home.spawn(Child::Send, async move {
            while let Some(bytes) = queued.recv().await {
                if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                    return;
                }
            }
            let _ = writer.shutdown().await;
        });
        [receive, send]
    }

    /// A client, and the server's side of its connection, accepted on core 0.
    fn connect(cores: &TestCores) -> (std::net::TcpStream, CountingIo<TcpStream>) {
        let (address, addresses) = std_mpsc::channel();
        let client = std::thread::spawn(move || {
            let address: std::net::SocketAddr = addresses.recv().expect("an address");
            std::net::TcpStream::connect(address).expect("a connection")
        });
        let accepted = cores.run(0, async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
            let _ = address.send(listener.local_addr().expect("its address"));
            let (stream, _) = listener.accept().await.expect("a connection");
            CountingIo::following_core(stream)
        });
        let client = client.join().expect("the client");
        client.set_read_timeout(Some(PATIENCE)).expect("a timeout");
        (client, accepted)
    }

    /// Block a core until the returned sender drops.
    fn block(cores: &TestCores, index: u16) -> std_mpsc::Sender<()> {
        let (blocked, is_blocked) = std_mpsc::channel();
        let (release, released) = std_mpsc::channel::<()>();
        let runtime = cores.runtimes.handle(cores.core(index));
        drop(runtime.expect("a runtime").spawn(async move {
            let _ = blocked.send(());
            let _ = released.recv_timeout(PATIENCE * 2);
        }));
        is_blocked.recv_timeout(PATIENCE).expect("a blocked core");
        release
    }

    #[test]
    fn a_moved_socket_does_not_need_its_old_core() {
        use std::io::{Read, Write};

        let cores = TestCores::start(2);
        let home = cores.home(0);
        let (mut client, accepted) = connect(&cores);
        let (mut reader, mut writer) = tokio::io::split(accepted);
        let (at_core, moved) = std_mpsc::channel();
        let _echo = home.spawn(Child::Receive, async move {
            let mut read = std::pin::pin!(async {
                let mut byte = [0];
                while reader.read_exact(&mut byte).await.is_ok() {
                    if writer.write_all(&byte).await.is_err() {
                        return;
                    }
                }
            });
            std::future::poll_fn(|cx| {
                let polled = read.as_mut().poll(cx);
                let _ = at_core.send(home_core_of_this_poll());
                polled
            })
            .await;
        });
        home.move_to(cores.core(1));
        while moved.recv_timeout(PATIENCE).expect("a poll") != Some(cores.core(1)) {}

        // Core 0 stops here, so its I/O driver reports no event.
        let release = block(&cores, 0);
        for sent in 0..10 {
            client.write_all(&[sent]).expect("a write");
            let mut echoed = [u8::MAX];
            client
                .read_exact(&mut echoed)
                .expect("an echo without core 0");
            assert_eq!(echoed, [sent]);
        }
        drop(release);
    }

    #[test]
    fn a_poll_from_outside_a_child_does_not_take_the_socket_away() {
        use std::io::{Read, Write};

        let cores = TestCores::start(2);
        let home = cores.home(0);
        let (mut client, accepted) = connect(&cores);
        let (mut reader, mut writer) = tokio::io::split(accepted);
        let (at_core, moved) = std_mpsc::channel();
        let (got, received) = std_mpsc::channel();
        let _receive = home.spawn(Child::Receive, async move {
            let mut byte = [0];
            let mut read = std::pin::pin!(reader.read_exact(&mut byte));
            let read = std::future::poll_fn(|cx| {
                let polled = read.as_mut().poll(cx);
                let _ = at_core.send(home_core_of_this_poll());
                polled
            })
            .await;
            let _ = got.send(read.map(|_| byte));
        });
        home.move_to(cores.core(1));
        while moved.recv_timeout(PATIENCE).expect("a poll") != Some(cores.core(1)) {}
        cores.run(0, async move {
            writer.write_all(b"w").await.expect("a write from core 0");
        });
        let mut written = [0];
        client.read_exact(&mut written).expect("the byte");
        assert_eq!(&written, b"w");
        client.write_all(b"r").expect("a write");
        let read = received
            .recv_timeout(PATIENCE)
            .expect("the child still gets its wakeup");
        assert_eq!(&read.expect("a read"), b"r");
    }

    #[test]
    fn a_poll_that_a_move_overtakes_does_not_take_the_socket_away() {
        use std::io::{Read, Write};

        let cores = TestCores::start(3);
        let home = cores.home(2);
        let (mut client, accepted) = connect(&cores);
        let (mut reader, mut writer) = tokio::io::split(accepted);
        let (at_core, moved) = std_mpsc::channel();
        let (got, received) = std_mpsc::channel();
        let _receive = home.spawn(Child::Receive, async move {
            let mut byte = [0];
            let mut read = std::pin::pin!(reader.read_exact(&mut byte));
            let read = std::future::poll_fn(|cx| {
                let polled = read.as_mut().poll(cx);
                let _ = at_core.send(current_core());
                polled
            })
            .await;
            let _ = got.send(read.map(|_| byte));
        });
        while moved.recv_timeout(PATIENCE).expect("a poll") != Some(cores.core(2)) {}

        // The reader misses the move to core 0, because core 2 is blocked.
        let release_core_2 = block(&cores, 2);
        home.move_to(cores.core(0));
        // The writer starts a poll on core 0, and the next move overtakes it.
        let (polling, is_polling) = std_mpsc::channel();
        let (go_on, may_go_on) = std_mpsc::channel::<()>();
        let mut waits = Some(may_go_on);
        let _send = home.spawn(
            Child::Send,
            std::future::poll_fn(move |cx| {
                if let Some(may_go_on) = waits.take() {
                    let _ = polling.send(current_core());
                    let _ = may_go_on.recv_timeout(PATIENCE);
                }
                Pin::new(&mut writer).poll_write(cx, b"w").map(|_| ())
            }),
        );
        assert_eq!(is_polling.recv_timeout(PATIENCE), Ok(Some(cores.core(0))));
        home.move_to(cores.core(1));
        drop(release_core_2);
        while moved.recv_timeout(PATIENCE).expect("a poll") != Some(cores.core(1)) {}
        drop(go_on);

        let mut written = [0];
        client.read_exact(&mut written).expect("the byte");
        assert_eq!(&written, b"w");
        client.write_all(b"r").expect("a write");
        let read = received
            .recv_timeout(PATIENCE)
            .expect("the reader still gets its wakeup");
        assert_eq!(&read.expect("a read"), b"r");
    }

    /// Each connection costs a fixed part and one message from each seat; a
    /// spectator sends none.
    #[test]
    fn spectators_count_only_as_receivers() {
        let cores = TestCores::start(2);
        let load = |index| {
            cores
                .runtimes
                .relay_load(cores.core(index))
                .expect("a core")
        };
        let (mut watched, mut played) = (None, None);
        let homes = (0..11).map(|_| cores.home(0)).collect::<Vec<_>>();
        for spectator in &homes[1..] {
            spectator.enter_room(&mut watched, RoomRole::Spectator);
        }
        assert_eq!(load(0), 10 * 12, "nobody sends");
        homes[0].enter_room(&mut watched, RoomRole::Seat);
        assert_eq!(load(0), 11 * 13, "one seat sends to all");
        homes[1].enter_room(&mut watched, RoomRole::Seat);
        assert_eq!(load(0), 11 * 14, "a spectator that takes a seat");
        let players = (0..4).map(|_| cores.home(1)).collect::<Vec<_>>();
        for player in &players {
            player.enter_room(&mut played, RoomRole::Seat);
        }
        assert_eq!((load(0), load(1)), (11 * 14, 4 * 16));
        drop(homes);
        assert_eq!((load(0), load(1)), (0, 4 * 16));
    }

    #[test]
    fn a_runner_fits_the_smallest_tokio_task() {
        fn runner_bytes<F>(_task: &F) -> usize
        where
            F: Future<Output = ()> + Send + 'static,
        {
            std::mem::size_of::<ChildRunner<F>>()
        }
        let large = [0_u8; 1_000];
        let bytes = runner_bytes(&async move {
            std::future::pending::<()>().await;
            std::hint::black_box(&large);
        });
        assert!(
            bytes <= 24,
            "a runner is {bytes} bytes: a task takes 256 bytes"
        );
    }

    /// Rooms that start and end at the same time leave an exact load behind,
    /// and rooms that start together spread evenly.
    #[test]
    fn the_relay_load_stays_exact_while_rooms_start_and_end() {
        const THREADS: usize = 8;
        let cores = TestCores::start(4);
        let loads = || {
            [0, 1, 2, 3].map(|index| {
                let load = cores.runtimes.relay_load(cores.core(index));
                load.expect("a core")
            })
        };
        let shared = Mutex::new(None);
        let kept = std::thread::scope(|scope| {
            let threads = [(); THREADS].map(|()| {
                scope.spawn(|| {
                    let home = cores.home(0);
                    for _ in 0..5_000 {
                        home.enter_room(
                            &mut shared.lock().expect("the shared room"),
                            RoomRole::Seat,
                        );
                        home.enter_room(&mut None, RoomRole::Seat);
                        home.leave_room();
                        let loads = loads();
                        // All threads in one room are the largest load.
                        let most = (THREADS * (THREADS + 12)) as u64;
                        assert!(loads.iter().all(|load| *load <= most), "{loads:?}");
                    }
                    home
                })
            });
            threads.map(|thread| thread.join().expect("a thread"))
        });
        assert_eq!(loads(), [0; 4]);
        std::thread::scope(|scope| {
            for home in &kept {
                scope.spawn(|| home.enter_room(&mut None, RoomRole::Seat));
            }
        });
        assert_eq!(loads(), [2 * 13; 4], "two rooms each");
    }

    /// Small rooms fill the gap that one more large room leaves between two
    /// cores, by CPU time and not by the messages alone.
    #[test]
    fn a_large_room_does_not_keep_too_many_small_rooms_away() {
        let cores = TestCores::start(2);
        let (mut large, mut homes) = (None, Vec::new());
        for _ in 0..32 {
            let home = cores.home(0);
            home.enter_room(&mut large, RoomRole::Seat);
            homes.push(home);
        }
        let mut pairs = [0_u32; 2];
        for _ in 0..200 {
            let mut room = None;
            for _ in 0..2 {
                let home = cores.home(0);
                home.enter_room(&mut room, RoomRole::Seat);
                homes.push(home);
            }
            let core = homes.last().expect("a home").core();
            pairs[usize::from(core == cores.core(1))] += 1;
        }
        // The room of 32 needs the CPU time of about 45 pairs.
        let ahead = pairs[1] - pairs[0];
        assert!((40..=60).contains(&ahead), "{pairs:?}");
    }

    #[test]
    fn a_new_room_goes_to_the_core_with_the_least_relay_work() {
        let cores = TestCores::start(3);
        let load = |index| {
            cores
                .runtimes
                .relay_load(cores.core(index))
                .expect("a core")
        };
        let enter = |room: &mut Option<Arc<RoomHome>>, count: usize| {
            (0..count)
                .map(|_| {
                    let home = cores.home(1);
                    home.enter_room(room, RoomRole::Seat);
                    home
                })
                .collect::<Vec<_>>()
        };
        let (mut big, mut small, mut next) = (None, None, None);
        // All cores are free, so the first room stays where its player is.
        let big_players = enter(&mut big, 4);
        assert_eq!((load(0), load(1), load(2)), (0, 64, 0));
        let small_players = enter(&mut small, 2);
        assert_eq!((load(0), load(1), load(2)), (28, 64, 0));
        assert!(small_players
            .iter()
            .all(|home| home.core() == cores.core(0)));

        // One of the big room's players opens a room. The player does not
        // count for the old room any more, but 45 is still more than 0.
        big_players[0].enter_room(&mut next, RoomRole::Seat);
        assert_eq!(big_players[0].core(), cores.core(2));
        assert_eq!((load(0), load(1), load(2)), (28, 45, 13));
        big_players[0].enter_room(&mut next, RoomRole::Seat);
        assert_eq!(load(2), 13, "the same room counts a player once");

        // A player that leaves stays on its core, without a room.
        big_players[0].leave_room();
        assert_eq!(big_players[0].core(), cores.core(2));
        drop(small_players);
        assert_eq!((load(0), load(1), load(2)), (0, 45, 0));
        drop(big_players);
        assert_eq!((load(0), load(1), load(2)), (0, 0, 0));
    }

    /// Byte `index` of connection `connection`'s stream.
    fn stream_byte(connection: usize, index: usize) -> u8 {
        let mixed = index.wrapping_mul(2_654_435_761).wrapping_add(connection) >> 11;
        u8::try_from(mixed & 0xff).expect("one byte")
    }

    /// Stream `total` bytes through the echo and check each one.
    async fn check_echo(
        address: std::net::SocketAddr,
        connection: usize,
        total: usize,
    ) -> io::Result<()> {
        let (mut reader, mut writer) = TcpStream::connect(address).await?.into_split();
        let sent = tokio::spawn(async move {
            let mut next = 0;
            while next < total {
                let end = total.min(next + 1 + (next * 7 + connection) % 5_000);
                let chunk = (next..end)
                    .map(|index| stream_byte(connection, index))
                    .collect::<Vec<_>>();
                writer.write_all(&chunk).await?;
                next = end;
                if next % 11 == 0 {
                    // Let the echo go idle, so that some moves find it parked.
                    tokio::time::sleep(Duration::from_micros(300)).await;
                }
            }
            writer.shutdown().await
        });
        let mut buffer = vec![0; 8_192];
        let mut received = 0;
        loop {
            let read = tokio::time::timeout(PATIENCE, reader.read(&mut buffer))
                .await
                .map_err(|_| io::Error::other(format!("no data after byte {received}")))??;
            if read == 0 {
                break;
            }
            for byte in &buffer[..read] {
                if *byte != stream_byte(connection, received) {
                    return Err(io::Error::other(format!("wrong byte {received}")));
                }
                received += 1;
            }
        }
        sent.await??;
        if received == total {
            Ok(())
        } else {
            Err(io::Error::other(format!("{received} of {total} bytes")))
        }
    }

    #[test]
    fn live_connections_keep_every_byte_during_random_moves() {
        const CORES: u16 = 4;
        const CONNECTIONS: usize = 32;
        const BYTES: usize = 1 << 20;
        let cores = TestCores::start(CORES);
        let homes = Arc::new(Mutex::new(Vec::<Arc<ConnectionHome>>::new()));
        let ends = Arc::new(Mutex::new(Vec::<ChildTask>::new()));
        let address = cores.run(0, {
            let runtimes = Arc::clone(&cores.runtimes);
            let (homes, ends) = (Arc::clone(&homes), Arc::clone(&ends));
            async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
                let address = listener.local_addr().expect("its address");
                tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let core = current_core().expect("a per-core runtime");
                        let home = ConnectionHome::new(Arc::clone(&runtimes), core);
                        let children = echo(&home, stream);
                        homes.lock().expect("homes").push(home);
                        ends.lock().expect("ends").extend(children);
                    }
                });
                address
            }
        });

        let stop = Arc::new(AtomicBool::new(false));
        let moves = Arc::new(AtomicUsize::new(0));
        let mover = std::thread::spawn({
            let (stop, moves, homes) = (Arc::clone(&stop), Arc::clone(&moves), Arc::clone(&homes));
            let runtimes = Arc::clone(&cores.runtimes);
            move || {
                let mut random = 0x9e37_79b9_7f4a_7c15_u64;
                while !stop.load(Ordering::Acquire) {
                    for home in homes.lock().expect("homes").iter() {
                        random ^= random << 13;
                        random ^= random >> 7;
                        random ^= random << 17;
                        let index = u16::try_from(random % u64::from(CORES)).expect("a core");
                        home.move_to(runtimes.core(index).expect("a core"));
                        moves.fetch_add(1, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        });

        let clients = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let results = clients.block_on(async {
            let streams = (0..CONNECTIONS)
                .map(|connection| tokio::spawn(check_echo(address, connection, BYTES)))
                .collect::<Vec<_>>();
            let mut results = Vec::new();
            for stream in streams {
                results.push(
                    stream
                        .await
                        .expect("a client")
                        .map_err(|error| error.to_string()),
                );
            }
            results
        });
        stop.store(true, Ordering::Release);
        mover.join().expect("the mover");
        assert_eq!(results, vec![Ok(()); CONNECTIONS]);
        assert!(
            moves.load(Ordering::Relaxed) > CONNECTIONS,
            "connections moved"
        );
        let ends = std::mem::take(&mut *ends.lock().expect("ends"));
        assert_eq!(ends.len(), CONNECTIONS * 2);
        cores.run(0, async move {
            for end in ends {
                assert_eq!(end.await, Ok(()), "a child ends with its connection");
            }
        });
    }
}
