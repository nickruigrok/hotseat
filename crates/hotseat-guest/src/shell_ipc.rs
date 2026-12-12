//! The desktop's local socket for the built-in apps, at
//! `$XDG_RUNTIME_DIR/hotseat-shell.sock`: newline-delimited JSON, one
//! request and one answer per line.
//!
//! - `{"type":"get_info"}` answers the desktop's [`ShellInfo`].
//! - `{"type":"set_theme","theme":…}` adds what a person chose in `theme`
//!   to their earlier choices, switches the desktop live, saves the choices
//!   for the next boot, and answers the new [`ShellInfo`].
//! - `{"type":"download","path":…}` has the viewer of the person driving
//!   the Seat save the file at `path` in the files directory, if the host
//!   could get it, and answers the [`ShellInfo`].
//! - `{"type":"open","path":…}` opens the file at the absolute `path`
//!   with its default app, as the XDG MIME specifications pick it (the
//!   Seat's browser when nothing else opens it), or, with `"appId":…`,
//!   with that one of the apps that open it, and answers the
//!   [`ShellInfo`].
//! - `{"type":"open_url","url":…}` opens the `http` or `https` address
//!   `url` in the Seat's browser, with its flags, and answers the
//!   [`ShellInfo`].
//! - `{"type":"open_terminal","path":…}` opens a terminal in the folder at
//!   the absolute `path`, a real folder in the apps' home, and answers the
//!   [`ShellInfo`].
//! - `{"type":"handlers","path":…}` answers the apps that open the file
//!   at the absolute `path`, its default first ([`FileHandler`]).
//! - `{"type":"set_default_handler","path":…,"appId":…}` makes that one
//!   of the apps that open the file at the absolute `path` in the apps'
//!   home the default for its type, in the user's `mimeapps.list`, and
//!   answers the [`ShellInfo`].
//! - `{"type":"notify","message":…,"refresh":…}` shows `message` on one
//!   line in a toast at the foot of the screen ([`toast_note`]), lists the
//!   desktop's folder again when `refresh` is true, and answers the
//!   [`ShellInfo`]: how an archive's extraction went.
//!
//! It changes only how the desktop looks, hands the person a file, opens
//! one, a web page or a terminal, and remembers which app opens which:
//! never egress, who drives, other files or secrets. The socket is the
//! apps' user's alone, and a connection that sits idle is closed;
//! [`ShellClient`] connects again.
//!
//! # Precedence
//!
//! A person may choose light or dark, the accent, wallpapers, the taskbar,
//! window buttons, corner radius and clock. The rest
//! (chrome, font, launcher icon, surface, border and text colors) is the
//! host's alone: it is dropped from what an app sends and from
//! `~/.config/hotseat/settings.json`, where the choices are kept.
//!
//! The desktop shows the host's theme with the person's choices on top
//! ([`personalize`]), from boot and each time the host configures the
//! Seat. A live update from the host wins over the choices it overlaps,
//! which are forgotten ([`yield_to_host`]), so it holds when the host
//! connects again.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hotseat_proto::{ColorScheme, Theme, ThemeConfig, ThemePalette, Viewport};
use rustix::fs::{AtFlags, Mode, OFlags};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, oneshot, watch};

use crate::apps::Removal;
use crate::init::SeatUser;
pub use crate::mime::FileHandler;
use crate::open::WebUrl;
use crate::shell::LockedTheme;
use crate::shell::text::MAX_LABEL_BYTES;

/// The socket's name in the runtime directory.
pub const SOCKET_NAME: &str = "hotseat-shell.sock";
/// The longest request or answer line: enough for a theme holding two
/// custom wallpapers.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// The most apps connected at once; more are turned away.
const MAX_CLIENTS: usize = 8;
/// How long to wait after the socket fails to accept, so a lasting
/// failure doesn't spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// How long an app may take to send a request, idle included, before its
/// connection is closed and its place freed.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the compositor may take to answer a request before the server
/// frees the client's slot. Kept longer than [`CLIENT_TIMEOUT`] so a
/// stalled compositor times out on the client once rather than closing
/// with EOF and triggering a reconnect retry.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an app may take to read the answer.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an app waits on the desktop to take a request or answer it,
/// so a desktop that hangs shows as an error instead of a frozen app.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most of a connection's line buffer kept between requests, so an
/// idle app doesn't hold a large request's memory.
const KEPT_LINE_BYTES: usize = 4096;
/// Where in the home the saved theme is kept.
const SETTINGS_DIRS: [&str; 2] = [".config", "hotseat"];
const SETTINGS_FILE: &str = "settings.json";

/// A request to the desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ShellRequest {
    /// What the desktop looks like and runs.
    GetInfo,
    /// Adds a person's choices to the desktop's theme (see the module's
    /// precedence).
    SetTheme {
        /// What the person chose; the host's own fields are ignored.
        theme: Theme,
    },
    /// Has the person's viewer save a file from the files directory.
    Download {
        /// Its path in the files directory.
        path: String,
    },
    /// Opens a file with its default app, or the one `app_id` names; a
    /// folder, with none named, opens in Files.
    Open {
        /// Its absolute path.
        path: PathBuf,
        /// The desktop file id of the app to open it with, one of those
        /// that open it; its default app when there is none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<String>,
    },
    /// Opens a web page in the Seat's browser.
    OpenUrl {
        /// Its address, checked as it is read.
        url: WebUrl,
    },
    /// Shows a file or a folder in Quick Look.
    Preview {
        /// Its absolute path, in the apps' home.
        path: PathBuf,
    },
    /// Starts an installed app, as the Start menu does.
    Launch {
        /// The app's desktop file id.
        app_id: String,
    },
    /// Opens a terminal in a folder.
    OpenTerminal {
        /// Its absolute path, in the apps' home.
        path: PathBuf,
    },
    /// The apps that open a file, its default first.
    Handlers {
        /// Its absolute path.
        path: PathBuf,
    },
    /// Makes one of the apps that open a file the default for its type.
    SetDefaultHandler {
        /// Its absolute path, in the apps' home.
        path: PathBuf,
        /// The app's desktop file id.
        app_id: String,
    },
    /// How an installed app may be removed, by where its entry is.
    AppRemoval {
        /// The app's desktop file id.
        app_id: String,
    },
    /// Uninstalls the package an app the app container's root installed
    /// came in, as deleting the app from the Trash does.
    UninstallApp {
        /// The app's desktop file id.
        app_id: String,
    },
    /// Shows a short note, such as how an archive's extraction went, and
    /// lists the desktop's folder again for what it made.
    Notify {
        /// The note.
        message: String,
        /// Whether to list the desktop's folder again: something there
        /// changed.
        refresh: bool,
    },
}

