//! The Package Installer (`hotseat-guest install <file.deb>`), which a
//! double-click on a Debian package opens: what the package is, whether it
//! runs on this machine and is installed already, and a button that
//! installs it with what it depends on ([`package::install`]). Installing
//! runs on a thread of its own, which wakes the window through a pipe as
//! it goes ([`AppView::watch_fd`]), so the window answers meanwhile and
//! sleeps while nothing happens. Once installed, the desktop's watch on
//! the apps' folders shows a new app in the Start menu.
//!
//! It also uninstalls the package an app came in, once the person deletes
//! the app from the Trash ([`run_uninstall`]), with no window: the desktop
//! tells how it went.

pub mod package;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use tiny_skia::Pixmap;

use self::package::{Package, Step};
use crate::damage::Rect;
use crate::files_app::{label, size_label};
use crate::shell::{TextStyle, to_f32};
use crate::shell_ipc::ShellRequest;
use crate::ui::draw::{
    BODY, CAPTION, CAPTION_STRONG, HERO, LabelCache, STRONG, with_alpha, wrap_lines,
};
use crate::ui::icons::AppIcon;
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::tokens::{CONTROL_HEIGHT, PAGE_PADDING, PILL_RADIUS};
use crate::ui::widgets::{PROGRESS_HEIGHT, Ui, progress_phase};
use crate::ui::window::{AppView, Copied, PointerEvent, Request, read_wakes};
use crate::wayland::keys::{CONTROL, KEY_C, KEY_ENTER, KEY_ESC, KEY_KPENTER, KEY_W};

/// The largest app entry read for its name.
const MAX_ENTRY: u64 = 64 * 1024;
/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (460, 290);
/// The window's app id, its desktop entry's.
pub const APP_ID: &str = crate::mime::PACKAGE_INSTALLER;
/// The package's icon.
const ICON: i32 = 48;
/// The gap beside the icon, and between buttons.
const GAP: i32 = 16;
const BUTTON_GAP: i32 = 8;
/// The narrowest button.
const MIN_BUTTON: i32 = 88;
/// The status band over the footer, and the wrapping of a warning notice.
const STATUS_HEIGHT: i32 = 34;
const NOTICE_INSET: i32 = 12;
const NOTICE_PAD_Y: i32 = 8;
const NOTICE_LINE: i32 = 16;
const NOTICE_LINES: usize = 3;
/// The footer's room above and below its buttons, under a hairline.
const FOOTER_PADDING: i32 = 16;
/// The most lines of the description shown, and their height.
const DESCRIPTION_LINES: usize = 3;
const LINE: i32 = 18;

/// Where installing stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// Read, waiting for the person.
    Ready,
    /// `apt-get` at work.
    Working(Step),
    /// Installed.
    Installed,
    /// Installing failed, for this reason.
    Failed(String),
}

/// What the buttons do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Install,
    Close,
}

/// What the installing thread tells the window.
#[derive(Debug)]
enum Progress {
    Step(Step),
    Done(Result<(), String>),
}

/// The thread installing: what it tells, and the pipe it wakes the window
/// through, which ends with it.
#[derive(Debug)]
struct Worker {
    wake: io::PipeReader,
    progress: Receiver<Progress>,
}

/// The Package Installer's window.
#[derive(Debug)]
pub struct Installer {
    link: ShellLink,
    /// The package read, or why it couldn't be.
    package: Result<Package, String>,
    /// The file's name, for when it couldn't be read.
    file_name: String,
    title: String,
    stage: Stage,
    /// When the active install began, driving the indeterminate progress bar.
    working_since: Option<Instant>,
    worker: Option<Worker>,
    size: (i32, i32),
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

/// Shows the package file at `path` until the window is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: &Path) -> Result<(), AppError> {
    shell_link::run(|link| Installer::new(link, path), WINDOW_SIZE)
}

