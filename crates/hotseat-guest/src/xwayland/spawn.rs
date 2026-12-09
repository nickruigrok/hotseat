//! Handing Xwayland its sockets: they are close-on-exec here, so no other
//! child inherits them, and only Xwayland's copies are opened up, between
//! `fork` and `exec`.

#![allow(unsafe_code)]

use std::io;
use std::os::fd::{BorrowedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use rustix::io::{FdFlags, fcntl_setfd};

/// The lowest descriptor Xwayland may inherit: 0, 1 and 2 are its stdio,
/// which `Command` sets up before opening these up, so one of them would
/// be replaced.
const FIRST_INHERITED: RawFd = 3;

/// Makes `command`'s process inherit `fds`, which stay close-on-exec in
/// this one.
///
/// # Errors
///
/// When one of `fds` is a stdio descriptor.
pub(super) fn inherit(command: &mut Command, fds: [RawFd; 4]) -> io::Result<()> {
    if fds.iter().any(|fd| *fd < FIRST_INHERITED) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a descriptor Xwayland inherits must be above stdio",
        ));
    }
    let open_up = move || -> io::Result<()> {
        for fd in fds {
            // SAFETY: the caller keeps every one of `fds` open until the
            // command has spawned, so the forked child holds them too; each
            // is 3 or above, so setting up stdio never closed or replaced it.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            fcntl_setfd(fd, FdFlags::empty())?;
        }
        Ok(())
    };
    // SAFETY: the closure runs in the forked child before `exec`, where
    // only async-signal-safe calls are allowed: it makes one `fcntl` system
    // call per descriptor, and allocates and locks nothing.
    unsafe {
        command.pre_exec(open_up);
    }
    Ok(())
}