/// `message` as a toast shows it: on one line, each control character a
/// space, trimmed and cut to what a label shows, never holding more;
/// `None` when nothing is left to show.
#[must_use]
pub fn toast_note(message: &str) -> Option<String> {
    let start = message.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    let mut note = String::new();
    for c in start.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if note.len() + c.len_utf8() > MAX_LABEL_BYTES {
            break;
        }
        note.push(c);
    }
    note.truncate(note.trim_end().len());
    (!note.is_empty()).then_some(note)
}

/// The desktop's answer: its state, or why the request failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellResponse {
    /// The desktop's state.
    Info(ShellInfo),
    /// The apps that open a file, its default first.
    Handlers(Vec<FileHandler>),
    /// How an app may be removed; none for one of the Seat image's own.
    Removal(Option<Removal>),
    /// Why the request failed.
    Error(String),
}

/// What the desktop looks like and runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellInfo {
    /// The theme, with the host's and the person's choices merged.
    pub theme: Theme,
    /// Light or dark, as the theme resolves.
    pub scheme: ColorScheme,
    /// Which controls the host locked for the active color scheme.
    #[serde(default)]
    pub locked: LockedTheme,
    /// The screen.
    pub viewport: Viewport,
    /// Whether an X server runs for X11 apps right now.
    pub xwayland_active: bool,
    /// Where files put on the Seat go: the apps' home.
    pub files_dir: PathBuf,
    /// How many apps the Start menu offers.
    pub apps_count: usize,
    /// The program the Seat starts as its browser, which the Start menu
    /// offers whether or not a desktop entry names it, so the
    /// Applications view in Files lists the same apps.
    pub browser: String,
    /// The guest's version.
    pub version: String,
}

/// The socket in `runtime_dir`.
#[must_use]
pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(SOCKET_NAME)
}

/// `theme` as a full configuration.
#[must_use]
pub fn theme_config(theme: &Theme) -> ThemeConfig {
    match theme {
        Theme::Mode(scheme) => ThemeConfig {
            mode: Some(*scheme),
            ..ThemeConfig::default()
        },
        Theme::Config(config) => config.as_ref().clone(),
    }
}

/// `host`'s theme with the appearance a person chose in Settings, saved
/// as `saved`, on top (see the module's precedence). When `host` sets
/// `locked: true`, any field explicitly configured in `host` is kept and
/// cannot be overridden by `saved`. From an empty `host`, it is what of
/// `saved` a person may choose.
#[must_use]
pub fn personalize(host: Theme, saved: Option<&Theme>) -> Theme {
    fn take<T>(host_slot: &mut Option<T>, saved_slot: Option<T>, locked: bool) {
        if !(locked && host_slot.is_some()) {
            *host_slot = saved_slot.or(host_slot.take());
        }
    }
    let Some(saved) = saved else {
        return host;
    };
    let saved = theme_config(saved);
    let mut config = theme_config(&host);
    let locked = config.locked == Some(true);
    take(&mut config.mode, saved.mode, locked);
    take(&mut config.taskbar, saved.taskbar, locked);
    take(&mut config.window_controls, saved.window_controls, locked);
    take(&mut config.clock, saved.clock, locked);
    take(&mut config.reduced_motion, saved.reduced_motion, locked);
    take(&mut config.radius, saved.radius, locked);
    let host_shared_accent = locked && config.accent.is_some();
    let both_accents_locked = locked
        && config.light.as_ref().is_some_and(|p| p.accent.is_some())
        && config.dark.as_ref().is_some_and(|p| p.accent.is_some());
    if !(host_shared_accent || both_accents_locked) {
        config.accent = saved.accent.or(config.accent);
    }
    for (palette, chosen) in [
        (&mut config.light, saved.light),
        (&mut config.dark, saved.dark),
    ] {
        let Some(chosen) = chosen else {
            continue;
        };
        let palette = palette.get_or_insert_with(ThemePalette::default);
        if !(host_shared_accent || locked && palette.accent.is_some()) {
            palette.accent = chosen.accent.or(palette.accent.take());
        }
        if !(locked && palette.wallpaper.is_some()) {
            palette.wallpaper = chosen.wallpaper.or(palette.wallpaper.take());
        }
    }
    Theme::Config(Box::new(config))
}

/// Drops fields from `choices` that `host` explicitly locked, keeping only
/// what a person is allowed to set so locked edits are never saved.
#[must_use]
pub fn allow_choices(host: &Theme, choices: &Theme) -> Theme {
    let mut choices = theme_config(&chosen(choices));
    let Theme::Config(host) = host else {
        return Theme::Config(Box::new(choices));
    };
    if host.locked != Some(true) {
        return Theme::Config(Box::new(choices));
    }
    if host.mode.is_some() {
        choices.mode = None;
    }
    if host.taskbar.is_some() {
        choices.taskbar = None;
    }
    if host.window_controls.is_some() {
        choices.window_controls = None;
    }
    if host.clock.is_some() {
        choices.clock = None;
    }
    if host.reduced_motion.is_some() {
        choices.reduced_motion = None;
    }
    if host.radius.is_some() {
        choices.radius = None;
    }
    let host_shared_accent = host.accent.is_some();
    let both_accents_locked = host.light.as_ref().is_some_and(|p| p.accent.is_some())
        && host.dark.as_ref().is_some_and(|p| p.accent.is_some());
    if host_shared_accent || both_accents_locked {
        choices.accent = None;
    }
    for (palette, host_palette) in [
        (&mut choices.light, host.light.as_ref()),
        (&mut choices.dark, host.dark.as_ref()),
    ] {
        let Some(palette) = palette else {
            continue;
        };
        if host_shared_accent || host_palette.is_some_and(|p| p.accent.is_some()) {
            palette.accent = None;
        }
        if host_palette.is_some_and(|p| p.wallpaper.is_some()) {
            palette.wallpaper = None;
        }
    }
    Theme::Config(Box::new(choices))
}