/// Uninstalls the package that owns the app `id`'s entry at `entry`, as
/// the app container sees it ([`package::uninstall`]), clears the app's
/// folders in the home, and shows the app again
/// ([`crate::app_trash::unhide`]): gone, or still installed when that
/// failed. The desktop tells how it went.
///
/// # Errors
///
/// Why it wasn't uninstalled.
pub fn run_uninstall(id: &str, entry: Option<&Path>) -> Result<(), String> {
    let home = crate::init::seat_home(None);
    let _lock = acquire_uninstall_lock(&home);
    let Some(entry) = entry else {
        crate::app_trash::sweep_data(&home, &[id]);
        if let Err(error) = crate::app_trash::unhide(&home, id) {
            tracing::warn!(%error, "the app's hiding entry stays");
        }
        return Ok(());
    };
    let name = crate::ui::read_file::read_regular(entry, MAX_ENTRY)
        .ok()
        .and_then(|read| String::from_utf8(read.bytes).ok())
        .and_then(|text| {
            crate::apps::parse_untrusted_entry(id, &text, &[], std::ffi::OsStr::new(""), None)
        })
        .map_or_else(|| id.to_owned(), |app| app.name);
    let uninstalled = package::uninstall(entry);
    if let Ok(package) = &uninstalled {
        crate::app_trash::sweep_data(&home, &[id, package]);
    }
    if let Err(error) = crate::app_trash::unhide(&home, id) {
        tracing::warn!(%error, "the app's hiding entry stays");
    }
    let message = match &uninstalled {
        Ok(_) => format!("Uninstalled {name}"),
        Err(reason) => format!("Couldn't uninstall {name}: {reason}"),
    };
    match ShellLink::connect() {
        Ok(mut link) => {
            let note = ShellRequest::Notify {
                message,
                refresh: false,
            };
            if let Err(error) = link.request(&note) {
                tracing::debug!(%error, "the desktop wasn't told");
            }
        }
        Err(error) => tracing::debug!(%error, "no desktop to tell"),
    }
    uninstalled.map(drop)
}

/// Serializes concurrent uninstalls (for example when emptying Trash with
/// multiple package apps) so they never collide on the apt/dpkg lock.
fn acquire_uninstall_lock(home: &Path) -> Option<std::fs::File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(|| home.join(".cache"), std::path::PathBuf::from);
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("hotseat-uninstall.lock"))
        .ok()?;
    let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive);
    Some(file)
}

impl Installer {
    /// The installer of the package file at `path`.
    #[must_use]
    pub fn new(link: ShellLink, path: &Path) -> Self {
        Self::with_package(link, label(path), Package::read(path))
    }

