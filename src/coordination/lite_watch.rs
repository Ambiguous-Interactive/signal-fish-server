//! A watch channel for one connection's state (#2019).
//!
//! tokio's `watch` keeps nine `Notify` wait lists in each channel, which
//! spreads the wakeups of many receivers and makes each channel about 400
//! bytes. A connection's close signal and ping probe state each have a few
//! receivers, so this channel keeps one `Notify` and is about 100 bytes. It has
//! the part of tokio's API that those channels use, with the same semantics:
//!
//! - A receiver from [`channel`] or [`Sender::subscribe`] has seen the current
//!   value.
//! - A send that changes the value gives a new version, and
//!   [`Receiver::changed`] completes for each receiver that has not seen it.
//! - When the last [`Sender`] drops, `changed` reports a version that the
//!   receiver has not seen, and after that returns [`RecvError`].
//! - [`Sender::borrow`] and [`Receiver::borrow`] hold a read lock, so a send
//!   waits until the borrow ends.

use std::{
    fmt,
    future::Future,
    ops::Deref,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, PoisonError, RwLock, RwLockReadGuard,
    },
};

use tokio::sync::Notify;

/// The low bit of [`Shared::state`] marks a channel whose senders are gone.
const CLOSED: u64 = 1;

/// Each change adds this to [`Shared::state`], above the [`CLOSED`] bit.
const VERSION_STEP: u64 = 2;

struct Shared<T> {
    value: RwLock<T>,
    /// The version (in steps of [`VERSION_STEP`]) and the [`CLOSED`] bit. A
    /// sender changes the version only while it holds the write lock.
    state: AtomicU64,
    senders: AtomicUsize,
    /// Wakes the receivers that wait in [`Receiver::changed`].
    notify: Notify,
}

impl<T> Shared<T> {
    fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn version(&self) -> u64 {
        self.state.load(Ordering::SeqCst) & !CLOSED
    }
}

/// Create a channel that holds `init`. The receiver has seen `init`.
pub(crate) fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: RwLock::new(init),
        state: AtomicU64::new(0),
        senders: AtomicUsize::new(1),
        notify: Notify::new(),
    });
    let receiver = Receiver {
        shared: Arc::clone(&shared),
        seen: 0,
    };
    (Sender { shared }, receiver)
}

/// The sending half. Clones send to the same channel; the channel closes
/// when the last clone drops.
pub(crate) struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving half. Each receiver keeps the last version it has seen.
pub(crate) struct Receiver<T> {
    shared: Arc<Shared<T>>,
    seen: u64,
}

/// Returned by [`Receiver::changed`] when every sender is gone and the
/// receiver has seen the last value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecvError(());

/// A borrow of the current value. It holds the channel's read lock, so do not
/// hold it across an `.await` or while sending on the same channel.
pub(crate) struct Ref<'a, T> {
    guard: RwLockReadGuard<'a, T>,
}

impl<T> Deref for Ref<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> Sender<T> {
    /// Change the value with `modify`. When it returns `true`, the change gets
    /// a new version and waiting receivers wake. Returns what `modify`
    /// returned. Receivers see the value only after `modify` returns.
    pub(crate) fn send_if_modified(&self, modify: impl FnOnce(&mut T) -> bool) -> bool {
        {
            let mut value = self
                .shared
                .value
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if !modify(&mut value) {
                return false;
            }
            self.shared.state.fetch_add(VERSION_STEP, Ordering::SeqCst);
        }
        self.shared.notify.notify_waiters();
        true
    }

    /// Change the value with `modify` and give it a new version.
    pub(crate) fn send_modify(&self, modify: impl FnOnce(&mut T)) {
        self.send_if_modified(|value| {
            modify(value);
            true
        });
    }

    /// Borrow the current value.
    pub(crate) fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.read(),
        }
    }

    /// A new receiver that has seen the current value.
    pub(crate) fn subscribe(&self) -> Receiver<T> {
        let guard = self.shared.read();
        let seen = self.shared.version();
        drop(guard);
        Receiver {
            shared: Arc::clone(&self.shared),
            seen,
        }
    }

    /// Whether both senders send to the same channel.
    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::SeqCst);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.shared.state.fetch_or(CLOSED, Ordering::SeqCst);
            self.shared.notify.notify_waiters();
        }
    }
}

