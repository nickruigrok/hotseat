//! The one network device a Seat has: its loopback, which a microVM's
//! kernel leaves down until PID 1 brings it up.
//!
//! `rustix` has no call for an interface's flags, so this reads and sets
//! them with `ioctl`, each call on a request this module owns.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::AsRawFd;

use rustix::net::{AddressFamily, SocketFlags, SocketType, socket_with};

/// The loopback interface's name, NUL-terminated.
const LOOPBACK: &[u8] = b"lo\0";

/// Brings the loopback interface up, unless it already is.
///
/// # Errors
///
/// When its flags can't be read or set, as without `CAP_NET_ADMIN`.
pub(crate) fn bring_up_loopback() -> io::Result<()> {
    let socket = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    // SAFETY: `ifreq` is plain old data, for which all zeros is a valid
    // value: an empty name and no flags.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, &byte) in request.ifr_name.iter_mut().zip(LOOPBACK) {
        *slot = libc::c_char::from_ne_bytes([byte]);
    }
    // `libc::Ioctl` is `c_ulong` on glibc and `c_int` on musl.
    #[allow(clippy::useless_conversion)]
    let get_flags =
        libc::Ioctl::try_from(libc::SIOCGIFFLAGS).map_err(|_| io::ErrorKind::InvalidInput)?;
    #[allow(clippy::useless_conversion)]
    let set_flags =
        libc::Ioctl::try_from(libc::SIOCSIFFLAGS).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: `SIOCGIFFLAGS` reads the NUL-terminated name in `request` and
    // writes the interface's flags into it; `request` is a whole `ifreq`
    // that lives across the call.
    if unsafe { libc::ioctl(socket.as_raw_fd(), get_flags, &raw mut request) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `SIOCGIFFLAGS` just set the union's flags field.
    let flags = unsafe { request.ifr_ifru.ifru_flags };
    let up = libc::c_short::try_from(libc::IFF_UP).map_err(|_| io::ErrorKind::InvalidInput)?;
    if flags & up != 0 {
        return Ok(());
    }
    request.ifr_ifru.ifru_flags = flags | up;
    // SAFETY: `SIOCSIFFLAGS` reads the name and flags in `request`, a whole
    // `ifreq` that lives across the call.
    if unsafe { libc::ioctl(socket.as_raw_fd(), set_flags, &raw const request) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