/// What a person may choose of `theme`, without the host's own fields.
#[must_use]
pub fn chosen(theme: &Theme) -> Theme {
    personalize(Theme::Config(Box::default()), Some(theme))
}

/// A person's `chosen` theme without what the host's live `update` sets,
/// so the host's newer word shows and holds (see the module's precedence).
#[must_use]
pub fn yield_to_host(chosen: &Theme, update: &Theme) -> Theme {
    fn yield_to<T, U>(chosen: &mut Option<T>, host: Option<&U>) {
        if host.is_some() {
            *chosen = None;
        }
    }
    let mut chosen = theme_config(chosen);
    let update = theme_config(update);
    yield_to(&mut chosen.mode, update.mode.as_ref());
    yield_to(&mut chosen.taskbar, update.taskbar.as_ref());
    yield_to(&mut chosen.window_controls, update.window_controls.as_ref());
    yield_to(&mut chosen.clock, update.clock.as_ref());
    yield_to(&mut chosen.reduced_motion, update.reduced_motion.as_ref());
    yield_to(&mut chosen.radius, update.radius.as_ref());
    yield_to(&mut chosen.accent, update.accent.as_ref());
    for (palette, host) in [
        (&mut chosen.light, update.light.as_ref()),
        (&mut chosen.dark, update.dark.as_ref()),
    ] {
        let Some(palette) = palette else {
            continue;
        };
        // The host's shared accent shows in both schemes.
        yield_to(&mut palette.accent, update.accent.as_ref());
        yield_to(
            &mut palette.accent,
            host.and_then(|host| host.accent.as_ref()),
        );
        yield_to(
            &mut palette.wallpaper,
            host.and_then(|host| host.wallpaper.as_ref()),
        );
    }
    Theme::Config(Box::new(chosen))
}

// ---- The saved theme ---------------------------------------------------------

/// The choices saved in `home`, if there is a valid file of them the
/// apps' `user` owns ([`load_config`]), without the host's own fields
/// ([`chosen`]).
#[must_use]
pub fn load_theme(home: &Path, user: Option<SeatUser>) -> Option<Theme> {
    load_config::<Theme>(home, user, SETTINGS_FILE, MAX_LINE_BYTES)
        .as_ref()
        .map(chosen)
}

/// Saves `theme` in `home` for the next boot ([`save_config`]).
///
/// # Errors
///
/// When the folder or file can't be written.
pub fn save_theme(home: &Path, user: Option<SeatUser>, theme: &Theme) -> io::Result<()> {
    save_config(home, user, SETTINGS_FILE, theme)
}

// ---- The person's config files ----------------------------------------------

/// The value saved as JSON in the file `name` of the settings folder in
/// `home`, if it is a regular file the apps' `user` owns, at most `max`
/// bytes long and valid. Read without following symbolic links, so a link
/// in the home can't point the guest at a file of root's, and without
/// waiting on anything but a regular file.
pub(crate) fn load_config<T: DeserializeOwned>(
    home: &Path,
    user: Option<SeatUser>,
    name: &str,
    max: usize,
) -> Option<T> {
    let dir = settings_dir(home, user, false).ok()?;
    let file = File::from(
        rustix::fs::openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let metadata = file.metadata().ok()?;
    let owned = user.is_none_or(|user| metadata.uid() == user.uid);
    if !metadata.is_file() || !owned {
        return None;
    }
    let mut json = Vec::new();
    file.take(u64::try_from(max).ok()? + 1)
        .read_to_end(&mut json)
        .ok()?;
    let value = (json.len() <= max)
        .then(|| serde_json::from_slice(&json).ok())
        .flatten();
    if value.is_none() {
        tracing::warn!(
            file = name,
            "a saved desktop file isn't valid; it is ignored"
        );
    }
    value
}

/// Saves `value` as JSON in the file `name` of the settings folder in
/// `home`: written to a new file the apps' `user` owns, then renamed over
/// the last, and never through a symbolic link, as the guest writes as
/// root into the user's home.
///
/// # Errors
///
/// When the folder or file can't be written.
pub(crate) fn save_config<T: Serialize>(
    home: &Path,
    user: Option<SeatUser>,
    name: &str,
    value: &T,
) -> io::Result<()> {
    let json = serde_json::to_vec(value)?;
    let temp = format!("{name}.tmp");
    let dir = settings_dir(home, user, true)?;
    match rustix::fs::unlinkat(&dir, temp.as_str(), AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let file = File::from(rustix::fs::openat(
        &dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let saved = write_settings(&file, &json, user).and_then(|()| {
        rustix::fs::renameat(&dir, temp.as_str(), &dir, name).map_err(io::Error::from)
    });
    if saved.is_err() {
        // Best effort: the next save removes it too.
        let _ = rustix::fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
    }
    saved
}

/// Writes `json` to the new settings `file`, the `user`'s alone whatever
/// the umask.
fn write_settings(mut file: &File, json: &[u8], user: Option<SeatUser>) -> io::Result<()> {
    rustix::fs::fchmod(file, Mode::from_raw_mode(0o600))?;
    if let Some(user) = user {
        std::os::unix::fs::fchown(file, Some(user.uid), Some(user.gid))?;
    }
    file.write_all(json)?;
    file.sync_all()
}

/// The settings folder in `home`, made (and given to `user`) when `create`
/// and missing, opened one folder at a time without following links. Each
/// folder must be the `user`'s, or the guest's own while it hands over one
/// it just made, so a folder swapped in between isn't used.
fn settings_dir(home: &Path, user: Option<SeatUser>, create: bool) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = rustix::fs::open(home, flags, Mode::empty())?;
    for name in SETTINGS_DIRS {
        let made = create
            && match rustix::fs::mkdirat(&dir, name, Mode::from_raw_mode(0o700)) {
                Ok(()) => true,
                Err(rustix::io::Errno::EXIST) => false,
                Err(error) => return Err(error.into()),
            };
        dir = rustix::fs::openat(&dir, name, flags, Mode::empty())?;
        let Some(user) = user else {
            continue;
        };
        let owner = rustix::fs::fstat(&dir)?.st_uid;
        let expected = if made {
            rustix::process::geteuid().as_raw()
        } else {
            user.uid
        };
        if owner != expected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the settings folder isn't the apps' user's",
            ));
        }
        if made {
            std::os::unix::fs::fchown(&dir, Some(user.uid), Some(user.gid))?;
        }
    }
    Ok(dir)
}

