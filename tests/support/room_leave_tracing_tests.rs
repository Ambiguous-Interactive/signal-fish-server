use super::*;
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use tracing_core::span::Current;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::{LookupSpan, Registry};

type LeaveFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

async fn paused_departure() -> (
    Arc<EnhancedGameServer>,
    PlayerId,
    mpsc::Receiver<Arc<ServerMessage>>,
    RoomEventMutationGuard,
) {
    let server = create_test_server().await;
    let player = PlayerId::new_v4();
    let (sender, receiver) = mpsc::channel(16);
    server.connect_client(player, sender).await;
    server
        .handle_join_room(
            &player,
            "trace-room".into(),
            Some("TRACE1".into()),
            "Actor".into(),
            Some(2),
            Some(true),
            None,
            None,
            None,
        )
        .await;
    let room = server.get_client_room(&player).await.expect("joined room");
    let gate = server
        .message_coordinator
        .lock_room_event_mutation(&room)
        .await;
    (server, player, receiver, gate)
}

#[derive(Clone)]
struct DepartureSpanEntries(Arc<AtomicBool>);

impl<S> tracing_subscriber::Layer<S> for DepartureSpanEntries
where
    S: tracing::Subscriber + for<'lookup> tracing_subscriber::registry::LookupSpan<'lookup>,
{
    fn on_enter(&self, id: &tracing::span::Id, context: tracing_subscriber::layer::Context<'_, S>) {
        if context
            .span(id)
            .is_some_and(|span| span.name() == "room.leave")
        {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

fn subscriber() -> tracing::Dispatch {
    tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::sink),
        ),
    )
}

/// A registry whose current-span lookup can return an ID whose stored span
/// data is already gone.
///
/// tracing-subscriber 0.3.23 `Context::lookup_current` calls `current_span()`
/// and then `span(id)`. The historical Windows panic reported exactly
/// `the subscriber should have data for the current span` from that second
/// lookup. This wrapper models the concurrent close between the two calls so
/// the regression is deterministic.
struct ClosedSpanLookupSubscriber {
    inner: Registry,
    closed: Arc<AtomicBool>,
}

impl Subscriber for ClosedSpanLookupSubscriber {
    fn register_callsite(
        &self,
        metadata: &'static Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        self.inner.register_callsite(metadata)
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.inner.new_span(span)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.inner.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.inner.record_follows_from(span, follows);
    }

    fn event(&self, event: &Event<'_>) {
        self.inner.event(event);
    }

    fn enter(&self, span: &Id) {
        self.inner.enter(span);
    }

    fn exit(&self, span: &Id) {
        self.inner.exit(span);
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.inner.clone_span(id)
    }

    fn try_close(&self, id: Id) -> bool {
        self.inner.try_close(id)
    }

    fn current_span(&self) -> Current {
        self.inner.current_span()
    }
}

impl<'a> LookupSpan<'a> for ClosedSpanLookupSubscriber {
    type Data = <Registry as LookupSpan<'a>>::Data;

    fn span_data(&'a self, id: &Id) -> Option<Self::Data> {
        if self.closed.load(Ordering::SeqCst) {
            None
        } else {
            self.inner.span_data(id)
        }
    }
}

fn closed_span_lookup_dispatch() -> (tracing::Dispatch, Arc<AtomicBool>) {
    let closed = Arc::new(AtomicBool::new(false));
    let dispatch = tracing::Dispatch::new(
        ClosedSpanLookupSubscriber {
            inner: Registry::default(),
            closed: closed.clone(),
        }
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::sink),
        ),
    );
    (dispatch, closed)
}

async fn legacy_held_span(span: tracing::Span) {
    let _guard = span.enter();
    futures_util::future::pending::<()>().await;
}

/// The historical production code held `Span::enter()` across
/// `get_client_room(...).await`. When that future was dropped on another
/// worker, the guard exited the span on the wrong thread and left the
/// originating worker's current span behind. If the span data closes before
/// the next lookup, tracing-subscriber panics with the historical message.
#[cfg(debug_assertions)]
#[test]
fn legacy_span_enter_across_await_panics_the_origin_worker() {
    let (dispatch, closed) = closed_span_lookup_dispatch();
    let (send_future, receive_future) = std::sync::mpsc::sync_channel::<LeaveFuture>(1);
    let (send_retained, receive_retained) = std::sync::mpsc::sync_channel::<tracing::Span>(1);
    let (cancelled, wait_for_cancellation) = std::sync::mpsc::sync_channel(1);
    let (finished, wait_for_finish) = std::sync::mpsc::sync_channel(1);

    let origin = std::thread::spawn({
        let dispatch = dispatch.clone();
        move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let span = tracing::info_span!("room.leave");
                let span_id = span.id().map(|id| id.into_u64());
                send_retained
                    .send(span.clone())
                    .expect("retain the span on the cancellation worker");
                let mut fut: LeaveFuture = Box::pin(legacy_held_span(span));
                let waker = futures_util::task::noop_waker();
                let mut context = std::task::Context::from_waker(&waker);
                assert!(fut.as_mut().poll(&mut context).is_pending());
                send_future.send(fut).expect("transfer paused departure");
                wait_for_cancellation
                    .recv_timeout(Duration::from_secs(5))
                    .expect("cancellation worker exits the span");
                assert_eq!(
                    tracing::Span::current().id().map(|id| id.into_u64()),
                    span_id,
                    "the legacy guard leaves its span current on the origin worker"
                );
                closed.store(true, Ordering::SeqCst);
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    tracing::info!("origin worker logs after cross-worker cancellation");
                }));
                let panic = panic.expect_err("the subscriber must reject the closed current span");
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .expect("panic payload is text");
                assert!(
                    message.contains("the subscriber should have data for the current span"),
                    "unexpected panic: {message}"
                );
            });
        }
    });

    let cancellation = std::thread::spawn(move || {
        let retained = receive_retained
            .recv_timeout(Duration::from_secs(5))
            .expect("receive retained span");
        let fut = receive_future
            .recv_timeout(Duration::from_secs(5))
            .expect("receive paused departure");
        drop(fut);
        cancelled
            .send(())
            .expect("report cross-worker cancellation");
        wait_for_finish
            .recv_timeout(Duration::from_secs(5))
            .expect("origin worker finishes its log attempt");
        drop(retained);
    });

    origin.join().expect("origin worker");
    finished.send(()).expect("origin worker finished");
    cancellation.join().expect("cancellation worker");
}

