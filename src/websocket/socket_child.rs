//! The child tasks of one connection, and the runtime that each runs on.
//!
//! Without per-core runtimes, a child is a plain tokio task. With them, it runs
//! on its connection's home core (see `core_home`).

use std::future::Future;

use crate::server::{ClientLifecycle, EnhancedGameServer};

/// A connection's child tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Child {
    Send,
    Receive,
    Ping,
    Stats,
}

#[cfg(not(all(feature = "core-runtimes", unix)))]
mod plain {
    use super::{Child, ClientLifecycle, EnhancedGameServer, Future};

    /// Waits for a child task. Dropping it detaches the child.
    pub(in crate::websocket) type ChildHandle = tokio::task::JoinHandle<()>;
    pub(in crate::websocket) type ChildError = tokio::task::JoinError;

    /// Starts the child tasks of one connection.
    pub(in crate::websocket) struct ChildSpawner;

    impl ChildSpawner {
        pub(in crate::websocket) fn new(
            _server: &EnhancedGameServer,
            _lifecycle: &ClientLifecycle,
        ) -> Self {
            Self
        }

        pub(in crate::websocket) fn spawn<F>(&self, _child: Child, task: F) -> ChildHandle
        where
            F: Future<Output = ()> + Send + 'static,
        {
            tokio::spawn(task)
        }
    }
}
#[cfg(not(all(feature = "core-runtimes", unix)))]
pub(super) use plain::{ChildError, ChildHandle, ChildSpawner};

#[cfg(all(feature = "core-runtimes", unix))]
mod movable {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use super::{Child, ClientLifecycle, EnhancedGameServer, Future};
    use crate::websocket::core_home::{current_core, ChildTask, ConnectionHome};

    pub(in crate::websocket) use crate::websocket::core_home::ChildError;

    /// Waits for a child task, wherever it runs. Dropping it detaches the child.
    #[derive(Debug)]
    pub(in crate::websocket) enum ChildHandle {
        /// The server does not run per-core runtimes.
        Plain(tokio::task::JoinHandle<()>),
        AtHome(ChildTask),
    }

    impl ChildHandle {
        #[cfg(all(test, signal_fish_repository_tests))]
        pub(in crate::websocket) fn abort(&self) {
            match self {
                Self::Plain(task) => task.abort(),
                Self::AtHome(task) => task.abort(),
            }
        }
    }

    impl Future for ChildHandle {
        type Output = Result<(), ChildError>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match &mut *self {
                Self::Plain(task) => Pin::new(task).poll(cx).map_err(ChildError::from),
                Self::AtHome(task) => Pin::new(task).poll(cx),
            }
        }
    }

    /// Starts the child tasks of one connection.
    pub(in crate::websocket) struct ChildSpawner {
        home: Option<Arc<ConnectionHome>>,
    }

    impl ChildSpawner {
        /// With per-core runtimes, the connection starts at home on the current
        /// runtime. The lifecycle keeps the home, so that a room can move it.
        pub(in crate::websocket) fn new(
            server: &EnhancedGameServer,
            lifecycle: &ClientLifecycle,
        ) -> Self {
            let home = server.core_runtimes().map(|runtimes| {
                let home = ConnectionHome::new(Arc::clone(runtimes), current_core());
                lifecycle.set_home(Arc::clone(&home));
                home
            });
            Self { home }
        }

        pub(in crate::websocket) fn spawn<F>(&self, child: Child, task: F) -> ChildHandle
        where
            F: Future<Output = ()> + Send + 'static,
        {
            match &self.home {
                Some(home) => ChildHandle::AtHome(home.spawn(child, task)),
                None => ChildHandle::Plain(tokio::spawn(task)),
            }
        }
    }
}
#[cfg(all(feature = "core-runtimes", unix))]
pub(super) use movable::{ChildError, ChildHandle, ChildSpawner};