// ---- The server, on the guest's I/O thread ------------------------------------

/// Asks the compositor's thread to answer a request: `None` once it has
/// stopped.
pub type Ask = Arc<dyn Fn(ShellRequest) -> Option<oneshot::Receiver<ShellResponse>> + Send + Sync>;

/// Serves the built-in apps on `listener` until the runtime stops. Each
/// request goes to the compositor through `ask`.
pub async fn serve(listener: tokio::net::UnixListener, ask: Ask) {
    let clients = Arc::new(Semaphore::new(MAX_CLIENTS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                tracing::warn!(%error, "accepting an app on the shell socket failed");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&clients).try_acquire_owned() else {
            continue;
        };
        let ask = Arc::clone(&ask);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = serve_client(stream, &ask).await {
                tracing::debug!(%error, "an app's shell connection ended");
            }
        });
    }
}

/// Saves in `home`, as `user`, each of the person's choices the compositor
/// sends on `saves`, the latest first when they come faster than the disk.
/// Returns once the compositor dropped its sender, after saving what it
/// sent last: `changed` reports a value not yet seen before the close.
pub async fn save_latest(
    mut saves: watch::Receiver<Option<Theme>>,
    home: PathBuf,
    user: Option<SeatUser>,
) {
    while saves.changed().await.is_ok() {
        let Some(theme) = saves.borrow_and_update().clone() else {
            continue;
        };
        let home = home.clone();
        match tokio::task::spawn_blocking(move || save_theme(&home, user, &theme)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "saving the desktop settings failed"),
            Err(error) => tracing::warn!(%error, "saving the desktop settings stopped"),
        }
    }
}

async fn serve_client(stream: tokio::net::UnixStream, ask: &Ask) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read);
    let mut line = Vec::new();
    loop {
        line.clear();
        line.shrink_to(KEPT_LINE_BYTES);
        let limit = u64::try_from(MAX_LINE_BYTES).unwrap_or(u64::MAX) + 1;
        let mut request = (&mut reader).take(limit);
        // An app that sits idle, or sends slowly, gives its place back.
        let read = request.read_until(b'\n', &mut line);
        let Ok(read) = tokio::time::timeout(READ_TIMEOUT, read).await else {
            return Ok(());
        };
        if read? == 0 {
            return Ok(());
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too long",
            ));
        }
        let response = match serde_json::from_slice::<ShellRequest>(&line) {
            Ok(request) => {
                let Some(answer) = ask(request) else {
                    return Ok(());
                };
                // A compositor that never answers gives the place back.
                let Ok(Ok(response)) = tokio::time::timeout(ANSWER_TIMEOUT, answer).await else {
                    return Ok(());
                };
                response
            }
            Err(error) => ShellResponse::Error(error.to_string()),
        };
        let mut answer = serde_json::to_vec(&response)?;
        answer.push(b'\n');
        tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&answer))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    }
}

// ---- The client, in the built-in apps ------------------------------------------

/// A built-in app's connection to the desktop, made again when the
/// desktop has closed it.
#[derive(Debug)]
pub struct ShellClient {
    path: PathBuf,
    reader: BufReader<UnixStream>,
}

impl ShellClient {
    /// Connects to the socket at `path`.
    ///
    /// # Errors
    ///
    /// When nothing listens there.
    pub fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            reader: open(path)?,
        })
    }

    /// Sends `request` and waits for the desktop's state, on a new
    /// connection once if the desktop closed the last (as it does one that
    /// sat idle). Requests are safe to send twice: a download or an open
    /// repeats only when the desktop drops the connection mid-answer, and
    /// at worst asks to save or shows the file twice.
    ///
    /// # Errors
    ///
    /// When the connection fails, the desktop takes longer than
    /// [`CLIENT_TIMEOUT`] (`TimedOut`), or it refuses the request.
    pub fn request(&mut self, request: &ShellRequest) -> io::Result<ShellInfo> {
        match self.ask(request)? {
            ShellResponse::Info(info) => Ok(info),
            ShellResponse::Handlers(_) | ShellResponse::Removal(_) => Err(unexpected()),
            ShellResponse::Error(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
        }
    }

    /// Opens the file at the absolute `path` with the app `app_id` names,
    /// one of its [`ShellClient::handlers`], or with its default app.
    ///
    /// # Errors
    ///
    /// As [`ShellClient::request`].
    pub fn open_with(&mut self, path: &Path, app_id: Option<&str>) -> io::Result<ShellInfo> {
        self.request(&ShellRequest::Open {
            path: path.to_path_buf(),
            app_id: app_id.map(str::to_owned),
        })
    }

    /// The apps that open the file at the absolute `path`, its default
    /// first.
    ///
    /// # Errors
    ///
    /// As [`ShellClient::request`].
    pub fn handlers(&mut self, path: &Path) -> io::Result<Vec<FileHandler>> {
        let request = ShellRequest::Handlers {
            path: path.to_path_buf(),
        };
        match self.ask(&request)? {
            ShellResponse::Handlers(handlers) => Ok(handlers),
            ShellResponse::Info(_) | ShellResponse::Removal(_) => Err(unexpected()),
            ShellResponse::Error(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
        }
    }

    /// How the installed app `app_id` names may be removed.
    ///
    /// # Errors
    ///
    /// As [`ShellClient::request`].
    pub fn removal(&mut self, app_id: &str) -> io::Result<Option<Removal>> {
        let request = ShellRequest::AppRemoval {
            app_id: app_id.to_owned(),
        };
        match self.ask(&request)? {
            ShellResponse::Removal(removal) => Ok(removal),
            ShellResponse::Info(_) | ShellResponse::Handlers(_) => Err(unexpected()),
            ShellResponse::Error(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
        }
    }

    /// Sends `request` and reads the desktop's answer, as
    /// [`ShellClient::request`] does.
    fn ask(&mut self, request: &ShellRequest) -> io::Result<ShellResponse> {
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        let answer = match self.exchange(&line) {
            Err(error) if closed(&error) => {
                self.reader = open(&self.path)?;
                self.exchange(&line)?
            }
            answer => answer?,
        };
        Ok(serde_json::from_slice(&answer)?)
    }

    /// Sends one request `line` and reads the answer's, closing the socket
    /// and normalizing to [`io::ErrorKind::TimedOut`] if the exchange times
    /// out so a late reply cannot corrupt the next request.
    fn exchange(&mut self, line: &[u8]) -> io::Result<Vec<u8>> {
        let result = (|| -> io::Result<Vec<u8>> {
            self.reader.get_mut().write_all(line)?;
            let mut answer = Vec::new();
            let limit = u64::try_from(MAX_LINE_BYTES).unwrap_or(u64::MAX) + 1;
            if self
                .reader
                .by_ref()
                .take(limit)
                .read_until(b'\n', &mut answer)?
                == 0
            {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok(answer)
        })();
        if let Err(ref error) = result
            && matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        {
            // A late answer would be read as the next one's, so the next
            // request connects again.
            let _ = self.reader.get_ref().shutdown(std::net::Shutdown::Both);
            return Err(io::ErrorKind::TimedOut.into());
        }
        result
    }
}

/// A connection to the socket at `path` that gives up on a desktop that
/// stops answering.
fn open(path: &Path) -> io::Result<BufReader<UnixStream>> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    Ok(BufReader::new(stream))
}

/// The error for an answer of another kind than the request's.
fn unexpected() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the desktop answered something else",
    )
}