    /// The installer of `package`, read from the file named `file_name`,
    /// or why it couldn't be.
    #[must_use]
    pub fn with_package(
        link: ShellLink,
        file_name: String,
        package: Result<Package, String>,
    ) -> Self {
        let title = match &package {
            Ok(package) => format!("Install {}", package.info.name),
            Err(_) => "Package Installer".to_owned(),
        };
        Self {
            link,
            package,
            file_name,
            title,
            stage: Stage::Ready,
            working_since: None,
            worker: None,
            size: (1, 1),
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// Where installing stands.
    #[must_use]
    pub const fn stage(&self) -> &Stage {
        &self.stage
    }

    /// Shows `stage`, as previews of the installing and finished states do.
    #[must_use]
    pub fn with_stage(mut self, stage: Stage) -> Self {
        self.stage = stage;
        self
    }

    /// The package, when it can be installed now: read, for this machine,
    /// and not being installed.
    fn installable(&self) -> Option<&Package> {
        self.package.as_ref().ok().filter(|package| {
            package.compatible() && matches!(self.stage, Stage::Ready | Stage::Failed(_))
        })
    }

    /// The buttons, left to right.
    fn buttons(&self) -> Vec<(&'static str, Action)> {
        match (&self.stage, self.installable()) {
            (Stage::Working(_), _) => Vec::new(),
            (Stage::Installed, _) => vec![("Done", Action::Close)],
            (Stage::Failed(_), Some(_)) => {
                vec![("Close", Action::Close), ("Retry", Action::Install)]
            }
            (Stage::Ready, Some(package)) => vec![
                ("Cancel", Action::Close),
                (package.action.label(), Action::Install),
            ],
            _ => vec![("Close", Action::Close)],
        }
    }

    /// Starts installing on a thread of its own.
    fn install(&mut self) {
        let Some((path, action)) = self
            .installable()
            .map(|package| (package.path.clone(), package.action))
        else {
            return;
        };
        let started = io::pipe().and_then(|(wake, mut writer)| {
            let (send, progress) = mpsc::channel();
            std::thread::Builder::new()
                .name("install".to_owned())
                .spawn(move || {
                    let result = package::install(&path, action, |step| {
                        send.send(Progress::Step(step)).ok();
                        writer.write_all(&[0]).ok();
                    });
                    send.send(Progress::Done(result)).ok();
                    // The pipe ending wakes the window to read that.
                })?;
            Ok(Worker { wake, progress })
        });
        match started {
            Ok(worker) => {
                self.worker = Some(worker);
                self.working_since = Some(Instant::now());
                self.stage = Stage::Working(Step::Installing);
            }
            Err(error) => self.stage = Stage::Failed(format!("Installing couldn't start: {error}")),
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Install => self.install(),
            Action::Close => self.close(),
        }
    }

    /// Closes the window, unless it is installing.
    fn close(&mut self) {
        if !matches!(self.stage, Stage::Working(_)) {
            self.requests.push_back(Request::Close);
        }
    }

    /// The line under the name: version, architecture and size.
    fn details(&self) -> String {
        match &self.package {
            Ok(package) => {
                let info = &package.info;
                let size = info
                    .installed_size
                    .map(|size| format!(" \u{00B7} {}", size_label(size)))
                    .unwrap_or_default();
                format!("{} \u{00B7} {}{size}", info.version, info.architecture)
            }
            Err(_) => "Can't be installed".to_owned(),
        }
    }

    /// The status over the buttons, and whether it is a warning.
    fn status(&self) -> Option<(String, bool)> {
        let package = match &self.package {
            Ok(package) => package,
            Err(reason) => return Some((reason.clone(), true)),
        };
        let name = &package.info.name;
        Some(match &self.stage {
            Stage::Ready if !package.compatible() => (
                format!(
                    "This package is built for {}, but this machine is {}.",
                    package.info.architecture, package.host_architecture
                ),
                true,
            ),
            Stage::Ready => (
                format!("Installed (version {})", package.installed.as_ref()?),
                false,
            ),
            Stage::Working(Step::Updating) => ("Updating package lists\u{2026}".to_owned(), false),
            Stage::Working(Step::Installing) => (format!("Installing {name}\u{2026}"), false),
            Stage::Installed => (format!("Installed {name}"), false),
            // The window header already names the package, so lead with the
            // error itself rather than consuming the notice with a prefix.
            Stage::Failed(reason) => (reason.clone(), true),
        })
    }

    fn draw(&self, ui: &mut Ui<'_, Action>, description: &[&str], warning_lines: &[&str]) {
        let palette = ui.palette;
        let (width, height) = self.size;
        let left = PAGE_PADDING;
        let room = width - 2 * PAGE_PADDING;

        let icon = Rect::new_clamped(left, PAGE_PADDING, ICON, ICON);
        ui.app_icon_faded(&AppIcon::PackageInstaller, icon, 1.0);
        let text_left = icon.right() + GAP;
        let text_room = width - PAGE_PADDING - text_left;
        let name = self
            .package
            .as_ref()
            .map_or(self.file_name.as_str(), |package| {
                package.info.name.as_str()
            });
        ui.label_centered(
            name,
            (text_left, icon.y() + 15),
            HERO,
            palette.text,
            text_room,
        );
        ui.label_centered(
            &self.details(),
            (text_left, icon.y() + 36),
            CAPTION,
            palette.text_muted,
            text_room,
        );

        let buttons_y = height - FOOTER_PADDING - CONTROL_HEIGHT;
        let footer = buttons_y - FOOTER_PADDING;
        let status_height = if warning_lines.len() > 1 {
            i32::try_from(warning_lines.len()).unwrap_or(0) * NOTICE_LINE + 2 * NOTICE_PAD_Y
        } else {
            STATUS_HEIGHT
        };
        let status = Rect::new_clamped(left, footer - 10 - status_height, room, status_height);

        let mut y = icon.bottom() + 20;
        if let Ok(package) = &self.package {
            ui.label(&package.info.summary, (left, y), STRONG, palette.text, room);
            y += LINE + 6;
        }
        // Leave room above a multi-line error notice so text never collides.
        let desc_bottom = if warning_lines.is_empty() {
            footer - 10
        } else {
            status.y() - 8
        };
        for line in description {
            if y + LINE > desc_bottom {
                break;
            }
            ui.label(line, (left, y), BODY, palette.text_muted, room);
            y += LINE;
        }

        ui.divider(0, footer, width);
        self.draw_status(ui, status, warning_lines);

        if matches!(self.stage, Stage::Working(_)) {
            let track_y = buttons_y + (CONTROL_HEIGHT - PROGRESS_HEIGHT) / 2;
            let track = Rect::new_clamped(left, track_y, room, PROGRESS_HEIGHT);
            let phase = if self.link.reduced_motion() {
                0.5
            } else {
                self.working_since
                    .map_or(0.28, |since| progress_phase(since.elapsed()))
            };
            ui.progress_bar(track, None, phase);
        } else {
            let mut right = width - PAGE_PADDING;
            for (text, action) in self.buttons().into_iter().rev() {
                let side = ui.button_width(text).max(MIN_BUTTON);
                right -= side;
                let rect = Rect::new_clamped(right, buttons_y, side, CONTROL_HEIGHT);
                // What the window is for stands out; closing stays quiet.
                if action == Action::Install || self.stage == Stage::Installed {
                    ui.primary_button(rect, text, action);
                } else {
                    ui.button(rect, text, action);
                }
                right -= BUTTON_GAP;
            }
        }
    }

    fn draw_status(&self, ui: &mut Ui<'_, Action>, status: Rect, warning_lines: &[&str]) {
        let palette = ui.palette;
        match self.status() {
            Some((text, true)) => {
                if warning_lines.len() <= 1 {
                    ui.notice(status, &text, None);
                } else {
                    ui.fill(status, to_f32(PILL_RADIUS), with_alpha(palette.close, 30));
                    let inner = status.width() - 2 * NOTICE_INSET;
                    for (row, line) in warning_lines.iter().enumerate() {
                        let cy = status.y()
                            + NOTICE_PAD_Y
                            + i32::try_from(row).unwrap_or(0) * NOTICE_LINE
                            + NOTICE_LINE / 2;
                        ui.label_centered(
                            line,
                            (status.x() + NOTICE_INSET, cy),
                            CAPTION,
                            palette.close,
                            inner,
                        );
                    }
                }
            }
            Some((text, false)) => {
                let (style, color) = if matches!(self.stage, Stage::Ready) {
                    (CAPTION, palette.text_muted)
                } else {
                    (CAPTION_STRONG, palette.accent)
                };
                ui.label_in(&text, status, style, color, false);
            }
            None => {}
        }
    }
}

/// `text` in `style` in at most `lines` lines of `room` pixels, the last
/// cut where it doesn't fit.
fn wrap<'a>(
    labels: &mut LabelCache,
    text: &'a str,
    style: TextStyle,
    room: i32,
    lines: usize,
) -> Vec<&'a str> {
    let mut wrapped = Vec::new();
    let mut rest = Some(text).filter(|text| !text.is_empty());
    while let Some(text) = rest {
        if wrapped.len() + 1 == lines {
            wrapped.push(text);
            break;
        }
        let (line, next) = wrap_lines(labels, text, style, room);
        wrapped.push(line);
        rest = next.filter(|next| !next.is_empty());
    }
    wrapped
}

