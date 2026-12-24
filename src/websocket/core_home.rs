//! Runs a connection's tasks on one core, and moves them between runtimes (#2021).
//!
//! The process has one shared runtime, whose threads steal work from each
//! other, and one current-thread runtime per core. A message to several players
//! is cheapest when the whole room is on one core: then no other thread has to
//! wake up, and the messages that wait for one player go out in fewer writes.
//! On a server with two CPUs, such a message took 9%, 14% and 20% less CPU time
//! in rooms of three, four and eight players, but no less in a room of two
//! (#2021). And a room with a core cannot use another CPU that is free. So every
//! connection starts on the shared runtime, and a room gets a core when it is
//! large enough. All its connections then move there while they are live.
//!
//! - Each child task of a connection runs inside a [`ChildRunner`]. An `async`
//!   task is plain data between two polls, so the runner can hand it to
//!   another runtime at any time. The task does not take part in the move.
//! - [`ConnectionHome::move_to`] stores the new core and wakes every runner.
//!   Each runner then hands its task over instead of polling it.
//! - The socket follows on its own: see `CountingIo::follow_core`.
//! - [`RoomHome`] knows where one room runs. A connection moves there when it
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
//!
//! **Polls are hot, and most connections are cold.** With thousands of
//! connections, each cache line that a poll reads is a miss. So a poll looks at
//! its [`ConnectionHome`] only after a move of any connection ([`MOVES`]).

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::num::NonZeroU16;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};

use futures_util::task::AtomicWaker;
use tokio::runtime::Handle;

use super::socket_child::Child;

/// One of the process's runtimes: the one of a core, or the shared one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoreId(u16);

impl CoreId {
    /// The runtime with several threads, on which every connection starts.
    pub(crate) const SHARED: Self = Self(u16::MAX);
}

thread_local! {
    /// The core whose runtime this thread runs. All other threads count as the
    /// shared runtime.
    static CURRENT_CORE: Cell<CoreId> = const { Cell::new(CoreId::SHARED) };
    /// The home of the connection whose child task this thread is polling.
    static POLLED_CHILD_HOME: RefCell<Option<Arc<ConnectionHome>>> =
        const { RefCell::new(None) };
}

/// Keeps a value that every poll reads apart from values that threads write all
/// the time. Some CPUs load cache lines in pairs of 64 bytes.
#[repr(align(128))]
struct OwnCacheLines<T>(T);

/// Changes after each move of a connection, and before the wakeups of the move.
/// A runner that saw the present value has seen its home core.
static MOVES: OwnCacheLines<AtomicU32> = OwnCacheLines(AtomicU32::new(0));

/// Whether this thread polls a connection's child task on the connection's home
/// core. A move can end that during the poll.
pub(super) fn is_home_of_this_poll() -> bool {
    POLLED_CHILD_HOME.with_borrow(|home| {
        let home = home.as_ref();
        home.is_some_and(|home| home.core() == CURRENT_CORE.get())
    })
}

/// The runtime that the current thread runs.
pub(super) fn current_core() -> CoreId {
    CURRENT_CORE.get()
}

/// Mark the current thread as the one that runs the runtime of the core with
/// this index.
pub(super) fn enter_core(index: u16) {
    CURRENT_CORE.set(CoreId(index));
}

/// The runtimes of this process.
#[derive(Debug)]
pub(crate) struct CoreRuntimes {
    shared: Handle,
    cores: Box<[Handle]>,
    /// A room with this many connections gets a core.
    min_connections: NonZeroU16,
    /// For each core, the sum of [`RoomState::relay_load`] over its rooms.
    relay_loads: Mutex<Box<[u64]>>,
}

impl CoreRuntimes {
    /// The shared runtime, and those of the cores in their order. A room with
    /// `min_connections` gets a core.
    pub(crate) fn new(
        shared: Handle,
        cores: impl IntoIterator<Item = Handle>,
        min_connections: NonZeroU16,
    ) -> Arc<Self> {
        let cores = cores.into_iter().collect::<Box<[_]>>();
        Arc::new(Self {
            shared,
            relay_loads: Mutex::new(vec![0; cores.len()].into_boxed_slice()),
            cores,
            min_connections,
        })
    }

