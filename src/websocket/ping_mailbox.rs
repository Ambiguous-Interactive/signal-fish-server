//! A one-slot mailbox from a connection's Ping ticker to its writer (#2019).
//!
//! The ticker has at most one Ping probe outstanding, so it never needs more
//! than one queued command. A tokio `mpsc` channel allocates a 32-slot block
//! when it is made (1,056 bytes for a 32-byte command) and 400 bytes of shared
//! state, for each connection. This mailbox keeps the one slot and its wakers
//! in one small allocation, with the same behavior as a one-slot bounded
//! channel:
//!
//! - [`PingMailboxSender::send`] waits until the slot is empty, and fails,
//!   returning the command, once the receiver has dropped.
//! - [`PingMailboxReceiver::recv`] returns the next command, or `None` once
//!   every sender has dropped and the slot is empty. It is cancel-safe: a
//!   command stays in the slot until a `recv` returns it. The writer polls a
//!   new `recv` each time its `select!` loops, so a poll takes one
//!   uncontended lock and registers no waiter.
//! - Dropping the receiver drops a command still in the slot, so the sender
//!   of a probe learns that no write will happen.

use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use tokio::sync::Notify;

/// State shared by a mailbox's senders and its receiver.
struct Shared<T> {
    state: Mutex<State<T>>,
    /// Wakes a waiting sender when the slot empties or the receiver drops.
    sender_wake: Notify,
}

struct State<T> {
    command: Option<T>,
    senders: usize,
    receiver_open: bool,
    /// The waker of the last `recv` that found nothing to return. A command
    /// or the last sender's drop wakes it. A stale waker (its `recv` was
    /// dropped) costs the receiving task one spurious poll.
    receiver_waker: Option<Waker>,
}

impl<T> State<T> {
    fn take_receiver_waker(&mut self) -> Option<Waker> {
        self.receiver_waker.take()
    }
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        // No code panics while it holds this lock, but a poisoned lock still
        // holds a consistent state.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Makes a mailbox with one sender and one receiver.
pub(super) fn ping_mailbox<T>() -> (PingMailboxSender<T>, PingMailboxReceiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            command: None,
            senders: 1,
            receiver_open: true,
            receiver_waker: None,
        }),
        sender_wake: Notify::new(),
    });
    (
        PingMailboxSender {
            shared: Arc::clone(&shared),
        },
        PingMailboxReceiver { shared },
    )
}

/// The sending half of a mailbox. Clones share the one slot.
pub(super) struct PingMailboxSender<T> {
    shared: Arc<Shared<T>>,
}

impl<T> PingMailboxSender<T> {
    /// Waits until the slot is empty and puts `command` in it. Returns the
    /// command as the error when the receiver has dropped. If this future is
    /// dropped before it completes, the command is dropped and the slot is
    /// unchanged.
    pub(super) async fn send(&self, command: T) -> Result<(), T> {
        loop {
            let slot_free = self.shared.sender_wake.notified();
            tokio::pin!(slot_free);
            // Register before the check, so a wake between the check and the
            // await is not lost.
            slot_free.as_mut().enable();
            {
                let mut state = self.shared.lock();
                if !state.receiver_open {
                    return Err(command);
                }
                if state.command.is_none() {
                    state.command = Some(command);
                    let receiver = state.take_receiver_waker();
                    drop(state);
                    if let Some(receiver) = receiver {
                        receiver.wake();
                    }
                    return Ok(());
                }
            }
            slot_free.await;
        }
    }
}

impl<T> Clone for PingMailboxSender<T> {
    fn clone(&self) -> Self {
        let mut state = self.shared.lock();
        state.senders = state.senders.saturating_add(1);
        drop(state);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for PingMailboxSender<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.senders = state.senders.saturating_sub(1);
        let receiver = if state.senders == 0 {
            state.take_receiver_waker()
        } else {
            None
        };
        drop(state);
        if let Some(receiver) = receiver {
            receiver.wake();
        }
    }
}

/// The receiving half of a mailbox.
pub(super) struct PingMailboxReceiver<T> {
    shared: Arc<Shared<T>>,
}

impl<T> PingMailboxReceiver<T> {
    /// Takes the next command, waiting for one. Returns `None` once every
    /// sender has dropped and the slot is empty. Cancel-safe: if this future
    /// is dropped before it completes, the slot keeps its command.
    pub(super) async fn recv(&mut self) -> Option<T> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut state = self.shared.lock();
        if let Some(command) = state.command.take() {
            drop(state);
            self.shared.sender_wake.notify_one();
            return Poll::Ready(Some(command));
        }
        if state.senders == 0 {
            return Poll::Ready(None);
        }
        // Check and register under one lock, so a command that arrives
        // after the check wakes this task.
        match &mut state.receiver_waker {
            Some(waker) if waker.will_wake(cx.waker()) => {}
            slot => *slot = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl<T> Drop for PingMailboxReceiver<T> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.receiver_open = false;
        let unread = state.command.take();
        drop(state);
        // Drop an unread command outside the lock: its own drop may wake
        // another task.
        drop(unread);
        self.shared.sender_wake.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn commands_arrive_in_order() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        for value in 0..3 {
            assert_eq!(sender.send(value).await, Ok(()));
            assert_eq!(receiver.recv().await, Some(value));
        }
    }

