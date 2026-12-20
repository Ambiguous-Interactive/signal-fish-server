//! Kernel TLS: the Linux kernel takes the record layer after the handshake.
//!
//! The experiment of #2023. rustls completes the handshake in user space, as
//! [`super::lean_tls::LeanTlsStream`] does. Then the stream gives the traffic
//! keys to the kernel (the `tls` upper-layer protocol), and the stream writes
//! and reads plaintext: the kernel encrypts each write into records and
//! decrypts each record before the read returns it. rustls's connection state
//! and the stream's ciphertext buffers go away.
//!
//! Only TLS 1.3 moves to the kernel. rustls and the kernel make TLS 1.2 GCM
//! nonces in different ways, so a TLS 1.2 connection that changed hands could
//! use a nonce twice; it stays in user space.
//!
//! What the kernel cannot do, the stream refuses:
//! - A key update from the peer fails the read. A kernel before Linux 6.14
//!   cannot change its receive key, and browsers do not send key updates.
//! - The stream does not update its own keys. It fails a write before the
//!   cipher suite's record limit (2^24 records for AES-GCM), and keeps the
//!   last record for `close_notify`.
//!
//! The behavior that the HTTP and WebSocket layers see is the same as with
//! the lean stream: `close_notify` ends reads cleanly, TCP's end without it is
//! `UnexpectedEof` once, and shutdown sends `close_notify` before TCP's end.
//! When the socket's send buffer is full, shutdown waits until the socket
//! takes the alert.

use std::{
    io::{self, IoSlice, IoSliceMut},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::fd::{AsFd, AsRawFd},
    pin::Pin,
    task::{ready, Context, Poll},
};

use nix::{
    errno::Errno,
    libc,
    sys::socket::{
        recvmsg, setsockopt,
        sockopt::{TcpTlsRx, TcpTlsTx, TcpUlp, TlsCryptoInfo},
        ControlMessageOwned, MsgFlags, TlsGetRecordType,
    },
};
use rustls::{CipherSuite, ConnectionTrafficSecrets, ExtractedSecrets, SupportedCipherSuite};
use rustls_pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};

/// Plaintext in one record at most: the kernel splits a larger write.
const MAX_FRAGMENT: usize = 16_384;

/// The TLS record types that the kernel reports for a record that is not
/// application data.
const RECORD_ALERT: u8 = 21;
const RECORD_HANDSHAKE: u8 = 22;

/// TLS alert descriptions that a read handles.
const ALERT_CLOSE_NOTIFY: u8 = 0;
const ALERT_USER_CANCELED: u8 = 90;

/// A warning-level `close_notify` alert.
const CLOSE_NOTIFY: [u8; 2] = [1, ALERT_CLOSE_NOTIFY];

/// The TLS 1.3 cipher suites that this kernel takes, from [`probe`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KernelTlsSupport {
    /// `TLS13_AES_128_GCM_SHA256`.
    pub aes_128_gcm: bool,
    /// `TLS13_AES_256_GCM_SHA384`.
    pub aes_256_gcm: bool,
    /// `TLS13_CHACHA20_POLY1305_SHA256`.
    pub chacha20_poly1305: bool,
}

impl KernelTlsSupport {
    /// Whether the kernel takes any TLS 1.3 cipher suite.
    pub fn any(&self) -> bool {
        self.aes_128_gcm || self.aes_256_gcm || self.chacha20_poly1305
    }

    /// Whether the kernel takes `suite`. Only TLS 1.3 suites can move.
    pub fn takes(&self, suite: SupportedCipherSuite) -> bool {
        if suite.tls13().is_none() {
            return false;
        }
        match suite.suite() {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => self.aes_128_gcm,
            CipherSuite::TLS13_AES_256_GCM_SHA384 => self.aes_256_gcm,
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => self.chacha20_poly1305,
            _ => false,
        }
    }
}

/// Find which TLS 1.3 cipher suites the kernel takes.
///
/// Each suite gets its own loopback connection, which takes the `tls`
/// upper-layer protocol and an all-zero key in both directions. The error is
/// the kernel's answer when it has no `tls` module (`ENOENT` without
/// `modprobe tls`).
pub fn probe() -> io::Result<KernelTlsSupport> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let mut support = KernelTlsSupport::default();
    for suite in [
        CipherSuite::TLS13_AES_128_GCM_SHA256,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
    ] {
        let socket = TcpStream::connect(address)?;
        let (_accepted, _) = listener.accept()?;
        setsockopt(&socket, TcpUlp::default(), &b"tls".as_slice())?;
        let Some(info) = zero_key_info(suite) else {
            continue;
        };
        let taken = setsockopt(&socket, TcpTlsTx, &info).is_ok()
            && setsockopt(&socket, TcpTlsRx, &info).is_ok();
        match suite {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => support.aes_128_gcm = taken,
            CipherSuite::TLS13_AES_256_GCM_SHA384 => support.aes_256_gcm = taken,
            _ => support.chacha20_poly1305 = taken,
        }
    }
    Ok(support)
}

