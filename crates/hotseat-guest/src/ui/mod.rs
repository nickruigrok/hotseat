//! The OS's own look, shared by the desktop shell and the built-in apps:
//!
//! - [`draw`]: drawing primitives and cached labels.
//! - [`wallpaper`]: the built-in wallpapers and custom images.
//! - [`widgets`]: the controls the built-in apps are made of.
//! - [`window`]: a Wayland window that runs an [`window::AppView`].

pub mod draw;
pub mod wallpaper;
pub mod widgets;
#[cfg(unix)]
pub mod window;
