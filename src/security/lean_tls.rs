//! A server TLS stream that holds buffers only while records are in flight.
//!
//! tokio-rustls drives rustls's buffered connection, which keeps a 4 KiB read
//! buffer for the whole life of the connection, also while it waits. An open
//! game connection waits most of the time, so this stream drives rustls's
//! unbuffered API instead and owns its buffers: ciphertext read from the
//! socket, ciphertext that waits for the socket, and plaintext that the reader
//! has not taken. Each buffer is freed when it drains, so a waiting connection
//! holds none of them (#2019).
//!
//! The behavior that the HTTP and WebSocket layers see is the same as with
//! tokio-rustls: one TLS record (or more for a large write) per write call, at
//! most 64 KiB of ciphertext ahead of the socket, `UnexpectedEof` once when the
//! peer ends TCP without `close_notify`, and a last attempt to send rustls's
//! alert when the connection fails.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};

use rustls::{
    server::{ServerConfig, ServerConnectionData, UnbufferedServerConnection},
    unbuffered::{
        ConnectionState, EncodeError, EncodeTlsData, EncryptError, InsufficientSizeError,
        UnbufferedStatus, WriteTraffic,
    },
};
use rustls_pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Bytes asked of the socket in one read, as rustls's buffered connection
/// reads.
const READ_SIZE: usize = 4096;

/// One TLS record on the wire at most: a 5-byte header and 2^14 bytes of
/// plaintext with up to 2,048 bytes of expansion.
const MAX_RECORD: usize = 5 + 16_384 + 2_048;

/// The most ciphertext held from the socket. rustls joins a handshake message
/// of up to 64 KiB across records, and one more record can follow it.
const MAX_INCOMING: usize = 0x1_0000 + MAX_RECORD;

/// Ciphertext accepted ahead of the socket, as rustls's default buffer limit.
const OUTGOING_LIMIT: usize = 64 * 1024;

/// Plaintext in one record at most.
const MAX_FRAGMENT: usize = 16_384;

/// Room for one record's header, explicit nonce, content type and tag.
const RECORD_OVERHEAD: usize = 64;

/// A server TLS stream over `IO` that holds no buffer while it waits.
///
/// Make one with [`LeanTlsStream::accept`], which completes the handshake.
pub struct LeanTlsStream<IO> {
    io: IO,
    conn: UnbufferedServerConnection,
    /// Ciphertext from the socket. The bytes from `incoming_start` to
    /// `incoming_len` wait for rustls; the bytes before them are processed,
    /// and the bytes after them are zeroed room for the next read.
    incoming: Vec<u8>,
    incoming_start: usize,
    incoming_len: usize,
    /// Ciphertext for the socket. The bytes before `outgoing_sent` are sent.
    outgoing: Vec<u8>,
    outgoing_sent: usize,
    /// Decrypted bytes that the reader has not taken. The bytes before
    /// `plaintext_taken` are taken.
    plaintext: Vec<u8>,
    plaintext_taken: usize,
    read_state: ReadState,
    close_notify_queued: bool,
    /// rustls failed: the stream no longer drives it.
    failed: bool,
    /// Bytes that [`Self::drop_sent_output`] moved, for the tests' bound on
    /// the copying.
    #[cfg(test)]
    moved_output: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadState {
    Open,
    /// The peer sent `close_notify`: reads end cleanly.
    PeerClosed,
    /// TCP ended without `close_notify`: the next read reports it.
    UncleanEof,
    /// The unclean end was reported: reads end.
    Ended,
}

/// What the caller of [`LeanTlsStream::process`] wants from rustls.
enum Want<'a, 'b> {
    Handshake,
    Read(&'a mut ReadBuf<'b>),
    Write(&'a [u8]),
    CloseNotify,
    /// Decrypt every whole record that waits, before the record layer moves
    /// to the kernel (#2023).
    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
    Drain,
}

/// Where [`LeanTlsStream::process`] stopped.
#[derive(Debug, PartialEq, Eq)]
enum Progress {
    /// The want is met: the handshake is complete, plaintext was delivered,
    /// or the data or `close_notify` was encrypted.
    Done,
    /// rustls needs more ciphertext from the socket.
    NeedInput,
    /// The peer closed the connection.
    PeerClosed,
}

enum Step {
    Again,
    Stop(Progress),
}

impl<IO> LeanTlsStream<IO> {
    /// The certificate chain that the client presented, if any.
    pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        self.conn.peer_certificates()
    }

