//! The Seat's Wayland compositor: a headless desktop of shared-memory
//! windows, drawn by the [shell](crate::shell) and streamed by the
//! [encoder](crate::encoder).
//!
//! It speaks the subset a browser and the common toolkits need:
//! `wl_compositor` and subsurfaces, `wl_shm`, `xdg_wm_base` toplevels and
//! popups with server-side decorations, a pointer and keyboard seat, the
//! clipboard and drops from the viewer, and one virtual `wl_output`. Every app window becomes a
//! [`WindowManager`] window, so the shell draws one uniform titlebar. X11
//! apps join through a lazily started [Xwayland](crate::xwayland), whose
//! windows the shell frames the same way.
//!
//! [`Compositor`] runs on one thread around a synchronous `poll` loop over
//! the Wayland socket, its clients and a wake-up socket for host commands.
//! An idle desktop sleeps in `poll`: no damage, no frame callbacks, no
//! frames, one wake-up a minute for the taskbar clock and, with desktop
//! icons, one a second to look whether their folder changed.

pub(crate) mod cursor_shape;
mod data;
pub(crate) mod keys;
mod mapping;
mod protocol;
mod shm;
mod x11;
mod xdg;

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, TryRecvError};
use hotseat_proto::{
    ActionData, CursorImage, GuestMessage, InputEvent, MouseButton, SeatEvent, SeatMode,
    StreamFrame, Theme, Viewport, WindowInfo,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use thiserror::Error;
use tiny_skia::Pixmap;
use wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::{
    self, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::server::xdg_popup::XdgPopup;
use wayland_protocols::xdg::shell::server::xdg_surface::XdgSurface;
use wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel;
use wayland_server::backend::{ClientId, ObjectId};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::protocol::wl_callback::WlCallback;
use wayland_server::protocol::wl_data_device::WlDataDevice;
use wayland_server::protocol::wl_data_source::WlDataSource;
use wayland_server::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_server::protocol::wl_output::WlOutput;
use wayland_server::protocol::wl_pointer::{self, WlPointer};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{Client, Display, DisplayHandle, ListeningSocket, Resource};

use self::data::{Clip, ClipKind, DropOffer};
use self::mapping::Mapping;
#[cfg(test)]
pub(crate) use self::x11::MAX_X11_WINDOWS;
pub(crate) use self::x11::{X11Properties, X11Request};
use crate::a11y::A11yWindow;
use crate::apps::{AppEntry, AppSources, SourcesStamp};
use crate::damage::Rect;
use crate::encoder::{EncodeError, EncoderPipeline, VideoFrame, encode_webp};
use crate::file_uri;
use crate::mime;
use crate::shell::desktop::Stamp;
use crate::shell::theme::ShellStyle;
use crate::shell::wm::DesktopDrop;
use crate::shell::{DesktopDir, DesktopItem, ShellAction, ShellRenderer, WindowId, WindowManager};
use crate::ui::draw;
use crate::xwayland::{Server, XWayland};

/// Frames and frame callbacks run at most this often: 60 a second.
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// How often the desktop's folder is looked at for changes made elsewhere:
/// in a terminal, in Files or by an agent.
const DESKTOP_POLL: Duration = Duration::from_secs(1);
/// How often the apps' directories and associations are looked at for
/// apps installed or removed, as in the app container: a few `stat`
/// calls, and a fresh read only when one changed.
const APPS_POLL: Duration = Duration::from_secs(2);
/// How long after a touchpad's last scroll its fingers count as lifted:
/// apps then end the scroll, as `wl_pointer.axis_stop` tells them.
const SCROLL_STOP: Duration = Duration::from_millis(60);
/// A wheel notch's `wl_pointer.axis` distance, as libinput reports it.
const NOTCH_PIXELS: f64 = 15.0;
/// How deep popups and subsurfaces may nest before the rest are ignored.
const MAX_TREE_DEPTH: usize = 16;
/// The largest client cursor image sent to viewers.
const MAX_CURSOR_SIDE: u32 = 128;
/// The largest screen side, which bounds the frames the shell draws.
pub const MAX_SCREEN_SIDE: u16 = 4096;
/// The largest device pixel ratio a viewer may report.
pub const MAX_DPR: f32 = 4.0;
/// The most pixels a screen drawn at 2x may have: 1440 by 900 at 2x, 2880
/// by 1800, is 5.18 million. A larger screen is drawn at 1x, where drawing
/// and encoding it keep up.
const MAX_HIDPI_PIXELS: u64 = 5_250_000;
/// The widest and tallest screen drawn at 2x, as the video takes it.
const MAX_HIDPI_SIDES: (u64, u64) = (3840, 2160);
/// The most surfaces one app may hold, and all apps together.
const MAX_SURFACES_PER_CLIENT: usize = 1024;
const MAX_SURFACES: usize = 4096;
/// The most windows on the desktop.
const MAX_WINDOWS: usize = 256;
/// The most damage rectangles a surface collects before a commit; past
/// this, the whole surface counts as damaged.
const MAX_PENDING_DAMAGE: usize = 64;
/// The most frame callbacks a surface collects before a commit, and all
/// surfaces together before a frame; past this, callbacks fire at once.
const MAX_PENDING_FRAMES: usize = 64;
const MAX_FRAME_CALLBACKS: usize = 4096;
/// The most pixel bytes all surfaces together may hold: 512 MiB.
const MAX_SURFACE_BYTES: usize = 512 * 1024 * 1024;
/// The most pastes waiting on apps that read slowly; past this, the
/// oldest is dropped.
const MAX_CLIPBOARD_WRITES: usize = 16;
/// How long a paste may wait on an app that doesn't read it.
const CLIPBOARD_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// The most recent input serials remembered, any app's, for checking the
/// serial an app copies with.
const MAX_INPUT_SERIALS: usize = 64;
/// Linux evdev button codes.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// The video codec of the Seat's stream: H.264 Constrained Baseline,
/// level 5.2, which covers every screen the encoder takes.
pub const VIDEO_CODEC: &str = "avc1.42E034";
/// The audio codec of the Seat's stream.
pub const AUDIO_CODEC: &str = "opus";

/// Why the compositor stopped or couldn't start.
#[derive(Debug, Error)]
pub enum CompositorError {
    /// The Wayland display couldn't start.
    #[error("the Wayland display couldn't start: {0}")]
    Init(#[from] wayland_server::backend::InitError),
    /// The Wayland socket couldn't be bound.
    #[error("the Wayland socket couldn't be bound: {0}")]
    Bind(#[from] wayland_server::BindError),
    /// The screen is empty, too large to draw, or has an invalid device
    /// pixel ratio.
    #[error(
        "the screen must be 1 to {MAX_SCREEN_SIDE} pixels a side, with a device pixel ratio above 0 and at most {MAX_DPR}"
    )]
    InvalidScreen,
    /// Polling or a client connection failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The desktop a Seat starts with.
#[derive(Debug, Clone, PartialEq)]
pub struct Desktop {
    /// The virtual screen.
    pub viewport: Viewport,
    /// The shell's theme.
    pub theme: Theme,
    /// Who drives.
    pub mode: SeatMode,
}

/// Whether the compositor can show `viewport`: each side 1 to
/// [`MAX_SCREEN_SIDE`] pixels, and a finite device pixel ratio above 0 and
/// at most [`MAX_DPR`].
#[must_use]
pub fn viewport_is_valid(viewport: Viewport) -> bool {
    let side = 1..=MAX_SCREEN_SIDE;
    side.contains(&viewport.width)
        && side.contains(&viewport.height)
        && viewport.dpr.is_finite()
        && viewport.dpr > 0.0
        && viewport.dpr <= MAX_DPR
}

/// The buffer pixels the compositor draws to each of `viewport`'s pixels:
/// 2 for a viewer of density 1.5 and up whose screen at 2x stays within
/// [`MAX_HIDPI_SIDES`] and [`MAX_HIDPI_PIXELS`], else 1. Layout, input and
/// windows stay in the viewport's pixels; frames, video and tiles are in
/// buffer pixels.
#[must_use]
pub(crate) fn effective_scale(viewport: Viewport) -> i32 {
    let (width, height) = (
        u64::from(viewport.width) * 2,
        u64::from(viewport.height) * 2,
    );
    let fits = width <= MAX_HIDPI_SIDES.0
        && height <= MAX_HIDPI_SIDES.1
        && width * height <= MAX_HIDPI_PIXELS;
    if viewport.dpr >= 1.5 && fits { 2 } else { 1 }
}

/// `viewport` with its device pixel ratio set to the scale it is drawn at
/// ([`effective_scale`]), as viewers are told it.
fn drawn_viewport(viewport: Viewport) -> Viewport {
    Viewport {
        dpr: crate::shell::to_f32(effective_scale(viewport)),
        ..viewport
    }
}

/// Messages the compositor sends to the host.
pub type Sink = Box<dyn FnMut(GuestMessage)>;
/// What to start on the Seat's desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRequest<'a> {
    /// The Seat's browser, with its flags, at a page or blank.
    Browser(Option<&'a str>),
    /// Any other app, started directly with these arguments.
    Program {
        /// The program.
        program: &'a OsStr,
        /// Its arguments.
        args: &'a [OsString],
    },
}

/// Starts an app: `Launch` actions' browser, or the Start menu's choice.
pub type Launcher = Box<dyn FnMut(LaunchRequest<'_>) -> io::Result<()>>;

/// The Seat's compositor, desktop shell and renderer.
pub struct Compositor {
    display: Display<State>,
    socket: ListeningSocket,
    socket_path: PathBuf,
    state: State,
    renderer: ShellRenderer,
    encoder: Arc<EncoderPipeline>,
    sink: Sink,
    launcher: Launcher,
    /// Screen damage not yet drawn.
    damage: Vec<Rect>,
    last_frame: Option<Instant>,
    cursor: Option<StreamFrame>,
    /// The next frame starts a new viewer's stream.
    restart_stream: bool,
    /// The windows as the host last heard of them.
    reported_windows: Vec<WindowInfo>,
    /// The X11 display, when X11 apps may run.
    xwayland: Option<XWayland>,
    /// The Xwayland serving it, while X11 apps run.
    x11_server: Option<Server>,
    /// When the taskbar clock next turns a minute.
    clock_due: Instant,
    /// The desktop's icons' folder, when the desktop shows one.
    desktop: Option<DesktopDir>,
    /// When it changed as last listed, and when it is next looked at.
    desktop_stamp: Option<Stamp>,
    desktop_due: Instant,
    /// Where the apps are read from, when they are kept up to date; when
    /// they changed as last read, and when they are next looked at.
    app_sources: Option<AppSources>,
    apps_stamp: Option<SourcesStamp>,
    apps_due: Instant,
}

impl fmt::Debug for Compositor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Compositor")
            .field("socket_path", &self.socket_path)
            .field("windows", &self.state.wm.windows().len())
            .finish_non_exhaustive()
    }
}

impl Compositor {
    /// Listens for apps at `socket_path` and draws `desktop` into
    /// `encoder`. Messages for the host go to `sink`; apps chosen in the
    /// Start menu and `Launch` actions go to `launcher`.
    ///
    /// # Errors
    ///
    /// When the socket can't be bound or the screen is invalid
    /// ([`viewport_is_valid`]).
    pub fn new(
        socket_path: &Path,
        desktop: Desktop,
        encoder: Arc<EncoderPipeline>,
        sink: Sink,
        launcher: Launcher,
    ) -> Result<Self, CompositorError> {
        if !viewport_is_valid(desktop.viewport) {
            return Err(CompositorError::InvalidScreen);
        }
        let viewport = drawn_viewport(desktop.viewport);
        let display = Display::<State>::new()?;
        let socket = ListeningSocket::bind_absolute(socket_path.to_path_buf())?;
        let dh = display.handle();
        protocol::create_globals(&dh);
        let wm = WindowManager::new(viewport.width, viewport.height, desktop.theme, desktop.mode);
        let mut renderer = ShellRenderer::new(&wm).ok_or(CompositorError::InvalidScreen)?;
        renderer.set_scale(effective_scale(viewport));
        let state = State::new(dh, wm, viewport)?;
        let mut compositor = Self {
            display,
            socket,
            socket_path: socket_path.to_path_buf(),
            state,
            renderer,
            encoder,
            sink,
            launcher,
            damage: Vec::new(),
            last_frame: None,
            cursor: None,
            restart_stream: false,
            reported_windows: Vec::new(),
            xwayland: None,
            x11_server: None,
            clock_due: Instant::now(),
            desktop: None,
            desktop_stamp: None,
            desktop_due: Instant::now(),
            app_sources: None,
            apps_stamp: None,
            apps_due: Instant::now(),
        };
        compositor.tick_clock();
        Ok(compositor)
    }

    /// Shows the time on the taskbar clock, and when it next turns.
    fn tick_clock(&mut self) {
        let (text, next) = wall_clock(SystemTime::now());
        self.state.wm.set_clock(text);
        self.clock_due = Instant::now() + next;
    }

    /// Sets the apps the Start menu offers, in its order.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        self.state.wm.set_apps(apps);
        self.state.wm_has_damage = true;
    }

    /// Reads the apps and what opens which file from `sources`, and reads
    /// them again whenever they change.
    pub fn set_app_sources(&mut self, sources: AppSources) {
        self.app_sources = Some(sources);
        self.reload_apps();
    }

    /// Reads the apps and their associations from their sources again.
    fn reload_apps(&mut self) {
        let Some(sources) = &self.app_sources else {
            return;
        };
        // Stamped first, so a change while they are read is seen next time.
        self.apps_stamp = Some(sources.stamp());
        self.apps_due = Instant::now() + APPS_POLL;
        let (apps, mime_apps) = sources.load();
        self.state.wm.set_mime_apps(mime_apps);
        self.set_apps(apps);
    }

    /// Reads the apps again if their sources changed since they were last
    /// read, once [`APPS_POLL`] has passed.
    fn watch_apps(&mut self, now: Instant) {
        if now < self.apps_due {
            return;
        }
        self.apps_due = now + APPS_POLL;
        let stamp = self.app_sources.as_ref().map(AppSources::stamp);
        if stamp != self.apps_stamp {
            self.reload_apps();
        }
    }

    /// The apps that open the file at `path`, its default first, as the
    /// XDG MIME specifications order them ([`crate::mime::handlers_for`]).
    #[must_use]
    pub fn file_handlers(&self, path: &Path) -> Vec<&AppEntry> {
        self.state.wm.file_handlers(path)
    }

    /// Opens the file at `path` with the app `app_id` names among those
    /// that open it ([`Compositor::file_handlers`]), or else with its
    /// default app. The browser opens it at its `file:` URI with the
    /// Seat's flags, as it does when no other app can.
    ///
    /// # Errors
    ///
    /// When `app_id` names no app that opens the file or one whose command
    /// can't take it, or when the app can't be started.
    pub fn open_file(&mut self, path: &Path, app_id: Option<&str>) -> io::Result<()> {
        let command = {
            let handlers = self.state.wm.file_handlers(path);
            let app = match app_id {
                Some(id) => Some(
                    handlers
                        .iter()
                        .copied()
                        .find(|app| app.id == id)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::NotFound,
                                format!("no app \"{id}\" opens this file"),
                            )
                        })?,
                ),
                None => handlers.first().copied(),
            };
            match app.filter(|app| !app.is_browser) {
                Some(app) => match app.command_for_file(path) {
                    Some(command) => Some(command),
                    None if app_id.is_some() => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("\"{}\" can't open a file", app.name),
                        ));
                    }
                    None => None,
                },
                None => None,
            }
        };
        match &command {
            Some((program, args)) => (self.launcher)(LaunchRequest::Program { program, args }),
            None => (self.launcher)(LaunchRequest::Browser(Some(&file_uri::encode(path)))),
        }
    }

    /// Makes the app `app_id` names, one of those that open the file at
    /// `path` in the apps' home, the default for files of its type, in the
    /// user's `mimeapps.list`, and reads the associations again so the
    /// desktop's icons and menus show it at once. The file is only named,
    /// never read: its type comes from its name.
    ///
    /// # Errors
    ///
    /// When the path isn't a plain one in the apps' home, the file has no
    /// type, `app_id` names no app that opens it, or the list can't be
    /// written.
    pub fn set_default_handler(&mut self, path: &Path, app_id: &str) -> io::Result<()> {
        let refused = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why.to_owned());
        let home = self
            .app_sources
            .as_ref()
            .map(|sources| sources.home.clone())
            .ok_or_else(|| refused("the apps aren't known yet"))?;
        let inside = path.strip_prefix(&home).is_ok_and(|rest| {
            rest.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                && rest.file_name().is_some()
        });
        if !path.is_absolute() || !inside {
            return Err(refused(
                "only a file in the home folder can have its default app changed",
            ));
        }
        let mime = self
            .state
            .wm
            .file_mime_type(path)
            .ok_or_else(|| refused("this kind of file has no default app to change"))?;
        if !self
            .state
            .wm
            .file_handlers(path)
            .iter()
            .any(|app| app.id == app_id)
        {
            return Err(refused(&format!("no app \"{app_id}\" opens this file")));
        }
        mime::set_default_application(&home, &mime, app_id)?;
        self.reload_apps();
        Ok(())
    }

    /// Shows the icons of `desktop` under the windows, kept up to date with
    /// its folder.
    pub fn set_desktop(&mut self, desktop: DesktopDir) {
        self.desktop = Some(desktop);
        self.refresh_desktop();
    }

    /// Lists the desktop's folder again and shows what is in it, after the
    /// Trash.
    pub fn refresh_desktop(&mut self) {
        let Some(desktop) = &self.desktop else {
            return;
        };
        let (mut items, stamp) = desktop.scan_with_stamp();
        items.insert(0, DesktopItem::trash(desktop.trash_full()));
        self.desktop_stamp = stamp;
        self.desktop_due = Instant::now() + DESKTOP_POLL;
        self.state
            .wm
            .set_desktop(desktop.path().to_path_buf(), items);
        self.state.wm_has_damage = true;
    }

    /// Lists the desktop's folder again if it or any `.desktop` file in it
    /// changed, or the Trash filled or emptied, since it was last listed,
    /// once [`DESKTOP_POLL`] has passed.
    fn watch_desktop(&mut self, now: Instant) {
        if now < self.desktop_due {
            return;
        }
        self.desktop_due = now + DESKTOP_POLL;
        let Some(desktop) = &self.desktop else {
            return;
        };
        let items = self.state.wm.stored_desktop_items();
        let trash = DesktopItem::trash(desktop.trash_full());
        if desktop.stamp(items) != self.desktop_stamp || items.first() != Some(&trash) {
            self.refresh_desktop();
        }
    }

    /// Makes a change to the desktop's folder, logging why it failed,
    /// then shows the folder as it is now.
    fn change_desktop<T>(
        &mut self,
        change: impl FnOnce(&DesktopDir) -> io::Result<T>,
    ) -> Option<T> {
        let changed = change(self.desktop.as_ref()?)
            .inspect_err(|error| tracing::warn!(%error, "couldn't change the desktop"))
            .ok();
        self.refresh_desktop();
        changed
    }

    /// Does what the desktop asked: opens one of its icons or changes its
    /// folder.
    fn desktop_action(&mut self, action: ShellAction) {
        match action {
            ShellAction::OpenDesktopFolder(path) => {
                if let Some(desktop) = &self.desktop
                    && path == desktop.path()
                    && let Err(error) = desktop.ensure_dir()
                {
                    tracing::warn!(%error, "couldn't create the Desktop folder");
                }
                self.open_files(&["--dir".into(), path.into()]);
            }
            ShellAction::OpenTrash => self.open_files(&["--trash".into()]),
            ShellAction::OpenDesktopFile(path) => {
                if let Err(error) = self.open_file(&path, None) {
                    tracing::warn!(%error, "couldn't open a desktop file");
                }
            }
            ShellAction::OpenDesktopFileWith { path, app_id } => {
                if let Err(error) = self.open_file(&path, Some(&app_id)) {
                    tracing::warn!(%error, app = app_id, "couldn't open a desktop file");
                }
            }
            ShellAction::SetDesktopFileDefault { path, app_id } => {
                if let Err(error) = self.set_default_handler(&path, &app_id) {
                    tracing::warn!(%error, app = app_id, "couldn't change a file's default app");
                }
            }
            ShellAction::DesktopNewFolder => {
                if let Some(name) = self.change_desktop(DesktopDir::create_folder) {
                    self.state.wm.begin_desktop_rename(&name);
                }
            }
            ShellAction::DesktopRename { from, to } => {
                let keep_selected = self.state.wm.desktop_selected_name() == Some(from.as_str());
                if self
                    .change_desktop(|desktop| desktop.rename(&from, &to))
                    .is_some()
                    && keep_selected
                {
                    self.state.wm.select_desktop_item(&to);
                }
            }
            ShellAction::DesktopDelete(name) => {
                self.change_desktop(|desktop| desktop.delete(&name));
            }
            ShellAction::DesktopTrash(name) => {
                self.change_desktop(|desktop| desktop.trash(&name));
            }
            ShellAction::EmptyTrash => {
                self.change_desktop(DesktopDir::empty_trash);
            }
            ShellAction::DesktopRefresh => {
                // Apps just installed or edited show too.
                self.reload_apps();
                self.refresh_desktop();
            }
            ShellAction::AddToDesktop(app) => {
                self.change_desktop(|desktop| desktop.add_app_shortcut(&app));
            }
            ShellAction::Pointer { .. }
            | ShellAction::Key { .. }
            | ShellAction::Close(_)
            | ShellAction::LaunchApp(_) => {}
        }
    }

    /// Opens Files with `args`: the guest is the Files app too, run as the
    /// apps' user.
    fn open_files(&mut self, args: &[OsString]) {
        let started = std::env::current_exe().and_then(|program| {
            let args: Vec<OsString> = std::iter::once("files".into())
                .chain(args.iter().cloned())
                .collect();
            (self.launcher)(LaunchRequest::Program {
                program: program.as_os_str(),
                args: &args,
            })
        });
        if let Err(error) = started {
            tracing::warn!(%error, "couldn't open Files");
        }
    }

    /// The desktop folder and optional target subfolder under screen point
    /// `x`, `y` when a file drop should land on the desktop; `None` when a
    /// window, taskbar, or popup is there instead.
    #[must_use]
    pub fn desktop_drop(&self, x: u16, y: u16) -> Option<(DesktopDir, Option<String>)> {
        let desktop = self.desktop.as_ref()?;
        let target = self
            .state
            .wm
            .desktop_drop_target(i32::from(x), i32::from(y))?;
        let folder = match target {
            DesktopDrop::Desktop => None,
            DesktopDrop::Folder(name) => Some(name),
        };
        Some((desktop.clone(), folder))
    }

    /// Serves X11 apps on `xwayland`'s display: Xwayland starts when the
    /// first one connects and stops with the last, so an idle Seat runs no
    /// X server.
    pub fn enable_xwayland(&mut self, xwayland: XWayland) {
        self.xwayland = Some(xwayland);
    }

    /// Serves an X server started elsewhere, which is ready: `wayland` is
    /// its Wayland connection and `wm` its window manager's.
    #[cfg(test)]
    pub(crate) fn adopt_xwayland(&mut self, wayland: UnixStream, wm: UnixStream) -> io::Result<()> {
        if self.x11_server.take().is_some() {
            self.state.x11_reset();
        }
        self.x11_server = Some(Server::start(&mut self.state, None, None, wayland, wm)?);
        Ok(())
    }

    /// Where apps connect: their `WAYLAND_DISPLAY`.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Runs until `handle` breaks or `commands` disconnects. `wake` is
    /// written to whenever a command is sent, which wakes the loop.
    ///
    /// # Errors
    ///
    /// When polling fails.
    pub fn run<C>(
        &mut self,
        commands: &Receiver<C>,
        wake: &UnixStream,
        mut handle: impl FnMut(&mut Self, C) -> ControlFlow<()>,
    ) -> Result<(), CompositorError> {
        wake.set_nonblocking(true)?;
        loop {
            if self.turn(Some(wake.as_fd()), None)? {
                let mut drain = [0; 64];
                while matches!((&*wake).read(&mut drain), Ok(read) if read > 0) {}
            }
            loop {
                match commands.try_recv() {
                    Ok(command) => {
                        if handle(self, command).is_break() {
                            self.settle();
                            return Ok(());
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.settle();
        }
    }

    /// One turn of the loop: waits up to `timeout` (or until the next
    /// frame is due) for apps or `extra`, handles what arrived and draws
    /// what is due. Returns whether `extra` is readable.
    ///
    /// # Errors
    ///
    /// When polling fails.
    pub fn dispatch(&mut self, timeout: Duration) -> Result<(), CompositorError> {
        self.turn(None, Some(timeout)).map(|_| ())
    }

    fn turn(
        &mut self,
        extra: Option<BorrowedFd<'_>>,
        limit: Option<Duration>,
    ) -> Result<bool, CompositorError> {
        let now = Instant::now();
        let due = self
            .frame_deadline(now)
            .into_iter()
            .chain(self.state.clipboard_deadline())
            .chain(self.state.drop_deadline())
            .chain(self.state.scroll_deadline())
            .chain(self.x11_server.as_ref().and_then(Server::deadline))
            .chain(self.desktop.as_ref().map(|_| self.desktop_due))
            .chain(self.app_sources.as_ref().map(|_| self.apps_due))
            .chain([self.clock_due])
            .min()
            .map(|at| at.saturating_duration_since(now));
        let timeout = match (due, limit) {
            (Some(due), Some(limit)) => Some(due.min(limit)),
            (due, limit) => due.or(limit),
        };
        let extra_ready = {
            let display_fd = self.display.as_fd();
            // The X11 display while no Xwayland runs, or the Xwayland that
            // does.
            let x11_fd = match &self.x11_server {
                Some(server) => Some(server.as_fd()),
                None => self.xwayland.as_ref().map(XWayland::as_fd),
            };
            let mut fds = vec![
                PollFd::new(&display_fd, PollFlags::IN),
                PollFd::new(&self.socket, PollFlags::IN),
            ];
            if let Some(extra) = &extra {
                fds.push(PollFd::new(extra, PollFlags::IN));
            }
            let x11_index = fds.len();
            if let Some(x11) = &x11_fd {
                fds.push(PollFd::new(x11, PollFlags::IN));
            }
            let pipes = fds.len();
            for read in &self.state.clipboard_reads {
                fds.push(PollFd::new(&read.stream, PollFlags::IN));
            }
            for write in &self.state.clipboard_writes {
                fds.push(PollFd::new(&write.file, PollFlags::OUT));
            }
            let timespec = timeout.map(|timeout| Timespec {
                tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(timeout.subsec_nanos()),
            });
            match poll(&mut fds, timespec.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            let ready = |fd: &PollFd<'_>| !fd.revents().is_empty();
            let extra_ready = extra.is_some() && fds.get(2).is_some_and(ready);
            let x11_ready = x11_fd.is_some() && fds.get(x11_index).is_some_and(ready);
            let io_ready = fds.get(pipes..).is_some_and(|rest| rest.iter().any(ready));
            (extra_ready, x11_ready, io_ready)
        };
        let (extra_ready, x11_ready, io_ready) = extra_ready;
        self.accept_clients();
        loop {
            match self.display.dispatch_clients(&mut self.state) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.pump_x11(x11_ready);
        if io_ready || !self.state.clipboard_writes.is_empty() {
            self.state.pump_clipboard();
        }
        self.state.pump_drop(Instant::now());
        self.state.pump_scroll(Instant::now());
        self.settle();
        Ok(extra_ready)
    }

    /// Adds the apps waiting to connect. A failed accept (the app hung up,
    /// or the guest is out of file descriptors) is logged and waits for
    /// the next turn: the desktop never stops for one app.
    fn accept_clients(&mut self) {
        loop {
            match self.socket.accept() {
                Ok(Some(stream)) => {
                    let mut dh = self.display.handle();
                    if let Err(error) = dh.insert_client(stream, Arc::new(protocol::ClientState)) {
                        tracing::warn!(%error, "couldn't add a Wayland client");
                    }
                }
                Ok(None) => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    tracing::warn!(%error, "accepting a Wayland client failed");
                    return;
                }
            }
        }
    }

    /// Starts Xwayland for the first X11 app, or hands what its server
    /// sent to the window manager; a server that stopped is let go, and its
    /// windows with it.
    fn pump_x11(&mut self, readable: bool) {
        match self.x11_server.take() {
            Some(server) => match server.pump(readable, &mut self.state) {
                Ok(server) => self.x11_server = Some(server),
                Err(stopped) => self.stop_x11(&stopped),
            },
            None if readable => {
                if let Some(xwayland) = &mut self.xwayland {
                    self.x11_server = xwayland.start(&mut self.state);
                }
            }
            None => {}
        }
    }

    fn stop_x11(&mut self, stopped: &crate::xwayland::Stopped) {
        self.state.x11_reset();
        if stopped.failed_start() {
            tracing::warn!(%stopped, "Xwayland didn't start; X11 apps waiting for it are turned away");
            if let Some(xwayland) = &self.xwayland {
                xwayland.turn_away();
            }
        } else {
            tracing::info!(%stopped, "Xwayland stopped; the next X11 app starts it again");
        }
    }

    /// After events: tells apps what changed, draws a due frame, and sends
    /// what the host should hear.
    fn settle(&mut self) {
        self.state.sync_windows();
        if let Some(server) = &mut self.x11_server
            && let Err(stopped) = server.apply(&mut self.state)
        {
            self.x11_server = None;
            self.stop_x11(&stopped);
            // Its windows left: the keyboard and the host hear where focus
            // went now.
            self.state.sync_windows();
        }
        for app in std::mem::take(&mut self.state.launches) {
            let request = if app.is_browser {
                LaunchRequest::Browser(None)
            } else {
                LaunchRequest::Program {
                    program: &app.program,
                    args: &app.args,
                }
            };
            if let Err(error) = (self.launcher)(request) {
                tracing::warn!(%error, app = app.id, "couldn't start an app from the Start menu");
            }
        }
        if Instant::now() >= self.clock_due {
            self.tick_clock();
        }
        if self.desktop.is_some() {
            self.watch_desktop(Instant::now());
        }
        if self.app_sources.is_some() {
            self.watch_apps(Instant::now());
        }
        // A rename a press elsewhere committed, as the press settles.
        while let Some(action) = self.state.wm.take_deferred_action() {
            self.desktop_action(action);
        }
        self.damage.extend(self.state.wm.take_damage());
        self.update_cursor();
        self.report_windows();
        // Messages before the frame: a host that just connected hears
        // `Ready` before the encoder can hand over the frame, which the I/O
        // thread would otherwise drop as coming before it.
        for message in std::mem::take(&mut self.state.outbox) {
            (self.sink)(message);
        }
        let now = Instant::now();
        if self.frame_deadline(now).is_some_and(|due| due <= now) {
            self.draw(now);
        }
        if let Err(error) = self.display.flush_clients() {
            tracing::debug!(%error, "couldn't flush a Wayland client");
        }
    }

    /// Tells the host when a window opened, closed, was retitled,
    /// minimized or restored, or focus moved; not when one only moved or
    /// resized, which would flood it while a window is dragged.
    fn report_windows(&mut self) {
        let windows = self.windows();
        let key = |window: &WindowInfo| {
            (
                window.id.clone(),
                window.title.clone(),
                window.app_id.clone(),
                window.focused,
                window.minimized,
            )
        };
        let unchanged = windows.len() == self.reported_windows.len()
            && windows
                .iter()
                .zip(&self.reported_windows)
                .all(|(now, before)| key(now) == key(before));
        if !unchanged {
            self.reported_windows.clone_from(&windows);
            self.state.outbox.push(GuestMessage::Event {
                event: SeatEvent::WindowChanged { windows },
            });
        }
    }

    /// When the next frame is due, if anything waits for one: an
    /// animation running waits for every frame, and an idle desktop for
    /// none.
    fn frame_deadline(&self, now: Instant) -> Option<Instant> {
        let waiting = !self.damage.is_empty()
            || !self.state.frame_callbacks.is_empty()
            || self.state.wm_has_damage
            || self.state.wm.has_active_animations()
            || self.renderer.has_active_animations();
        waiting.then(|| self.last_frame.map_or(now, |last| last + FRAME_INTERVAL))
    }

    /// Draws the damage, hands the frame to the encoder and tells apps
    /// their frame is shown.
    fn draw(&mut self, now: Instant) {
        // A new wallpaper is drawn before its fade's clock starts, which
        // it would otherwise outlast.
        self.renderer.prepare(&self.state.wm);
        let now = now.max(Instant::now());
        self.last_frame = Some(now);
        self.state.wm_has_damage = false;
        self.state.wm.tick(now);
        self.damage.extend(self.state.wm.take_damage());
        self.damage.extend(self.renderer.tick(&self.state.wm, now));
        let damage = std::mem::take(&mut self.damage);
        // What the renderer redrew, which can reach past the damage, so
        // viewers get every pixel that changed.
        let damage = if damage.is_empty() {
            damage
        } else {
            self.renderer.render(&self.state.wm, &damage)
        };
        if !damage.is_empty() {
            // The frame is in buffer pixels, the screen's times its scale.
            let scale = self.state.scale();
            let _ = self.encoder.try_submit(VideoFrame {
                pixmap: self.renderer.shared_frame(),
                damage: damage.iter().map(|rect| rect.scale(scale)).collect(),
                at: now,
                restart: std::mem::take(&mut self.restart_stream),
            });
        }
        let time = self.state.time();
        for callback in std::mem::take(&mut self.state.frame_callbacks) {
            if callback.is_alive() {
                callback.done(time);
            }
        }
    }

    fn update_cursor(&mut self) {
        // An app's cursor image is converted only when it changed.
        let app_cursor = self.state.pointer.cursor.is_some();
        if app_cursor && !self.state.cursor_dirty && self.cursor.is_some() {
            return;
        }
        self.state.cursor_dirty = false;
        let frame = self.state.cursor_frame();
        if self.cursor.as_ref() != Some(&frame) {
            self.cursor = Some(frame.clone());
            // Through the outbox, after `Ready` when a host just connected:
            // the I/O thread drops what reaches a new host before it.
            self.state.outbox.push(GuestMessage::Stream(frame));
        }
    }

    // ---- The desktop, for the host -------------------------------------

    /// The virtual screen, its device pixel ratio the scale it is drawn
    /// at ([`effective_scale`]).
    #[must_use]
    pub const fn viewport(&self) -> Viewport {
        self.state.viewport
    }

    /// Who drives, as the taskbar shows it.
    #[must_use]
    pub const fn mode(&self) -> SeatMode {
        self.state.wm.mode()
    }

    /// The desktop's theme.
    #[must_use]
    pub const fn theme(&self) -> &Theme {
        self.state.wm.theme()
    }

    /// Whether an X server runs for X11 apps right now.
    #[must_use]
    pub const fn xwayland_active(&self) -> bool {
        self.x11_server.is_some()
    }

    /// How many apps the Start menu offers.
    #[must_use]
    pub fn apps_count(&self) -> usize {
        self.state.wm.apps().len()
    }

    /// The stream's `Config` frame for the current screen and `mode`.
    #[must_use]
    pub fn config_frame(&self) -> StreamFrame {
        StreamFrame::Config {
            viewport: self.state.viewport,
            video_codec: VIDEO_CODEC.to_owned(),
            audio_codec: AUDIO_CODEC.to_owned(),
            mode: self.mode(),
        }
    }

    /// Sends `message` to the host, after what the desktop already queued.
    pub fn emit(&mut self, message: GuestMessage) {
        self.state.outbox.push(message);
    }

    /// Redraws the whole screen and resends the cursor, for a viewer that
    /// just connected: the video restarts with a keyframe, so it never
    /// depends on frames sent before.
    pub fn refresh(&mut self) {
        let (width, height) = self.state.wm.size();
        self.damage.push(Rect::new_clamped(0, 0, width, height));
        self.restart_stream = true;
        self.cursor = None;
    }

    /// Delivers pointer or keyboard input to the shell and the apps.
    pub fn input(&mut self, event: &InputEvent) {
        // The shell records what the input changed as its own damage.
        let action = self.state.wm.handle_input(event, Instant::now());
        if let InputEvent::PointerMove { x, y }
        | InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerUp { x, y, .. }
        | InputEvent::Wheel { x, y, .. } = event
        {
            self.state.pointer.position = (i32::from(*x), i32::from(*y));
        }
        match action {
            Some(ShellAction::Pointer { window, x, y }) => {
                self.state.pointer_to_window(window, x, y, event);
            }
            Some(ShellAction::Key { window }) => self.state.key_to_window(window, event),
            Some(ShellAction::Close(window)) => self.state.close_window(window),
            Some(ShellAction::LaunchApp(app)) => {
                // The menu took the input: open popups close and the
                // pointer leaves the window under it, as for any shell click.
                self.state.dismiss_popups_outside(None);
                self.state.pointer_leave();
                self.state.launches.push(app);
            }
            Some(action) => {
                self.state.dismiss_popups_outside(None);
                self.state.pointer_leave();
                self.desktop_action(action);
            }
            None => {
                if let InputEvent::PointerDown { .. } = event {
                    self.state.dismiss_popups_outside(None);
                }
                if !matches!(event, InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. }) {
                    self.state.pointer_leave();
                }
            }
        }
        while let Some(action) = self.state.wm.take_deferred_action() {
            self.desktop_action(action);
        }
        self.state.sync_windows();
    }

    /// Types `text` into the focused window on a US keyboard.
    ///
    /// # Errors
    ///
    /// The first character no key types; nothing is typed then.
    pub fn type_text(&mut self, text: &str) -> Result<(), char> {
        for event in keys::type_text(text)? {
            self.input(&event);
        }
        Ok(())
    }

    /// Presses a chord such as `Ctrl+C`; `false` when it names an unknown
    /// key and nothing was pressed.
    pub fn press_chord(&mut self, chord: &str) -> bool {
        let Some(events) = keys::chord(chord) else {
            return false;
        };
        for event in events {
            self.input(&event);
        }
        true
    }

    /// Releases every key and button held for the apps and the shell, so
    /// whoever drives next starts clean.
    pub fn release_input(&mut self) {
        self.state.release_input();
        self.state.wm.reset_input();
        self.state.wm_has_damage = true;
    }

    /// Switches who drives, as the taskbar shows it, releasing what the
    /// last driver held.
    pub fn set_mode(&mut self, mode: SeatMode) {
        self.release_input();
        self.state.wm.set_mode(mode);
    }

    /// Sends every change as H.264 while the Seat records, so its replay,
    /// made of the video alone, misses none.
    pub fn set_recording(&self, on: bool) {
        self.encoder.set_recording(on);
    }

    /// Switches the shell's theme live. Apps are configured again so
    /// built-in ones restyle, unless only the wallpaper changed, which no
    /// app draws.
    pub fn set_theme(&mut self, theme: Theme) {
        let before = self.state.wm.style().clone();
        self.state.wm.set_theme(theme);
        self.state.wm_has_damage = true;
        let after = self.state.wm.style();
        let restyled = *after
            != ShellStyle {
                wallpaper: after.wallpaper.clone(),
                ..before
            };
        self.state.sync_windows_inner(restyled);
    }

    /// Resizes the virtual screen, drawn at the scale its device pixel
    /// ratio sets ([`effective_scale`]); apps and outputs follow. Returns
    /// `false`, changing nothing, for a screen the compositor can't show
    /// ([`viewport_is_valid`]).
    pub fn resize(&mut self, viewport: Viewport) -> bool {
        if !viewport_is_valid(viewport) {
            return false;
        }
        let viewport = drawn_viewport(viewport);
        if viewport == self.state.viewport {
            return true;
        }
        let rescaled = effective_scale(viewport) != self.state.scale();
        self.state.viewport = viewport;
        self.state
            .wm
            .resize_viewport(viewport.width, viewport.height);
        self.state.wm_has_damage = true;
        // StreamFrame::Config resets the viewer's VideoDecoder even when
        // physical frame dimensions stay identical across a scale switch.
        self.restart_stream = true;
        self.state.send_output_modes();
        if rescaled {
            // Every window's pixels are drawn again at the new scale until
            // its app commits a buffer at it, and the whole screen with them.
            self.renderer.set_scale(self.state.scale());
            let windows: Vec<WindowId> = self.state.windows.keys().copied().collect();
            for window in windows {
                self.state.present(window, &[]);
            }
            let (width, height) = self.state.wm.size();
            self.damage.push(Rect::new_clamped(0, 0, width, height));
        }
        true
    }

    /// The open windows, bottom to top.
    #[must_use]
    pub fn windows(&self) -> Vec<WindowInfo> {
        let focused = self.state.wm.focused();
        self.state
            .wm
            .windows()
            .iter()
            .map(|window| {
                let rect = window.rect();
                WindowInfo {
                    id: window.id().get().to_string(),
                    title: window.title().to_owned(),
                    app_id: self.state.app_id(window.id()).unwrap_or_default(),
                    focused: focused == Some(window.id()),
                    minimized: window.is_minimized(),
                    x: rect.x(),
                    y: rect.y(),
                    width: rect.width().unsigned_abs(),
                    height: rect.height().unsigned_abs(),
                }
            })
            .collect()
    }

    /// The id of the window with keyboard focus, if one has it.
    #[must_use]
    pub fn focused_window_id(&self) -> Option<String> {
        self.state.wm.focused().map(|id| id.get().to_string())
    }

    /// The window `id` names, or without one the focused window, else the
    /// top one, as an accessibility tree reads it.
    #[must_use]
    pub fn a11y_window(&self, id: Option<&str>) -> Option<A11yWindow> {
        let windows = self.state.wm.windows();
        let window = if let Some(id) = id {
            windows
                .iter()
                .find(|window| window.id().get().to_string() == id)
        } else {
            let focused = self.state.wm.focused();
            windows
                .iter()
                .find(|window| Some(window.id()) == focused)
                .or_else(|| windows.last())
        }?;
        let unique_title = windows
            .iter()
            .filter(|other| other.title() == window.title())
            .count()
            == 1;
        Some(A11yWindow {
            id: window.id().get().to_string(),
            title: window.title().to_owned(),
            frame: window.rect(),
            client: self.state.wm.client_rect(window),
            unique_title,
        })
    }

    /// Focuses and raises a window by the id [`Compositor::windows`] gives;
    /// `false` when there is none.
    pub fn focus_window(&mut self, id: &str) -> bool {
        let Some(id) = self
            .state
            .wm
            .windows()
            .iter()
            .map(crate::shell::Window::id)
            .find(|window| window.get().to_string() == id)
        else {
            return false;
        };
        let focused = self.state.wm.focus_window(id);
        self.state.wm_has_damage = true;
        self.state.sync_windows();
        focused
    }

    /// The screen as it is now, as a lossless WebP image in the screen's
    /// pixels, where input lands, whatever scale it is drawn at: settled,
    /// with any animation, such as a window opening, ended where it was
    /// going.
    ///
    /// # Errors
    ///
    /// When the WebP encoder fails.
    pub fn screenshot(&mut self) -> Result<ActionData, EncodeError> {
        self.state.sync_windows();
        self.damage.extend(self.state.wm.take_damage());
        if !self.damage.is_empty() {
            self.draw(Instant::now());
        }
        // Drawing sets off what changed since the last frame, so this
        // follows it.
        if self.state.wm.has_active_animations() || self.renderer.has_active_animations() {
            self.state.wm.finish_animations();
            self.renderer.finish_animations();
            self.draw(Instant::now());
        }
        let viewport = self.state.viewport;
        let frame = self.renderer.frame();
        // Halved, each pixel blends the four drawn for it.
        let halved;
        let frame = if self.state.scale() == 1 {
            frame
        } else {
            halved = draw::resample(
                frame,
                u32::from(viewport.width),
                u32::from(viewport.height),
                tiny_skia::FilterQuality::Bilinear,
            )
            .ok_or(EncodeError::ScreenTooLarge)?;
            &halved
        };
        let side = |value: u32| u16::try_from(value).map_err(|_| EncodeError::ScreenTooLarge);
        Ok(ActionData::Screenshot {
            width: side(frame.width())?,
            height: side(frame.height())?,
            mime: "image/webp".to_owned(),
            data: encode_webp(frame)?,
        })
    }

    /// The clipboard's text, or file list, as the last app or host set it;
    /// `None` while it holds an image.
    #[must_use]
    pub fn clipboard(&self) -> Option<String> {
        self.state
            .clipboard
            .as_ref()
            .filter(|clip| clip.kind != ClipKind::Png)
            .map(|clip| String::from_utf8_lossy(&clip.data).into_owned())
    }

    /// Replaces the clipboard's text and offers it to the focused app.
    pub fn set_clipboard(&mut self, text: &[u8]) {
        let clip = Clip {
            kind: ClipKind::Text,
            data: Arc::from(text),
        };
        self.state.set_clipboard(clip, false);
    }

    /// Replaces the clipboard with `data` as `mime` names it (any
    /// `text/plain`, `image/png` or `text/uri-list`) and offers it to the
    /// focused app. `false`, changing nothing, for another type or more
    /// than the clipboard holds of it.
    pub fn set_clipboard_as(&mut self, mime: &str, data: &[u8]) -> bool {
        let Some(clip) = Clip::new(mime, data) else {
            return false;
        };
        self.state.set_clipboard(clip, false);
        true
    }

    /// Drags the files of `uri_list`, a `text/uri-list`, onto the app under
    /// screen point `x`, `y` and drops them there, to copy. `false` when no
    /// app that takes drops is there.
    pub fn drop_files(&mut self, x: u16, y: u16, uri_list: &[u8]) -> bool {
        self.state
            .drop_uris(i32::from(x), i32::from(y), Arc::from(uri_list))
    }

    /// Starts the browser, at `url` or blank.
    ///
    /// # Errors
    ///
    /// When it can't be started.
    pub fn launch(&mut self, url: Option<&str>) -> io::Result<()> {
        (self.launcher)(LaunchRequest::Browser(url))
    }

    /// Starts `program` with `args`, directly, never through a shell.
    ///
    /// # Errors
    ///
    /// When it can't be started.
    pub fn launch_program(&mut self, program: &str, args: &[String]) -> io::Result<()> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        (self.launcher)(LaunchRequest::Program {
            program: OsStr::new(program),
            args: &args,
        })
    }
}

// ---- Protocol state ---------------------------------------------------------

/// What a surface is.
#[derive(Debug)]
enum Role {
    None,
    Subsurface(Subsurface),
    Xdg(Xdg),
    Cursor,
    /// An X11 window's, by its X11 id.
    X11(u32),
}

#[derive(Debug)]
struct Subsurface {
    parent: ObjectId,
    position: (i32, i32),
    pending_position: Option<(i32, i32)>,
}

#[derive(Debug)]
struct Xdg {
    resource: XdgSurface,
    /// Whether the app acked a configure.
    acked: bool,
    /// Whether the app committed once since getting its role, so the
    /// initial configure went out.
    initial_commit: bool,
    geometry: Option<Rect>,
    pending_geometry: Option<Rect>,
    kind: XdgKind,
}

#[derive(Debug)]
enum XdgKind {
    Unassigned,
    Toplevel(Box<Toplevel>),
    Popup(Box<Popup>),
}

#[derive(Debug)]
struct Toplevel {
    resource: XdgToplevel,
    window: Option<WindowId>,
    title: String,
    app_id: String,
    /// The size and states last configured.
    configured: Option<(i32, i32, Vec<u8>)>,
    decoration: Option<ZxdgToplevelDecorationV1>,
    /// Who draws the window's frame: the shell, unless the app asked to
    /// draw its own.
    decoration_mode: zxdg_toplevel_decoration_v1::Mode,
}

#[derive(Debug)]
struct Popup {
    resource: XdgPopup,
    /// The parent's `wl_surface`.
    parent: ObjectId,
    /// The popup's geometry relative to its parent's geometry.
    rect: Rect,
    grabbed: bool,
}

#[derive(Debug)]
enum BufferChange {
    Attach(WlBuffer),
    Detach,
}

#[derive(Debug, Default)]
struct Pending {
    buffer: Option<BufferChange>,
    /// Damage in surface coordinates.
    damage: Vec<Rect>,
    /// Damage in buffer pixels.
    buffer_damage: Vec<Rect>,
    frame: Vec<WlCallback>,
    scale: Option<i32>,
    transform: Option<wayland_server::protocol::wl_output::Transform>,
}

#[derive(Debug)]
struct Surface {
    resource: WlSurface,
    pending: Pending,
    /// A copy of the last committed buffer.
    pixels: Option<Pixmap>,
    /// How `pixels` map onto the surface.
    mapping: Mapping,
    role: Role,
    /// Subsurfaces, bottom to top, all above this surface.
    children: Vec<ObjectId>,
}

impl Surface {
    /// The surface's size: its buffer's, turned and scaled down; `None`
    /// without a buffer.
    fn size(&self) -> Option<(i32, i32)> {
        let pixels = self.pixels.as_ref()?;
        self.mapping.surface_size(pixels.width(), pixels.height())
    }
}

/// The cursor an app set over its surface.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppCursor {
    /// Its own image: a surface, or none to hide the cursor, and the
    /// hotspot.
    Surface(Option<ObjectId>, i32, i32),
    /// A standard cursor, by its CSS name.
    Shape(&'static str),
}

#[derive(Debug, Default)]
struct PointerState {
    position: (i32, i32),
    focus: Option<WlSurface>,
    /// Where the pointer is pressed: it stays there until released.
    grab: Option<WlSurface>,
    buttons: Vec<u32>,
    enter_serial: u32,
    /// The cursor the focused app set.
    cursor: Option<AppCursor>,
    /// A touchpad scroll still going: where it went, when its fingers
    /// count as lifted, and whether it scrolled across and down.
    scrolling: Option<(WlSurface, Instant, (bool, bool))>,
}

#[derive(Debug, Default)]
struct KeyboardState {
    focus: Option<WlSurface>,
    pressed: Vec<u32>,
    /// Held modifier keys and their bits: left and right count apart, so
    /// releasing one Shift keeps the other's.
    modifiers: Vec<(u32, u32)>,
    depressed: u32,
    locked: u32,
}

#[derive(Debug)]
struct ClipboardRead {
    stream: UnixStream,
    kind: ClipKind,
    data: Vec<u8>,
}

#[derive(Debug)]
struct ClipboardWrite {
    file: File,
    data: Arc<[u8]>,
    written: usize,
    /// When the paste is given up on.
    deadline: Instant,
}

/// Everything the protocol handlers share.
pub(crate) struct State {
    dh: DisplayHandle,
    wm: WindowManager,
    /// The shell has damage the compositor hasn't taken yet.
    wm_has_damage: bool,
    viewport: Viewport,
    epoch: Instant,
    serial: u32,
    surfaces: HashMap<ObjectId, Surface>,
    windows: HashMap<WindowId, ObjectId>,
    /// Popup surfaces, bottom to top.
    popups: Vec<ObjectId>,
    outputs: Vec<WlOutput>,
    pointers: Vec<WlPointer>,
    keyboards: Vec<WlKeyboard>,
    data_devices: Vec<WlDataDevice>,
    keymap: File,
    pointer: PointerState,
    keyboard: KeyboardState,
    clipboard: Option<Clip>,
    selection: Option<WlDataSource>,
    /// The viewer's drop on its way into an app.
    drop: Option<DropOffer>,
    clipboard_reads: Vec<ClipboardRead>,
    clipboard_writes: Vec<ClipboardWrite>,
    /// Serials of recent key, button and keyboard focus events, with the
    /// app each went to, oldest first.
    input_serials: VecDeque<(ClientId, u32)>,
    frame_callbacks: Vec<WlCallback>,
    outbox: Vec<GuestMessage>,
    /// Apps chosen in the Start menu, started once events settle.
    launches: Vec<AppEntry>,
    scratch: Vec<u8>,
    /// The app's cursor changed since it was last sent.
    cursor_dirty: bool,
    /// The X11 windows of the running Xwayland.
    x11: x11::X11,
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("surfaces", &self.surfaces.len())
            .finish_non_exhaustive()
    }
}

impl State {
    fn new(dh: DisplayHandle, wm: WindowManager, viewport: Viewport) -> io::Result<Self> {
        Ok(Self {
            dh,
            wm,
            wm_has_damage: true,
            viewport,
            epoch: Instant::now(),
            serial: 0,
            surfaces: HashMap::new(),
            windows: HashMap::new(),
            popups: Vec::new(),
            outputs: Vec::new(),
            pointers: Vec::new(),
            keyboards: Vec::new(),
            data_devices: Vec::new(),
            keymap: protocol::keymap_file()?,
            pointer: PointerState::default(),
            keyboard: KeyboardState::default(),
            clipboard: None,
            selection: None,
            drop: None,
            clipboard_reads: Vec::new(),
            clipboard_writes: Vec::new(),
            input_serials: VecDeque::new(),
            frame_callbacks: Vec::new(),
            outbox: Vec::new(),
            launches: Vec::new(),
            scratch: Vec::new(),
            cursor_dirty: false,
            x11: x11::X11::default(),
        })
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    /// The buffer pixels drawn to each screen pixel ([`effective_scale`]).
    fn scale(&self) -> i32 {
        effective_scale(self.viewport)
    }

    /// A serial for an input event to `surface`'s app, remembered so the
    /// app may name it when it copies.
    fn input_serial(&mut self, surface: &WlSurface) -> u32 {
        let serial = self.next_serial();
        if let Some(client) = surface.client() {
            if self.input_serials.len() >= MAX_INPUT_SERIALS {
                self.input_serials.pop_front();
            }
            self.input_serials.push_back((client.id(), serial));
        }
        serial
    }

    /// Whether `client` may set the clipboard in answer to the event with
    /// `serial`: only the app with keyboard focus, for input it was sent.
    /// So an app in the background can't replace what was copied.
    fn may_set_selection(&self, client: &Client, serial: u32) -> bool {
        let focused = self
            .keyboard
            .focus
            .as_ref()
            .and_then(Resource::client)
            .is_some_and(|focus| focus == *client);
        focused && self.is_input_serial(client, serial)
    }

    /// Whether `serial` is one of the recent input events `client` was
    /// sent.
    fn is_input_serial(&self, client: &Client, serial: u32) -> bool {
        let id = client.id();
        self.input_serials
            .iter()
            .any(|(owner, sent)| *owner == id && *sent == serial)
    }

    /// Whether `client` may take the pointer to move or resize `window`, in
    /// answer to the input event with `serial`: only while the primary button
    /// pressed in that window is held. So an app in the background can't drag
    /// the pointer away, and non-primary buttons never strand a shell drag.
    fn may_grab_pointer(&self, client: &Client, serial: u32, window: WindowId) -> bool {
        self.pointer
            .buttons
            .contains(&evdev_button(MouseButton::Left))
            && self
                .pointer
                .grab
                .as_ref()
                .is_some_and(|grab| self.window_of(&grab.id()) == Some(window))
            && self.is_input_serial(client, serial)
    }

    /// Takes the held pointer from the app, as the shell moves or resizes
    /// its window: it hears the pointer leave, so it doesn't wait on a
    /// release that never comes.
    fn take_pointer_grab(&mut self) {
        self.pointer.grab = None;
        self.pointer.buttons.clear();
        self.pointer_leave();
    }

    /// Milliseconds since the compositor started, as input events carry.
    fn time(&self) -> u32 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "event times wrap around, as the protocol expects"
        )]
        let time = self.epoch.elapsed().as_millis() as u32;
        time
    }

    /// Framed windows and overlays on the desktop, including retained X11
    /// frames whose surface is temporarily gone.
    pub(super) fn window_count(&self) -> usize {
        self.wm.windows().len() + self.wm.overlays().len()
    }

    fn app_id(&self, window: WindowId) -> Option<String> {
        // An X11 window keeps its frame between surfaces: it is known by
        // its window, not its surface.
        if let Some(x11) = self.x11_window_of(window) {
            return self.x11_app_id(x11);
        }
        let surface = self.surfaces.get(self.windows.get(&window)?)?;
        match &surface.role {
            Role::Xdg(Xdg {
                kind: XdgKind::Toplevel(toplevel),
                ..
            }) => Some(toplevel.app_id.clone()),
            _ => None,
        }
    }

    // ---- Surface trees -----------------------------------------------------

    /// The toplevel surface a surface belongs to, through subsurfaces and
    /// popups.
    fn root_of(&self, mut id: ObjectId) -> Option<ObjectId> {
        for _ in 0..MAX_TREE_DEPTH {
            match &self.surfaces.get(&id)?.role {
                Role::Subsurface(sub) => id = sub.parent.clone(),
                Role::Xdg(Xdg {
                    kind: XdgKind::Popup(popup),
                    ..
                }) => id = popup.parent.clone(),
                Role::Xdg(Xdg {
                    kind: XdgKind::Toplevel(_),
                    ..
                })
                | Role::X11(_) => return Some(id),
                _ => return None,
            }
        }
        None
    }

    fn window_of(&self, surface: &ObjectId) -> Option<WindowId> {
        let root = self.root_of(surface.clone())?;
        match &self.surfaces.get(&root)?.role {
            Role::Xdg(Xdg {
                kind: XdgKind::Toplevel(toplevel),
                ..
            }) => toplevel.window,
            Role::X11(_) => self
                .windows
                .iter()
                .find(|(_, shown)| **shown == root)
                .map(|(window, _)| *window),
            _ => None,
        }
    }

    fn geometry_offset(&self, id: &ObjectId) -> (i32, i32) {
        match self.surfaces.get(id).map(|surface| &surface.role) {
            Some(Role::Xdg(xdg)) => xdg.geometry.map_or((0, 0), |rect| (rect.x(), rect.y())),
            _ => (0, 0),
        }
    }

    /// Where a surface's top-left corner is in its window's client area.
    fn surface_origin(&self, id: &ObjectId, depth: usize) -> Option<(i32, i32)> {
        if depth > MAX_TREE_DEPTH {
            return None;
        }
        let surface = self.surfaces.get(id)?;
        let (gx, gy) = self.geometry_offset(id);
        match &surface.role {
            Role::Subsurface(sub) => {
                let (px, py) = self.surface_origin(&sub.parent, depth + 1)?;
                Some((
                    px.saturating_add(sub.position.0),
                    py.saturating_add(sub.position.1),
                ))
            }
            Role::Xdg(Xdg {
                kind: XdgKind::Toplevel(_),
                ..
            }) => Some((gx.saturating_neg(), gy.saturating_neg())),
            Role::X11(_) => Some((0, 0)),
            Role::Xdg(Xdg {
                kind: XdgKind::Popup(popup),
                ..
            }) => {
                let (px, py) = self.surface_origin(&popup.parent, depth + 1)?;
                let (pgx, pgy) = self.geometry_offset(&popup.parent);
                Some((
                    px.saturating_add(pgx)
                        .saturating_add(popup.rect.x())
                        .saturating_sub(gx),
                    py.saturating_add(pgy)
                        .saturating_add(popup.rect.y())
                        .saturating_sub(gy),
                ))
            }
            _ => None,
        }
    }

    /// A surface and its subsurfaces, top to bottom, with their origins.
    fn tree(
        &self,
        id: &ObjectId,
        origin: (i32, i32),
        depth: usize,
        out: &mut Vec<(ObjectId, (i32, i32))>,
    ) {
        if depth > MAX_TREE_DEPTH {
            return;
        }
        let Some(surface) = self.surfaces.get(id) else {
            return;
        };
        for child in surface.children.iter().rev() {
            if let Some(Role::Subsurface(sub)) = self.surfaces.get(child).map(|child| &child.role) {
                let at = (
                    origin.0.saturating_add(sub.position.0),
                    origin.1.saturating_add(sub.position.1),
                );
                self.tree(child, at, depth + 1, out);
            }
        }
        out.push((id.clone(), origin));
    }

    /// Every surface of a window, top to bottom, with its origin in the
    /// client area: popups first, then the toplevel's tree.
    fn window_surfaces(&self, root: &ObjectId) -> Vec<(ObjectId, (i32, i32))> {
        let mut surfaces = Vec::new();
        for popup in self.popups.iter().rev() {
            if self.root_of(popup.clone()).as_ref() == Some(root)
                && let Some(origin) = self.surface_origin(popup, 0)
            {
                self.tree(popup, origin, 0, &mut surfaces);
            }
        }
        if let Some(origin) = self.surface_origin(root, 0) {
            self.tree(root, origin, 0, &mut surfaces);
        }
        surfaces
    }

    /// Draws a window's surfaces into one image of its client area, in
    /// buffer pixels at the screen's scale, and hands it to the shell.
    /// `damage` is in the client area's screen pixels; empty means all of
    /// it.
    fn present(&mut self, window: WindowId, damage: &[Rect]) {
        let Some(root) = self.windows.get(&window).cloned() else {
            return;
        };
        // A window whose own surface has nothing to show, an X11 window
        // between buffers, keeps none of its old pixels.
        if self
            .surfaces
            .get(&root)
            .is_none_or(|surface| surface.pixels.is_none())
        {
            if self.wm.clear_client_buffer(window) {
                self.wm_has_damage = true;
            }
            return;
        }
        let Some(client) = self.wm.client_area(window) else {
            return;
        };
        let scale = self.scale();
        let (Ok(width), Ok(height)) = (
            u32::try_from(client.width().saturating_mul(scale)),
            u32::try_from(client.height().saturating_mul(scale)),
        ) else {
            return;
        };
        let area = Rect::new_clamped(0, 0, client.width(), client.height());
        let surfaces = self.window_surfaces(&root);
        // One plain surface exactly over the client area at the screen's
        // scale, as most apps are, onto pixels of the same size: only its
        // damage is copied, into those pixels.
        let plain = Mapping {
            scale,
            ..Mapping::default()
        };
        if let [(id, (0, 0))] = surfaces.as_slice()
            && let Some(surface) = self.surfaces.get(id)
            && let Some(pixels) = &surface.pixels
            && surface.mapping == plain
            && (pixels.width(), pixels.height()) == (width, height)
            && let Some(buffer) = self.wm.client_buffer_mut(window)
            && (buffer.width(), buffer.height()) == (width, height)
        {
            let whole = [area];
            for &rect in if damage.is_empty() {
                &whole[..]
            } else {
                damage
            } {
                if let Some(rect) = rect.intersect(area) {
                    draw::copy_rect(pixels, buffer, rect.scale(scale));
                }
            }
            self.wm.damage_client_buffer(window, damage);
            self.wm_has_damage = true;
            return;
        }
        let Some(mut canvas) = Pixmap::new(width, height) else {
            return;
        };
        for (id, (x, y)) in surfaces.into_iter().rev() {
            let Some(surface) = self.surfaces.get(&id) else {
                continue;
            };
            let (Some(pixels), Some((width, height))) = (&surface.pixels, surface.size()) else {
                continue;
            };
            // Only what shows is drawn: a surface an app put far outside
            // its window would overflow the drawing's coordinates.
            if Rect::new_clamped(x, y, width, height)
                .intersect(area)
                .is_some()
            {
                surface.mapping.draw(&mut canvas, pixels, (x, y), scale);
            }
        }
        self.wm.commit_client_buffer(window, canvas, damage);
        self.wm_has_damage = true;
    }

    // ---- Windows -----------------------------------------------------------

    /// Tells apps their new size, states and focus after the shell moved,
    /// resized, focused or closed windows.
    fn sync_windows(&mut self) {
        self.sync_windows_inner(false);
    }

    /// [`Self::sync_windows`], and when `force_configure` is set, sends a
    /// configure to every mapped toplevel even if its size and states didn't
    /// change (used when the shell's theme changes so built-in apps refresh).
    fn sync_windows_inner(&mut self, force_configure: bool) {
        self.sync_keyboard_focus();
        self.sync_x11();
        let focused = self.wm.focused();
        let windows: Vec<(WindowId, ObjectId)> = self
            .windows
            .iter()
            .map(|(id, surface)| (*id, surface.clone()))
            .collect();
        for (window, surface_id) in windows {
            let Some(frame) = self.wm.window(window) else {
                continue;
            };
            let client = self.wm.client_rect(frame);
            let placement = frame.placement();
            let activated = focused == Some(window);
            let resizing = self.wm.is_resizing(window);
            let Some(Surface {
                role:
                    Role::Xdg(Xdg {
                        resource,
                        kind: XdgKind::Toplevel(toplevel),
                        ..
                    }),
                ..
            }) = self.surfaces.get_mut(&surface_id)
            else {
                continue;
            };
            let states =
                xdg::toplevel_states(placement, activated, resizing, toplevel.resource.version());
            let wanted = (client.width(), client.height(), states);
            if !force_configure && toplevel.configured.as_ref() == Some(&wanted) {
                continue;
            }
            self.serial = self.serial.wrapping_add(1);
            toplevel
                .resource
                .configure(wanted.0, wanted.1, wanted.2.clone());
            resource.configure(self.serial);
            let resized = toplevel
                .configured
                .as_ref()
                .is_some_and(|(width, height, _)| (*width, *height) != (wanted.0, wanted.1));
            toplevel.configured = Some(wanted);
            if resized {
                // The last frame shows at the new size until the app
                // commits one.
                self.present(window, &[]);
            }
        }
    }

    fn close_window(&mut self, window: WindowId) {
        if let Some(x11) = self.x11_window_of(window) {
            self.x11_close(x11);
            return;
        }
        let Some(surface) = self.windows.get(&window) else {
            return;
        };
        if let Some(Role::Xdg(Xdg {
            kind: XdgKind::Toplevel(toplevel),
            ..
        })) = self.surfaces.get(surface).map(|surface| &surface.role)
        {
            toplevel.resource.close();
        }
    }

    /// Drops a window or overlay when its toplevel goes away.
    fn unmap_window(&mut self, window: WindowId) {
        let grab_belongs = self
            .pointer
            .grab
            .as_ref()
            .is_some_and(|surface| self.window_of(&surface.id()) == Some(window));
        if grab_belongs {
            self.pointer.grab = None;
            self.pointer.buttons.clear();
        }
        let focus_belongs = self
            .pointer
            .focus
            .as_ref()
            .is_some_and(|surface| self.window_of(&surface.id()) == Some(window));
        if focus_belongs {
            self.pointer_leave();
        }
        self.windows.remove(&window);
        if self.wm.remove_window(window) || self.wm.remove_overlay(window) {
            self.wm_has_damage = true;
        }
    }

    /// Drops pointer grab and focus pointing at `surface` (e.g., an unmapped popup).
    fn release_pointer_surface(&mut self, surface_id: &ObjectId) {
        if self
            .pointer
            .grab
            .as_ref()
            .is_some_and(|grab| grab.id() == *surface_id)
        {
            self.pointer.grab = None;
            self.pointer.buttons.clear();
        }
        if self
            .pointer
            .focus
            .as_ref()
            .is_some_and(|focus| focus.id() == *surface_id)
        {
            self.pointer_leave();
        }
    }

    // ---- Input -------------------------------------------------------------

    /// The topmost surface of `window` under client-area point `x`, `y`,
    /// with the point in that surface.
    fn surface_at(&self, window: WindowId, x: i32, y: i32) -> Option<(WlSurface, f64, f64)> {
        let root = self.windows.get(&window)?;
        for (id, (sx, sy)) in self.window_surfaces(root) {
            let surface = self.surfaces.get(&id)?;
            let Some((width, height)) = surface.size() else {
                continue;
            };
            if Rect::new_clamped(sx, sy, width, height).contains(x, y) {
                return Some((surface.resource.clone(), offset(x, sx), offset(y, sy)));
            }
        }
        // Outside every surface (a window larger than its app's buffer):
        // the toplevel still gets the pointer.
        let surface = self.surfaces.get(root)?;
        let (sx, sy) = self.surface_origin(root, 0)?;
        Some((surface.resource.clone(), offset(x, sx), offset(y, sy)))
    }

    fn pointer_to_window(&mut self, window: WindowId, x: i32, y: i32, event: &InputEvent) {
        let target = match &self.pointer.grab {
            Some(grab) if grab.is_alive() => {
                let origin = self.surface_origin(&grab.id(), 0).unwrap_or((0, 0));
                Some((grab.clone(), offset(x, origin.0), offset(y, origin.1)))
            }
            _ => self.surface_at(window, x, y),
        };
        let Some((surface, sx, sy)) = target else {
            self.pointer_leave();
            return;
        };
        if let InputEvent::PointerDown { .. } = event {
            self.dismiss_popups_outside(Some(&surface));
        }
        if !surface.is_alive() {
            return;
        }
        self.pointer_enter(&surface, sx, sy);
        let time = self.time();
        let pointers = self.client_pointers(&surface);
        match event {
            InputEvent::PointerMove { .. } => {
                for pointer in &pointers {
                    pointer.motion(time, sx, sy);
                }
            }
            InputEvent::PointerDown { button, .. } | InputEvent::PointerUp { button, .. } => {
                let pressed = matches!(event, InputEvent::PointerDown { .. });
                let code = evdev_button(*button);
                if pressed {
                    if !self.pointer.buttons.contains(&code) {
                        self.pointer.buttons.push(code);
                    }
                    self.pointer.grab = Some(surface.clone());
                } else {
                    self.pointer.buttons.retain(|held| *held != code);
                    if self.pointer.buttons.is_empty() {
                        self.pointer.grab = None;
                    }
                }
                let serial = self.input_serial(&surface);
                let state = if pressed {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                for pointer in &pointers {
                    pointer.motion(time, sx, sy);
                    pointer.button(serial, time, code, state);
                }
            }
            InputEvent::Wheel {
                dx, dy, continuous, ..
            } => {
                if *dx == 0 && *dy == 0 {
                    return;
                }
                self.scroll(surface, &pointers, time, (*dx, *dy), *continuous);
            }
            InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. } => {}
        }
        for pointer in &pointers {
            if pointer.version() >= 5 {
                pointer.frame();
            }
        }
    }

    /// Scrolls `surface`'s app by `dx`, `dy`, as a touchpad when
    /// `continuous`, else as a wheel, by something either way.
    fn scroll(
        &mut self,
        surface: WlSurface,
        pointers: &[WlPointer],
        time: u32,
        (dx, dy): (i32, i32),
        continuous: bool,
    ) {
        // A touchpad's scroll ends, in its own frame, before a
        // wheel's or another surface's starts.
        if !continuous
            || self
                .pointer
                .scrolling
                .as_ref()
                .is_some_and(|(before, ..)| *before != surface)
        {
            let scrolling = self.pointer.scrolling.take();
            self.stop_scrolling(scrolling);
        }
        // A touchpad scrolls pixel for pixel, its fingers lifting
        // once it stops; a wheel by notches, 120 each.
        let source = if continuous {
            wl_pointer::AxisSource::Finger
        } else {
            wl_pointer::AxisSource::Wheel
        };
        let axes = [
            (wl_pointer::Axis::VerticalScroll, dy),
            (wl_pointer::Axis::HorizontalScroll, dx),
        ];
        for pointer in pointers {
            if pointer.version() >= 5 {
                pointer.axis_source(source);
            }
            for (axis, delta) in axes.into_iter().filter(|(_, delta)| *delta != 0) {
                if continuous {
                    pointer.axis(time, axis, f64::from(delta));
                    continue;
                }
                if pointer.version() >= 8 {
                    pointer.axis_value120(axis, delta);
                }
                pointer.axis(time, axis, f64::from(delta) * NOTCH_PIXELS / 120.0);
            }
        }
        if continuous {
            let (across, down) = self
                .pointer
                .scrolling
                .take()
                .map_or((false, false), |(_, _, moved)| moved);
            let moved = (across || dx != 0, down || dy != 0);
            self.pointer.scrolling = Some((surface, Instant::now() + SCROLL_STOP, moved));
        }
    }

    /// When a touchpad's scroll ends, if one is going.
    pub(super) fn scroll_deadline(&self) -> Option<Instant> {
        self.pointer.scrolling.as_ref().map(|(_, at, _)| *at)
    }

    /// Ends a touchpad's scroll once it has been still for [`SCROLL_STOP`].
    pub(super) fn pump_scroll(&mut self, now: Instant) {
        if self.scroll_deadline().is_some_and(|at| at <= now) {
            let scrolling = self.pointer.scrolling.take();
            self.stop_scrolling(scrolling);
        }
    }

    /// Tells the app a touchpad scrolled that its fingers lifted, on each
    /// axis it scrolled.
    fn stop_scrolling(&self, scrolling: Option<(WlSurface, Instant, (bool, bool))>) {
        let Some((surface, _, (across, down))) =
            scrolling.filter(|(surface, ..)| surface.is_alive())
        else {
            return;
        };
        let time = self.time();
        let axes = [
            (wl_pointer::Axis::HorizontalScroll, across),
            (wl_pointer::Axis::VerticalScroll, down),
        ];
        for pointer in self.client_pointers(&surface) {
            if pointer.version() < 5 {
                continue;
            }
            pointer.axis_source(wl_pointer::AxisSource::Finger);
            for (axis, _) in axes.iter().filter(|(_, moved)| *moved) {
                pointer.axis_stop(time, *axis);
            }
            pointer.frame();
        }
    }

    fn client_pointers(&self, surface: &WlSurface) -> Vec<WlPointer> {
        self.pointers
            .iter()
            .filter(|pointer| pointer.id().same_client_as(&surface.id()))
            .cloned()
            .collect()
    }

    fn client_keyboards(&self, surface: &WlSurface) -> Vec<WlKeyboard> {
        self.keyboards
            .iter()
            .filter(|keyboard| keyboard.id().same_client_as(&surface.id()))
            .cloned()
            .collect()
    }

    fn pointer_enter(&mut self, surface: &WlSurface, x: f64, y: f64) {
        if self.pointer.focus.as_ref() == Some(surface) {
            return;
        }
        self.pointer_leave();
        let serial = self.next_serial();
        self.pointer.enter_serial = serial;
        for pointer in self.client_pointers(surface) {
            pointer.enter(serial, surface, x, y);
            if pointer.version() >= 5 {
                pointer.frame();
            }
        }
        self.pointer.focus = Some(surface.clone());
    }

    /// Whether `client` may set the cursor with `serial`: only the app
    /// under the pointer, naming its latest enter, sets its look.
    fn may_set_cursor(&self, client: &Client, serial: u32) -> bool {
        serial == self.pointer.enter_serial
            && self
                .pointer
                .focus
                .as_ref()
                .and_then(Resource::client)
                .is_some_and(|focus| focus == *client)
    }

    fn pointer_leave(&mut self) {
        if self.pointer.grab.is_some() {
            return;
        }
        if self.pointer.cursor.take().is_some() {
            self.cursor_dirty = true;
        }
        if self.pointer.scrolling.as_ref().map(|(surface, ..)| surface)
            == self.pointer.focus.as_ref()
        {
            let scrolling = self.pointer.scrolling.take();
            self.stop_scrolling(scrolling);
        }
        let Some(surface) = self.pointer.focus.take() else {
            return;
        };
        if !surface.is_alive() {
            return;
        }
        let serial = self.next_serial();
        for pointer in self.client_pointers(&surface) {
            pointer.leave(serial, &surface);
            if pointer.version() >= 5 {
                pointer.frame();
            }
        }
    }

    fn key_to_window(&mut self, window: WindowId, event: &InputEvent) {
        let (InputEvent::KeyDown { code, .. } | InputEvent::KeyUp { code, .. }) = event else {
            return;
        };
        let Some(key) = keys::evdev_code(code) else {
            return;
        };
        let Some(surface) = self
            .windows
            .get(&window)
            .and_then(|id| self.surfaces.get(id))
            .map(|surface| surface.resource.clone())
        else {
            return;
        };
        self.keyboard_enter(Some(&surface));
        let pressed = matches!(event, InputEvent::KeyDown { .. });
        if pressed {
            if !self.keyboard.pressed.contains(&key) {
                self.keyboard.pressed.push(key);
            }
        } else {
            self.keyboard.pressed.retain(|held| *held != key);
        }
        let serial = self.input_serial(&surface);
        let time = self.time();
        let state = if pressed {
            wl_keyboard::KeyState::Pressed
        } else {
            wl_keyboard::KeyState::Released
        };
        let keyboards = self.client_keyboards(&surface);
        for keyboard in &keyboards {
            keyboard.key(serial, time, key, state);
        }
        let mods_changed = if let Some(bit) = keys::modifier_bit(code) {
            let held = &mut self.keyboard.modifiers;
            held.retain(|(other, _)| *other != key);
            if pressed {
                held.push((key, bit));
            }
            self.keyboard.depressed = held.iter().fold(0, |bits, (_, bit)| bits | bit);
            true
        } else if code == "CapsLock" && pressed {
            self.keyboard.locked ^= keys::CAPS_LOCK;
            true
        } else {
            false
        };
        if mods_changed {
            let serial = self.input_serial(&surface);
            for keyboard in &keyboards {
                keyboard.modifiers(serial, self.keyboard.depressed, 0, self.keyboard.locked, 0);
            }
        }
    }

    /// Moves keyboard focus to the shell's focused window.
    fn sync_keyboard_focus(&mut self) {
        let surface = self
            .wm
            .focused()
            .and_then(|window| self.windows.get(&window))
            .and_then(|id| self.surfaces.get(id))
            .map(|surface| surface.resource.clone());
        self.keyboard_enter(surface.as_ref());
    }

    fn keyboard_enter(&mut self, surface: Option<&WlSurface>) {
        if self.keyboard.focus.as_ref() == surface {
            return;
        }
        if let Some(old) = self.keyboard.focus.take()
            && old.is_alive()
        {
            let serial = self.next_serial();
            for keyboard in self.client_keyboards(&old) {
                keyboard.leave(serial, &old);
            }
        }
        let Some(surface) = surface else {
            return;
        };
        let serial = self.input_serial(surface);
        for keyboard in self.client_keyboards(surface) {
            keyboard.enter(serial, surface, Vec::new());
            keyboard.modifiers(serial, self.keyboard.depressed, 0, self.keyboard.locked, 0);
        }
        self.keyboard.focus = Some(surface.clone());
        self.offer_selection();
    }

    /// Releases held keys and buttons in the apps that got their presses.
    fn release_input(&mut self) {
        let scrolling = self.pointer.scrolling.take();
        self.stop_scrolling(scrolling);
        let time = self.time();
        if let Some(surface) = self.keyboard.focus.clone().filter(Resource::is_alive) {
            let keyboards = self.client_keyboards(&surface);
            for key in std::mem::take(&mut self.keyboard.pressed) {
                let serial = self.next_serial();
                for keyboard in &keyboards {
                    keyboard.key(serial, time, key, wl_keyboard::KeyState::Released);
                }
            }
            if self.keyboard.depressed != 0 {
                self.keyboard.depressed = 0;
                let serial = self.next_serial();
                for keyboard in &keyboards {
                    keyboard.modifiers(serial, 0, 0, self.keyboard.locked, 0);
                }
            }
        }
        self.keyboard.pressed.clear();
        self.keyboard.modifiers.clear();
        self.keyboard.depressed = 0;
        if let Some(surface) = self.pointer.grab.take().filter(Resource::is_alive) {
            let pointers = self.client_pointers(&surface);
            for button in std::mem::take(&mut self.pointer.buttons) {
                let serial = self.next_serial();
                for pointer in &pointers {
                    pointer.button(serial, time, button, wl_pointer::ButtonState::Released);
                    if pointer.version() >= 5 {
                        pointer.frame();
                    }
                }
            }
        }
        self.pointer.buttons.clear();
    }

    /// The cursor viewers should see: the app's own over its surface, the
    /// shell's elsewhere.
    fn cursor_frame(&self) -> StreamFrame {
        let css = |name: &str| StreamFrame::Cursor {
            hot_x: 0,
            hot_y: 0,
            image: CursorImage::Css(name.to_owned()),
        };
        let (surface, hot_x, hot_y) = match &self.pointer.cursor {
            None => return css(self.wm.cursor()),
            Some(AppCursor::Shape(name)) => return css(name),
            Some(AppCursor::Surface(surface, hot_x, hot_y)) => (surface, hot_x, hot_y),
        };
        let Some((surface, pixels)) = surface
            .as_ref()
            .and_then(|id| self.surfaces.get(id))
            .and_then(|surface| Some((surface, surface.pixels.as_ref()?)))
        else {
            return css("none");
        };
        let side = |value: i32| {
            u16::try_from(value)
                .ok()
                .filter(|&side| u32::from(side) <= MAX_CURSOR_SIDE)
        };
        let Some((width, height)) = surface.size() else {
            return css("default");
        };
        let (Some(width), Some(height)) = (side(width), side(height)) else {
            return css("default");
        };
        // The image viewers see is the surface: the buffer turned and
        // scaled.
        let Some(mut image) = Pixmap::new(u32::from(width), u32::from(height)) else {
            return css("default");
        };
        surface.mapping.draw(&mut image, pixels, (0, 0), 1);
        let pixels = &image;
        let mut rgba = Vec::with_capacity(pixels.data().len());
        for pixel in pixels.pixels() {
            let color = pixel.demultiply();
            rgba.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
        }
        StreamFrame::Cursor {
            hot_x: u16::try_from(*hot_x).unwrap_or(0),
            hot_y: u16::try_from(*hot_y).unwrap_or(0),
            image: CursorImage::Rgba {
                width,
                height,
                pixels: rgba,
            },
        }
    }

    /// Tells every output the screen's mode and scale, and every surface
    /// the scale to draw at.
    fn send_output_modes(&self) {
        let scale = self.scale();
        for output in &self.outputs {
            protocol::send_output_mode(output, self.viewport, scale);
        }
        for surface in self.surfaces.values() {
            protocol::send_preferred_scale(&surface.resource, scale);
        }
    }
}

