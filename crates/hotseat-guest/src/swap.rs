//! Turning a swap area on: `rustix` has no call for it, so this makes the
//! one `swapon` system call.
#![allow(unsafe_code)]

use std::ffi::CStr;
use std::io;

/// `SWAP_FLAG_PREFER` (`<linux/swap.h>`): the flags carry the area's
/// priority, in their low bits (`SWAP_FLAG_PRIO_SHIFT` is 0).
const SWAP_FLAG_PREFER: libc::c_int = 0x8000;
/// `SWAP_FLAG_PRIO_MASK`: the bits the priority takes.
const SWAP_FLAG_PRIO_MASK: libc::c_int = 0x7fff;

/// Turns the formatted swap area at `path` on, used before any area of a
/// lower `priority`.
///
/// # Errors
///
/// When the kernel refuses, as without `CAP_SYS_ADMIN` or swap support,
/// or when `path` holds no swap area.
pub(crate) fn swap_on(path: &CStr, priority: u16) -> io::Result<()> {
    let flags = SWAP_FLAG_PREFER | (libc::c_int::from(priority) & SWAP_FLAG_PRIO_MASK);
    // SAFETY: `path` is a NUL-terminated string that lives across the call,
    // which only reads it.
    if unsafe { libc::swapon(path.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