/// The cipher suites that connections give to the kernel, decided once at
/// startup and logged. `None` when kernel TLS is off. When the kernel has no
/// TLS support or takes no TLS 1.3 suite, the support takes no suite:
/// connections stay in user space, and the metrics count them as kept.
pub fn startup_support(enabled: bool) -> Option<KernelTlsSupport> {
    if !enabled {
        return None;
    }
    match probe() {
        Ok(support) if support.any() => {
            tracing::info!(
                aes_128_gcm = support.aes_128_gcm,
                aes_256_gcm = support.aes_256_gcm,
                chacha20_poly1305 = support.chacha20_poly1305,
                "Kernel TLS is on: TLS 1.3 connections give their record layer to the kernel \
                 after the handshake"
            );
            Some(support)
        }
        Ok(_) => {
            tracing::warn!(
                "Kernel TLS is configured, but the kernel takes no TLS 1.3 cipher suite; \
                 connections stay in user space"
            );
            Some(KernelTlsSupport::default())
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "Kernel TLS is configured, but the kernel has no TLS support (load its `tls` \
                 module); connections stay in user space"
            );
            Some(KernelTlsSupport::default())
        }
    }
}

/// The kernel's key record for `suite` with an all-zero key, for [`probe`].
fn zero_key_info(suite: CipherSuite) -> Option<TlsCryptoInfo> {
    let info = |cipher_type| libc::tls_crypto_info {
        version: libc::TLS_1_3_VERSION,
        cipher_type,
    };
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => Some(TlsCryptoInfo::Aes128Gcm(
            libc::tls12_crypto_info_aes_gcm_128 {
                info: info(libc::TLS_CIPHER_AES_GCM_128),
                iv: [0; 8],
                key: [0; 16],
                salt: [0; 4],
                rec_seq: [0; 8],
            },
        )),
        CipherSuite::TLS13_AES_256_GCM_SHA384 => Some(TlsCryptoInfo::Aes256Gcm(
            libc::tls12_crypto_info_aes_gcm_256 {
                info: info(libc::TLS_CIPHER_AES_GCM_256),
                iv: [0; 8],
                key: [0; 32],
                salt: [0; 4],
                rec_seq: [0; 8],
            },
        )),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => Some(TlsCryptoInfo::Chacha20Poly1305(
            libc::tls12_crypto_info_chacha20_poly1305 {
                info: info(libc::TLS_CIPHER_CHACHA20_POLY1305),
                iv: [0; 12],
                key: [0; 32],
                salt: [],
                rec_seq: [0; 8],
            },
        )),
        _ => None,
    }
}

/// The kernel's TLS 1.3 key record for one direction.
///
/// TLS 1.3 makes each record's nonce from a 12-byte IV and the record's
/// sequence number. The kernel splits the IV for AES-GCM: 4 bytes of salt and
/// 8 bytes of IV. ChaCha20-Poly1305 takes all 12 as the IV.
fn crypto_info(sequence: u64, secrets: &ConnectionTrafficSecrets) -> io::Result<TlsCryptoInfo> {
    let info = |cipher_type| libc::tls_crypto_info {
        version: libc::TLS_1_3_VERSION,
        cipher_type,
    };
    let rec_seq = sequence.to_be_bytes();
    match secrets {
        ConnectionTrafficSecrets::Aes128Gcm { key, iv } => {
            let (salt, iv) = split_gcm_iv(iv.as_ref())?;
            Ok(TlsCryptoInfo::Aes128Gcm(
                libc::tls12_crypto_info_aes_gcm_128 {
                    info: info(libc::TLS_CIPHER_AES_GCM_128),
                    iv,
                    key: copy_key(key.as_ref())?,
                    salt,
                    rec_seq,
                },
            ))
        }
        ConnectionTrafficSecrets::Aes256Gcm { key, iv } => {
            let (salt, iv) = split_gcm_iv(iv.as_ref())?;
            Ok(TlsCryptoInfo::Aes256Gcm(
                libc::tls12_crypto_info_aes_gcm_256 {
                    info: info(libc::TLS_CIPHER_AES_GCM_256),
                    iv,
                    key: copy_key(key.as_ref())?,
                    salt,
                    rec_seq,
                },
            ))
        }
        ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv } => Ok(
            TlsCryptoInfo::Chacha20Poly1305(libc::tls12_crypto_info_chacha20_poly1305 {
                info: info(libc::TLS_CIPHER_CHACHA20_POLY1305),
                iv: copy_key(iv.as_ref())?,
                key: copy_key(key.as_ref())?,
                salt: [],
                rec_seq,
            }),
        ),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the kernel does not take this cipher",
        )),
    }
}