    /// The underlying transport.
    pub fn get_ref(&self) -> &IO {
        &self.io
    }

    /// Bytes of buffer capacity that the stream holds now.
    pub fn buffered_capacity(&self) -> usize {
        self.incoming
            .capacity()
            .saturating_add(self.outgoing.capacity())
            .saturating_add(self.plaintext.capacity())
    }

    fn unsent_len(&self) -> usize {
        self.outgoing.len().saturating_sub(self.outgoing_sent)
    }

    /// Remove the sent bytes from the front of `outgoing` when they are at
    /// least as many as the unsent bytes. A slow socket can keep `outgoing`
    /// from draining, and without this its sent prefix would grow with each
    /// write. Each byte moves at most once for each byte sent before it.
    fn drop_sent_output(&mut self) {
        let sent = self.outgoing_sent;
        if sent == 0 || sent < self.unsent_len() {
            return;
        }
        let len = self.outgoing.len();
        if sent <= len {
            self.outgoing.copy_within(sent..len, 0);
            self.outgoing.truncate(len.saturating_sub(sent));
            self.outgoing_sent = 0;
            #[cfg(test)]
            {
                self.moved_output = self.moved_output.saturating_add(len.saturating_sub(sent));
            }
        }
    }

    /// Free the input buffer if it holds no part of a record.
    fn release_idle_input(&mut self) {
        if self.incoming_start >= self.incoming_len {
            self.incoming = Vec::new();
            self.incoming_start = 0;
            self.incoming_len = 0;
        }
    }

    /// Move stashed plaintext to `buf`. Returns whether any was there.
    fn take_plaintext(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        let Some(rest) = self.plaintext.get(self.plaintext_taken..) else {
            return false;
        };
        if rest.is_empty() {
            return false;
        }
        let take = rest.len().min(buf.remaining());
        if let Some(now) = rest.get(..take) {
            buf.put_slice(now);
        }
        self.plaintext_taken = self.plaintext_taken.saturating_add(take);
        if self.plaintext_taken >= self.plaintext.len() {
            self.plaintext = Vec::new();
            self.plaintext_taken = 0;
        }
        true
    }

