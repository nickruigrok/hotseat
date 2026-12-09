//! The `AF_VSOCK` socket a microVM's host connects to.
//!
//! Binding is the one call `rustix` has no safe `AF_VSOCK` address for,
//! and Tokio watches a raw socket only through an `unsafe` registration;
//! creating, listening, accepting and I/O stay safe.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

use tokio::io::unix::AsyncFd;

use rustix::net::{AddressFamily, SocketFlags, SocketType, listen as listen_on, socket_with};

/// Connections waiting to be accepted.
const BACKLOG: i32 = 4;

/// A non-blocking listener on vsock `port`, for any host CID.
///
/// # Errors
///
/// When the kernel has no vsock support or the port is taken.
pub(crate) fn listen(port: u32) -> io::Result<OwnedFd> {
    let socket = socket_with(
        AddressFamily::VSOCK,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    let address = libc::sockaddr_vm {
        svm_family: libc::sa_family_t::try_from(libc::AF_VSOCK)
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: libc::VMADDR_CID_ANY,
        svm_zero: [0; 4],
    };
    let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_vm>())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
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