/// Split a 12-byte AES-GCM IV into the kernel's salt and IV.
fn split_gcm_iv(iv: &[u8]) -> io::Result<([u8; 4], [u8; 8])> {
    let (salt, rest) = iv.split_first_chunk::<4>().ok_or_else(key_size)?;
    Ok((*salt, copy_key(rest)?))
}

fn copy_key<const N: usize>(bytes: &[u8]) -> io::Result<[u8; N]> {
    <[u8; N]>::try_from(bytes).map_err(|_| key_size())
}

fn key_size() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "a TLS key or IV has an unexpected size",
    )
}

/// Give the connection's traffic keys to the kernel.
///
/// The socket must have the `tls` upper-layer protocol, and no ciphertext of
/// the connection may wait in user space.
pub(super) fn install_keys<F: AsFd>(socket: &F, secrets: &ExtractedSecrets) -> io::Result<()> {
    let (tx_sequence, tx) = &secrets.tx;
    let (rx_sequence, rx) = &secrets.rx;
    setsockopt(socket, TcpTlsTx, &crypto_info(*tx_sequence, tx)?)?;
    setsockopt(socket, TcpTlsRx, &crypto_info(*rx_sequence, rx)?)?;
    Ok(())
}

/// Give the socket the `tls` upper-layer protocol. Until keys are installed,
/// the socket carries bytes as plain TCP, so a failure later in the switch
/// leaves a working user-space TLS stream.
pub(super) fn attach_upper_layer<F: AsFd>(socket: &F) -> io::Result<()> {
    setsockopt(socket, TcpUlp::default(), &b"tls".as_slice()).map_err(io::Error::from)
}

/// The writes that the keys can still encrypt before the suite's limit.
pub(super) fn record_budget(suite: SupportedCipherSuite, tx_sequence: u64) -> u64 {
    suite
        .tls13()
        .map_or(0, |suite| suite.common.confidentiality_limit)
        .saturating_sub(tx_sequence)
}

/// The socket under a kernel TLS stream. The stream sends `close_notify` and
/// reads control records with its own `sendmsg` and `recvmsg`, outside the
/// socket's read and write paths. Each call returns the bytes it moved, so
/// that a counting socket counts it like its own reads and writes.
pub trait KernelTlsSocket: AsFd {
    /// Wait until the socket may take a write.
    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// Run `write` on the socket. A `WouldBlock` from it clears the write
    /// readiness, so that the next [`Self::poll_write_ready`] waits.
    fn try_write_with(&self, write: &mut dyn FnMut() -> io::Result<usize>) -> io::Result<usize>;

    /// Run `read` on the socket. A `WouldBlock` from it clears the read
    /// readiness.
    fn try_read_with(&self, read: &mut dyn FnMut() -> io::Result<usize>) -> io::Result<usize>;
}

impl KernelTlsSocket for tokio::net::TcpStream {
    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        tokio::net::TcpStream::poll_write_ready(self, cx)
    }

    fn try_write_with(&self, write: &mut dyn FnMut() -> io::Result<usize>) -> io::Result<usize> {
        self.try_io(Interest::WRITABLE, write)
    }

    fn try_read_with(&self, read: &mut dyn FnMut() -> io::Result<usize>) -> io::Result<usize> {
        self.try_io(Interest::READABLE, read)
    }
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

/// What a read does after a record that is not application data.
#[derive(Debug, PartialEq, Eq)]
enum Control {
    /// `close_notify`: reads end cleanly.
    CloseNotify,
    /// `user_canceled`, which TLS 1.3 sends before `close_notify`.
    Ignored,
}

