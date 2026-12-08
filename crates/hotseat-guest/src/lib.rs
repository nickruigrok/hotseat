//! `hotseat-guest`'s core, kept apart from its PID 1 entry point so it is
//! tested on any platform:
//!
//! - [`arbiter`]: who drives the Seat, enforced atomically.
//! - [`damage`]: screen geometry and changed regions.
//! - [`shell`]: the desktop and its software renderer.
//! - [`encoder`]: WebP tiles, H.264 and Opus for the live stream.

pub mod arbiter;
pub mod damage;
pub mod encoder;
pub mod shell;