    pub(super) fn cores(&self) -> &[Handle] {
        &self.cores
    }

    /// The core with this index, if the process has it.
    #[cfg(test)]
    pub(crate) fn core(&self, index: u16) -> Option<CoreId> {
        self.cores.get(usize::from(index)).map(|_| CoreId(index))
    }

    fn handle(&self, core: CoreId) -> &Handle {
        // `SHARED` is no index.
        self.cores.get(usize::from(core.0)).unwrap_or(&self.shared)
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

    /// Give a room with this load the core with the least relay work. One lock
    /// for the choice and the claim: rooms that need a core together must not
    /// all choose the same one.
    fn claim_core(&self, load: u64) -> CoreId {
        let mut loads = self.relay_loads();
        let least = (0..).zip(loads.iter_mut()).min_by_key(|(_, load)| **load);
        least.map_or(CoreId::SHARED, |(core, least)| {
            *least = least.saturating_add(load);
            CoreId(core)
        })
    }

    /// The load of one room on `core` changed.
    fn change_load(&self, core: CoreId, before: u64, now: u64) {
        if let Some(load) = self.relay_loads().get_mut(usize::from(core.0)) {
            *load = load.saturating_sub(before).saturating_add(now);
        }
    }
}

/// Where one room's connections run.
#[derive(Debug)]
pub(crate) struct RoomHome {
    runtimes: Arc<CoreRuntimes>,
    state: Mutex<RoomState>,
}

#[derive(Debug)]
struct RoomState {
    core: CoreId,
    seats: u64,
    spectators: u64,
    /// The connections that move when the room gets a core. Empty after that.
    without_core: Vec<Weak<ConnectionHome>>,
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

impl RoomState {
    fn connections(&self) -> u64 {
        self.seats.saturating_add(self.spectators)
    }

    /// The CPU time that the room needs, in messages for each round of play.
    fn relay_load(&self) -> u64 {
        self.connections()
            .saturating_mul(self.seats.saturating_add(CONNECTION_COST))
    }