    /// Run rustls over the buffered ciphertext until `want` is met, rustls
    /// needs more input, or the peer has closed. Records that rustls makes on
    /// the way (handshake messages, alerts, key updates) go to `outgoing`.
    fn process(&mut self, want: &mut Want<'_, '_>) -> io::Result<Progress> {
        self.drop_sent_output();
        loop {
            let Self {
                conn,
                incoming,
                incoming_start,
                incoming_len,
                outgoing,
                plaintext,
                read_state,
                ..
            } = self;
            let filled = incoming
                .get_mut(*incoming_start..*incoming_len)
                .ok_or_else(inconsistent)?;
            let UnbufferedStatus { mut discard, state } = conn.process_tls_records(filled);
            let step = match state.map_err(tls_error)? {
                ConnectionState::ReadTraffic(mut traffic) => match want {
                    // The handshake is complete and data has already come:
                    // it stays in rustls for the first read.
                    Want::Handshake => Step::Stop(Progress::Done),
                    // rustls decrypts one record for each call, so the
                    // records after it wait encrypted in `incoming`.
                    Want::Read(buf) => {
                        if let Some(record) = traffic.next_record() {
                            let record = record.map_err(tls_error)?;
                            discard = discard.saturating_add(record.discard);
                            let take = record.payload.len().min(buf.remaining());
                            let (now, later) = record
                                .payload
                                .split_at_checked(take)
                                .unwrap_or((record.payload, &[] as &[u8]));
                            buf.put_slice(now);
                            plaintext.extend_from_slice(later);
                        }
                        Step::Stop(Progress::Done)
                    }
                    // rustls encrypts only after the decrypted records are
                    // taken: keep them for the reader.
                    Want::Write(_) | Want::CloseNotify => {
                        drain_records(&mut traffic, plaintext, &mut discard)?;
                        Step::Again
                    }
                    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                    Want::Drain => {
                        drain_records(&mut traffic, plaintext, &mut discard)?;
                        Step::Again
                    }
                },
                ConnectionState::EncodeTlsData(encoder) => {
                    encode_into(outgoing, encoder)?;
                    Step::Again
                }
                // The encoded records are in `outgoing`, which keeps their
                // order and goes out with the next send.
                ConnectionState::TransmitTlsData(transmit) => {
                    transmit.done();
                    Step::Again
                }
                ConnectionState::WriteTraffic(mut writer) => match want {
                    Want::Handshake => Step::Stop(Progress::Done),
                    Want::Read(_) => Step::Stop(Progress::NeedInput),
                    Want::Write(data) => {
                        encrypt_into(outgoing, &mut writer, data)?;
                        Step::Stop(Progress::Done)
                    }
                    Want::CloseNotify => {
                        close_notify_into(outgoing, &mut writer)?;
                        Step::Stop(Progress::Done)
                    }
                    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                    Want::Drain => Step::Stop(Progress::Done),
                },
                ConnectionState::BlockedHandshake => match want {
                    Want::Handshake => Step::Stop(Progress::NeedInput),
                    Want::Read(_) | Want::Write(_) | Want::CloseNotify => {
                        return Err(handshake_incomplete());
                    }
                    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                    Want::Drain => return Err(handshake_incomplete()),
                },
                ConnectionState::PeerClosed => {
                    if *read_state == ReadState::Open {
                        *read_state = ReadState::PeerClosed;
                    }
                    match want {
                        Want::Handshake => return Err(closed_in_handshake()),
                        Want::Read(_) => Step::Stop(Progress::PeerClosed),
                        // rustls reports the peer's close_notify once, and
                        // then lets this side write until it sends its own.
                        Want::Write(_) | Want::CloseNotify => Step::Again,
                        // A closing connection stays in user space.
                        #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                        Want::Drain => Step::Stop(Progress::PeerClosed),
                    }
                }
                // Both sides have sent close_notify (rustls also sends one
                // itself when TLS 1.2 keys run out). rustls reports
                // PeerClosed first, which already ended the read side.
                ConnectionState::Closed => match want {
                    Want::Handshake => return Err(closed_in_handshake()),
                    Want::Read(_) => Step::Stop(Progress::PeerClosed),
                    Want::Write(_) => return Err(io::ErrorKind::BrokenPipe.into()),
                    Want::CloseNotify => Step::Stop(Progress::Done),
                    #[cfg(all(feature = "tls-kernel", target_os = "linux"))]
                    Want::Drain => Step::Stop(Progress::PeerClosed),
                },
                // The server config does not accept early data, so rustls
                // does not report ReadEarlyData.
                _ => {
                    return Err(io::Error::other("unexpected TLS connection state"));
                }
            };
            // rustls sees only the slice from `incoming_start`: moving the
            // start is its discard, without moving the bytes after it.
            let start = incoming_start
                .checked_add(discard)
                .filter(|start| start <= incoming_len)
                .ok_or_else(inconsistent)?;
            if start == *incoming_len {
                *incoming_start = 0;
                *incoming_len = 0;
            } else {
                *incoming_start = start;
            }
            match step {
                Step::Again => {}
                Step::Stop(progress) => return Ok(progress),
            }
        }
    }
}

impl<IO: AsyncRead + AsyncWrite + Unpin> LeanTlsStream<IO> {
    /// Complete the server side of a TLS handshake on `io`.
    pub async fn accept(io: IO, config: Arc<ServerConfig>) -> io::Result<Self> {
        let conn = UnbufferedServerConnection::new(config).map_err(tls_error)?;
        let mut stream = Self {
            io,
            conn,
            incoming: Vec::new(),
            incoming_start: 0,
            incoming_len: 0,
            outgoing: Vec::new(),
            outgoing_sent: 0,
            plaintext: Vec::new(),
            plaintext_taken: 0,
            read_state: ReadState::Open,
            close_notify_queued: false,
            failed: false,
            #[cfg(test)]
            moved_output: 0,
        };
        std::future::poll_fn(|cx| stream.poll_handshake(cx)).await?;
        stream.release_idle_input();
        Ok(stream)
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let progress = match self.process(&mut Want::Handshake) {
                Ok(progress) => progress,
                Err(error) => {
                    self.fail(cx);
                    return Poll::Ready(Err(error));
                }
            };
            // Send the flight that rustls made before waiting for the
            // client's answer, and the last flight (session tickets) before
            // the stream is handed on.
            ready!(self.poll_send(cx))?;
            match progress {
                Progress::Done => return Poll::Ready(Ok(())),
                Progress::NeedInput => {
                    if ready!(self.poll_fill(cx))? == 0 {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the TLS handshake ended early",
                        )));
                    }
                }
                Progress::PeerClosed => {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
            }
        }
    }

    /// Send `outgoing` to the socket, and free it when it is all sent.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let unsent = self
                .outgoing
                .get(self.outgoing_sent..)
                .ok_or_else(inconsistent)?;
            if unsent.is_empty() {
                break;
            }
            let written = ready!(Pin::new(&mut self.io).poll_write(cx, unsent))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.outgoing_sent = self.outgoing_sent.saturating_add(written);
        }
        self.outgoing = Vec::new();
        self.outgoing_sent = 0;
        Poll::Ready(Ok(()))
    }

    /// Read ciphertext from the socket after the filled bytes. Returns how
    /// many bytes came; 0 is the end of TCP.
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.incoming.is_empty() {
            // The stream holds no input buffer: read on the stack first, so
            // that a read that waits allocates nothing.
            let mut first = [0_u8; READ_SIZE];
            let mut buf = ReadBuf::new(&mut first);
            ready!(Pin::new(&mut self.io).poll_read(cx, &mut buf))?;
            let read = buf.filled();
            if !read.is_empty() {
                let mut incoming = Vec::with_capacity(READ_SIZE);
                incoming.extend_from_slice(read);
                incoming.resize(READ_SIZE, 0);
                self.incoming = incoming;
                self.incoming_start = 0;
                self.incoming_len = read.len();
            }
            return Poll::Ready(Ok(read.len()));
        }
        if self.incoming_len >= self.incoming.len() && self.incoming_start > 0 {
            // Make room by moving the waiting bytes to the front.
            self.incoming
                .copy_within(self.incoming_start..self.incoming_len, 0);
            self.incoming_len = self.incoming_len.saturating_sub(self.incoming_start);
            self.incoming_start = 0;
        }
        if self.incoming_len >= self.incoming.len() {
            let grown = self
                .incoming
                .len()
                .saturating_add(READ_SIZE)
                .min(MAX_INCOMING);
            if grown <= self.incoming.len() {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TLS input is larger than the buffer limit",
                )));
            }
            self.incoming.resize(grown, 0);
        }
        let room = self
            .incoming
            .get_mut(self.incoming_len..)
            .ok_or_else(inconsistent)?;
        let mut buf = ReadBuf::new(room);
        ready!(Pin::new(&mut self.io).poll_read(cx, &mut buf))?;
        let read = buf.filled().len();
        self.incoming_len = self.incoming_len.saturating_add(read);
        Poll::Ready(Ok(read))
    }

    /// Stop driving rustls after a failure, and send the alerts that rustls
    /// queued for it if the socket takes them now. The failure stands either
    /// way. rustls does not keep every failure: a call with nothing queued
    /// would parse the failed input again, so this takes only what is queued.
    fn fail(&mut self, cx: &mut Context<'_>) {
        if self.failed {
            return;
        }
        self.failed = true;
        self.plaintext = Vec::new();
        self.plaintext_taken = 0;
        for _ in 0..8 {
            if !self.conn.wants_write() {
                break;
            }
            let Self {
                conn,
                incoming,
                incoming_start,
                incoming_len,
                outgoing,
                ..
            } = self;
            let Some(filled) = incoming.get_mut(*incoming_start..*incoming_len) else {
                break;
            };
            match conn.process_tls_records(filled).state {
                Ok(ConnectionState::EncodeTlsData(encoder)) => {
                    if encode_into(outgoing, encoder).is_err() {
                        break;
                    }
                }
                // rustls fails a call only when no decrypted data waits, so
                // its queued records come first here.
                _ => break,
            }
        }
        self.incoming = Vec::new();
        self.incoming_start = 0;
        self.incoming_len = 0;
        if let Poll::Ready(Err(error)) = self.poll_send(cx) {
            tracing::debug!(%error, "Could not send the TLS alert");
        }
    }
}

