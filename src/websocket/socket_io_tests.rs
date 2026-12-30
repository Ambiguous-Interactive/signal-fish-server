use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    static COUNTERS: SocketIoCounters = SocketIoCounters::new();
    let mut io = CountingIo::with_counters(
        ShortWriter {
            limit: 4,
            written: Vec::new(),
            vectored: true,
        },
        &COUNTERS,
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
        COUNTERS.sample(),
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
    static COUNTERS: SocketIoCounters = SocketIoCounters::new();
    let (mut peer, local) = tokio::io::duplex(64);
    let mut io = CountingIo::with_counters(local, &COUNTERS);
    peer.write_all(b"hello").await.expect("peer write");
    let mut buf = [0_u8; 64];
    assert_eq!(io.read(&mut buf).await.expect("read"), 5);
    drop(peer);
    assert_eq!(io.read(&mut buf).await.expect("eof"), 0);
    assert_eq!(
        COUNTERS.sample(),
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
    static COUNTERS: SocketIoCounters = SocketIoCounters::new();
    let threads = (0..THREADS)
        .map(|_| {
            std::thread::spawn(|| {
                COUNTERS.record_write(10);
                COUNTERS.record_read(3);
            })
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread.join().expect("recording thread");
    }
    let count = THREADS as u64;
    assert_eq!(
        COUNTERS.sample(),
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
    static COUNTERS: SocketIoCounters = SocketIoCounters::new();
    let (peer, local) = tokio::io::duplex(64);
    drop(peer);
    let mut io = CountingIo::with_counters(local, &COUNTERS);
    io.write(b"lost").await.expect_err("closed peer");
    assert_eq!(COUNTERS.sample(), SocketIoSample::default());
}
