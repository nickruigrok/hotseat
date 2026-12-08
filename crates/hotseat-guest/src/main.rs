//! `hotseat-guest`: PID 1 inside every Seat, one static binary.
//!
//! It runs on three threads:
//!
//! 1. Compositor, desktop shell and takeover arbiter, on a synchronous
//!    `epoll` loop (`wayland-server` is `!Send` and needs steady frame
//!    pacing).
//! 2. Video and audio encoder, fed by a bounded channel of two frames, so a
//!    slow link drops stale frames instead of building lag.
//! 3. Control I/O on a `current_thread` Tokio runtime: the host transport,
//!    the CDP proxy and AT-SPI2.
//!
//! Only `epoll`, never `io_uring`: gVisor blocks `io_uring`.

use std::fmt;

/// Why the guest stopped.
#[derive(thiserror::Error)]
enum GuestError {
    #[error("hotseat-guest runs as PID 1 inside a Seat image and is not implemented yet")]
    NotYetImplemented,
}

/// `main` prints its error through `Debug`; show the message.
impl fmt::Debug for GuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn main() -> Result<(), GuestError> {
    Err(GuestError::NotYetImplemented)
}