#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
impl<IO: AsyncRead + AsyncWrite + std::os::fd::AsFd + Unpin> LeanTlsStream<IO> {
    /// Move the record layer to the kernel (#2023).
    ///
    /// Call it after [`Self::accept`]. The stream decrypts the records that
    /// came with the handshake, reads exactly to the end of a record that
    /// came in part, and gives the traffic keys to the kernel. The plaintext
    /// that waits goes to the kernel stream's first reads.
    ///
    /// The stream stays in user space, and comes back as `Ok(Err(self))`,
    /// when the connection is not TLS 1.3, the kernel does not take its
    /// cipher suite, the peer is closing, or the socket refuses the `tls`
    /// upper-layer protocol. An error means that the connection failed.
    pub async fn into_kernel(
        mut self,
        support: super::kernel_tls::KernelTlsSupport,
    ) -> io::Result<Result<super::kernel_tls::KernelTlsStream<IO>, Self>> {
        let Some(suite) = self.conn.negotiated_cipher_suite() else {
            return Ok(Err(self));
        };
        let movable = !self.failed
            && !self.close_notify_queued
            && self.read_state == ReadState::Open
            && self.conn.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_3)
            && support.takes(suite);
        if !movable {
            return Ok(Err(self));
        }
        if !std::future::poll_fn(|cx| self.poll_record_boundary(cx)).await? {
            return Ok(Err(self));
        }
        if let Err(error) = super::kernel_tls::attach_upper_layer(&self.io) {
            tracing::debug!(%error, "The socket refused kernel TLS");
            return Ok(Err(self));
        }
        let Self {
            io,
            conn,
            plaintext,
            plaintext_taken,
            ..
        } = self;
        let peer_certificates = conn
            .peer_certificates()
            .map(|chain| chain.to_vec().into_boxed_slice());
        let (secrets, _kernel) = conn.dangerous_into_kernel_connection().map_err(tls_error)?;
        super::kernel_tls::install_keys(&io, &secrets)?;
        let records_left = super::kernel_tls::record_budget(suite, secrets.tx.0);
        Ok(Ok(super::kernel_tls::KernelTlsStream::new(
            io,
            plaintext,
            plaintext_taken,
            peer_certificates,
            records_left,
        )))
    }
}

