//! The Hotseat host: runs each Seat in an isolated sandbox through a
//! [`SeatDriver`] and serves the Seat API.
//!
//! - [`driver`]: the one seam between Hotseat and each sandbox.
//! - [`guest_conn`]: the host's connection to the guest inside a Seat.
//! - [`manager`]: every Seat's lifecycle, above the driver.
//! - [`network`]: each Seat's egress policy and the proxy enforcing it.
//! - [`profiles`]: persistent `/home/seat` profiles, one Seat at a time.
//! - [`tokens`]: short-lived viewer tokens for one Seat each.
//! - [`api`]: the Seat API over HTTP and WebSocket.

pub mod api;
pub mod driver;
pub mod guest_conn;
pub mod manager;
pub mod network;
pub mod profiles;
pub mod tokens;
mod viewer_page;

pub use driver::{DriverConfig, DriverKind, GuestTransport, RunningSeat, SeatDriver};
pub use manager::SeatManager;
pub use network::{EgressGuard, EgressRules};
pub use tokens::{TokenSigner, ViewerScope};

use hotseat_proto::SeatId;

/// Why the host could not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// `--driver` named no driver.
    #[error("unknown driver {0:?}; expected firecracker, libkrun or gvisor")]
    UnknownDriver(String),
    /// No driver runs on this operating system.
    #[error("no driver runs on {0}; Hotseat runs on Linux and macOS")]
    UnsupportedPlatform(String),
    /// The driver can't run here, or failed.
    #[error("{0}")]
    Driver(String),
    /// The driver can't pause or restore Seats.
    #[error("the {0} driver can't pause or resume Seats")]
    SnapshotsUnsupported(DriverKind),
    /// No Seat has this id.
    #[error("no seat {0}")]
    SeatNotFound(SeatId),
    /// The Seat is paused, so it can't do that.
    #[error("seat {0} is paused")]
    SeatPaused(SeatId),
    /// Another Seat holds the profile.
    #[error("the profile {0:?} is in use by another seat")]
    ProfileInUse(String),
    /// The Seat's settings can't be run.
    #[error("invalid seat spec: {0}")]
    InvalidSpec(String),
    /// The request asks for something out of bounds.
    #[error("{0}")]
    InvalidRequest(String),
    /// The host is stopping, so it starts no Seats.
    #[error("the host is shutting down")]
    ShuttingDown,
    /// The guest isn't connected any more.
    #[error("the seat's guest disconnected")]
    GuestDisconnected,
    /// The guest didn't answer in time.
    #[error("the seat's guest didn't answer in time")]
    GuestTimeout,
    /// The guest sent something it shouldn't.
    #[error("the seat's guest broke protocol: {0}")]
    GuestProtocol(String),
    /// The system has no randomness to give.
    #[error("no randomness available: {0}")]
    Random(String),
    /// A file, socket or process failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The host's result type.
pub type Result<T, E = HostError> = std::result::Result<T, E>;
