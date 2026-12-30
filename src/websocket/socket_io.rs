//! Socket read and write counters for accepted connections (issue #1923).
//!
//! [`CountingIo`] wraps each accepted TCP stream below HTTP, WebSocket, and
//! TLS, so one counted write is one successful socket write call. The counters
//! are process-wide: socket I/O is a process resource, like CPU time, and the
//! accept paths have no handle to a server instance. Every HTTP request on an
//! accepted socket counts, including metrics scrapes.
//!
//! With the `core-runtimes` feature, the wrapper also moves the socket to the
//! I/O driver of its connection's new home core (issue #2126).

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(all(feature = "core-runtimes", unix))]
use super::core_home::{self, CoreId};

/// Successful socket read and write calls, and their bytes.
///
/// One set of relaxed counters serves every thread. In C16 ABBA checks the
/// cost stayed within host drift. Per-thread shards added about 0.5% user
/// instructions per receipt and saved nothing (issue #1923).
#[derive(Debug)]
pub(crate) struct SocketIoCounters {
    writes: AtomicU64,
    write_bytes: AtomicU64,
    reads: AtomicU64,
    read_bytes: AtomicU64,
}

/// One relaxed read of [`SocketIoCounters`]. The four values are not one
/// atomic snapshot; each value is monotonic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SocketIoSample {
    pub writes: u64,
    pub write_bytes: u64,
    pub reads: u64,
    pub read_bytes: u64,
}

impl SocketIoCounters {
    pub(crate) const fn new() -> Self {
        Self {
            writes: AtomicU64::new(0),
            write_bytes: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
        }
    }

    fn record_read(&self, bytes: usize) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn record_write(&self, bytes: usize) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.write_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(crate) fn sample(&self) -> SocketIoSample {
        SocketIoSample {
            writes: self.writes.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            reads: self.reads.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Counters for every socket this process accepts.
pub(crate) static ACCEPTED_SOCKET_IO: SocketIoCounters = SocketIoCounters::new();

/// An accepted stream that counts its successful reads and writes.
///
/// A call counts only when it returns `Ready(Ok(n))` with `n > 0`. Pending
/// calls, errors, end of stream, flushes, and shutdowns do not count. A
/// partial write counts once, with the bytes it wrote.
#[derive(Debug)]
pub struct CountingIo<T> {
    inner: T,
    counters: &'static SocketIoCounters,
    #[cfg(all(feature = "core-runtimes", unix))]
    driver: Option<DriverCore<T>>,
}

/// The core whose I/O driver watches a stream.
#[cfg(all(feature = "core-runtimes", unix))]
#[derive(Debug)]
struct DriverCore<T> {
    core: CoreId,
    /// Makes the same socket again, watched by the current runtime's driver.
    watch_here: fn(&T) -> io::Result<T>,
}

impl<T> CountingIo<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self::with_counters(inner, &ACCEPTED_SOCKET_IO)
    }

    pub(crate) fn with_counters(inner: T, counters: &'static SocketIoCounters) -> Self {
        Self {
            inner,
            counters,
            #[cfg(all(feature = "core-runtimes", unix))]
            driver: None,
        }
    }

    /// The wrapped stream.
    pub fn get_ref(&self) -> &T {
        &self.inner
    }
}

impl CountingIo<tokio::net::TcpStream> {
    /// Wrap a stream that the current runtime accepted.
    pub(crate) fn accepted(stream: tokio::net::TcpStream) -> Self {
        #[cfg(all(feature = "core-runtimes", unix))]
        return Self::following_core(stream);
        #[cfg(not(all(feature = "core-runtimes", unix)))]
        return Self::new(stream);
    }
}

#[cfg(all(feature = "core-runtimes", unix))]
impl CountingIo<tokio::net::TcpStream> {
    /// Wrap a stream that the current runtime accepted, so that it can follow
    /// its connection to another one.
    pub(crate) fn following_core(stream: tokio::net::TcpStream) -> Self {
        let mut io = Self::new(stream);
        io.driver = Some(DriverCore {
            core: core_home::current_core(),
            watch_here: |stream: &tokio::net::TcpStream| {
                use std::os::fd::AsFd;

                // Tokio cannot move a stream out of a borrow, so make a second
                // descriptor of the same socket. The caller drops the first.
                let socket = stream.as_fd().try_clone_to_owned()?;
                tokio::net::TcpStream::from_std(std::net::TcpStream::from(socket))
            },
        });
        io
    }
}

#[cfg(all(feature = "core-runtimes", unix))]
impl<T> CountingIo<T> {
    /// Let the current runtime's I/O driver watch the stream, if a child task
    /// of the connection polls it at the connection's new home.
    ///
    /// Polls from anywhere else change nothing, so the socket cannot go back
    /// while some children have not moved yet, or when a move overtakes a poll.
    /// `&mut self` orders this check and the change with the other children's
    /// polls of the socket.
    ///
    /// If the socket cannot register here, it keeps its old driver: that costs
    /// a wakeup between threads for each event, but it stays correct.
    fn follow_core(&mut self) {
        let Some(driver) = &mut self.driver else {
            return;
        };
        let here = core_home::current_core();
        if driver.core == here || !core_home::is_home_of_this_poll() {
            return;
        }
        driver.core = here;
        match (driver.watch_here)(&self.inner) {
            Ok(stream) => self.inner = stream,
            Err(error) => {
                tracing::warn!(%error, "A socket stays with its old core's I/O driver");
            }
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CountingIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        #[cfg(all(feature = "core-runtimes", unix))]
        self.follow_core();
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = buf.filled().len().saturating_sub(before);
        if matches!(result, Poll::Ready(Ok(()))) && read > 0 {
            self.counters.record_read(read);
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CountingIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        #[cfg(all(feature = "core-runtimes", unix))]
        self.follow_core();
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.count_write(&result);
        result
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        #[cfg(all(feature = "core-runtimes", unix))]
        self.follow_core();
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.count_write(&result);
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl<T> CountingIo<T> {
    fn count_write(&self, result: &Poll<io::Result<usize>>) {
        if let Poll::Ready(Ok(written @ 1..)) = result {
            self.counters.record_write(*written);
        }
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "socket_io_tests.rs"]
mod tests;