#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
impl<IO: AsyncRead + AsyncWrite + Unpin> LeanTlsStream<IO> {
    /// Decrypt the whole records that wait, send what rustls makes on the
    /// way, and read exactly to the end of a record that came in part.
    /// Returns `true` at a record boundary with nothing left to send, and
    /// `false` when the connection must stay in user space.
    fn poll_record_boundary(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        loop {
            match self.process(&mut Want::Drain) {
                Ok(Progress::Done | Progress::NeedInput) => {}
                Ok(Progress::PeerClosed) => return Poll::Ready(Ok(false)),
                Err(error) => {
                    self.fail(cx);
                    return Poll::Ready(Err(error));
                }
            }
            // rustls reports the peer's close_notify once: a read may have
            // seen it already.
            if self.read_state != ReadState::Open {
                return Poll::Ready(Ok(false));
            }
            ready!(self.poll_send(cx))?;
            let missing = self
                .incoming
                .get(self.incoming_start..self.incoming_len)
                .map_or(0, missing_record_bytes);
            if self.incoming_start >= self.incoming_len {
                self.release_idle_input();
                return Poll::Ready(Ok(true));
            }
            // A whole record that rustls did not take: leave it to rustls.
            if missing == 0 {
                return Poll::Ready(Ok(false));
            }
            // The end of TCP inside a record: the reads find it.
            if ready!(self.poll_fill_exact(cx, missing))? == 0 {
                return Poll::Ready(Ok(false));
            }
        }
    }