    #[tokio::test]
    async fn recv_waits_for_a_command() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        let receiving = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        assert_eq!(sender.send(7).await, Ok(()));
        let received = timeout(WAIT, receiving)
            .await
            .expect("recv did not wake for the command")
            .expect("the receiving task failed");
        assert_eq!(received, Some(7));
    }

    #[tokio::test]
    async fn a_second_send_waits_until_the_slot_is_empty() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        assert_eq!(sender.send(1).await, Ok(()));
        let second_sender = sender.clone();
        let mut second = tokio::spawn(async move { second_sender.send(2).await });
        let waited = timeout(Duration::from_millis(50), &mut second).await;
        assert!(waited.is_err(), "a send into a full slot must wait");
        assert_eq!(receiver.recv().await, Some(1));
        let sent = timeout(WAIT, second)
            .await
            .expect("the waiting send did not wake when the slot emptied")
            .expect("the sending task failed");
        assert_eq!(sent, Ok(()));
        assert_eq!(receiver.recv().await, Some(2));
    }

    #[tokio::test]
    async fn recv_returns_none_after_every_sender_drops() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        let clone = sender.clone();
        assert_eq!(clone.send(3).await, Ok(()));
        drop(sender);
        drop(clone);
        // A command sent before the last sender dropped is still delivered.
        assert_eq!(receiver.recv().await, Some(3));
        assert_eq!(receiver.recv().await, None);
    }

    #[tokio::test]
    async fn a_waiting_recv_wakes_when_the_last_sender_drops() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        let receiving = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        drop(sender);
        let received = timeout(WAIT, receiving)
            .await
            .expect("recv did not wake when the last sender dropped")
            .expect("the receiving task failed");
        assert_eq!(received, None);
    }

    #[tokio::test]
    async fn send_fails_after_the_receiver_drops() {
        let (sender, receiver) = ping_mailbox::<u32>();
        drop(receiver);
        assert_eq!(sender.send(4).await, Err(4));
    }

    #[tokio::test]
    async fn a_waiting_send_fails_when_the_receiver_drops() {
        let (sender, receiver) = ping_mailbox::<u32>();
        assert_eq!(sender.send(5).await, Ok(()));
        let second_sender = sender.clone();
        let second = tokio::spawn(async move { second_sender.send(6).await });
        tokio::task::yield_now().await;
        drop(receiver);
        let sent = timeout(WAIT, second)
            .await
            .expect("the waiting send did not wake when the receiver dropped")
            .expect("the sending task failed");
        assert_eq!(sent, Err(6));
    }

    #[tokio::test]
    async fn dropping_the_receiver_drops_an_unread_command() {
        let (sender, receiver) = ping_mailbox::<tokio::sync::oneshot::Sender<()>>();
        let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
        assert!(sender.send(outcome_tx).await.is_ok());
        drop(receiver);
        // The probe's sender learns that no write will happen.
        assert!(timeout(WAIT, outcome_rx)
            .await
            .expect("the unread command was not dropped")
            .is_err());
    }

    #[tokio::test]
    async fn a_cancelled_recv_keeps_the_command() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        // Cancel a recv that is waiting, as a lost `select!` branch does.
        let waited = timeout(Duration::from_millis(10), receiver.recv()).await;
        assert!(
            waited.is_err(),
            "recv returned {waited:?} from an empty slot"
        );
        assert_eq!(sender.send(8).await, Ok(()));
        // Cancel a recv that has not been polled since the command arrived.
        drop(receiver.recv());
        assert_eq!(receiver.recv().await, Some(8));
    }

    #[tokio::test]
    async fn a_new_recv_wakes_after_a_dropped_recv_registered() {
        let (sender, mut receiver) = ping_mailbox::<u32>();
        // A recv registers its waker and is dropped, as a lost `select!`
        // branch is.
        let waited = timeout(Duration::from_millis(10), receiver.recv()).await;
        assert!(
            waited.is_err(),
            "recv returned {waited:?} from an empty slot"
        );
        let receiving = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        assert_eq!(sender.send(9).await, Ok(()));
        let received = timeout(WAIT, receiving)
            .await
            .expect("the new recv did not wake for the command")
            .expect("the receiving task failed");
        assert_eq!(received, Some(9));
    }

    #[test]
    fn the_mailbox_is_smaller_than_the_channel_it_replaces() {
        // ArcInner of the shared state, against the 1,056-byte block plus the
        // 400 bytes of channel state of a one-slot tokio channel of a 32-byte
        // command.
        let size = std::mem::size_of::<Shared<[u64; 4]>>() + 2 * std::mem::size_of::<usize>();
        assert!(size <= 256, "the mailbox holds {size} bytes");
    }
}