/// Whether `error` means the desktop closed the connection.
fn closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected
    )
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{TaskbarPosition, Wallpaper, WallpaperPreset, WindowChrome};

    use super::*;

    #[test]
    fn a_launch_names_an_installed_app_by_its_id_only() {
        let request: ShellRequest =
            serde_json::from_str(r#"{"type":"launch","appId":"foot"}"#).expect("parses");
        assert_eq!(
            request,
            ShellRequest::Launch {
                app_id: "foot".to_owned()
            }
        );
        let with_program = r#"{"type":"launch","appId":"foot","program":"/bin/sh"}"#;
        assert!(serde_json::from_str::<ShellRequest>(with_program).is_err());
    }

    #[test]
    fn requests_and_answers_read_as_documented() {
        let request: ShellRequest =
            serde_json::from_str(r#"{"type":"set_theme","theme":"dark"}"#).expect("parses");
        assert_eq!(
            request,
            ShellRequest::SetTheme {
                theme: Theme::Mode(ColorScheme::Dark)
            }
        );
        for bad in [
            r#"{"type":"set_egress"}"#,
            r#"{"type":"set_theme","theme":"neon"}"#,
            r#"{"type":"GetInfo"}"#,
        ] {
            assert!(serde_json::from_str::<ShellRequest>(bad).is_err(), "{bad}");
        }
        let error = serde_json::to_value(ShellResponse::Error("no".to_owned())).expect("json");
        assert_eq!(error, serde_json::json!({ "error": "no" }));

        let open = |json: &str| serde_json::from_str::<ShellRequest>(json).expect("parses");
        assert_eq!(
            open(r#"{"type":"open","path":"/a.pdf"}"#),
            ShellRequest::Open {
                path: "/a.pdf".into(),
                app_id: None
            }
        );
        assert_eq!(
            open(r#"{"type":"open","path":"/a.pdf","appId":"viewer"}"#),
            ShellRequest::Open {
                path: "/a.pdf".into(),
                app_id: Some("viewer".to_owned())
            }
        );
        assert_eq!(
            open(r#"{"type":"handlers","path":"/a.pdf"}"#),
            ShellRequest::Handlers {
                path: "/a.pdf".into()
            }
        );
        assert_eq!(
            open(r#"{"type":"set_default_handler","path":"/a.pdf","appId":"viewer"}"#),
            ShellRequest::SetDefaultHandler {
                path: "/a.pdf".into(),
                app_id: "viewer".to_owned()
            }
        );
        assert_eq!(
            open(r#"{"type":"preview","path":"/home/seat/Files/a.png"}"#),
            ShellRequest::Preview {
                path: "/home/seat/Files/a.png".into()
            }
        );
        assert_eq!(
            open(r#"{"type":"open_terminal","path":"/home/seat/Files"}"#),
            ShellRequest::OpenTerminal {
                path: "/home/seat/Files".into()
            }
        );
        let page = ShellRequest::OpenUrl {
            url: WebUrl::try_from("https://example.com/a".to_owned()).expect("valid"),
        };
        let json = serde_json::json!({ "type": "open_url", "url": "https://example.com/a" });
        assert_eq!(serde_json::to_value(&page).expect("json"), json);
        assert_eq!(open(&json.to_string()), page);
        for refused in [
            r#"{"type":"open_url","url":"file:///etc/passwd"}"#,
            r#"{"type":"open_url","url":"javascript:alert(1)"}"#,
            r#"{"type":"open_url","url":"https://"}"#,
        ] {
            assert!(
                serde_json::from_str::<ShellRequest>(refused).is_err(),
                "{refused}"
            );
        }
        let default_open = ShellRequest::Open {
            path: "/a.pdf".into(),
            app_id: None,
        };
        assert_eq!(
            serde_json::to_value(default_open).expect("json"),
            serde_json::json!({ "type": "open", "path": "/a.pdf" })
        );
        assert_eq!(
            open(r#"{"type":"notify","message":"Extracted a","refresh":true}"#),
            ShellRequest::Notify {
                message: "Extracted a".to_owned(),
                refresh: true
            }
        );
        let handlers = ShellResponse::Handlers(vec![FileHandler {
            id: "viewer".to_owned(),
            name: "Viewer".to_owned(),
        }]);
        assert_eq!(
            serde_json::to_value(handlers).expect("json"),
            serde_json::json!({ "handlers": [{ "id": "viewer", "name": "Viewer" }] })
        );
    }

    #[test]
    fn a_persons_appearance_wins_over_the_hosts_theme_but_not_its_chrome() {
        let host = Theme::Config(Box::new(ThemeConfig {
            chrome: Some(WindowChrome::Borderless),
            taskbar: Some(TaskbarPosition::Top),
            font: Some("Inter".to_owned()),
            ..ThemeConfig::default()
        }));
        let saved = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            chrome: Some(WindowChrome::Windowed),
            taskbar: Some(TaskbarPosition::Bottom),
            reduced_motion: Some(true),
            dark: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Arcs)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        assert_eq!(personalize(host.clone(), None), host);
        let only_chosen = theme_config(&chosen(&host));
        assert_eq!(only_chosen.taskbar, Some(TaskbarPosition::Top));
        assert_eq!((only_chosen.chrome, only_chosen.font), (None, None));
        let merged = theme_config(&personalize(host, Some(&saved)));
        assert_eq!(merged.mode, Some(ColorScheme::Dark));
        assert_eq!(merged.taskbar, Some(TaskbarPosition::Bottom));
        assert_eq!(merged.reduced_motion, Some(true));
        assert_eq!(merged.chrome, Some(WindowChrome::Borderless));
        assert_eq!(merged.font.as_deref(), Some("Inter"));
        assert_eq!(
            merged.dark.and_then(|palette| palette.wallpaper),
            Some(Wallpaper::Preset(WallpaperPreset::Arcs))
        );
    }

    #[test]
    fn locked_host_fields_cannot_be_overridden_while_unset_fields_stay_editable() {
        let host = Theme::Config(Box::new(ThemeConfig {
            locked: Some(true),
            mode: Some(ColorScheme::Dark),
            reduced_motion: Some(true),
            accent: Some("#635BFF".parse().expect("hex")),
            dark: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        let attempt = Theme::Config(Box::new(ThemeConfig {
            locked: Some(false),
            mode: Some(ColorScheme::Light),
            reduced_motion: Some(false),
            clock: Some(false),
            taskbar: Some(TaskbarPosition::Top),
            accent: Some("#E11D48".parse().expect("hex")),
            dark: Some(ThemePalette {
                accent: Some("#E11D48".parse().expect("hex")),
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Arcs)),
                ..ThemePalette::default()
            }),
            light: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Mesh)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));

        // Guests can never clear or set `locked` through chosen/settings.json.
        assert_eq!(theme_config(&chosen(&attempt)).locked, None);

        // `allow_choices` drops locked fields and keeps only editable ones.
        let allowed = theme_config(&allow_choices(&host, &attempt));
        assert_eq!(allowed.mode, None);
        assert_eq!(allowed.reduced_motion, None);
        assert_eq!(allowed.accent, None);
        assert_eq!(allowed.clock, Some(false));
        assert_eq!(allowed.taskbar, Some(TaskbarPosition::Top));
        assert_eq!(allowed.dark.as_ref().and_then(|p| p.accent.as_ref()), None);
        assert_eq!(
            allowed.dark.as_ref().and_then(|p| p.wallpaper.as_ref()),
            None
        );
        assert_eq!(
            allowed.light.as_ref().and_then(|p| p.wallpaper.as_ref()),
            Some(&Wallpaper::Preset(WallpaperPreset::Mesh))
        );

        // Even an unvalidated `saved` theme cannot override locked host fields.
        let merged = theme_config(&personalize(host, Some(&attempt)));
        assert_eq!(merged.locked, Some(true));
        assert_eq!(merged.mode, Some(ColorScheme::Dark));
        assert_eq!(merged.reduced_motion, Some(true));
        assert_eq!(
            merged.accent.as_ref().map(hotseat_proto::HexColor::as_str),
            Some("#635BFF")
        );
        assert_eq!(merged.clock, Some(false));
        assert_eq!(merged.taskbar, Some(TaskbarPosition::Top));
        assert_eq!(
            merged.dark.as_ref().and_then(|p| p.wallpaper.as_ref()),
            Some(&Wallpaper::Preset(WallpaperPreset::Dunes))
        );
        assert_eq!(merged.dark.as_ref().and_then(|p| p.accent.as_ref()), None);
    }

    #[test]
    fn single_scheme_accent_lock_leaves_other_scheme_editable() {
        // Single-scheme accent lock (only `dark.accent` set): drops
        // `dark.accent`, keeps `light.accent` and shared `accent` so light
        // mode stays customizable while `dark.accent` remains protected.
        let dark_only_host = Theme::Config(Box::new(ThemeConfig {
            locked: Some(true),
            dark: Some(ThemePalette {
                accent: Some("#818CF8".parse().expect("hex")),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        let accent_edit = Theme::Config(Box::new(ThemeConfig {
            accent: Some("#E11D48".parse().expect("hex")),
            light: Some(ThemePalette {
                accent: Some("#E11D48".parse().expect("hex")),
                ..ThemePalette::default()
            }),
            dark: Some(ThemePalette {
                accent: Some("#E11D48".parse().expect("hex")),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        let allowed_single = theme_config(&allow_choices(&dark_only_host, &accent_edit));
        assert_eq!(
            allowed_single
                .accent
                .as_ref()
                .map(hotseat_proto::HexColor::as_str),
            Some("#E11D48")
        );
        assert_eq!(
            allowed_single.dark.as_ref().and_then(|p| p.accent.as_ref()),
            None
        );
        assert_eq!(
            allowed_single
                .light
                .as_ref()
                .and_then(|p| p.accent.as_ref())
                .map(hotseat_proto::HexColor::as_str),
            Some("#E11D48")
        );
        let shared_only = Theme::Config(Box::new(ThemeConfig {
            accent: Some("#E11D48".parse().expect("hex")),
            ..ThemeConfig::default()
        }));
        let merged = personalize(dark_only_host, Some(&shared_only));
        let merged_cfg = theme_config(&merged);
        assert_eq!(
            merged_cfg
                .accent
                .as_ref()
                .map(hotseat_proto::HexColor::as_str),
            Some("#E11D48")
        );
        assert_eq!(
            merged_cfg
                .dark
                .as_ref()
                .and_then(|p| p.accent.as_ref())
                .map(hotseat_proto::HexColor::as_str),
            Some("#818CF8")
        );
        // Resolved styles use the user's accent in light mode and the host's
        // locked accent in dark mode.
        let mut dark_resolved = merged.clone();
        dark_resolved.apply_update(Theme::Mode(ColorScheme::Dark));
        assert_eq!(
            crate::shell::ShellStyle::resolve(&merged).palette.accent,
            crate::ui::draw::rgb(0xE1, 0x1D, 0x48)
        );
        assert_eq!(
            crate::shell::ShellStyle::resolve(&dark_resolved)
                .palette
                .accent,
            crate::ui::draw::rgb(0x81, 0x8C, 0xF8)
        );
    }

    #[test]
    fn the_hosts_live_update_wins_over_the_choices_it_overlaps() {
        let rose = Some(
            "#E11D48"
                .parse::<hotseat_proto::HexColor>()
                .expect("a color"),
        );
        let arcs = Some(Wallpaper::Preset(WallpaperPreset::Arcs));
        let palette = ThemePalette {
            accent: rose.clone(),
            wallpaper: arcs.clone(),
            ..ThemePalette::default()
        };
        let person = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            clock: Some(false),
            reduced_motion: Some(true),
            accent: rose.clone(),
            light: Some(palette.clone()),
            dark: Some(palette),
            ..ThemeConfig::default()
        }));
        let flipped = theme_config(&yield_to_host(&person, &Theme::Mode(ColorScheme::Light)));
        assert_eq!(flipped.mode, None);
        assert_eq!(flipped.clock, Some(false));
        assert_eq!(flipped.reduced_motion, Some(true));

        let update = Theme::Config(Box::new(ThemeConfig {
            accent: Some("#445566".parse().expect("a color")),
            reduced_motion: Some(false),
            dark: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        let kept = theme_config(&yield_to_host(&person, &update));
        assert_eq!(kept.mode, Some(ColorScheme::Dark));
        assert_eq!(kept.accent, None);
        assert_eq!(kept.reduced_motion, None);
        let (light, dark) = (kept.light.expect("light"), kept.dark.expect("dark"));
        assert_eq!(
            (light.accent, dark.accent),
            (None, None),
            "the host's accent shows"
        );
        assert_eq!((light.wallpaper, dark.wallpaper), (arcs, None));
    }

    fn home() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let home = std::env::temp_dir().join(format!(
            "hotseat-shell-ipc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("home");
        home
    }

    #[test]
    fn a_saved_theme_loads_on_the_next_boot() {
        let home = home();
        assert_eq!(load_theme(&home, None), None);
        let theme = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            ..ThemeConfig::default()
        }));
        save_theme(&home, None, &Theme::Mode(ColorScheme::Light)).expect("saves");
        save_theme(&home, None, &theme).expect("saves over it");
        assert_eq!(load_theme(&home, None), Some(theme));
        std::fs::write(home.join(".config/hotseat/settings.json"), "{").expect("corrupts");
        assert_eq!(load_theme(&home, None), None);
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[test]
    fn saving_never_follows_a_link_in_the_home() {
        let home = home();
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("dir");
        std::os::unix::fs::symlink(&elsewhere, home.join(".config")).expect("link");
        assert!(save_theme(&home, None, &Theme::default()).is_err());
        assert_eq!(load_theme(&home, None), None);
        assert_eq!(std::fs::read_dir(&elsewhere).expect("dir").count(), 0);

        std::fs::remove_file(home.join(".config")).expect("unlink");
        std::fs::create_dir_all(home.join(".config/hotseat")).expect("dir");
        let target = elsewhere.join("target");
        std::fs::write(&target, "kept").expect("target");
        for name in ["settings.json.tmp", SETTINGS_FILE] {
            let link = home.join(".config/hotseat").join(name);
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link).expect("link");
        }
        assert_eq!(load_theme(&home, None), None, "a linked file isn't read");
        save_theme(&home, None, &Theme::default()).expect("saves past the links");
        assert_eq!(std::fs::read_to_string(&target).expect("target"), "kept");
        assert_eq!(load_theme(&home, None), Some(chosen(&Theme::default())));
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(made.success());
    }

    #[test]
    fn a_pipe_in_place_of_the_settings_is_refused_at_once() {
        let home = home();
        std::fs::create_dir_all(home.join(".config/hotseat")).expect("dir");
        mkfifo(&home.join(".config/hotseat/settings.json"));
        let (done, loaded) = std::sync::mpsc::channel();
        let path = home.clone();
        std::thread::spawn(move || done.send(load_theme(&path, None)));
        let loaded = loaded
            .recv_timeout(Duration::from_secs(5))
            .expect("never waits for a writer");
        assert_eq!(loaded, None);
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[test]
    fn saved_settings_too_long_are_refused_and_the_hosts_fields_dropped() {
        let home = home();
        let file = home.join(".config/hotseat/settings.json");
        save_theme(&home, None, &Theme::default()).expect("saves");
        let mut padded = b"\"dark\"".to_vec();
        padded.resize(MAX_LINE_BYTES + 1, b' ');
        std::fs::write(&file, padded).expect("pads");
        assert_eq!(load_theme(&home, None), None);

        let tampered = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            chrome: Some(WindowChrome::Borderless),
            font: Some("/root/font.ttf".to_owned()),
            launcher_icon: Some("/etc/shadow".to_owned()),
            light: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Arcs)),
                surface: Some("#000000".parse().expect("a color")),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        std::fs::write(&file, serde_json::to_vec(&tampered).expect("json")).expect("tampers");
        let loaded = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            light: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Arcs)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        assert_eq!(load_theme(&home, None), Some(loaded));
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[test]
    fn settings_are_the_apps_users_alone() {
        use std::os::unix::fs::PermissionsExt;

        let home = home();
        let me = SeatUser {
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
        };
        save_theme(&home, Some(me), &Theme::Mode(ColorScheme::Dark)).expect("saves");
        assert_eq!(
            load_theme(&home, Some(me)).map(|theme| theme.mode()),
            Some(ColorScheme::Dark)
        );
        let file = home.join(".config/hotseat/settings.json");
        let mode = std::fs::metadata(&file)
            .expect("saved")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!home.join(".config/hotseat/settings.json.tmp").exists());

        // Folders someone else owns are neither read nor written.
        let other = SeatUser {
            uid: me.uid.wrapping_add(1),
            gid: me.gid,
        };
        assert_eq!(load_theme(&home, Some(other)), None);
        assert!(save_theme(&home, Some(other), &Theme::default()).is_err());
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    fn info() -> ShellInfo {
        ShellInfo {
            theme: Theme::default(),
            scheme: ColorScheme::Light,
            locked: LockedTheme::default(),
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: PathBuf::from("/home/seat"),
            apps_count: 0,
            browser: String::new(),
            version: "0.0.0".to_owned(),
        }
    }

    #[tokio::test]
    async fn the_last_choice_is_saved_when_the_desktop_stops() {
        let home = home();
        let (choices, received) = watch::channel(None);
        let saving = tokio::spawn(save_latest(received, home.clone(), None));
        choices.send_replace(Some(Theme::Mode(ColorScheme::Light)));
        // The saver is writing the first choice when the last comes, just
        // before the desktop stops.
        tokio::task::yield_now().await;
        choices.send_replace(Some(Theme::Mode(ColorScheme::Dark)));
        drop(choices);
        saving.await.expect("the saver finishes");
        assert_eq!(
            load_theme(&home, None),
            Some(chosen(&Theme::Mode(ColorScheme::Dark)))
        );
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[tokio::test(start_paused = true)]
    async fn apps_that_stall_give_their_places_back() {
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixStream;

        let dir = home();
        let path = socket_path(&dir);
        let listener = tokio::net::UnixListener::bind(&path).expect("binds");
        let ask: Ask = Arc::new(|_| {
            let (reply, answer) = oneshot::channel();
            reply.send(ShellResponse::Info(info())).ok()?;
            Some(answer)
        });
        tokio::spawn(serve(listener, ask));
        let get_info = b"{\"type\":\"get_info\"}\n";

        let mut stalled = Vec::new();
        for _ in 0..MAX_CLIENTS {
            stalled.push(UnixStream::connect(&path).await.expect("connects"));
        }
        let mut turned_away = UnixStream::connect(&path).await.expect("connects");
        let _ = turned_away.write_all(get_info).await;
        let mut answer = Vec::new();
        let _ = turned_away.read_to_end(&mut answer).await;
        assert!(answer.is_empty(), "every place is taken");

        tokio::time::sleep(READ_TIMEOUT + Duration::from_secs(1)).await;
        for mut app in stalled {
            assert_eq!(app.read(&mut [0; 1]).await.expect("closed"), 0);
        }
        let mut app = UnixStream::connect(&path).await.expect("connects");
        app.write_all(get_info).await.expect("sends");
        let mut answer = String::new();
        tokio::io::BufReader::new(app)
            .read_line(&mut answer)
            .await
            .expect("answers");
        assert!(answer.starts_with("{\"info\":"), "{answer}");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[tokio::test(start_paused = true)]
    async fn a_compositor_that_never_answers_gives_the_place_back() {
        use tokio::net::UnixStream;

        let dir = home();
        let path = socket_path(&dir);
        let listener = tokio::net::UnixListener::bind(&path).expect("binds");
        let wedged = Arc::new(std::sync::Mutex::new(Vec::new()));
        let held = Arc::clone(&wedged);
        let ask: Ask = Arc::new(move |_| {
            let (reply, answer) = oneshot::channel::<ShellResponse>();
            held.lock().ok()?.push(reply);
            Some(answer)
        });
        tokio::spawn(serve(listener, ask));

        let mut app = UnixStream::connect(&path).await.expect("connects");
        app.write_all(b"{\"type\":\"get_info\"}\n")
            .await
            .expect("sends");
        tokio::time::sleep(ANSWER_TIMEOUT + Duration::from_secs(1)).await;
        assert_eq!(app.read(&mut [0; 1]).await.expect("closed"), 0);
        assert_eq!(wedged.lock().expect("lock").len(), 1, "still unanswered");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn the_client_gives_up_on_a_desktop_that_never_answers() {
        let dir = home();
        let path = socket_path(&dir);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("binds");
        let (done, finished) = std::sync::mpsc::channel::<()>();
        // A desktop that stays silent on the first two connections (covering
        // both the initial exchange and the reconnect retry after timeout),
        // then answers normally on the third.
        let desktop = std::thread::spawn(move || {
            let (_first, _) = listener.accept().expect("first");
            let (mut second, _) = listener.accept().expect("second");
            let (third, _) = listener.accept().expect("third");
            // Even if a late reply is written to the timed-out second socket,
            // the client already shut it down and reads only from the third.
            let _ = second.write_all(b"{\"error\":\"late\"}\n");
            let mut reader = BufReader::new(third);
            let mut request = String::new();
            reader.read_line(&mut request).expect("reads third");
            let mut answer = serde_json::to_vec(&ShellResponse::Info(info())).expect("json");
            answer.push(b'\n');
            reader.get_mut().write_all(&answer).expect("answers third");
            let _ = finished.recv();
        });
        let mut client = ShellClient::connect(&path).expect("connects");
        let first = client
            .request(&ShellRequest::GetInfo)
            .expect_err("first times out");
        assert_eq!(first.kind(), io::ErrorKind::TimedOut);
        let second = client
            .request(&ShellRequest::GetInfo)
            .expect_err("retry after timeout also normalizes to TimedOut");
        assert_eq!(second.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            client
                .request(&ShellRequest::GetInfo)
                .expect("third reconnects cleanly"),
            info()
        );
        done.send(()).expect("the desktop waits");
        desktop.join().expect("the desktop ran");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn the_client_connects_again_once_the_desktop_closed_its_connection() {
        let dir = home();
        let path = socket_path(&dir);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("binds");
        // A desktop that answers one request per connection, then closes
        // it as it does one that sat idle.
        let desktop = std::thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accepts");
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                reader.read_line(&mut request).expect("reads");
                let mut answer = serde_json::to_vec(&ShellResponse::Info(info())).expect("json");
                answer.push(b'\n');
                reader.get_mut().write_all(&answer).expect("answers");
            }
        });
        let mut client = ShellClient::connect(&path).expect("connects");
        assert_eq!(
            client.request(&ShellRequest::GetInfo).expect("answers"),
            info()
        );
        assert_eq!(
            client
                .request(&ShellRequest::GetInfo)
                .expect("answers again"),
            info()
        );
        desktop.join().expect("the desktop ran");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn a_toast_note_is_one_trimmed_line_cut_to_a_label() {
        assert_eq!(
            toast_note(" \tExtracted\nnotes\r\u{7}.tgz \n").as_deref(),
            Some("Extracted notes  .tgz")
        );
        for nothing in ["", "   ", "\n\r\t\u{0}"] {
            assert_eq!(toast_note(nothing), None, "{nothing:?}");
        }
        let huge = format!("{}{}", " ".repeat(10_000), "é".repeat(MAX_LABEL_BYTES));
        let note = toast_note(&huge).expect("a note");
        assert_eq!(note, "é".repeat(MAX_LABEL_BYTES / 2));
        assert!(note.capacity() <= 2 * MAX_LABEL_BYTES);
    }
}
