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
    /// Wrap a stream that a per-core runtime accepted, so that it can follow
    /// its connection to another core. Off a per-core runtime, the stream
    /// stays where it is.
    pub(crate) fn following_core(stream: tokio::net::TcpStream) -> Self {
        let mut io = Self::new(stream);
        io.driver = core_home::current_core().map(|core| DriverCore {
            core,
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
    /// Let the current core's I/O driver watch the stream, if a child task of
    /// the connection polls it on the connection's new home core.
    ///
    /// Polls from anywhere else change nothing, so the socket cannot go back
    /// while some children have not moved yet, or when a move overtakes a poll.
    /// `&mut self` orders this check and the change with the other children's
    /// polls of the socket.
    ///
    /// If the socket cannot register here, it keeps its old driver: that costs
    /// a wakeup between cores for each event, but it stays correct.
    fn follow_core(&mut self) {
        let (Some(driver), Some(home)) = (&mut self.driver, core_home::home_core_of_this_poll())
        else {
            return;
        };
        if driver.core == home {
            return;
        }
        driver.core = home;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn leaked_counters() -> &'static SocketIoCounters {
        Box::leak(Box::new(SocketIoCounters::new()))
    }

    /// A writer that accepts at most `limit` bytes per call.
    struct ShortWriter {
        limit: usize,
        written: Vec<u8>,
        vectored: bool,
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let count = buf.len().min(self.limit);
            self.written.extend_from_slice(&buf[..count]);
            Poll::Ready(Ok(count))
        }

        fn is_write_vectored(&self) -> bool {
            self.vectored
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn partial_writes_count_each_successful_call_and_its_bytes() {
        let counters = leaked_counters();
        let mut io = CountingIo::with_counters(
            ShortWriter {
                limit: 4,
                written: Vec::new(),
                vectored: true,
            },
            counters,
        );
        assert!(io.is_write_vectored(), "the wrapper keeps vectored support");
        io.write_all(b"0123456789").await.expect("write all");
        assert_eq!(io.write(b"").await.expect("empty write"), 0);
        io.flush().await.expect("flush");
        io.shutdown().await.expect("shutdown");
        let bufs = [io::IoSlice::new(b"ab"), io::IoSlice::new(b"cdef")];
        // The default vectored write writes the first non-empty buffer.
        let written = io.write_vectored(&bufs).await.expect("vectored write");
        assert_eq!(written, 2);
        assert_eq!(io.get_ref().written, b"0123456789ab");
        assert_eq!(
            counters.sample(),
            SocketIoSample {
                writes: 4,
                write_bytes: 12,
                reads: 0,
                read_bytes: 0,
            },
            "three partial writes and one vectored write count; empty, flush, \
             and shutdown calls do not"
        );
    }

    #[tokio::test]
    async fn reads_count_data_and_ignore_end_of_stream() {
        let counters = leaked_counters();
        let (mut peer, local) = tokio::io::duplex(64);
        let mut io = CountingIo::with_counters(local, counters);
        peer.write_all(b"hello").await.expect("peer write");
        let mut buf = [0_u8; 64];
        assert_eq!(io.read(&mut buf).await.expect("read"), 5);
        drop(peer);
        assert_eq!(io.read(&mut buf).await.expect("eof"), 0);
        assert_eq!(
            counters.sample(),
            SocketIoSample {
                writes: 0,
                write_bytes: 0,
                reads: 1,
                read_bytes: 5,
            }
        );
    }

    #[test]
    fn a_sample_sums_concurrent_threads() {
        const THREADS: usize = 8;
        let counters = leaked_counters();
        let threads = (0..THREADS)
            .map(|_| {
                std::thread::spawn(move || {
                    counters.record_write(10);
                    counters.record_read(3);
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().expect("recording thread");
        }
        let count = THREADS as u64;
        assert_eq!(
            counters.sample(),
            SocketIoSample {
                writes: count,
                write_bytes: count * 10,
                reads: count,
                read_bytes: count * 3,
            },
            "relaxed adds from every thread must sum exactly"
        );
    }

    #[tokio::test]
    async fn failed_writes_do_not_count() {
        let counters = leaked_counters();
        let (peer, local) = tokio::io::duplex(64);
        drop(peer);
        let mut io = CountingIo::with_counters(local, counters);
        io.write(b"lost").await.expect_err("closed peer");
        assert_eq!(counters.sample(), SocketIoSample::default());
    }
}
