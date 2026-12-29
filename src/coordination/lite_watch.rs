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
    #[cfg(all(test, signal_fish_repository_tests))]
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

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "lite_watch_tests.rs"]
mod tests;
