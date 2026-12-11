//! The OS's own look, shared by the desktop shell and the built-in apps:
//!
//! - [`draw`]: drawing primitives and cached labels.
//! - [`icons`]: app icons, the launcher's glyph and line glyphs.
//! - [`image_view`]: an image decoded within limits, fitted, zoomed and
//!   panned: the Image Viewer's and Quick Look's.
//! - [`motion`]: short eased transitions.
//! - [`open_with`]: a file's `Open with` submenu, on the desktop and in
//!   Files alike.
//! - [`pane`]: a window's sidebar and scrolling content sheet.
//! - [`read_file`]: a file a built-in app shows, read within a limit.
//! - [`shell_link`]: a built-in app's link to the desktop.
//! - [`targets`]: a built-in app's click targets, pressed and let go.
//! - [`text_field`]: a one-line text field's text, caret and selection.
//! - [`text_view`]: text in a monospaced grid with line numbers, to read
//!   or edit: the Text Editor's and Quick Look's.
//! - [`thumbnails`]: pictures made small on a worker, for Files' rows,
//!   Quick Look's folder and the desktop's icons.
//! - [`tokens`]: Clarity's radii, spacing and sizes, shared by everything.
//! - [`wallpaper`]: the built-in wallpapers and custom images.
//! - [`widgets`]: the controls the built-in apps are made of.
//! - [`window`]: a Wayland window that runs an [`window::AppView`].

pub mod draw;
pub mod icons;
#[cfg(unix)]
pub mod image_view;
pub mod motion;
pub mod open_with;
pub mod pane;
#[cfg(unix)]
pub mod read_file;
#[cfg(unix)]
pub mod shell_link;
pub mod targets;
#[cfg(unix)]
pub mod text_field;
#[cfg(unix)]
pub mod text_view;
#[cfg(unix)]
pub mod thumbnails;
pub mod tokens;
pub mod wallpaper;
pub mod widgets;
#[cfg(unix)]
pub mod window;