/// The repaired production path enters and exits `room.leave` within one poll.
/// Dropping its paused future on another worker must not leave a current span
/// on the polling worker.
#[tokio::test]
async fn instrumented_room_leave_does_not_panic_the_origin_worker() {
    let (server, player, _receiver, gate) = paused_departure().await;
    let (dispatch, _closed) = closed_span_lookup_dispatch();
    let mut leave: LeaveFuture = Box::pin(
        async move {
            server.leave_room_locked(&player, false).await;
        }
        .with_subscriber(dispatch.clone()),
    );
    assert!(futures_util::poll!(tokio::task::unconstrained(leave.as_mut())).is_pending());
    let current = tracing::dispatcher::with_default(&dispatch, || {
        tracing::Span::current().id().map(|id| id.into_u64())
    });
    assert_eq!(
        current, None,
        "the instrumented departure exits before yielding"
    );

    let (send_future, receive_future) = std::sync::mpsc::sync_channel::<LeaveFuture>(1);
    send_future.send(leave).expect("transfer paused departure");
    std::thread::spawn(move || drop(receive_future.recv().expect("receive paused departure")))
        .join()
        .expect("cancellation worker");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::info!("origin worker logs after instrumented cancellation");
        });
    }));
    assert!(result.is_ok(), "the repaired path leaves no current span");
    drop(gate);
}

#[tokio::test]
async fn pending_room_leave_does_not_enter_unrelated_task_context() {
    let (server, player, _receiver, gate) = paused_departure().await;
    let entries = Arc::new(AtomicBool::new(false));
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(DepartureSpanEntries(entries.clone()))
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(std::io::sink),
            ),
    );
    let mut leave = Box::pin(
        server
            .leave_room_locked(&player, false)
            .with_subscriber(dispatch.clone()),
    );
    assert!(futures_util::poll!(tokio::task::unconstrained(leave.as_mut())).is_pending());
    assert!(
        entries.load(Ordering::Relaxed),
        "the pending departure must enter room.leave while being polled"
    );
    let current = tracing::dispatcher::with_default(&dispatch, || {
        tracing::Span::current()
            .metadata()
            .map(|metadata| metadata.name())
    });
    assert_eq!(
        current, None,
        "a pending room departure leaked its trace span"
    );
    drop(leave);
    drop(gate);
}

#[tokio::test]
async fn room_leave_canceled_on_another_worker_does_not_break_logging() {
    let (server, player, _receiver, gate) = paused_departure().await;
    let dispatch = subscriber();
    let runtime = tokio::runtime::Handle::current();
    let other_runtime = runtime.clone();
    let (send_future, receive_future) = std::sync::mpsc::sync_channel::<LeaveFuture>(1);
    let (send_done, receive_done) = std::sync::mpsc::sync_channel(1);
    let origin = std::thread::spawn(move || {
        let _runtime = runtime.enter();
        let mut leave: LeaveFuture = Box::pin(
            async move {
                server.leave_room_locked(&player, false).await;
            }
            .with_subscriber(dispatch.clone()),
        );
        let waker = futures_util::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        assert!(leave.as_mut().poll(&mut context).is_pending());
        send_future
            .send(leave)
            .expect("transfer the paused departure");
        receive_done
            .recv_timeout(Duration::from_secs(5))
            .expect("other worker canceled departure");
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::info!("unrelated connection event");
            assert!(
                tracing::Span::current().id().is_none(),
                "cancellation left a stale span on the origin worker"
            );
        });
    });
    let cancellation = std::thread::spawn(move || {
        let _runtime = other_runtime.enter();
        let leave = receive_future
            .recv_timeout(Duration::from_secs(5))
            .expect("receive paused departure");
        drop(leave);
        send_done.send(()).expect("report cancellation");
    });
    cancellation.join().expect("cancellation worker");
    origin
        .join()
        .expect("origin worker must still be able to log");
    drop(gate);
}