impl AppView for Installer {
    const MIN_SIZE: (i32, i32) = (460, 290);
    const MAX_SIZE: Option<(i32, i32)> = Some((460, 290));

    fn title(&self) -> &str {
        &self.title
    }

    fn app_id(&self) -> &str {
        APP_ID
    }

    fn font(&self) -> Option<&str> {
        self.link.font()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.on_resize(width, height);
        let palette = self.link.palette();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), false);
        let room = self.size.0 - 2 * PAGE_PADDING;
        let description = self.package.as_ref().map_or_else(
            |_| Vec::new(),
            |package| {
                wrap(
                    labels,
                    &package.info.description,
                    BODY,
                    room,
                    DESCRIPTION_LINES,
                )
            },
        );
        let warning_text = self
            .status()
            .and_then(|(text, warning)| warning.then_some(text));
        let warning_lines = warning_text.as_deref().map_or_else(Vec::new, |text| {
            wrap(labels, text, CAPTION, room - 2 * NOTICE_INSET, NOTICE_LINES)
        });
        let mut hits = self.targets.begin();
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                self.targets.pointer(),
                &mut hits,
            )
            .with_pressed(self.targets.pressed());
            self.draw(&mut ui, &description, &warning_lines);
        }
        self.targets.end(hits);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Motion { x, y } => self.targets.motion(x, y),
            PointerEvent::Leave => self.targets.leave(),
            PointerEvent::Press { x, y, .. } => self.targets.press(x, y).is_some(),
            PointerEvent::Menu { .. } => false,
            // A press let go elsewhere is drawn unpressed.
            PointerEvent::Release { x, y } => {
                let held = self.targets.pressed().is_some();
                if let Some(action) = self.targets.release(x, y) {
                    self.act(action);
                    return true;
                }
                held
            }
        }
    }

    fn on_scroll(&mut self, _x: i32, _y: i32, _delta: (f32, f32), _smooth: bool) -> bool {
        false
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        match key {
            KEY_ENTER | KEY_KPENTER => {
                if matches!(self.stage, Stage::Installed) {
                    self.close();
                } else {
                    self.install();
                }
                true
            }
            KEY_ESC => {
                self.close();
                true
            }
            KEY_C if modifiers & CONTROL != 0 => {
                if let Some((text, true)) = self.status() {
                    self.requests.push_back(Request::Copy(Copied::Text(text)));
                    return true;
                }
                false
            }
            KEY_W if modifiers & CONTROL != 0 => {
                self.close();
                true
            }
            _ => false,
        }
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
    }

    fn on_close(&mut self) -> bool {
        !matches!(self.stage, Stage::Working(_))
    }

    fn on_configure(&mut self) -> bool {
        self.link.refresh()
    }

    fn cursor(&self) -> &'static str {
        if self.targets.hovered().is_some() {
            "pointer"
        } else {
            "default"
        }
    }

    fn animating(&self) -> bool {
        !self.link.reduced_motion() && matches!(self.stage, Stage::Working(_))
    }

    fn watch_fds(&self) -> Vec<BorrowedFd<'_>> {
        self.worker
            .iter()
            .map(|worker| worker.wake.as_fd())
            .collect()
    }

    fn on_watch(&mut self) -> bool {
        let Some(worker) = &mut self.worker else {
            return false;
        };
        let ended = read_wakes(&mut worker.wake);
        while let Ok(progress) = worker.progress.try_recv() {
            self.stage = match progress {
                Progress::Step(step) => Stage::Working(step),
                Progress::Done(Ok(())) => Stage::Installed,
                Progress::Done(Err(reason)) => Stage::Failed(reason),
            };
        }
        if ended {
            self.worker = None;
            self.working_since = None;
            if matches!(self.stage, Stage::Working(_)) {
                self.stage = Stage::Failed("Installing stopped unexpectedly.".to_owned());
            }
        } else if !matches!(self.stage, Stage::Working(_)) {
            self.working_since = None;
        }
        true
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }
}

#[cfg(test)]
mod tests;
