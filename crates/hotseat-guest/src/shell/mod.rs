//! The desktop shell: a classic window manager and the software
//! compositor that draws it.
//!
//! - [`desktop`]: the desktop's icons, from `Desktop` in the apps' home.
//! - [`theme`]: resolves a Seat's theme into colors and layout choices.
//! - [`text`]: single-line labels.
//! - [`wm`]: windows, taskbar, snapping, `Alt+Tab` and shortcuts.
//! - [`render`]: draws it all, redrawing only damage.

pub mod desktop;
pub mod render;
pub mod text;
pub mod theme;
pub mod wm;

pub use desktop::{DesktopDir, DesktopItem, DesktopKind};
pub use render::ShellRenderer;
pub use text::{TextRenderer, TextStyle};
pub use theme::{LockedTheme, Palette, ShellStyle};
pub use wm::{
    Horizontal, Hover, Overlay, Placement, ResizeEdges, ShellAction, Switcher, TaskbarLayout,
    TitleButton, Vertical, Window, WindowId, WindowManager,
};

/// A screen coordinate as `f32` for drawing.
#[expect(
    clippy::cast_precision_loss,
    reason = "screen coordinates are far below 2^24, where f32 is exact"
)]
pub(crate) const fn to_f32(value: i32) -> f32 {
    value as f32
}

/// A drawing measure rounded toward zero to whole pixels, saturating.
#[expect(
    clippy::cast_possible_truncation,
    reason = "float to int casts saturate, and label measures are small"
)]
pub(crate) const fn to_i32(value: f32) -> i32 {
    value as i32
}

/// A color channel, rounded and limited to `0..=255`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to the u8 range first"
)]
pub(crate) fn to_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}
