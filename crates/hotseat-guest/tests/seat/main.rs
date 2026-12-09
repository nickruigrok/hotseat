//! The guest against real Wayland apps and a real host.
#![cfg(test)]
#![cfg(unix)]

mod app;
mod compositor;
mod control;
mod xwayland;