impl<T> Receiver<T> {
    /// Borrow the current value without marking it seen.
    pub(crate) fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.read(),
        }
    }

    /// Borrow the current value and mark it seen.
    pub(crate) fn borrow_and_update(&mut self) -> Ref<'_, T> {
        let guard = self.shared.read();
        // Senders change the version only under the write lock, so this is
        // the version of the borrowed value.
        self.seen = self.shared.version();
        Ref { guard }
    }

    /// Whether the value has a version that this receiver has not seen.
    /// Returns [`RecvError`] when every sender is gone, as tokio's watch does.
    #[cfg(test)]
    pub(crate) fn has_changed(&self) -> Result<bool, RecvError> {
        let state = self.shared.state.load(Ordering::SeqCst);
        if state & CLOSED != 0 {
            return Err(RecvError(()));
        }
        Ok(state & !CLOSED != self.seen)
    }

    /// Wait for a version that this receiver has not seen, and mark it seen.
    /// Returns [`RecvError`] when every sender is gone and no unseen version
    /// is left. Cancel-safe.
    ///
    /// Not an `async fn`: one would keep a second copy of `self` in the
    /// future, which a connection's tasks hold while they wait (#2019).
    #[allow(
        clippy::manual_async_fn,
        reason = "an async fn keeps a second copy of self in its future (#2019)"
    )]
    pub(crate) fn changed(&mut self) -> impl Future<Output = Result<(), RecvError>> + '_ {
        async move {
            loop {
                // A `Notified` gets every `notify_waiters` call made after it
                // was created, so a send after the check below wakes it.
                let notified = self.shared.notify.notified();
                let state = self.shared.state.load(Ordering::SeqCst);
                let version = state & !CLOSED;
                if version != self.seen {
                    self.seen = version;
                    return Ok(());
                }
                if state & CLOSED != 0 {
                    return Err(RecvError(()));
                }
                notified.await;
            }
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            seen: self.seen,
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `RwLock`'s Debug does not wait for a held lock.
        f.debug_struct("Sender")
            .field("value", &self.shared.value)
            .field("state", &self.shared.state)
            .finish()
    }
}