/// A server TLS stream whose record layer is in the kernel.
///
/// Make one with [`super::lean_tls::LeanTlsStream::into_kernel`].
pub struct KernelTlsStream<IO> {
    io: IO,
    /// Plaintext that rustls decrypted before the switch and the reader has
    /// not taken. The bytes before `plaintext_taken` are taken.
    plaintext: Vec<u8>,
    plaintext_taken: usize,
    peer_certificates: Option<Box<[CertificateDer<'static>]>>,
    read_state: ReadState,
    /// Shutdown started: writes fail.
    write_closed: bool,
    /// The socket took `close_notify`, or the key had no record left for it:
    /// shutdown ends TCP's write side.
    close_notify_done: bool,
    /// Records that the transmit key can still encrypt. Writes leave the last
    /// one for `close_notify`.
    records_left: u64,
}

impl<IO> KernelTlsStream<IO> {
    pub(super) fn new(
        io: IO,
        plaintext: Vec<u8>,
        plaintext_taken: usize,
        peer_certificates: Option<Box<[CertificateDer<'static>]>>,
        records_left: u64,
    ) -> Self {
        let mut stream = Self {
            io,
            plaintext,
            plaintext_taken,
            peer_certificates,
            read_state: ReadState::Open,
            write_closed: false,
            close_notify_done: false,
            records_left,
        };
        if stream.plaintext_taken >= stream.plaintext.len() {
            stream.plaintext = Vec::new();
            stream.plaintext_taken = 0;
        }
        stream
    }

    /// The certificate chain that the client presented, if any.
    pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        self.peer_certificates.as_deref()
    }

    /// The underlying transport.
    pub fn get_ref(&self) -> &IO {
        &self.io
    }

    /// Bytes of buffer capacity that the stream holds now.
    pub fn buffered_capacity(&self) -> usize {
        self.plaintext.capacity()
    }

    /// Move plaintext from before the switch to `buf`. Returns whether any
    /// was there.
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
}

impl<IO: KernelTlsSocket> KernelTlsStream<IO> {
    /// Read the record that is not application data, which the kernel holds
    /// at the front of the socket after a read failed with `EIO`.
    fn receive_control_record(&self) -> io::Result<Control> {
        let mut payload = [0_u8; 64];
        let mut control = [0_u8; 64];
        let mut record_type = None;
        let socket = self.io.as_fd().as_raw_fd();
        let bytes = self
            .io
            .try_read_with(&mut || {
                let mut iov = [IoSliceMut::new(&mut payload)];
                let received =
                    recvmsg::<()>(socket, &mut iov, Some(&mut control), MsgFlags::MSG_DONTWAIT)?;
                for message in received.cmsgs().map_err(io::Error::from)? {
                    if let ControlMessageOwned::TlsGetRecordType(kind) = message {
                        record_type = Some(record_type_byte(kind));
                    }
                }
                Ok(received.bytes)
            })
            .map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    io::Error::other(
                        "kernel TLS reported a record that is not application data, but none \
                         waits",
                    )
                } else {
                    error
                }
            })?;
        let record_type = record_type.ok_or_else(|| {
            io::Error::other("kernel TLS returned a record without its record type")
        })?;
        let payload = payload.get(..bytes).unwrap_or_default();
        classify(record_type, payload)
    }

    /// Send `close_notify`, and wait while the socket's send buffer is full.
    fn poll_send_close_notify(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            ready!(self.io.poll_write_ready(cx))?;
            match self
                .io
                .try_write_with(&mut || send_close_notify(self.io.as_fd()))
            {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result.map(drop)),
            }
        }
    }
}

/// Send `close_notify` now: an alert record from the kernel. Returns the
/// alert's bytes.
fn send_close_notify(socket: std::os::fd::BorrowedFd<'_>) -> io::Result<usize> {
    let control = close_notify_control();
    let iov = [IoSlice::new(&CLOSE_NOTIFY)];
    let message = socket2::MsgHdr::new()
        .with_buffers(&iov)
        .with_control(&control);
    let sent = socket2::SockRef::from(&socket).sendmsg(&message, libc::MSG_DONTWAIT)?;
    if sent == CLOSE_NOTIFY.len() {
        Ok(sent)
    } else {
        Err(io::ErrorKind::WriteZero.into())
    }
}

fn record_type_byte(kind: TlsGetRecordType) -> u8 {
    match kind {
        TlsGetRecordType::ChangeCipherSpec => 20,
        TlsGetRecordType::Alert => RECORD_ALERT,
        TlsGetRecordType::Handshake => RECORD_HANDSHAKE,
        TlsGetRecordType::ApplicationData => 23,
        TlsGetRecordType::Unknown(kind) => kind,
        _ => 0,
    }
}

