//! The Hotseat host: runs each Seat in an isolated sandbox through a
//! [`SeatDriver`] and serves the Seat API.

pub mod driver;

pub use driver::{DriverKind, GuestTransport, RunningSeat, SeatDriver};

/// Why the host could not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// `--driver` named no driver.
    #[error("unknown driver {0:?}; expected firecracker, libkrun or gvisor")]
    UnknownDriver(String),
    /// No driver runs on this operating system.
    #[error("no driver runs on {0}; Hotseat runs on Linux and macOS")]
    UnsupportedPlatform(String),
}

/// The host's result type.
pub type Result<T, E = HostError> = std::result::Result<T, E>;
