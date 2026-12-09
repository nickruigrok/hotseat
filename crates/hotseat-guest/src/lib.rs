//! `hotseat-guest`'s core, kept apart from its PID 1 entry point so it is
//! tested on any platform:
//!
//! - [`arbiter`]: who drives the Seat, enforced atomically.
//! - [`damage`]: screen geometry and changed regions.
//! - [`shell`]: the desktop and its software renderer.
//! - [`encoder`]: WebP tiles, H.264 and Opus for the live stream.
//! - [`wayland`]: the compositor apps draw into.
//! - [`audio`]: the speaker, into the encoder.
//! - [`control`]: the link to the host, and the session behind it.
//! - [`init`]: PID 1's duties and starting apps.

pub mod arbiter;
#[cfg(unix)]
pub mod audio;
#[cfg(unix)]
pub mod control;
pub mod damage;
pub mod encoder;
#[cfg(unix)]
pub mod init;
pub mod shell;
#[cfg(target_os = "linux")]
mod vsock;
#[cfg(unix)]
pub mod wayland;