impl<T: fmt::Debug> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("value", &self.shared.value)
            .field("seen", &self.seen)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{channel, RecvError, Shared};

    /// Whether `changed` completes without waiting.
    async fn changed_now<T>(receiver: &mut super::Receiver<T>) -> Option<Result<(), RecvError>> {
        tokio::time::timeout(Duration::from_millis(20), receiver.changed())
            .await
            .ok()
    }

    #[tokio::test]
    async fn a_new_receiver_has_seen_the_value() {
        let (sender, mut receiver) = channel(1);
        assert_eq!(changed_now(&mut receiver).await, None);
        sender.send_modify(|value| *value = 2);
        let mut late = sender.subscribe();
        assert_eq!(changed_now(&mut late).await, None);
        assert_eq!(*late.borrow(), 2);
        assert_eq!(changed_now(&mut receiver).await, Some(Ok(())));
        assert_eq!(*receiver.borrow(), 2);
    }

    #[tokio::test]
    async fn an_unmodified_send_gives_no_version() {
        let (sender, mut receiver) = channel(1);
        assert!(!sender.send_if_modified(|value| {
            *value = 5;
            false
        }));
        // The value changed in place, but no receiver hears of it.
        assert_eq!(changed_now(&mut receiver).await, None);
        assert_eq!(*sender.borrow(), 5);
        assert!(sender.send_if_modified(|_| true));
        assert_eq!(changed_now(&mut receiver).await, Some(Ok(())));
    }

    #[tokio::test]
    async fn borrow_and_update_marks_the_value_seen_and_borrow_does_not() {
        let (sender, mut receiver) = channel(1);
        assert_eq!(receiver.has_changed(), Ok(false));
        sender.send_modify(|value| *value = 2);
        assert_eq!(receiver.has_changed(), Ok(true));
        assert_eq!(*receiver.borrow(), 2);
        assert_eq!(receiver.has_changed(), Ok(true));
        assert_eq!(*receiver.borrow_and_update(), 2);
        assert_eq!(receiver.has_changed(), Ok(false));
        assert_eq!(changed_now(&mut receiver).await, None);
        drop(sender);
        assert_eq!(receiver.has_changed(), Err(RecvError(())));
    }

    #[tokio::test]
    async fn several_sends_make_one_change_for_a_receiver_that_waits_later() {
        let (sender, mut receiver) = channel(0);
        for value in 1..=3 {
            sender.send_modify(|current| *current = value);
        }
        assert_eq!(changed_now(&mut receiver).await, Some(Ok(())));
        assert_eq!(*receiver.borrow(), 3);
        assert_eq!(changed_now(&mut receiver).await, None);
    }

    #[tokio::test]
    async fn a_clone_keeps_what_its_source_had_seen() {
        let (sender, mut receiver) = channel(0);
        sender.send_modify(|value| *value = 1);
        let mut clone = receiver.clone();
        assert_eq!(changed_now(&mut receiver).await, Some(Ok(())));
        assert_eq!(changed_now(&mut clone).await, Some(Ok(())));
        let mut fresh = receiver.clone();
        assert_eq!(changed_now(&mut fresh).await, None);
    }

    #[tokio::test]
    async fn the_channel_closes_when_the_last_sender_drops() {
        let (sender, mut receiver) = channel(0);
        let other = sender.clone();
        assert!(sender.same_channel(&other));
        drop(sender);
        assert_eq!(changed_now(&mut receiver).await, None);
        // A change sent just before the close is reported first.
        other.send_modify(|value| *value = 9);
        drop(other);
        assert_eq!(changed_now(&mut receiver).await, Some(Ok(())));
        assert_eq!(*receiver.borrow(), 9);
        assert_eq!(changed_now(&mut receiver).await, Some(Err(RecvError(()))));
        assert_eq!(changed_now(&mut receiver).await, Some(Err(RecvError(()))));
    }

    /// Records whether it was woken.
    struct WakeFlag(std::sync::atomic::AtomicBool);

    impl std::task::Wake for WakeFlag {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Each `changed` future is parked (polled to `Pending`) before the send
    /// or the close, and the test checks that the send or the close woke it.
    /// A later poll alone would not show that: it reads the new state even
    /// when no wake came.
    #[test]
    fn a_parked_receiver_wakes_for_a_send_and_for_the_close() {
        use std::future::Future as _;
        use std::sync::atomic::Ordering;
        use std::task::{Context, Poll, Waker};

        let (sender, mut receiver) = channel(0);
        let flag = std::sync::Arc::new(WakeFlag(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(std::sync::Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        {
            let mut changed = std::pin::pin!(receiver.changed());
            assert!(changed.as_mut().poll(&mut cx).is_pending());
            assert!(!flag.0.load(Ordering::SeqCst));
            sender.send_modify(|value| *value = 4);
            assert!(
                flag.0.load(Ordering::SeqCst),
                "the send wakes the parked receiver"
            );
            assert_eq!(changed.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        }
        assert_eq!(*receiver.borrow_and_update(), 4);
        flag.0.store(false, Ordering::SeqCst);
        let mut changed = std::pin::pin!(receiver.changed());
        assert!(changed.as_mut().poll(&mut cx).is_pending());
        assert!(!flag.0.load(Ordering::SeqCst));
        drop(sender);
        assert!(
            flag.0.load(Ordering::SeqCst),
            "the close wakes the parked receiver"
        );
        assert_eq!(
            changed.as_mut().poll(&mut cx),
            Poll::Ready(Err(RecvError(())))
        );
    }

    /// `changed` creates its `Notified` before it reads the state and does
    /// not call `enable`. That is enough: tokio gives each `notify_waiters`
    /// call to every `Notified` created before it, polled or not. So a send,
    /// or the last sender's close, between the state check and the first
    /// poll still wakes the receiver. (`enable` matters only for
    /// `notify_one`, which this channel does not use.)
    #[tokio::test]
    async fn an_unpolled_notified_gets_a_send_and_the_close() {
        let (sender, receiver) = channel(0);
        let notified = receiver.shared.notify.notified();
        sender.send_modify(|value| *value = 1);
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("a send reaches a Notified created before it");
        let notified = receiver.shared.notify.notified();
        drop(sender);
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("the close reaches a Notified created before it");
    }

    #[test]
    fn debug_output_shows_the_value() {
        let (sender, receiver) = channel(4_217_u32);
        assert!(format!("{sender:?}").contains("4217"), "{sender:?}");
        assert!(format!("{receiver:?}").contains("4217"), "{receiver:?}");
    }

    #[tokio::test]
    async fn channels_of_different_senders_are_not_the_same() {
        let (first, _first_rx) = channel(0);
        let (second, _second_rx) = channel(0);
        assert!(!first.same_channel(&second));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn receivers_on_other_threads_see_every_last_value() {
        // Each receiver waits for changes until it has seen the final value.
        // A lost wakeup would leave a receiver waiting until the timeout.
        // Miri switches threads between single steps, so it needs fewer rounds.
        const LAST: u64 = if cfg!(miri) { 250 } else { 5_000 };
        let (sender, receiver) = channel(0_u64);
        let mut waiters = Vec::new();
        for _ in 0..4 {
            let mut receiver = receiver.clone();
            waiters.push(tokio::spawn(async move {
                loop {
                    if *receiver.borrow_and_update() == LAST {
                        return;
                    }
                    receiver.changed().await.unwrap();
                }
            }));
        }
        drop(receiver);
        let senders: Vec<_> = (0..2).map(|_| sender.clone()).collect();
        let writers: Vec<_> = senders
            .into_iter()
            .map(|sender| {
                tokio::spawn(async move {
                    for _ in 0..LAST {
                        sender.send_if_modified(|value| {
                            if *value < LAST {
                                *value += 1;
                                true
                            } else {
                                false
                            }
                        });
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap();
        }
        assert_eq!(*sender.borrow(), LAST);
        for waiter in waiters {
            tokio::time::timeout(Duration::from_secs(10), waiter)
                .await
                .expect("a receiver missed the last change")
                .unwrap();
        }
    }

    #[test]
    fn the_shared_state_is_far_smaller_than_tokio_watch() {
        // tokio's watch state is 352 bytes for a close request (#2019).
        let lite =
            std::mem::size_of::<Shared<Option<crate::coordination::ConnectionCloseRequest>>>();
        assert!(lite <= 112, "the shared state is {lite} bytes");
    }
}