    /// Read at most `wanted` bytes after the filled bytes, so that no byte
    /// after the record's end leaves the socket.
    fn poll_fill_exact(&mut self, cx: &mut Context<'_>, wanted: usize) -> Poll<io::Result<usize>> {
        let end = self.incoming_len.saturating_add(wanted);
        if end > MAX_INCOMING {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS input is larger than the buffer limit",
            )));
        }
        if self.incoming.len() < end {
            self.incoming.resize(end, 0);
        }
        let room = self
            .incoming
            .get_mut(self.incoming_len..end)
            .ok_or_else(inconsistent)?;
        let mut buf = ReadBuf::new(room);
        ready!(Pin::new(&mut self.io).poll_read(cx, &mut buf))?;
        let read = buf.filled().len();
        self.incoming_len = self.incoming_len.saturating_add(read);
        Poll::Ready(Ok(read))
    }
}

/// The bytes that the record at the front of `waiting` still lacks: the rest
/// of its 5-byte header, or the rest of its body. 0 when it is whole.
#[cfg(all(feature = "tls-kernel", target_os = "linux"))]
fn missing_record_bytes(waiting: &[u8]) -> usize {
    const HEADER: usize = 5;
    match waiting.get(3..HEADER) {
        Some(&[high, low]) => HEADER
            .saturating_add(usize::from(u16::from_be_bytes([high, low])))
            .saturating_sub(waiting.len()),
        _ => HEADER.saturating_sub(waiting.len()),
    }
}