    fn count(&mut self, role: RoomRole) -> &mut u64 {
        match role {
            RoomRole::Seat => &mut self.seats,
            RoomRole::Spectator => &mut self.spectators,
        }
    }
}

impl RoomHome {
    fn new(runtimes: &Arc<CoreRuntimes>) -> Arc<Self> {
        Arc::new(Self {
            runtimes: Arc::clone(runtimes),
            state: Mutex::new(RoomState {
                core: CoreId::SHARED,
                seats: 0,
                spectators: 0,
                without_core: Vec::new(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, RoomState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count the connection, and move it to the room. With enough connections,
    /// the room first gets its core, and the others move too.
    fn enter(&self, connection: &Arc<ConnectionHome>, role: RoomRole) {
        // The last reference to a connection must not end under the lock.
        let mut others = Vec::new();
        let mut state = self.state();
        let before = state.relay_load();
        let count = state.count(role);
        *count = count.saturating_add(1);
        let now = state.relay_load();
        if state.core != CoreId::SHARED {
            self.runtimes.change_load(state.core, before, now);
        } else if state.connections() < u64::from(self.runtimes.min_connections.get()) {
            state.without_core.push(Arc::downgrade(connection));
        } else {
            state.core = self.runtimes.claim_core(now);
            let waiting = std::mem::take(&mut state.without_core);
            others.extend(waiting.iter().filter_map(Weak::upgrade));
            for other in &others {
                other.move_to(state.core);
            }
        }
        // Under the lock, so that this cannot undo a later move of the room.
        connection.move_to(state.core);
        drop(state);
        drop(others);
    }

    /// The connection stays where it is, but no longer moves with the room.
    fn leave(&self, connection: &ConnectionHome, role: RoomRole) {
        let mut state = self.state();
        let before = state.relay_load();
        let count = state.count(role);
        *count = count.saturating_sub(1);
        if state.core == CoreId::SHARED {
            state
                .without_core
                .retain(|other| !std::ptr::eq(other.as_ptr(), connection));
        } else {
            let now = state.relay_load();
            self.runtimes.change_load(state.core, before, now);
        }
    }
}

/// What one child's runner and its [`ChildTask`] tell each other.
#[derive(Debug, Default)]
struct ChildSignal {
    /// Wakes the runner. The waker of a tokio task never changes, so a runner
    /// stores it only once, and a wakeup leaves it here for the next one.
    waker: Mutex<Option<Waker>>,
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
    fn waker(&self) -> MutexGuard<'_, Option<Waker>> {
        self.waker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake_runner(&self) {
        if let Some(waker) = &*self.waker() {
            waker.wake_by_ref();
        }
    }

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

/// The runtime on which one connection's child tasks run.
#[derive(Debug)]
pub(crate) struct ConnectionHome {
    runtimes: Arc<CoreRuntimes>,
    core: AtomicU16,
    children: ChildSignals,
    /// The room that the connection is in, and what it does there.
    room: Mutex<Option<(Arc<RoomHome>, RoomRole)>>,
}

/// A connection that ends leaves its room.
impl Drop for ConnectionHome {
    fn drop(&mut self) {
        self.leave_room();
    }
}

impl ConnectionHome {
    pub(crate) fn new(runtimes: Arc<CoreRuntimes>, core: CoreId) -> Arc<Self> {
        Arc::new(Self {
            runtimes,
            core: AtomicU16::new(core.0),
            children: ChildSignals::default(),
            room: Mutex::new(None),
        })
    }

    /// Move to the room that the connection enters. The first connection of a
    /// room makes the room's home.
    pub(crate) fn enter_room(self: &Arc<Self>, home: &mut Option<Arc<RoomHome>>, role: RoomRole) {
        let mut room = self.room.lock().unwrap_or_else(PoisonError::into_inner);
        let home = home.get_or_insert_with(|| RoomHome::new(&self.runtimes));
        if let Some((old_home, old_role)) = room.take() {
            if Arc::ptr_eq(&old_home, home) && old_role == role {
                *room = Some((old_home, old_role));
                return;
            }
            // Leave the old room first, so that it does not count below.
            old_home.leave(self, old_role);
        }
        home.enter(self, role);
        *room = Some((Arc::clone(home), role));
    }

    /// Stay on this runtime, without a room.
    pub(crate) fn leave_room(&self) {
        let mut room = self.room.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((home, role)) = room.take() {
            home.leave(self, role);
        }
    }

    /// The runtime of the room that the connection is in.
    #[cfg(test)]
    pub(crate) fn room_core(&self) -> Option<CoreId> {
        let room = self.room.lock().unwrap_or_else(PoisonError::into_inner);
        room.as_ref().map(|(home, _)| home.state().core)
    }

    /// The connection's home: its children run there, or move there.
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
        MOVES.0.fetch_add(1, Ordering::AcqRel);
        // Every child, also an idle one: see the module's note on wakeups.
        for child in [Child::Send, Child::Receive, Child::Ping, Child::Stats] {
            self.signal(child).wake_runner();
        }
    }

    /// Run one child task at the connection's home. A connection starts each
    /// kind of child once.
    pub(super) fn spawn<F>(self: &Arc<Self>, child: Child, task: F) -> ChildTask
    where
        F: Future<Output = ()> + Send + 'static,
    {
        ChildRunner {
            task: Some(Box::pin(task)),
            home: Some(Arc::clone(self)),
            child,
            is_registered: false,
            seen_moves: 0,
        }
        .run_on(&self.runtimes, self.core());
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
        signal.wake_runner();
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

/// Polls one child task at its connection's home.
///
/// Every idle connection has three runners. A tokio task takes a multiple of
/// 128 bytes, and one with a future of at most 24 bytes takes only 128.
struct ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    /// Boxed, so a move hands over one pointer.
    task: Option<Pin<Box<F>>>,
    /// While the task is polled, [`POLLED_CHILD_HOME`] has it instead. A clone
    /// there would write to a cache line that other threads use.
    home: Option<Arc<ConnectionHome>>,
    child: Child,
    /// The runner's waker is in its [`ChildSignal`].
    is_registered: bool,
    /// The value of [`MOVES`] before the last look at the home.
    seen_moves: u32,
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
    fn run_on(self, runtimes: &CoreRuntimes, core: CoreId) {
        drop(runtimes.handle(core).spawn(self));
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
        if let Some(home) = &self.home {
            let signal = home.signal(self.child);
            // The waker keeps the memory of this runner's tokio task.
            drop(signal.waker().take());
            signal.report(end);
        }
    }

    /// Whether the child must go on somewhere else, and then also hands it over.
    fn follows_home(&mut self, cx: &Context<'_>) -> bool {
        let moves = MOVES.0.load(Ordering::Acquire);
        if self.is_registered && self.seen_moves == moves {
            return false;
        }
        let Some(home) = &self.home else {
            return false;
        };
        if !self.is_registered {
            // Store it before the look at the home: a move after this line
            // wakes this runner, and one before it is visible below.
            *home.signal(self.child).waker() = Some(cx.waker().clone());
            self.is_registered = true;
        }
        self.seen_moves = moves;
        let core = home.core();
        if core == current_core() {
            return false;
        }
        let runtimes = Arc::clone(&home.runtimes);
        let moved = Self {
            task: self.task.take(),
            home: self.home.take(),
            child: self.child,
            is_registered: false,
            seen_moves: 0,
        };
        moved.run_on(&runtimes, core);
        true
    }
}

impl<F> Future for ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if this.follows_home(cx) {
            return Poll::Ready(());
        }
        // Only now is the waker stored: an abort after this line wakes this
        // runner, and one before it is visible here.
        #[cfg(test)]
        if this.is_aborted() {
            this.finish(Err(ChildError::Cancelled));
            return Poll::Ready(());
        }
        let Some(task) = this.task.as_mut() else {
            return Poll::Ready(());
        };
        let mut exchange_home =
            || POLLED_CHILD_HOME.with_borrow_mut(|home| std::mem::swap(home, &mut this.home));
        exchange_home();
        let polled = std::panic::catch_unwind(AssertUnwindSafe(|| task.as_mut().poll(cx)));
        exchange_home();
        match polled {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(())) => this.finish(Ok(())),
            Err(_) => this.finish(Err(ChildError::Panicked)),
        }
        Poll::Ready(())
    }
}

#[cfg(test)]
impl<F> ChildRunner<F>
where
    F: Future<Output = ()> + Send + 'static,
{
    fn is_aborted(&self) -> bool {
        let home = self.home.as_ref();
        home.is_some_and(|home| home.signal(self.child).aborted.load(Ordering::Acquire))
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

    /// A shared runtime, and per-core runtimes on their own threads, which end
    /// with this value.
    struct TestCores {
        _shared: tokio::runtime::Runtime,
        runtimes: Arc<CoreRuntimes>,
        stop: watch::Sender<bool>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl TestCores {
        fn start(count: u16) -> Self {
            Self::start_with(count, 3)
        }

        fn start_with(count: u16, min_connections: u16) -> Self {
            let min_connections = min_connections.try_into().expect("not zero");
            let (stop, _) = watch::channel(false);
            let built = (0..count)
                .map(|_| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime")
                })
                .collect::<Vec<_>>();
            let shared = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a shared runtime");
            let cores = built.iter().map(|runtime| runtime.handle().clone());
            let runtimes = CoreRuntimes::new(shared.handle().clone(), cores, min_connections);
            let threads = built
                .into_iter()
                .zip(0..)
                .map(|(runtime, index)| {
                    let mut stopped = stop.subscribe();
                    std::thread::spawn(move || {
                        enter_core(index);
                        runtime.block_on(async move {
                            let _ = stopped.wait_for(|stop| *stop).await;
                        });
                    })
                })
                .collect();
            Self {
                _shared: shared,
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

        /// A connection that the shared runtime has just accepted.
        fn new_home(&self) -> Arc<ConnectionHome> {
            ConnectionHome::new(Arc::clone(&self.runtimes), CoreId::SHARED)
        }

        fn load(&self, index: u16) -> u64 {
            let load = self.runtimes.relay_load(self.core(index));
            load.expect("a core")
        }

        /// Run `future` on a runtime and wait for it here.
        fn run<T: Send + 'static>(
            &self,
            core: CoreId,
            future: impl Future<Output = T> + Send + 'static,
        ) -> T {
            let (done, result) = std_mpsc::channel();
            drop(self.runtimes.handle(core).spawn(async move {
                let _ = done.send(future.await);
            }));
            result.recv_timeout(PATIENCE).expect("the future ends")
        }

        fn tasks(&self) -> usize {
            let runtimes = self.runtimes.cores.iter().chain([&self.runtimes.shared]);
            runtimes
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

    fn home_of_this_poll() -> Option<CoreId> {
        is_home_of_this_poll().then(current_core)
    }

    /// A child that reports the core of each of its polls and then waits.
    fn report_core(
        polls: std_mpsc::Sender<Option<CoreId>>,
    ) -> impl Future<Output = ()> + Send + 'static {
        std::future::poll_fn(move |_| {
            let _ = polls.send(home_of_this_poll());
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
        let [first, second, third] = [0, 1, 2].map(|index| cores.core(index));
        for target in [first, third, CoreId::SHARED, second, CoreId::SHARED, first] {
            home.move_to(target);
            assert_eq!(home.core(), target);
            for _ in &children {
                assert_eq!(
                    polls.recv_timeout(PATIENCE),
                    Ok(Some(target)),
                    "an idle child must follow the move at once"
                );
            }
        }
        home.move_to(first);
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
        let accepted = cores.run(cores.core(0), async move {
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
        drop(runtime.spawn(async move {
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
                let _ = at_core.send(home_of_this_poll());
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
                let _ = at_core.send(home_of_this_poll());
                polled
            })
            .await;
            let _ = got.send(read.map(|_| byte));
        });
        home.move_to(cores.core(1));
        while moved.recv_timeout(PATIENCE).expect("a poll") != Some(cores.core(1)) {}
        cores.run(cores.core(0), async move {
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
        while moved.recv_timeout(PATIENCE).expect("a poll") != cores.core(2) {}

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
        assert_eq!(is_polling.recv_timeout(PATIENCE), Ok(cores.core(0)));
        home.move_to(cores.core(1));
        drop(release_core_2);
        while moved.recv_timeout(PATIENCE).expect("a poll") != cores.core(1) {}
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
        let (mut watched, mut played) = (None, None);
        let homes = (0..11).map(|_| cores.new_home()).collect::<Vec<_>>();
        for spectator in &homes[1..] {
            spectator.enter_room(&mut watched, RoomRole::Spectator);
        }
        assert_eq!(cores.load(0), 10 * 12, "nobody sends");
        homes[0].enter_room(&mut watched, RoomRole::Seat);
        assert_eq!(cores.load(0), 11 * 13, "one seat sends to all");
        homes[1].enter_room(&mut watched, RoomRole::Seat);
        assert_eq!(cores.load(0), 11 * 14, "a spectator that takes a seat");
        let players = (0..4).map(|_| cores.new_home()).collect::<Vec<_>>();
        for player in &players {
            player.enter_room(&mut played, RoomRole::Seat);
        }
        assert_eq!((cores.load(0), cores.load(1)), (11 * 14, 4 * 16));
        drop(homes);
        assert_eq!((cores.load(0), cores.load(1)), (0, 4 * 16));
    }

    /// The linker puts statics next to each other. The socket counters were on
    /// the same cache line, and they change with every read and write.
    #[test]
    fn a_poll_reads_no_cache_line_that_others_write() {
        assert_eq!(std::mem::align_of_val(&MOVES), 128);
        assert_eq!(std::mem::size_of_val(&MOVES), 128);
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
    /// rooms that get their cores together spread evenly, and nobody misses the
    /// move of a room.
    #[test]
    fn the_relay_load_stays_exact_while_rooms_start_and_end() {
        const THREADS: usize = 8;
        let cores = TestCores::start(4);
        let loads = || [0, 1, 2, 3].map(|index| cores.load(index));
        let enter = |home: &Arc<ConnectionHome>, room: &Mutex<Option<Arc<RoomHome>>>| {
            home.enter_room(&mut room.lock().expect("a room"), RoomRole::Seat);
        };
        let shared = Mutex::new(None);
        for _ in 0..200 {
            let homes = std::thread::scope(|scope| {
                let threads = [(); THREADS].map(|()| {
                    scope.spawn(|| {
                        let home = cores.new_home();
                        for _ in 0..25 {
                            enter(&home, &shared);
                            home.enter_room(&mut None, RoomRole::Seat);
                            assert_eq!(home.core(), CoreId::SHARED, "a room of one");
                            home.leave_room();
                            // All threads in one room are the largest load.
                            let most = (THREADS * (THREADS + 12)) as u64;
                            let loads = loads();
                            assert!(loads.iter().all(|load| *load <= most), "{loads:?}");
                        }
                        enter(&home, &shared);
                        home
                    })
                });
                threads.map(|thread| thread.join().expect("a thread"))
            });
            let room_core = homes[0].room_core();
            assert_ne!(room_core, Some(CoreId::SHARED));
            for home in &homes {
                assert_eq!(Some(home.core()), room_core, "every connection moved");
            }
            drop(homes);
            assert_eq!(loads(), [0; 4]);
            // A new room, so that the next round has the move again.
            drop(shared.lock().expect("the shared room").take());
        }

        let kept = std::thread::scope(|scope| {
            let threads = [(); THREADS].map(|()| {
                scope.spawn(|| {
                    let mut room = None;
                    [(); 3].map(|()| {
                        let home = cores.new_home();
                        home.enter_room(&mut room, RoomRole::Seat);
                        home
                    })
                })
            });
            threads.map(|thread| thread.join().expect("a thread"))
        });
        assert_eq!(loads(), [2 * 3 * 15; 4], "two rooms each");
        drop(kept);
        assert_eq!(loads(), [0; 4]);
    }

    /// Smaller rooms fill the gap that one more large room leaves between two
    /// cores, by CPU time and not by the messages alone.
    #[test]
    fn a_large_room_does_not_keep_too_many_smaller_rooms_away() {
        let cores = TestCores::start(2);
        let mut homes = Vec::new();
        let mut open_room = |players: usize| {
            let mut room = None;
            for _ in 0..players {
                let home = cores.new_home();
                home.enter_room(&mut room, RoomRole::Seat);
                homes.push(home);
            }
            homes.last().expect("a home").core()
        };
        let large = open_room(32);
        let mut near_large = 0_i32;
        for _ in 0..200 {
            near_large += if open_room(4) == large { 1 } else { -1 };
        }
        // The room of 32 is as much work as 22 rooms of four.
        assert!((20..=24).contains(&-near_large), "{near_large}");
    }

    #[test]
    fn a_room_gets_the_core_with_the_least_work_when_it_is_large_enough() {
        let cores = TestCores::start(3);
        let loads = || (cores.load(0), cores.load(1), cores.load(2));
        let homes = |count: usize| (0..count).map(|_| cores.new_home()).collect::<Vec<_>>();
        let (mut big, mut small, mut pair) = (None, None, None);
        let big_players = homes(4);
        for player in &big_players[..2] {
            player.enter_room(&mut big, RoomRole::Seat);
            assert_eq!(player.core(), CoreId::SHARED);
        }
        assert_eq!(loads(), (0, 0, 0), "two connections need no core");
        for (player, load) in big_players[2..].iter().zip([3 * 15, 4 * 16]) {
            player.enter_room(&mut big, RoomRole::Seat);
            assert_eq!(loads(), (load, 0, 0));
        }
        assert!(big_players.iter().all(|home| home.core() == cores.core(0)));
        let small_players = homes(3);
        for player in &small_players {
            player.enter_room(&mut small, RoomRole::Seat);
        }
        assert_eq!(loads(), (64, 45, 0));
        assert!(small_players
            .iter()
            .all(|home| home.core() == cores.core(1)));

        // One of the big room's players opens a room for two, and no longer
        // counts for the old room.
        big_players[0].enter_room(&mut pair, RoomRole::Seat);
        assert_eq!(big_players[0].core(), CoreId::SHARED);
        assert_eq!(loads(), (45, 45, 0));
        big_players[1].enter_room(&mut big, RoomRole::Seat);
        assert_eq!(loads(), (45, 45, 0), "the same room counts a player once");

        // A player that leaves stays on its core, and so does a room that has
        // become small.
        big_players[1].leave_room();
        assert_eq!(big_players[1].core(), cores.core(0));
        big_players[2].leave_room();
        assert_eq!(
            (big_players[3].core(), loads()),
            (cores.core(0), (13, 45, 0))
        );
        big_players[0].enter_room(&mut big, RoomRole::Spectator);
        assert_eq!(big_players[0].core(), cores.core(0));
        assert_eq!(loads(), (2 * 13, 45, 0));
        drop(small_players);
        assert_eq!(loads(), (26, 0, 0));
        drop(big_players);
        assert_eq!(loads(), (0, 0, 0));
    }

    #[test]
    fn the_smallest_room_with_a_core_is_a_setting() {
        for min_connections in 1..=4 {
            let cores = TestCores::start_with(1, min_connections);
            let mut room = None;
            let homes = [(); 5].map(|()| cores.new_home());
            for (count, home) in (1..).zip(&homes) {
                home.enter_room(&mut room, RoomRole::Seat);
                let has_core = homes[0].core() == cores.core(0);
                assert_eq!(has_core, count >= min_connections, "{count} connections");
                assert_eq!(home.core(), homes[0].core());
            }
        }
    }

    #[test]
    fn a_connection_that_left_a_small_room_does_not_move_with_it() {
        let cores = TestCores::start(1);
        let (mut room, mut other) = (None, None);
        let homes = [(); 6].map(|()| cores.new_home());
        homes[0].enter_room(&mut room, RoomRole::Seat);
        homes[1].enter_room(&mut room, RoomRole::Seat);
        homes[0].leave_room();
        homes[2].enter_room(&mut room, RoomRole::Seat);
        homes[1].enter_room(&mut other, RoomRole::Seat);
        homes[3].enter_room(&mut room, RoomRole::Seat);
        assert_eq!(cores.load(0), 0, "never more than two at a time");
        homes[4].enter_room(&mut room, RoomRole::Seat);
        let on_core = homes.each_ref().map(|home| home.core() == cores.core(0));
        assert_eq!(on_core, [false, false, true, true, true, false]);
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
        let address = cores.run(CoreId::SHARED, {
            let runtimes = Arc::clone(&cores.runtimes);
            let (homes, ends) = (Arc::clone(&homes), Arc::clone(&ends));
            async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
                let address = listener.local_addr().expect("its address");
                tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let home = ConnectionHome::new(Arc::clone(&runtimes), current_core());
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
                        let index = random % (u64::from(CORES) + 1);
                        let core = runtimes.core(index.try_into().expect("a core"));
                        home.move_to(core.unwrap_or(CoreId::SHARED));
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
        cores.run(cores.core(0), async move {
            for end in ends {
                assert_eq!(end.await, Ok(()), "a child ends with its connection");
            }
        });
    }
}
