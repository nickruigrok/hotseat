//! A built-in app's link to the desktop, shared by the Image Viewer, the
//! Text Editor, Quick Look and the Activity Monitor: the desktop's theme,
//! read again when the window is configured, and the requests the app
//! makes of it through the shell socket ([`crate::shell_ipc`]).

use std::io;
use std::path::Path;

use thiserror::Error;

use super::window::{self, AppView, WindowError};
use crate::shell::{Palette, ShellStyle};
use crate::shell_ipc::{self, ShellClient, ShellInfo, ShellRequest};

/// Why a built-in app couldn't run.
#[derive(Debug, Error)]
pub enum AppError {
    /// There is no `XDG_RUNTIME_DIR` to find the desktop in.
    #[error("XDG_RUNTIME_DIR isn't set")]
    NoRuntimeDir,
    /// The desktop's shell socket didn't answer.
    #[error("the desktop didn't answer: {0}")]
    Shell(#[from] io::Error),
    /// The window couldn't open or failed.
    #[error(transparent)]
    Window(#[from] WindowError),
}

/// The desktop as an app sees it: its theme, and the socket to ask it
/// things through, when connected.
#[derive(Debug)]
pub struct ShellLink {
    client: Option<ShellClient>,
    info: ShellInfo,
    style: ShellStyle,
}

impl ShellLink {
    /// Connects to the desktop the environment names
    /// (`XDG_RUNTIME_DIR`) and reads its theme.
    ///
    /// # Errors
    ///
    /// When there is no runtime directory or the desktop doesn't answer.
    pub fn connect() -> Result<Self, AppError> {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or(AppError::NoRuntimeDir)?;
        let mut client = ShellClient::connect(&shell_ipc::socket_path(Path::new(&runtime_dir)))?;
        let info = client.request(&ShellRequest::GetInfo)?;
        Ok(Self {
            client: Some(client),
            style: ShellStyle::resolve(&info.theme),
            info,
        })
    }

    /// A link to no desktop, showing `info`'s theme: requests fail.
    #[must_use]
    pub fn offline(info: ShellInfo) -> Self {
        Self {
            client: None,
            style: ShellStyle::resolve(&info.theme),
            info,
        }
    }

    /// What the desktop last said of itself.
    #[must_use]
    pub const fn info(&self) -> &ShellInfo {
        &self.info
    }

    /// The theme's colors.
    #[must_use]
    pub const fn palette(&self) -> Palette {
        self.style.palette
    }

    /// The theme's font for labels, if it sets one.
    #[must_use]
    pub fn font(&self) -> Option<&str> {
        self.style.font.as_deref()
    }

    /// Whether the desktop's theme reduces motion.
    #[must_use]
    pub const fn reduced_motion(&self) -> bool {
        self.style.reduced_motion
    }

    /// Reads the desktop's theme again; returns whether it changed.
    pub fn refresh(&mut self) -> bool {
        let Some(client) = &mut self.client else {
            return false;
        };
        let Ok(info) = client.request(&ShellRequest::GetInfo) else {
            return false;
        };
        let changed = info != self.info;
        self.style = ShellStyle::resolve(&info.theme);
        self.info = info;
        changed
    }

    /// Asks the desktop for `request`.
    ///
    /// # Errors
    ///
    /// Why the desktop refused it or couldn't be reached, in words to show.
    pub fn request(&mut self, request: &ShellRequest) -> Result<(), String> {
        let client = self
            .client
            .as_mut()
            .ok_or_else(|| "the desktop isn't reachable".to_owned())?;
        let info = client.request(request).map_err(|error| error.to_string())?;
        self.style = ShellStyle::resolve(&info.theme);
        self.info = info;
        Ok(())
    }
}

/// The desktop's state as a test shows it: the default theme in `scheme`.
#[cfg(test)]
pub(crate) fn test_info(scheme: hotseat_proto::ColorScheme) -> ShellInfo {
    ShellInfo {
        theme: hotseat_proto::Theme::Mode(scheme),
        scheme,
        locked: crate::shell::LockedTheme::default(),
        viewport: hotseat_proto::Viewport::default(),
        xwayland_active: false,
        files_dir: std::path::PathBuf::from("/home/seat"),
        apps_count: 0,
        browser: String::new(),
        version: "0.0.0".to_owned(),
    }
}

/// Connects to the desktop, makes the app's view from the link with
/// `view`, and runs it in a window of `size` until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run<V: AppView + 'static>(
    view: impl FnOnce(ShellLink) -> V,
    size: (u32, u32),
) -> Result<(), AppError> {
    let link = ShellLink::connect()?;
    window::run(view(link), size)?;
    Ok(())
}
