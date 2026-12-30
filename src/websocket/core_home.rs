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
    #[cfg(all(test, signal_fish_repository_tests))]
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

    #[cfg(all(test, signal_fish_repository_tests))]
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
    #[cfg(all(test, signal_fish_repository_tests))]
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
        for child in [Child::Send, Child::Receive, Child::Stats] {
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

#[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "core_home_tests.rs"]
mod tests;