/// Decide what a read does with a record that is not application data.
fn classify(record_type: u8, payload: &[u8]) -> io::Result<Control> {
    match (record_type, payload) {
        (RECORD_ALERT, [_level, ALERT_CLOSE_NOTIFY]) => Ok(Control::CloseNotify),
        (RECORD_ALERT, [_level, ALERT_USER_CANCELED]) => Ok(Control::Ignored),
        (RECORD_ALERT, [_level, description]) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            format!("the peer sent TLS alert {description}"),
        )),
        (RECORD_ALERT, _) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the peer sent a TLS alert that is not 2 bytes",
        )),
        (RECORD_HANDSHAKE, _) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the peer sent a TLS handshake message after the record layer moved to the \
             kernel (a key update?), which kernel TLS cannot take",
        )),
        (other, _) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("kernel TLS returned TLS record type {other}"),
        )),
    }
}

/// The control message that makes the kernel send a write as an alert record:
/// one `cmsghdr` (`SOL_TLS`, `TLS_SET_RECORD_TYPE`) with the record type.
/// Linux lays a `cmsghdr` out as a `size_t` length and two `int`s, and pads
/// the data to the alignment of `size_t`.
fn close_notify_control() -> [u8; CLOSE_NOTIFY_CONTROL_LEN] {
    let mut control = [0_u8; CLOSE_NOTIFY_CONTROL_LEN];
    let fields = (CMSG_HEADER_LEN.saturating_add(1))
        .to_ne_bytes()
        .into_iter()
        .chain(libc::SOL_TLS.to_ne_bytes())
        .chain(libc::TLS_SET_RECORD_TYPE.to_ne_bytes())
        .chain([RECORD_ALERT]);
    for (slot, byte) in control.iter_mut().zip(fields) {
        *slot = byte;
    }
    control
}

/// The size of a Linux `cmsghdr`.
const CMSG_HEADER_LEN: usize =
    std::mem::size_of::<usize>() + 2 * std::mem::size_of::<libc::c_int>();

/// A `cmsghdr` and one byte of data, padded to the alignment of `size_t`.
const CLOSE_NOTIFY_CONTROL_LEN: usize =
    (CMSG_HEADER_LEN + 1).next_multiple_of(std::mem::size_of::<usize>());

impl<IO: AsyncRead + KernelTlsSocket + Unpin> AsyncRead for KernelTlsStream<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.take_plaintext(buf) {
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
            match ready!(Pin::new(&mut this.io).poll_read(cx, buf)) {
                Ok(()) if buf.filled().len() > filled_before => return Poll::Ready(Ok(())),
                Ok(()) => this.read_state = ReadState::UncleanEof,
                // The kernel holds a record that is not application data.
                Err(error) if error.raw_os_error() == Some(Errno::EIO as i32) => {
                    match this.receive_control_record() {
                        Ok(Control::CloseNotify) => this.read_state = ReadState::PeerClosed,
                        Ok(Control::Ignored) => {}
                        Err(error) => return Poll::Ready(Err(error)),
                    }
                }
                Err(error) if error.raw_os_error() == Some(Errno::EBADMSG as i32) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "a TLS record failed to decrypt",
                    )));
                }
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl<IO: AsyncWrite + KernelTlsSocket + Unpin> AsyncWrite for KernelTlsStream<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.write_closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // The last record stays for close_notify. A write takes what the
        // other records can carry.
        let data_records = this.records_left.saturating_sub(1);
        if data_records == 0 {
            return Poll::Ready(Err(io::Error::other(
                "the TLS keys reached their record limit, and kernel TLS cannot update them",
            )));
        }
        let capacity = usize::try_from(data_records)
            .unwrap_or(usize::MAX)
            .saturating_mul(MAX_FRAGMENT);
        let data = data.get(..capacity).unwrap_or(data);
        let written = ready!(Pin::new(&mut this.io).poll_write(cx, data))?;
        this.records_left = this.records_left.saturating_sub(records_for(written));
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    /// Send `close_notify`, then end TCP's write side. While the send buffer
    /// is full, this waits: TCP's end must not overtake the alert. A key with
    /// no record left sends no alert.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.write_closed = true;
        if !this.close_notify_done {
            if this.records_left > 0 {
                ready!(this.poll_send_close_notify(cx))?;
                this.records_left = this.records_left.saturating_sub(1);
            }
            this.close_notify_done = true;
        }
        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}

/// The records that the kernel makes for a write of `len` bytes.
fn records_for(len: usize) -> u64 {
    u64::try_from(len.div_ceil(MAX_FRAGMENT).max(1)).unwrap_or(u64::MAX)
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "kernel_tls_tests.rs"]
mod tests;