impl<IO: AsyncRead + AsyncWrite + Unpin> AsyncRead for LeanTlsStream<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.take_plaintext(buf) {
                this.release_idle_input();
                return Poll::Ready(Ok(()));
            }
            match this.read_state {
                ReadState::Open => {}
                ReadState::PeerClosed | ReadState::Ended => return Poll::Ready(Ok(())),
                ReadState::UncleanEof => {
                    this.read_state = ReadState::Ended;
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
            }
            let filled_before = buf.filled().len();
            match this.process(&mut Want::Read(buf)) {
                Ok(Progress::Done) => {
                    if buf.filled().len() > filled_before {
                        // The reader may not read again soon: free the input
                        // now if no part of a record is left.
                        this.release_idle_input();
                        return Poll::Ready(Ok(()));
                    }
                    // Only empty records came: look again.
                    continue;
                }
                Ok(Progress::PeerClosed) => continue,
                Ok(Progress::NeedInput) => {}
                Err(error) => {
                    this.fail(cx);
                    return Poll::Ready(Err(error));
                }
            }
            // Records that rustls made while reading (a key update) go out
            // with the next write or flush, as with tokio-rustls: a read
            // that waits for the socket to take them would take the write
            // side's wakeup from a task that writes.
            match this.poll_fill(cx) {
                Poll::Pending => {
                    this.release_idle_input();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(0)) => this.read_state = ReadState::UncleanEof,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl<IO: AsyncRead + AsyncWrite + Unpin> AsyncWrite for LeanTlsStream<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.close_notify_queued {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if this.unsent_len() >= OUTGOING_LIMIT {
            ready!(this.poll_send(cx))?;
        }
        let room = OUTGOING_LIMIT.saturating_sub(this.unsent_len()).max(1);
        let accepted = data.get(..room).unwrap_or(data);
        match this.process(&mut Want::Write(accepted)) {
            // A write can process the last record that a read left (a key
            // update): free the input then, as a read does.
            Ok(Progress::Done) => this.release_idle_input(),
            Ok(Progress::PeerClosed | Progress::NeedInput) => {
                this.fail(cx);
                return Poll::Ready(Err(io::Error::other(
                    "TLS stopped before it encrypted the data",
                )));
            }
            Err(error) => {
                this.fail(cx);
                return Poll::Ready(Err(error));
            }
        }
        // Send now if the socket takes it. Otherwise the ciphertext waits for
        // the next write or flush, as it waits in rustls with tokio-rustls.
        if let Poll::Ready(Err(error)) = this.poll_send(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(accepted.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_send(cx))?;
        Pin::new(&mut this.io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.close_notify_queued && !this.failed {
            this.close_notify_queued = true;
            // As tokio-rustls: a connection that cannot encrypt any more
            // still ends its TCP side.
            if let Err(error) = this.process(&mut Want::CloseNotify) {
                tracing::debug!(%error, "Could not queue the TLS close_notify");
                this.fail(cx);
            }
        }
        ready!(this.poll_send(cx))?;
        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}

/// Move every decrypted record that rustls offers to `plaintext`.
fn drain_records(
    traffic: &mut rustls::unbuffered::ReadTraffic<'_, '_, ServerConnectionData>,
    plaintext: &mut Vec<u8>,
    discard: &mut usize,
) -> io::Result<()> {
    while let Some(record) = traffic.next_record() {
        let record = record.map_err(tls_error)?;
        *discard = discard.saturating_add(record.discard);
        plaintext.extend_from_slice(record.payload);
    }
    Ok(())
}

/// Append the handshake record that rustls offers to `outgoing`.
fn encode_into(
    outgoing: &mut Vec<u8>,
    mut encoder: EncodeTlsData<'_, ServerConnectionData>,
) -> io::Result<()> {
    write_into(
        outgoing,
        READ_SIZE,
        |target| encoder.encode(target),
        |error| match error {
            EncodeError::InsufficientSize(InsufficientSizeError { required_size }) => {
                Some(*required_size)
            }
            _ => None,
        },
    )
}

/// Append `data`, encrypted, to `outgoing`.
fn encrypt_into(
    outgoing: &mut Vec<u8>,
    writer: &mut WriteTraffic<'_, ServerConnectionData>,
    data: &[u8],
) -> io::Result<()> {
    let records = data
        .len()
        .checked_div(MAX_FRAGMENT)
        .unwrap_or(0)
        .saturating_add(1);
    let room = data
        .len()
        .saturating_add(records.saturating_mul(RECORD_OVERHEAD));
    write_into(
        outgoing,
        room,
        |target| writer.encrypt(data, target),
        encrypt_required_size,
    )
}

/// Append an encrypted `close_notify` alert to `outgoing`.
fn close_notify_into(
    outgoing: &mut Vec<u8>,
    writer: &mut WriteTraffic<'_, ServerConnectionData>,
) -> io::Result<()> {
    write_into(
        outgoing,
        RECORD_OVERHEAD,
        |target| writer.queue_close_notify(target),
        encrypt_required_size,
    )
}

fn encrypt_required_size(error: &EncryptError) -> Option<usize> {
    match error {
        EncryptError::InsufficientSize(InsufficientSizeError { required_size }) => {
            Some(*required_size)
        }
        _ => None,
    }
}

/// Append what `write` puts in a buffer to `outgoing`, with more room when
/// rustls asks for it.
fn write_into<E>(
    outgoing: &mut Vec<u8>,
    mut room: usize,
    mut write: impl FnMut(&mut [u8]) -> Result<usize, E>,
    required_size: impl Fn(&E) -> Option<usize>,
) -> io::Result<()>
where
    E: std::error::Error + Send + Sync + 'static,
{
    let start = outgoing.len();
    loop {
        // Amortized growth: records that wait for a slow socket append here
        // one after another.
        outgoing.resize(start.saturating_add(room), 0);
        let target = outgoing.get_mut(start..).ok_or_else(inconsistent)?;
        match write(target) {
            Ok(written) => {
                outgoing.truncate(start.saturating_add(written));
                return Ok(());
            }
            Err(error) => match required_size(&error) {
                Some(required) if required > room => room = required,
                _ => {
                    outgoing.truncate(start);
                    return Err(io::Error::other(error));
                }
            },
        }
    }
}

fn tls_error(error: rustls::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn failed() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the TLS connection failed earlier",
    )
}

fn handshake_incomplete() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the TLS handshake is not complete",
    )
}

fn closed_in_handshake() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the peer closed the connection during the TLS handshake",
    )
}

fn inconsistent() -> io::Error {
    io::Error::other("TLS buffer positions are inconsistent")
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "lean_tls_tests.rs"]
mod tests;
