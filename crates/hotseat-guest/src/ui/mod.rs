//! The OS's own look, shared by the desktop shell and the built-in apps:
//!
//! - [`draw`]: drawing primitives and cached labels.
//! - [`icons`]: app icons, the launcher's glyph and line glyphs.
//! - [`motion`]: short eased transitions.
//! - [`open_with`]: a file's `Open with` submenu, on the desktop and in
//!   Files alike.
//! - [`pane`]: a window's sidebar and scrolling content sheet.
//! - [`text_field`]: a one-line text field's text, caret and selection.
//! - [`tokens`]: Clarity's radii, spacing and sizes, shared by everything.
//! - [`wallpaper`]: the built-in wallpapers and custom images.
//! - [`widgets`]: the controls the built-in apps are made of.
//! - [`window`]: a Wayland window that runs an [`window::AppView`].

pub mod draw;
pub mod icons;
pub mod motion;
pub mod open_with;
pub mod pane;
#[cfg(unix)]
pub mod text_field;
pub mod tokens;
pub mod wallpaper;
pub mod widgets;
#[cfg(unix)]
pub mod window;
