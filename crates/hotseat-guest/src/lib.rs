//! `hotseat-guest`'s core, kept apart from its PID 1 entry point so it is
//! tested on any platform:
//!
//! - [`apps`]: the apps the Start menu offers, from desktop entries.
//! - [`mime`]: which apps open a file, by its MIME type and
//!   `mimeapps.list`.
//! - [`arbiter`]: who drives the Seat, enforced atomically.
//! - [`calendar`]: dates in UTC, for the clock, files and screenshots.
//! - [`time_zone`]: time zones' offsets from UTC, from the zone database.
//! - [`damage`]: screen geometry and changed regions.
//! - [`shell`]: the desktop and its software renderer.
//! - [`ui`]: drawing, wallpapers, widgets and windows the shell and the
//!   built-in apps share.
//! - [`encoder`]: WebP tiles, H.264 and Opus for the live stream.
//! - [`wayland`]: the compositor apps draw into.
//! - [`a11y`]: windows' accessibility trees, and the refs agents click.
//! - [`portal`]: the desktop portal's settings, the color scheme apps
//!   follow.
//! - [`audio`]: the speaker, into the encoder.
//! - [`control`]: the link to the host, and the session behind it.
//! - [`contain`]: the app container, where a microVM Seat's apps may use
//!   `sudo` without reaching the guest or the host.
//! - [`files`]: files the host puts on the Seat and gets from it.
//! - `elf`: whether an ELF file is a program to run or a shared library.
//! - [`file_uri`]: `file:` URIs and the `text/uri-list`s that carry them.
//! - [`shell_ipc`]: the desktop's local socket for the built-in apps.
//! - [`open`]: `hotseat-guest open`, the apps' `xdg-open`.
//! - [`archive`]: archives extracted beside themselves.
//! - [`extract_app`]: `hotseat-guest extract`, the Archive Extractor,
//!   which shows an archive's progress when it takes long.
//! - [`settings`]: the built-in Settings app.
//! - [`files_app`]: the built-in Files app.
//! - [`image_app`]: the built-in Image Viewer.
//! - [`editor_app`]: the built-in Text Editor.
//! - [`preview_app`]: Quick Look, a file's preview on `Space`.
//! - [`monitor_app`]: the built-in Activity Monitor.
//! - [`trash`]: the apps' user's Trash, kept as the Trash specification
//!   says.
//! - [`cdp`]: the browser's `DevTools` protocol, on the Seat's loopback.
//! - [`profile`]: the browser's profile, readied to open only the page
//!   a cold start asks for.
//! - [`egress`]: the apps' way out, through the host's egress proxy.
//! - [`watch`]: folders watched for changes made anywhere, with
//!   `inotify`.
//! - [`install_app`]: the Package Installer, for `.deb` packages, which
//!   also uninstalls a package whose app was deleted from the Trash.
//! - [`app_trash`]: apps moved to the Trash from Files, and what deleting
//!   them removes.
//! - [`init`]: PID 1's duties and starting apps.
//! - [`xwayland`]: X11 apps, through Xwayland started when one connects.

#[cfg(unix)]
pub mod a11y;
#[cfg(unix)]
pub mod app_trash;
pub mod apps;
pub mod arbiter;
#[cfg(unix)]
pub mod archive;
#[cfg(unix)]
pub mod audio;
pub mod calendar;
#[cfg(unix)]
pub mod cdp;
#[cfg(unix)]
pub mod contain;
#[cfg(unix)]
pub mod control;
pub mod damage;
#[cfg(unix)]
pub mod editor_app;
#[cfg(unix)]
pub mod egress;
#[cfg(unix)]
mod elf;
pub mod encoder;
#[cfg(unix)]
pub mod extract_app;
#[cfg(unix)]
pub mod file_uri;
#[cfg(unix)]
pub mod files;
#[cfg(unix)]
pub mod files_app;
#[cfg(unix)]
pub mod image_app;
#[cfg(unix)]
pub mod init;
#[cfg(unix)]
pub mod install_app;
pub mod mime;
#[cfg(unix)]
pub mod monitor_app;
#[cfg(target_os = "linux")]
mod netdev;
#[cfg(unix)]
pub mod open;
#[cfg(unix)]
pub mod portal;
#[cfg(unix)]
pub mod preview_app;
#[cfg(unix)]
pub mod profile;
#[cfg(unix)]
pub mod settings;
pub mod shell;
#[cfg(unix)]
pub mod shell_ipc;
#[cfg(target_os = "linux")]
mod swap;
pub mod time_zone;
#[cfg(unix)]
pub mod trash;
pub mod ui;
#[cfg(target_os = "linux")]
mod vsock;
#[cfg(unix)]
pub mod watch;
#[cfg(unix)]
pub mod wayland;
#[cfg(unix)]
pub mod xwayland;
