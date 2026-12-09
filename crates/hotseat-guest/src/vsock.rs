//! The `AF_VSOCK` sockets of a microVM's guest: the one its host connects
//! to, and the ones it opens to its host's egress proxy.
//!
//! Binding and connecting are the calls `rustix` has no safe `AF_VSOCK`
//! address for, and Tokio watches a raw socket only through an `unsafe`
//! registration; creating, listening, accepting and I/O stay safe.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use rustix::io::Errno;
use rustix::net::{
    AddressFamily, Shutdown, SocketFlags, SocketType, listen as listen_on, shutdown, socket_with,
    sockopt,
};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Connections waiting to be accepted.
const BACKLOG: i32 = 4;

/// A new non-blocking vsock stream socket.
fn stream_socket() -> io::Result<OwnedFd> {
    Ok(socket_with(
        AddressFamily::VSOCK,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?)
}

/// The vsock address `cid`:`port`, and its length.
fn address(cid: u32, port: u32) -> io::Result<(libc::sockaddr_vm, libc::socklen_t)> {
    let address = libc::sockaddr_vm {
        svm_family: libc::sa_family_t::try_from(libc::AF_VSOCK)
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: cid,
        svm_zero: [0; 4],
    };
    let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_vm>())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    Ok((address, len))
}

/// A non-blocking listener on vsock `port`, for any host CID.
///
/// # Errors
///
/// When the kernel has no vsock support or the port is taken.
pub(crate) fn listen(port: u32) -> io::Result<OwnedFd> {
    let socket = stream_socket()?;
    let (address, len) = address(libc::VMADDR_CID_ANY, port)?;
    // SAFETY: `socket` is an open socket this function owns; `address` is a
    // fully initialized `sockaddr_vm` that lives across the call, and `len`
    // is exactly its size, so the kernel reads only that struct.
    let bound = unsafe { libc::bind(socket.as_raw_fd(), (&raw const address).cast(), len) };
    if bound != 0 {
        return Err(io::Error::last_os_error());
    }
    listen_on(&socket, BACKLOG)?;
    Ok(socket)
}

/// A connection to the host's vsock `port`, on the current Tokio runtime.
///
/// # Errors
///
/// When the kernel has no vsock support, or nothing on the host listens
/// on `port`.
pub(crate) async fn connect_host(port: u32) -> io::Result<VsockStream> {
    let socket = stream_socket()?;
    let (address, len) = address(libc::VMADDR_CID_HOST, port)?;
    // SAFETY: `socket` is an open socket this function owns; `address` is a
    // fully initialized `sockaddr_vm` that lives across the call, and `len`
    // is exactly its size, so the kernel reads only that struct.
    let connected = unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), len) };
    // A non-blocking socket connects on its own after `EINPROGRESS`, and
    // after `EINTR` too: it is done once it is writable.
    let pending = connected != 0 && {
        let error = io::Error::last_os_error();
        match Errno::from_io_error(&error) {
            Some(Errno::INPROGRESS | Errno::INTR) => true,
            _ => return Err(error),
        }
    };
    let socket = register(socket)?;
    if pending {
        let _writable = socket.writable().await?;
        sockopt::socket_error(socket.get_ref())?.map_err(io::Error::from)?;
    }
    Ok(VsockStream(socket))
}

/// Puts a vsock socket on the current Tokio runtime.
///
/// # Errors
///
/// When the runtime can't watch it.
pub(crate) fn register(socket: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: the `AsyncFd` owns the `OwnedFd`, so the descriptor stays
    // open, and is the same one, for as long as the `AsyncFd` lives.
    unsafe { AsyncFd::register(socket) }.map_err(io::Error::from)
}

/// A connected vsock stream on the Tokio runtime, read and written as any
/// other.
#[derive(Debug)]
pub(crate) struct VsockStream(AsyncFd<OwnedFd>);

impl AsyncRead for VsockStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut guard = ready!(self.0.poll_read_ready(cx))?;
            let unfilled = buf.initialize_unfilled();
            match guard.try_io(|socket| {
                rustix::io::read(socket.get_ref(), &mut *unfilled).map_err(io::Error::from)
            }) {
                Ok(Ok(read)) => {
                    buf.advance(read);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_would_block) => {}
            }
        }
    }
}

impl AsyncWrite for VsockStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = ready!(self.0.poll_write_ready(cx))?;
            match guard.try_io(|socket| {
                rustix::io::write(socket.get_ref(), bytes).map_err(io::Error::from)
            }) {
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(result) => return Poll::Ready(result),
                Err(_would_block) => {}
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(shutdown(self.0.get_ref(), Shutdown::Write).map_err(io::Error::from))
    }
}