/// The taskbar clock's text for `now`, `HH:MM` in UTC, the Seat's time
/// zone, and how long until it turns.
fn wall_clock(now: SystemTime) -> (String, Duration) {
    const MINUTE: u64 = 60;
    const DAY: u64 = 24 * 60 * MINUTE;
    let since = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since.as_secs() % DAY;
    let text = format!("{:02}:{:02}", seconds / 3600, seconds / MINUTE % 60);
    let into_minute = Duration::new(seconds % MINUTE, since.subsec_nanos());
    (
        text,
        Duration::from_secs(MINUTE).saturating_sub(into_minute),
    )
}

/// A point relative to an origin, without overflowing however far apart
/// an app put them.
fn offset(at: i32, origin: i32) -> f64 {
    f64::from(at) - f64::from(origin)
}

fn evdev_button(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::Right => BTN_RIGHT,
    }
}

/// Writes `data` to `file`, which the caller made non-blocking, as far as
/// it goes now; `true` when all of it is written or the reader is gone.
fn write_some(file: &mut File, data: &[u8], written: &mut usize) -> bool {
    loop {
        let Some(rest) = data.get(*written..).filter(|rest| !rest.is_empty()) else {
            return true;
        };
        match file.write(rest) {
            Ok(0) => return true,
            Ok(count) => *written += count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_is_drawn_at_2x_when_asked_and_small_enough() {
        let scale = |width, height, dpr| effective_scale(Viewport { width, height, dpr });
        assert_eq!(scale(1440, 900, 1.0), 1);
        assert_eq!(scale(1440, 900, 1.25), 1);
        assert_eq!(scale(1440, 900, 1.5), 2);
        assert_eq!(scale(1440, 900, 2.0), 2);
        assert_eq!(scale(1280, 800, 2.0), 2);
        assert_eq!(scale(1440, 900, 3.0), 2, "never more than 2x");
        // 2x of a screen past 5.25 million pixels, or past 3840 by 2160,
        // is more than the video takes.
        assert_eq!(scale(1680, 1050, 2.0), 1);
        assert_eq!(scale(1920, 1080, 2.0), 1);
        assert_eq!(scale(2000, 600, 2.0), 1);
    }

    #[test]
    fn the_clock_shows_utc_hours_and_minutes_until_the_next_minute() {
        let at = |seconds: u64, nanos: u32| SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
        let afternoon = 20_000 * 86_400 + 14 * 3600 + 5 * 60;
        assert_eq!(
            wall_clock(at(afternoon + 30, 250_000_000)),
            ("14:05".to_owned(), Duration::from_millis(29_750))
        );
        assert_eq!(
            wall_clock(at(afternoon, 0)),
            ("14:05".to_owned(), Duration::from_secs(60))
        );
        assert_eq!(
            wall_clock(at(afternoon + 9 * 3600 + 54 * 60 + 59, 0)),
            ("23:59".to_owned(), Duration::from_secs(1))
        );
        assert_eq!(wall_clock(at(0, 0)).0, "00:00");
    }
}
