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
mod toplevel_icon;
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
    ActionData, ColorScheme, CursorImage, GuestMessage, InputEvent, MouseButton, SeatEvent,
    SeatMode, StreamFrame, Theme, ThemeConfig, Viewport, WindowInfo,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use thiserror::Error;
use tiny_skia::{IntRect, Pixmap};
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

use self::data::{AppDrag, Clip, ClipKind, DesktopFiles, DropOffer};
use self::mapping::Mapping;
#[cfg(test)]
pub(crate) use self::x11::MAX_X11_WINDOWS;
pub(crate) use self::x11::{X11Properties, X11Request, X11WindowType};
use crate::a11y::A11yWindow;
use crate::app_trash::TrashedApp;
use crate::apps::{AppEntry, AppSources};
use crate::audio::AudioControl;
use crate::calendar;
use crate::damage::Rect;
use crate::encoder::{EncodeError, EncoderPipeline, VideoFrame, encode_webp};
use crate::file_uri;
use crate::files::FilesRoot;
use crate::files_app::Properties;
use crate::mime;
use crate::monitor_app::system::{self, CpuTimes};
use crate::shell::desktop::Pasted;
use crate::shell::theme::ShellStyle;
use crate::shell::wm::{Cell, DesktopDrop, SystemLoad, ToastKind};
use crate::shell::{DesktopDir, DesktopItem, ShellAction, ShellRenderer, WindowId, WindowManager};
use crate::time_zone::TimeZone;
use crate::ui::draw;
use crate::watch::DirWatch;
use crate::xwayland::{Server, XWayland};

/// Frames and frame callbacks run at most this often: 60 a second.
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// The terminal `Open in Terminal` starts, and the shell it runs: the
/// apps' user's login shell is `nologin`.
const TERMINAL: &str = "foot";
const TERMINAL_SHELL: &str = "/bin/bash";
/// A wheel notch's `wl_pointer.axis` distance: 10 units, one scroll step
/// by the convention Wayland's toolkits share.
const NOTCH_PIXELS: f64 = 10.0;
/// What a continuous scroll's pixels are divided by for `wl_pointer.axis`.
/// Wayland's toolkits, GTK and Qt as much as the browsers, read 10 axis
/// units as one scroll step, which moves a page about 120 pixels: a unit
/// is 12 of them. Pixels sent as they are would scroll 12 times too far;
/// divided, a page moves pixel for pixel. The built-in apps read the axis
/// at the same scale.
const CONTINUOUS_AXIS_DIVISOR: f64 = 12.0;
/// How deep popups and subsurfaces may nest before the rest are ignored.
const MAX_TREE_DEPTH: usize = 16;
/// The largest client cursor image sent to viewers.
const MAX_CURSOR_SIDE: u32 = 128;
/// The largest screen side, which bounds the frames the shell draws.
pub const MAX_SCREEN_SIDE: u16 = 4096;
/// The largest device pixel ratio a viewer may report.
pub const MAX_DPR: f32 = 4.0;
/// The longest and shortest sides of a screen drawn at 2x, either way
/// round, as the video takes it.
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
/// The most portable-app executable icon lookups cached on `State`.
const MAX_PORTABLE_ICONS: usize = 64;
/// Linux evdev button codes.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// The video codec of the Seat's stream: H.264 Constrained Baseline,
/// level 5.2, which covers every screen the encoder takes.
pub const VIDEO_CODEC: &str = "avc1.42E034";
/// What a toast says when a screenshot couldn't be taken or saved.
const SCREENSHOT_FAILED: &str = "Couldn't save the screenshot";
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
/// [`MAX_HIDPI_SIDES`], else 1. Layout, input and windows stay in the
/// viewport's pixels; frames, video and tiles are in buffer pixels.
#[must_use]
pub(crate) fn effective_scale(viewport: Viewport) -> i32 {
    let (width, height) = (
        u64::from(viewport.width) * 2,
        u64::from(viewport.height) * 2,
    );
    let fits = width.max(height) <= MAX_HIDPI_SIDES.0 && width.min(height) <= MAX_HIDPI_SIDES.1;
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

/// Whether `path` in the apps' home is a program to run as it is: a regular
/// file, itself and not a link, with an execute bit, that is an ELF
/// program ([`crate::elf`]), as an app's own binary or an `.AppImage`, and
/// not a shared library. Only paths inside
/// the apps' home are inspected, walked one plain segment at a time via
/// `desktop.home_folder` and never through a link, so an app can't point the
/// root guest at a file or device outside its home. A script is never run on
/// a double click, but opens in its app; a FIFO or device is never opened,
/// and the file is opened without blocking and re-checked once open.
fn is_elf_program(desktop: &DesktopDir, path: &Path) -> bool {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, RawMode, fstat, openat, statat};
    use std::path::Component;
    const EXECUTE: RawMode = 0o111;
    let Some(Component::Normal(name)) = path.components().next_back() else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(dir) = desktop.home_folder(parent) else {
        return false;
    };
    let is_exec_regular = |st_mode: RawMode| {
        FileType::from_raw_mode(st_mode) == FileType::RegularFile && st_mode & EXECUTE != 0
    };
    if !statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|stat| is_exec_regular(stat.st_mode))
    {
        return false;
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let Ok(fd) = openat(&dir, name, flags, Mode::empty()) else {
        return false;
    };
    fstat(&fd).is_ok_and(|stat| is_exec_regular(stat.st_mode))
        && crate::elf::kind_of(&File::from(fd)) == Some(crate::elf::ElfKind::Program)
}

/// What starts `app`: the Seat's browser, with its flags, when it is
/// the browser, or else its program and arguments.
fn app_request(app: &AppEntry) -> LaunchRequest<'_> {
    if app.is_browser {
        LaunchRequest::Browser(None)
    } else {
        LaunchRequest::Program {
            program: &app.program,
            args: &app.args,
        }
    }
}

/// Starts an app: `Launch` actions' browser, or the Start menu's choice.
pub type Launcher = Box<dyn FnMut(LaunchRequest<'_>) -> io::Result<()>>;

/// Takes a change to the desktop's files to run off the compositor's
/// thread, or hands it back when too many already wait.
pub type DesktopJobs = Box<dyn FnMut(DesktopJob) -> Option<DesktopJob>>;

/// A change to the desktop's files, such as a paste, a drop or a delete:
/// run off the compositor's thread ([`DesktopJob::run`]), so a large or
/// slow one never stalls the desktop, then shown
/// ([`Compositor::finish_desktop_job`]).
#[derive(Debug)]
pub struct DesktopJob {
    desktop: DesktopDir,
    work: DesktopWork,
}

/// What a [`DesktopJob`] does.
#[derive(Debug)]
enum DesktopWork {
    /// Moves the host's drop, `paths` staged in `files`, onto the desktop
    /// or into its folder `folder`.
    Receive {
        files: FilesRoot,
        paths: Vec<String>,
        folder: Option<String>,
    },
    /// Pastes the clipboard's files, moved when `cut`, else copied.
    Paste { cut: bool, paths: Vec<PathBuf> },
    /// Moves or copies the files an app dragged onto the desktop.
    Drop(DesktopFiles),
    /// Saves a screenshot, `image`, as a PNG named `name` and numbered
    /// when taken.
    Screenshot { name: String, image: Pixmap },
    /// Deletes the desktop's items `names` for good.
    Delete(Vec<String>),
    /// Moves the desktop's items `names` to the Trash.
    Trash(Vec<String>),
    /// Moves the desktop's items `names` into its folder `folder`.
    MoveInto { names: Vec<String>, folder: String },
    /// Empties the Trash.
    EmptyTrash,
    /// Renames `from` to `to` on the desktop.
    Rename {
        from: String,
        to: String,
        keep_selected: bool,
    },
    /// Creates a new item on the desktop and begins editing its name.
    Create {
        failed: &'static str,
        create: fn(&DesktopDir) -> io::Result<String>,
    },
    /// Places a shortcut to `app` on the desktop.
    AddShortcut { app: AppEntry, at: Option<Cell> },
}

/// What a [`DesktopJob`] did, for the compositor to show.
#[derive(Debug)]
pub struct DesktopDone(Done);

/// What each kind of [`DesktopWork`] did.
#[derive(Debug)]
enum Done {
    /// How many of the host's files were copied, or why not all.
    Received(io::Result<usize>),
    /// The clipboard's files pasted, `cut` or copied.
    Pasted {
        cut: bool,
        paths: Vec<PathBuf>,
        pasted: Pasted,
    },
    /// The files an app dropped.
    Dropped { files: DesktopFiles, pasted: Pasted },
    /// The screenshot's PNG, saved, or why it wasn't.
    Screenshot(io::Result<Vec<u8>>),
    /// Whether a delete, move to the Trash or move into a folder changed
    /// all it was asked to, or why none; `failed` says what wasn't.
    Changed {
        failed: String,
        changed: io::Result<bool>,
    },
    /// The apps among what the emptied Trash held, or why it wasn't.
    EmptiedTrash(io::Result<Vec<TrashedApp>>),
    /// A rename on the desktop finished.
    Renamed {
        from: String,
        to: String,
        keep_selected: bool,
        result: io::Result<()>,
    },
    /// A newly created item on the desktop, ready for inline rename.
    Created {
        failed: &'static str,
        result: io::Result<String>,
    },
    /// A newly added app shortcut on the desktop.
    AddedShortcut {
        app_name: String,
        at: Option<Cell>,
        result: io::Result<String>,
    },
}

impl DesktopJob {
    /// Copies or moves the files, as long as that takes.
    #[must_use]
    pub fn run(self) -> DesktopDone {
        let Self { desktop, work } = self;
        DesktopDone(match work {
            DesktopWork::Receive {
                files,
                paths,
                folder,
            } => Done::Received(desktop.receive_dropped_files(&files, &paths, folder.as_deref())),
            DesktopWork::Paste { cut, paths } => {
                let pasted = desktop.paste(&paths, cut, None);
                Done::Pasted { cut, paths, pasted }
            }
            DesktopWork::Drop(files) => {
                let pasted = match &files.target {
                    DesktopDrop::Trash => Pasted {
                        made: Vec::new(),
                        failed: desktop.trash_paths(&files.paths),
                    },
                    DesktopDrop::Folder(name) => {
                        desktop.paste(&files.paths, files.moved, Some(name))
                    }
                    DesktopDrop::Desktop => desktop.paste(&files.paths, files.moved, None),
                };
                Done::Dropped { files, pasted }
            }
            DesktopWork::Screenshot { name, image } => Done::Screenshot(
                image
                    .encode_png()
                    .map_err(io::Error::other)
                    .and_then(|png| desktop.save_png(&name, &png).map(|_| png)),
            ),
            DesktopWork::Delete(names) => Done::Changed {
                failed: format!("Couldn't delete {}", items(&names)),
                changed: each(&names, |name| desktop.delete(name)).map(|()| true),
            },
            DesktopWork::Trash(names) => Done::Changed {
                failed: format!("Couldn't move {} to the Trash", items(&names)),
                changed: each(&names, |name| desktop.trash(name)).map(|()| true),
            },
            // Each icon that couldn't move is logged as it is tried.
            DesktopWork::MoveInto { names, folder } => Done::Changed {
                failed: format!("Couldn't move {} into {}", items(&names), quoted(&folder)),
                changed: desktop
                    .move_into_folder(&names, &folder)
                    .map(|moved| moved == names.len()),
            },
            DesktopWork::EmptyTrash => Done::EmptiedTrash(desktop.empty_trash()),
            DesktopWork::Rename {
                from,
                to,
                keep_selected,
            } => {
                let result = desktop.rename(&from, &to);
                Done::Renamed {
                    from,
                    to,
                    keep_selected,
                    result,
                }
            }
            DesktopWork::Create { failed, create } => Done::Created {
                failed,
                result: create(&desktop),
            },
            DesktopWork::AddShortcut { app, at } => {
                let result = desktop.add_app_shortcut(&app);
                Done::AddedShortcut {
                    app_name: app.name,
                    at,
                    result,
                }
            }
        })
    }
}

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
    /// The zone the Seat's clock shows: the system's until the host says.
    time_zone: TimeZone,
    /// The desktop's icons' folder, when the desktop shows one, and it
    /// and the Trash watched for changes made elsewhere: in a terminal,
    /// in Files or by an agent.
    desktop: Option<DesktopDir>,
    desktop_watch: DirWatch,
    /// The places the apps are read from ([`State::app_sources`]) watched
    /// for apps installed or removed, as in the app container.
    apps_watch: DirWatch,
    /// Quick Look's off-thread selection notifier while open.
    quick_look: Option<crate::preview_app::Notifier>,
    /// What a person chose of the desktop's look on the desktop itself,
    /// such as the taskbar's edge, for the session to keep as it keeps
    /// what they choose in Settings.
    theme_choice: Option<Theme>,
    /// The processor's time when the Control Center last read it, for the
    /// next reading to measure the share busy since: zero until the first,
    /// which measures it since boot.
    cpu_times: CpuTimes,
    /// What runs pastes and drops onto the desktop off the compositor's
    /// thread; without, they run in place.
    desktop_jobs: Option<DesktopJobs>,
    /// The cut being pasted on the desktop, until it is: pasting it again
    /// meanwhile would find its files gone.
    pasting_cut: Option<Vec<PathBuf>>,
    /// The Seat's sound as the shell sets it, which the speaker reads.
    audio: Arc<AudioControl>,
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
            time_zone: TimeZone::read_local(),
            desktop: None,
            desktop_watch: DirWatch::new(),
            apps_watch: DirWatch::new(),
            quick_look: None,
            theme_choice: None,
            cpu_times: CpuTimes::default(),
            desktop_jobs: None,
            pasting_cut: None,
            audio: Arc::default(),
        };
        compositor.tick_clock();
        Ok(compositor)
    }

    /// Shows the time on the taskbar clock and the date in its tooltip,
    /// and when it next turns.
    fn tick_clock(&mut self) {
        let (text, date, today, next) = wall_clock(SystemTime::now(), &self.time_zone);
        self.state.wm.set_clock(text, date, today);
        self.clock_due = Instant::now() + next;
    }

    /// Shows the Seat's time in `zone`: on the taskbar clock at once, and
    /// in screenshots' names and the desktop's Properties from now on.
    pub fn set_time_zone(&mut self, zone: TimeZone) {
        self.time_zone = zone;
        self.tick_clock();
        self.state.wm_has_damage = true;
    }

    /// Sets the apps the Start menu offers, in its order.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        self.state.wm.set_apps(apps);
        self.state.wm_has_damage = true;
    }

    /// Reads the apps and what opens which file from `sources`, and reads
    /// them again whenever they change.
    pub fn set_app_sources(&mut self, sources: AppSources) {
        self.state.app_sources = Some(sources);
        self.reload_apps();
    }

    /// Reads the apps and their associations from their sources again,
    /// and watches the places they were read from.
    fn reload_apps(&mut self) {
        let Some(sources) = &self.state.app_sources else {
            return;
        };
        self.state.portable_icons.clear();
        // Watched first, so a change while they are read is seen.
        self.apps_watch.set_paths(sources.watched());
        let (apps, mime_apps) = sources.load();
        self.state.wm.set_mime_apps(mime_apps);
        self.set_apps(apps);
        self.state.refresh_window_fallback_icons();
    }

    /// The apps that open the file at `path`, its default first, as the
    /// XDG MIME specifications order them ([`crate::mime::handlers_for`]).
    #[must_use]
    pub fn file_handlers(&self, path: &Path) -> Vec<&AppEntry> {
        self.state.wm.file_handlers(path)
    }

    /// Opens the file at `path` with the app `app_id` names among those
    /// that open it ([`Compositor::file_handlers`]), or else with its
    /// default app; with none named, a folder opens in Files, a shortcut
    /// starts its app and a program ([`is_elf_program`]) runs. The browser
    /// opens a file at its `file:` URI with the Seat's flags, as it does
    /// when no other app can.
    ///
    /// # Errors
    ///
    /// When `app_id` names no app that opens the file or one whose command
    /// can't take it, or when the app can't be started.
    pub fn open_file(&mut self, path: &Path, app_id: Option<&str>) -> io::Result<()> {
        if app_id.is_none() {
            // A folder, itself and not a link to one, opens in Files as on
            // the desktop.
            if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
                return self.open_files(&["--dir".into(), path.into()]);
            }
            // A shortcut starts its app, as on the desktop.
            if let Some(app) = self
                .desktop
                .as_ref()
                .and_then(|desktop| desktop.shortcut_at(path))
            {
                return (self.launcher)(app_request(&app));
            }
            // A program in the apps' home, as an app's own binary or an
            // `.AppImage`, runs directly.
            if self
                .desktop
                .as_ref()
                .is_some_and(|desktop| is_elf_program(desktop, path))
            {
                return (self.launcher)(LaunchRequest::Program {
                    program: path.as_os_str(),
                    args: &[],
                });
            }
        }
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

    /// Opens a terminal in the folder at `path`, the apps' home or a real
    /// folder in it reached through no link ([`DesktopDir::home_folder`]):
    /// [`TERMINAL`] running [`TERMINAL_SHELL`], handed the path as an
    /// argument of its own, never through a shell.
    ///
    /// # Errors
    ///
    /// When the path isn't such a folder, or the terminal can't be
    /// started.
    pub fn open_terminal(&mut self, path: &Path) -> io::Result<()> {
        let desktop = self.desktop.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the home folder isn't known yet")
        })?;
        desktop.home_folder(path)?;
        let args = [
            OsString::from("--working-directory"),
            path.into(),
            TERMINAL_SHELL.into(),
        ];
        (self.launcher)(LaunchRequest::Program {
            program: OsStr::new(TERMINAL),
            args: &args,
        })
    }

    /// Shows the file or folder at `path` in the apps' home in Quick
    /// Look, run as the apps' user, reached through no link on the way.
    ///
    /// # Errors
    ///
    /// When the path isn't in the apps' home, or Quick Look can't be
    /// started.
    pub fn preview(&mut self, path: &Path) -> io::Result<()> {
        let desktop = self.desktop.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the home folder isn't known yet")
        })?;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
        };
        let folder = desktop.home_folder(parent)?;
        rustix::fs::statat(&folder, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        let leaf = parent.join(name);
        self.open_guest_app("preview", &[leaf.into()])
    }

    /// Shows the file or folder at `path` on the desktop in the Quick Look
    /// already open, in place, as Files' selection does, without blocking
    /// the compositor thread.
    fn follow_in_quick_look(&self, path: &Path) {
        if let Some(notifier) = &self.quick_look {
            notifier.notify(path.to_path_buf());
        }
    }

    /// Takes what woke the desktop's watches, `ready` in the order
    /// [`Compositor::turn`] polls them: the desktop's folder, the apps'
    /// folders, and its pictures' thumbnails, made since, drawn.
    fn take_watches(&mut self, ready: [bool; 3]) {
        if ready[0] {
            self.desktop_watch.drain();
        }
        if ready[1] {
            self.apps_watch.drain();
        }
        if ready[2] && self.renderer.take_thumbnails() {
            self.state.wm.damage_desktop();
            self.state.wm_has_damage = true;
        }
    }

    /// Tells the Quick Look listening at `socket`, run as `user` if not
    /// the guest's own, of the desktop's selection while it is open.
    pub fn set_quick_look(&mut self, socket: PathBuf, user: Option<u32>) {
        self.quick_look = Some(crate::preview_app::Notifier::new(socket, user));
    }

    /// Finishes removing the apps the emptied Trash held: uninstalls the
    /// package apps and sweeps personal app data inside the app container.
    fn uninstall_trashed_apps(&mut self, apps: Vec<TrashedApp>) {
        for app in apps {
            let entry = app.package.then(|| {
                self.state
                    .app_sources
                    .as_ref()
                    .and_then(|sources| sources.package_entry(&app.id))
            });
            let mut args: Vec<OsString> = vec![app.id.into()];
            if let Some(Some(path)) = entry {
                args.push(path.into_os_string());
            }
            if let Err(error) = self.open_guest_app("uninstall", &args) {
                tracing::warn!(%error, "couldn't finish removing a trashed app");
            }
        }
    }

    /// Shows the file at `path` on the desktop in Quick Look; what fails
    /// says so in a toast.
    fn preview_from_desktop(&mut self, path: &Path) {
        if let Err(error) = self.preview(path) {
            self.report_failure(&error, format!("Couldn't preview {}", quoted_file(path)));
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
            .state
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
        self.renderer
            .confine_thumbnails(desktop.home().to_path_buf(), desktop.owner_uid());
        self.state.wm.set_desktop_layout(desktop.load_layout());
        self.desktop_watch.set_paths(desktop.watched());
        self.desktop = Some(desktop);
        self.refresh_desktop();
    }

    /// Saves where the person arranged the desktop's icons, once they did.
    fn save_desktop_layout(&mut self) {
        let (Some(layout), Some(desktop)) = (self.state.wm.take_desktop_layout(), &self.desktop)
        else {
            return;
        };
        if let Err(error) = desktop.save_layout(&layout) {
            tracing::warn!(%error, "couldn't save where the desktop's icons are");
        }
    }

    /// Lists the desktop's folder again and shows what is in it, after the
    /// Trash.
    pub fn refresh_desktop(&mut self) {
        let Some(desktop) = &self.desktop else {
            return;
        };
        let mut items = desktop.scan();
        items.insert(0, DesktopItem::trash(desktop.trash_full()));
        self.state
            .wm
            .set_desktop(desktop.path().to_path_buf(), items);
        self.state.wm_has_damage = true;
    }

    /// Shows `text` in a toast at the foot of the screen, in place of any
    /// toast showing: it fades out by itself.
    pub fn show_toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.state.wm.show_toast(kind, text, Instant::now());
    }

    /// The toast showing, if any: what the person last did that failed,
    /// or that finished with nothing else to show for it.
    #[must_use]
    pub fn toast(&self) -> Option<&str> {
        self.state.wm.toast()
    }

    /// The Properties card showing of a desktop icon, if any.
    #[must_use]
    pub fn desktop_properties(&self) -> Option<&Properties> {
        self.state
            .wm
            .desktop_properties()
            .map(|(properties, _)| properties)
    }

    /// The Seat's sound, which the taskbar's volume sets: for the speaker
    /// to read.
    #[must_use]
    pub fn audio_control(&self) -> Arc<AudioControl> {
        Arc::clone(&self.audio)
    }

    /// What a person last chose of the desktop's look on the desktop
    /// itself, such as the taskbar's edge from its menu, once: only what
    /// they chose, as Settings sends it, for the session to add to their
    /// choices, show and save.
    pub fn take_theme_choice(&mut self) -> Option<Theme> {
        self.theme_choice.take()
    }

    /// Reads the memory and the processor in use once, for the Control
    /// Center that just opened: the processor's busy share since it last
    /// read it. Nothing polls; without `/proc` it shows none.
    fn sample_system_load(&mut self) {
        let read = |path| std::fs::read_to_string(path).ok();
        let memory = read("/proc/meminfo")
            .as_deref()
            .and_then(system::parse_meminfo);
        let cpu = read("/proc/stat").as_deref().and_then(system::parse_cpu);
        let load = memory.zip(cpu).map(|(memory, cpu)| {
            let busy = cpu.busy.saturating_sub(self.cpu_times.busy);
            let total = cpu.total.saturating_sub(self.cpu_times.total);
            self.cpu_times = cpu;
            SystemLoad {
                memory: percent(memory.used, memory.total),
                cpu: percent(busy, total),
            }
        });
        self.state.wm.set_system_load(load);
        self.state.wm_has_damage = true;
    }

    /// Logs why what the person asked for failed, and tells them `text`
    /// in a toast.
    fn report_failure(&mut self, error: &io::Error, text: String) {
        tracing::warn!(%error, "{text}");
        self.show_toast(ToastKind::Failed, text);
    }

    /// Hands pastes and drops onto the desktop to `jobs`, which runs each
    /// off the compositor's thread and hands back what it did
    /// ([`Compositor::finish_desktop_job`]).
    pub fn set_desktop_jobs(&mut self, jobs: DesktopJobs) {
        self.desktop_jobs = Some(jobs);
    }

    /// Runs `work` on the desktop's folder: handed off when something
    /// takes it, else in place. Hands `work` back when it isn't run: with
    /// no desktop, or when too many wait, which a toast says.
    fn run_desktop_job(&mut self, work: DesktopWork) -> Option<DesktopWork> {
        let Some(desktop) = self.desktop.clone() else {
            return Some(work);
        };
        let job = DesktopJob { desktop, work };
        let Some(jobs) = &mut self.desktop_jobs else {
            let done = job.run();
            self.finish_desktop_job(done);
            return None;
        };
        let refused = jobs(job)?;
        tracing::warn!("too many pastes and drops wait; one was refused");
        self.show_toast(ToastKind::Note, "Desktop is still busy with other files");
        Some(refused.work)
    }

    /// Shows what a paste or drop did: its icons where they were let go,
    /// and a toast saying what couldn't be put there. A cut pasted whole
    /// empties the clipboard, so it pastes once, unless something else was
    /// copied meanwhile. The app that dragged files here hears only now
    /// whether they all landed.
    pub fn finish_desktop_job(&mut self, done: DesktopDone) {
        self.refresh_desktop();
        match done.0 {
            Done::Received(Ok(_))
            | Done::Changed {
                changed: Ok(true), ..
            } => {}
            Done::Received(Err(error)) => {
                let text = "Couldn't move the dropped files to Desktop".to_owned();
                self.report_failure(&error, text);
            }
            Done::Pasted { cut, paths, pasted } => {
                if cut && self.pasting_cut.as_ref() == Some(&paths) {
                    self.pasting_cut = None;
                }
                if cut
                    && pasted.failed.is_empty()
                    && self.state.clipboard.as_ref().and_then(Clip::paths) == Some((true, paths))
                {
                    self.state.clear_clipboard();
                }
                self.report_failures(&pasted.failed, |items| format!("Couldn't paste {items}"));
            }
            Done::Dropped { files, pasted } => {
                // Finished only when nothing failed: a folder gone fails
                // the whole batch as one, and a move partly done must not
                // tell the dragging app to delete its originals.
                files.answer(pasted.failed.is_empty() && !files.paths.is_empty());
                if files.target == DesktopDrop::Desktop && !pasted.made.is_empty() {
                    self.state.wm.place_dropped_items(&pasted.made, files.at);
                }
                let verb = if files.moved { "move" } else { "copy" };
                self.report_failures(&pasted.failed, |items| match files.target {
                    DesktopDrop::Trash => format!("Couldn't move {items} to the Trash"),
                    DesktopDrop::Folder(_) | DesktopDrop::Desktop => {
                        format!("Couldn't {verb} {items}")
                    }
                });
            }
            Done::Screenshot(Ok(png)) => {
                // Too large for the clipboard, it is on the desktop alone.
                if let Some(clip) = Clip::new("image/png", &png) {
                    self.state.copy(clip);
                }
                self.show_toast(ToastKind::Done, "Saved screenshot to Desktop");
            }
            Done::Screenshot(Err(error)) => {
                self.report_failure(&error, SCREENSHOT_FAILED.to_owned());
            }
            Done::Changed {
                failed,
                changed: Ok(false),
            } => self.show_toast(ToastKind::Failed, failed),
            Done::Changed {
                failed,
                changed: Err(error),
            } => self.report_failure(&error, failed),
            Done::EmptiedTrash(Ok(apps)) => self.uninstall_trashed_apps(apps),
            Done::EmptiedTrash(Err(error)) => {
                self.report_failure(&error, "Couldn't empty the Trash".to_owned());
            }
            Done::Renamed {
                from,
                to,
                keep_selected,
                result,
            } => match result {
                Ok(()) => {
                    self.state.wm.rename_desktop_slot(&from, &to);
                    if keep_selected {
                        self.state.wm.select_desktop_item(&to);
                    }
                }
                Err(error) => {
                    self.report_failure(&error, format!("Couldn't rename {}", quoted(&from)));
                }
            },
            Done::Created { failed, result } => match result {
                Ok(name) => self.state.wm.begin_desktop_rename(&name),
                Err(error) => self.report_failure(&error, failed.to_owned()),
            },
            Done::AddedShortcut {
                app_name,
                at,
                result,
            } => match result {
                Ok(name) => {
                    if let Some(cell) = at {
                        self.state.wm.place_desktop_item(&name, cell);
                    }
                    self.show_toast(ToastKind::Done, format!("Added {app_name} to Desktop"));
                }
                Err(error) => {
                    self.report_failure(&error, format!("Couldn't add {app_name} to Desktop"));
                }
            },
        }
    }

    /// The name of the app `app_id` names, or the id itself.
    fn app_name(&self, app_id: &str) -> String {
        self.state
            .wm
            .apps()
            .iter()
            .find(|app| app.id == app_id)
            .map_or_else(|| app_id.to_owned(), |app| app.name.clone())
    }

    /// Does what the desktop asked: opens one of its icons or changes its
    /// folder. What fails says so in a toast.
    fn desktop_action(&mut self, action: ShellAction) {
        match action {
            ShellAction::OpenDesktopFolder(path) => self.open_desktop_folder(path),
            ShellAction::OpenTrash => {
                if let Err(error) = self.open_files(&["--trash".into()]) {
                    self.report_failure(&error, "Couldn't open the Trash".to_owned());
                }
            }
            ShellAction::OpenDesktopFile(path) => {
                if let Err(error) = self.open_file(&path, None) {
                    self.report_failure(&error, format!("Couldn't open {}", quoted_file(&path)));
                }
            }
            ShellAction::Preview(path) => self.preview_from_desktop(&path),
            ShellAction::FollowSelection(path) => self.follow_in_quick_look(&path),
            ShellAction::OpenDesktopFileWith { path, app_id } => {
                if let Err(error) = self.open_file(&path, Some(&app_id)) {
                    let app = self.app_name(&app_id);
                    let text = format!("Couldn't open {} with {app}", quoted_file(&path));
                    self.report_failure(&error, text);
                }
            }
            ShellAction::SetDesktopFileDefault { path, app_id } => {
                if let Err(error) = self.set_default_handler(&path, &app_id) {
                    let app = self.app_name(&app_id);
                    let text =
                        format!("Couldn't make {app} the default for {}", quoted_file(&path));
                    self.report_failure(&error, text);
                }
            }
            ShellAction::DesktopNewFolder => {
                self.create_on_desktop("Couldn't make a new folder", DesktopDir::create_folder);
            }
            ShellAction::DesktopNewTextFile => {
                let failed = "Couldn't make a new text file";
                self.create_on_desktop(failed, DesktopDir::create_text_file);
            }
            ShellAction::OpenTerminal(path) => self.open_terminal_from_desktop(&path),
            ShellAction::DesktopProperties(name) => self.show_desktop_properties(&name),
            ShellAction::DesktopRename { from, to } => self.rename_on_desktop(&from, &to),
            // Refused when too many wait, which a toast says.
            ShellAction::DesktopDelete(names) => {
                let _ = self.run_desktop_job(DesktopWork::Delete(names));
            }
            ShellAction::DesktopTrash(names) => {
                let _ = self.run_desktop_job(DesktopWork::Trash(names));
            }
            ShellAction::DesktopMoveInto { names, folder } => {
                let names = names.into_iter().filter(|name| *name != folder).collect();
                let _ = self.run_desktop_job(DesktopWork::MoveInto { names, folder });
            }
            ShellAction::DesktopCopy { names, cut } => self.copy_from_desktop(&names, cut),
            ShellAction::DesktopPaste => self.paste_on_desktop(),
            ShellAction::DesktopDropOnWindow { x, y, names } => {
                if let Some(desktop) = &self.desktop {
                    let paths = names.iter().map(|name| desktop.path().join(name));
                    let list = file_uri::uri_list(paths);
                    self.state.drop_uris(x, y, Arc::from(list));
                }
            }
            ShellAction::OpenSettings => {
                if let Err(error) = self.open_guest_app("settings", &[]) {
                    self.report_failure(&error, "Couldn't open Settings".to_owned());
                }
            }
            ShellAction::OpenActivityMonitor => {
                if let Err(error) = self.open_guest_app("monitor", &[]) {
                    self.report_failure(&error, "Couldn't open Activity Monitor".to_owned());
                }
            }
            ShellAction::SampleSystemLoad => self.sample_system_load(),
            ShellAction::CopyText(text) => self.state.copy(Clip::text(text.as_bytes())),
            ShellAction::PasteIntoRename => {
                if let Some(text) = self.clipboard() {
                    let line = text.lines().next().unwrap_or_default();
                    self.state.wm.paste_into_desktop_rename(line);
                }
            }
            ShellAction::EmptyTrash => {
                let _ = self.run_desktop_job(DesktopWork::EmptyTrash);
            }
            ShellAction::DesktopRefresh => {
                // Apps just installed or edited show too.
                self.reload_apps();
                self.refresh_desktop();
            }
            ShellAction::AddToDesktop { app, at } => self.add_to_desktop(&app, at),
            ShellAction::SetTaskbarPosition(position) => {
                self.theme_choice = Some(Theme::Config(Box::new(ThemeConfig {
                    taskbar: Some(position),
                    ..ThemeConfig::default()
                })));
            }
            ShellAction::SetColorScheme(scheme) => self.theme_choice = Some(Theme::Mode(scheme)),
            ShellAction::SetAudio { muted, volume } => self.audio.set(muted, volume),
            ShellAction::Screenshot(area) => self.take_screenshot(area),
            ShellAction::Close(window) => self.state.close_window(window),
            ShellAction::Pointer { .. } | ShellAction::Key { .. } | ShellAction::LaunchApp(_) => {}
        }
    }

    /// Takes a screenshot of `area` of the screen, or all of it, as the
    /// screen settles, without the region screenshot's scrim, at the
    /// screen's scale; saves it to the desktop as a PNG and copies it, off
    /// the compositor's thread.
    fn take_screenshot(&mut self, area: Option<Rect>) {
        if self.desktop.is_none() {
            self.show_toast(ToastKind::Failed, SCREENSHOT_FAILED);
            return;
        }
        let name = screenshot_name(SystemTime::now(), &self.time_zone);
        self.settle_frame();
        let (width, height) = self.state.wm.size();
        let area = area
            .unwrap_or_else(|| Rect::new_clamped(0, 0, width, height))
            .scale(self.state.scale());
        let image = IntRect::from_xywh(
            area.x(),
            area.y(),
            area.width().unsigned_abs(),
            area.height().unsigned_abs(),
        )
        .and_then(|area| self.renderer.frame().clone_rect(area));
        let Some(image) = image else {
            self.show_toast(ToastKind::Failed, SCREENSHOT_FAILED);
            return;
        };
        // Refused when too many wait, which a toast says.
        let _ = self.run_desktop_job(DesktopWork::Screenshot { name, image });
    }

    /// Renames the desktop's `from` to `to`, keeping its place and, when
    /// it was, its selection; queued in order with other desktop jobs so
    /// renames never race ahead of queued deletes or moves.
    fn rename_on_desktop(&mut self, from: &str, to: &str) {
        let keep_selected = self.state.wm.desktop_selected_name() == Some(from);
        let _ = self.run_desktop_job(DesktopWork::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            keep_selected,
        });
    }

    /// Makes something new on the desktop with `create`, which names it,
    /// and edits its name in place; queued in order with other desktop jobs.
    fn create_on_desktop(
        &mut self,
        failed: &'static str,
        create: fn(&DesktopDir) -> io::Result<String>,
    ) {
        let _ = self.run_desktop_job(DesktopWork::Create { failed, create });
    }

    /// Opens a terminal in `path`, the desktop's folder or one on it, or
    /// says in a toast that it couldn't.
    fn open_terminal_from_desktop(&mut self, path: &Path) {
        if let Err(error) = self.open_terminal(path) {
            let text = format!("Couldn't open a terminal in {}", quoted_file(path));
            self.report_failure(&error, text);
        }
    }

    /// Shows the Properties card of the desktop's icon `name`, or says in
    /// a toast that it couldn't be read.
    fn show_desktop_properties(&mut self, name: &str) {
        let Some(desktop) = &self.desktop else {
            return;
        };
        match desktop.properties(name, &self.time_zone) {
            Ok(properties) => self.state.wm.show_desktop_properties(properties),
            Err(error) => {
                let text = format!("Couldn't read the properties of {}", quoted(name));
                self.report_failure(&error, text);
            }
        }
    }

    /// Opens `path`, the desktop's folder or one on it, in Files; the
    /// desktop's own is made first if it isn't there yet.
    fn open_desktop_folder(&mut self, path: PathBuf) {
        if let Some(desktop) = &self.desktop
            && path == desktop.path()
            && let Err(error) = desktop.ensure_dir()
        {
            tracing::warn!(%error, "couldn't create the Desktop folder");
        }
        let failed = format!("Couldn't open {}", quoted_file(&path));
        if let Err(error) = self.open_files(&["--dir".into(), path.into()]) {
            self.report_failure(&error, failed);
        }
    }

    /// Puts the clipboard's files on the desktop, copied or, when cut,
    /// moved ([`Compositor::finish_desktop_job`] shows them); a cut already
    /// being pasted is pasted once.
    fn paste_on_desktop(&mut self) {
        let Some((cut, paths)) = self.state.clipboard.as_ref().and_then(Clip::paths) else {
            return;
        };
        if cut {
            if self.pasting_cut.as_ref() == Some(&paths) {
                return;
            }
            self.pasting_cut = Some(paths.clone());
        }
        if self
            .run_desktop_job(DesktopWork::Paste { cut, paths })
            .is_some()
        {
            self.pasting_cut = None;
        }
    }

    /// Puts the desktop's icons `names` on the clipboard, `cut` to be
    /// moved where they are pasted, or copied.
    fn copy_from_desktop(&mut self, names: &[String], cut: bool) {
        if let Some(desktop) = &self.desktop {
            let paths = names.iter().map(|name| desktop.path().join(name));
            self.state.copy(Clip::files(cut, paths));
        }
    }

    /// Says in a toast what `failed`, in the words `text` makes of the
    /// files' names, logging why.
    fn report_failures(
        &mut self,
        failed: &[(String, io::Error)],
        text: impl FnOnce(String) -> String,
    ) {
        let Some((_, error)) = failed.first() else {
            return;
        };
        let names: Vec<String> = failed.iter().map(|(name, _)| name.clone()).collect();
        self.report_failure(error, text(items(&names)));
    }

    /// Puts a shortcut to `app` on the desktop, in the first free cell from
    /// `at` or the first free cell, and says so in a toast.
    fn add_to_desktop(&mut self, app: &AppEntry, at: Option<Cell>) {
        let _ = self.run_desktop_job(DesktopWork::AddShortcut {
            app: app.clone(),
            at,
        });
    }

    /// Opens Files with `args`.
    fn open_files(&mut self, args: &[OsString]) -> io::Result<()> {
        self.open_guest_app("files", args)
    }

    /// Opens the built-in app `name` with `args`: the guest is Files and
    /// Settings too, run as the apps' user.
    ///
    /// # Errors
    ///
    /// When the guest's own program can't be found, or the app can't be
    /// started.
    pub fn open_guest_app(&mut self, name: &str, args: &[OsString]) -> io::Result<()> {
        std::env::current_exe().and_then(|program| {
            let args: Vec<OsString> = std::iter::once(name.into())
                .chain(args.iter().cloned())
                .collect();
            (self.launcher)(LaunchRequest::Program {
                program: program.as_os_str(),
                args: &args,
            })
        })
    }

    /// Moves the host's drop at screen point `x`, `y`, `paths` staged in
    /// `files`, onto the desktop or into its folder there
    /// ([`Compositor::finish_desktop_job`] shows them). Whether the desktop
    /// took them: not when a window, the taskbar or a popup is there.
    pub fn drop_host_files(
        &mut self,
        x: u16,
        y: u16,
        files: &FilesRoot,
        paths: Vec<String>,
    ) -> bool {
        if self.desktop.is_none() {
            return false;
        }
        let Some(target) = self
            .state
            .wm
            .desktop_drop_target(i32::from(x), i32::from(y))
        else {
            return false;
        };
        let folder = match target {
            // A file from the host was never here to throw away: it lands
            // beside the Trash.
            DesktopDrop::Desktop | DesktopDrop::Trash => None,
            DesktopDrop::Folder(name) => Some(name),
        };
        // Refused, the toast has said so.
        self.run_desktop_job(DesktopWork::Receive {
            files: files.clone(),
            paths,
            folder,
        });
        true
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
            .chain(self.state.drag_deadline())
            .chain(self.x11_server.as_ref().and_then(Server::deadline))
            .chain(self.desktop_watch.due())
            .chain(self.apps_watch.due())
            .chain(self.state.wm.deadline())
            .chain(self.renderer.trim_deadline())
            .chain([self.clock_due])
            .min()
            .map(|at| at.saturating_duration_since(now));
        let timeout = match (due, limit) {
            (Some(due), Some(limit)) => Some(due.min(limit)),
            (due, limit) => due.or(limit),
        };
        let (extra_ready, x11_ready, io_ready, watches_ready) = {
            let display_fd = self.display.as_fd();
            let watch_fds = [
                self.desktop_watch.fd(),
                self.apps_watch.fd(),
                self.renderer.thumbnails_fd(),
            ];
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
            let watch_indexes = watch_fds.each_ref().map(|fd| {
                fd.as_ref().map(|fd| {
                    fds.push(PollFd::new(fd, PollFlags::IN));
                    fds.len() - 1
                })
            });
            let pipes = fds.len();
            for read in &self.state.clipboard_reads {
                fds.push(PollFd::new(&read.stream, PollFlags::IN));
            }
            for write in &self.state.clipboard_writes {
                fds.push(PollFd::new(&write.file, PollFlags::OUT));
            }
            if let Some(stream) = self.state.drag_stream() {
                fds.push(PollFd::new(stream, PollFlags::IN));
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
            let watches_ready = watch_indexes
                .map(|index| index.and_then(|index| fds.get(index)).is_some_and(ready));
            (extra_ready, x11_ready, io_ready, watches_ready)
        };
        self.take_watches(watches_ready);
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
        if let Some(files) = self.state.pump_drag(Instant::now())
            && let Some(DesktopWork::Drop(files)) = self.run_desktop_job(DesktopWork::Drop(files))
        {
            files.answer(false);
        }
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
            if let Err(error) = (self.launcher)(app_request(&app)) {
                self.report_failure(&error, format!("Couldn't start {}", app.name));
            }
        }
        if Instant::now() >= self.clock_due {
            self.tick_clock();
        }
        let now = Instant::now();
        if self.desktop_watch.take_due(now) {
            self.refresh_desktop();
        }
        if self.apps_watch.take_due(now) {
            self.reload_apps();
        }
        // What a press set off besides what it did, as the press settles.
        while let Some(action) = self.state.wm.take_deferred_action() {
            self.desktop_action(action);
        }
        self.save_desktop_layout();
        self.damage.extend(self.state.wm.take_damage());
        self.update_cursor();
        self.report_windows();
        // Messages before the frame: a host that just connected hears
        // `Ready` before the encoder can hand over the frame, which the I/O
        // thread would otherwise drop as coming before it.
        for message in std::mem::take(&mut self.state.outbox) {
            (self.sink)(message);
        }
        self.state.release_held_callbacks();
        let now = Instant::now();
        if self.frame_deadline(now).is_some_and(|due| due <= now) {
            self.draw(now);
        }
        self.renderer.trim(now);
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
    /// animation running waits for every frame, the shell's deadline
    /// passing (a tooltip or a toast) for one, and an idle desktop for
    /// none.
    fn frame_deadline(&self, now: Instant) -> Option<Instant> {
        let waiting = !self.damage.is_empty()
            || !self.state.unpresented.is_empty()
            || !self.state.frame_callbacks.is_empty()
            || self.state.wm_has_damage
            || self.state.wm.has_active_animations()
            || self.renderer.has_active_animations()
            || self.state.wm.deadline().is_some_and(|due| due <= now);
        waiting.then(|| self.last_frame.map_or(now, |last| last + FRAME_INTERVAL))
    }

    /// Draws the damage, hands the frame to the encoder and tells apps
    /// their frame is shown.
    fn draw(&mut self, now: Instant) {
        self.state.present_committed();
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
        // Unwatched, the frame is drawn, for screenshots and apps, but not
        // encoded: the stream starts over once someone watches.
        if !damage.is_empty() && self.encoder.is_watched() {
            // The frame is in buffer pixels, the screen's times its scale.
            let scale = self.state.scale();
            let _ = self.encoder.try_submit(VideoFrame {
                pixmap: self.renderer.shared_frame(),
                damage: damage.iter().map(|rect| rect.scale(scale)).collect(),
                at: now,
                restart: std::mem::take(&mut self.restart_stream),
                scale,
            });
        }
        // Presentation or shell ticks may uncover a window whose frame
        // callbacks were held while covered: release them before firing.
        self.state.release_held_callbacks();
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

    /// The desktop's color scheme, as its theme resolves.
    #[must_use]
    pub fn color_scheme(&self) -> ColorScheme {
        self.state.wm.style().scheme
    }

    /// Whether the desktop's theme reduces motion.
    #[must_use]
    pub fn reduced_motion(&self) -> bool {
        self.state.wm.style().reduced_motion
    }

    /// Which desktop and appearance settings the host locked for the active
    /// color scheme.
    #[must_use]
    pub const fn locked(&self) -> crate::shell::LockedTheme {
        self.state.wm.locked()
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
        if let InputEvent::PointerMove { x, y }
        | InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerUp { x, y, .. }
        | InputEvent::Wheel { x, y, .. } = event
        {
            self.state.pointer.position = (i32::from(*x), i32::from(*y));
        }
        // An app's drag holds the pointer and Escape until it is let go,
        // ahead of the shell, which so never sees half of a gesture.
        if self.state.drag_input(event) {
            return;
        }
        // A region screenshot takes the input: apps' popups stay open.
        let selecting = self.state.wm.is_selecting_region();
        // The shell records what the input changed as its own damage,
        // skipping client areas whose committed input region excludes the point.
        let view = SurfaceView {
            surfaces: &self.state.surfaces,
            popups: &self.state.popups,
            windows: &self.state.windows,
        };
        let action = self
            .state
            .wm
            .handle_input_with(event, Instant::now(), &|window, cx, cy| {
                view.accepts_window_input(window, cx, cy)
            });
        match action {
            Some(ShellAction::Pointer { window, x, y }) => {
                self.state.pointer_to_window(window, x, y, event);
            }
            Some(ShellAction::Key { window }) => self.state.key_to_window(window, event),
            Some(ShellAction::Close(window)) => self.state.close_window(window),
            // A screenshot shows the screen as it is, apps' popups open.
            Some(ShellAction::Screenshot(area)) => self.take_screenshot(area),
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
                if !selecting && let InputEvent::PointerDown { .. } = event {
                    self.state.dismiss_popups_outside(None);
                }
                if self.state.wm.is_selecting_region()
                    || !matches!(event, InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. })
                {
                    self.state.pointer_leave();
                }
            }
        }
        while let Some(action) = self.state.wm.take_deferred_action() {
            self.desktop_action(action);
        }
        self.save_desktop_layout();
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

    /// Encodes the stream, picture and sound, only while someone watches
    /// it ([`HostMessage::SetWatched`](hotseat_proto::HostMessage::SetWatched)):
    /// watched again, it sends the whole screen. Once nobody watches, the
    /// Seat gives the host back memory it holds only as a cache
    /// ([`crate::init::reclaim_memory`]).
    pub fn set_watched(&mut self, watched: bool) {
        let was = self.encoder.is_watched();
        if watched && !was {
            self.refresh();
        }
        self.encoder.set_watched(watched);
        if was && !watched {
            crate::init::reclaim_memory();
        }
    }

    /// Switches the shell's theme live. Apps are configured again so
    /// built-in ones restyle, unless only the wallpaper changed, which no
    /// app draws.
    pub fn set_theme(&mut self, theme: Theme) {
        let mut updated = self.state.wm.theme().clone();
        updated.apply_update(theme);
        let locked = crate::shell::LockedTheme::from_host(&updated, updated.mode());
        self.set_theme_with_locks(updated, locked);
    }

    /// Switches the shell's theme and host lock mask live. Apps are configured
    /// again so built-in ones restyle or update disabled controls whenever
    /// anything beyond wallpaper changed.
    pub fn set_theme_with_locks(&mut self, theme: Theme, locked: crate::shell::LockedTheme) {
        let before = self.state.wm.style().clone();
        let before_locked = self.state.wm.locked();
        self.state.wm.set_theme(theme);
        self.state.wm.set_locked(locked);
        self.state.wm_has_damage = true;
        let after = self.state.wm.style();
        let restyled = locked != before_locked
            || *after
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
        self.settle_frame();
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

    /// Draws what changed, and every animation at its end, so the frame
    /// shows the screen as it settles.
    fn settle_frame(&mut self) {
        self.state.sync_windows();
        self.state.present_committed();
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
        self.state.set_clipboard(Clip::text(text), false);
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

    /// Drags the files of `uri_list`, a `text/uri-list` of files staged for
    /// the drop, onto the app under screen point `x`, `y` and drops them
    /// there: to move when the app prefers it, as Files does to take them
    /// into its folder, else to copy, as an app that only opens them reads
    /// them where they are. `false` when no app that takes drops is there.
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
    /// Double-buffered minimum and maximum content sizes (`0` = unbounded),
    /// latched on `wl_surface.commit`.
    pending_min_size: (i32, i32),
    pending_max_size: (i32, i32),
    /// A new icon of its own, or none, latched on `wl_surface.commit`
    /// (`xdg_toplevel_icon_v1`).
    pending_icon: Option<Change<Arc<Pixmap>>>,
    /// Its own icon, kept while it is unmapped.
    icon: Option<Arc<Pixmap>>,
    /// Whether the app asked for full screen before its window mapped.
    pending_fullscreen: bool,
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

/// A value set since the last `wl_surface.commit`, latched by the next:
/// `None` inside unsets it.
#[derive(Debug)]
struct Change<T>(Option<T>);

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
    /// A new input region: `None` inside for all of the surface.
    input_region: Option<Change<protocol::Region>>,
}

#[derive(Debug)]
struct Surface {
    resource: WlSurface,
    pending: Pending,
    /// A copy of the last committed buffer.
    pixels: Option<Pixmap>,
    /// Whether every pixel of `pixels` is opaque, as its buffer's format
    /// says.
    opaque: bool,
    /// How `pixels` map onto the surface.
    mapping: Mapping,
    /// Where it takes the pointer, within its size: `None` for all of it.
    input_region: Option<protocol::Region>,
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

    /// Whether it takes the pointer at `x`, `y` in its own coordinates:
    /// inside its size and its input region.
    fn accepts_input(&self, x: i32, y: i32) -> bool {
        let inside = self
            .size()
            .is_some_and(|(width, height)| Rect::new_clamped(0, 0, width, height).contains(x, y));
        inside
            && self
                .input_region
                .as_ref()
                .is_none_or(|region| region.contains(x, y))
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
    /// The serial of the primary button's press there, while it is held:
    /// what an app's drag must name.
    press_serial: Option<u32>,
    enter_serial: u32,
    /// The cursor the focused app set.
    cursor: Option<AppCursor>,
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
    /// The type it is read as.
    mime: &'static str,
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
    /// An app's drag, from its press until it lands.
    app_drag: Option<AppDrag>,
    clipboard_reads: Vec<ClipboardRead>,
    clipboard_writes: Vec<ClipboardWrite>,
    /// Serials of recent key, button and keyboard focus events, with the
    /// app each went to, oldest first.
    input_serials: VecDeque<(ClientId, u32)>,
    frame_callbacks: Vec<WlCallback>,
    /// Frame callbacks of windows nothing of which shows, minimized or
    /// covered, held until each shows again: an app nobody sees isn't
    /// asked for 60 frames a second.
    held_callbacks: Vec<(WindowId, WlCallback)>,
    /// Windows whose apps committed since the last frame, with what
    /// changed in their client areas, empty for all of it: each is
    /// presented once, as the next frame is drawn, however often its app
    /// committed.
    unpresented: Vec<(WindowId, Vec<Rect>)>,
    outbox: Vec<GuestMessage>,
    /// Apps chosen in the Start menu, started once events settle.
    launches: Vec<AppEntry>,
    scratch: Vec<u8>,
    /// The app's cursor changed since it was last sent.
    cursor_dirty: bool,
    /// The X11 windows of the running Xwayland.
    x11: x11::X11,
    /// Where the apps and their icons are read from, when they are kept
    /// up to date; a window's icon named by its app is looked up there.
    app_sources: Option<AppSources>,
    /// Bounded cache of fallback icons resolved from icon themes or client
    /// executable bundles (`/proc/<pid>/exe`), keyed by
    /// `(exe_path, app_id)`.
    portable_icons: HashMap<(Option<PathBuf>, String), Option<Arc<Pixmap>>>,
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
            app_drag: None,
            clipboard_reads: Vec::new(),
            clipboard_writes: Vec::new(),
            input_serials: VecDeque::new(),
            frame_callbacks: Vec::new(),
            held_callbacks: Vec::new(),
            unpresented: Vec::new(),
            outbox: Vec::new(),
            launches: Vec::new(),
            scratch: Vec::new(),
            cursor_dirty: false,
            x11: x11::X11::default(),
            app_sources: None,
            portable_icons: HashMap::new(),
        })
    }

    /// Resolves a fallback icon for a window that provided no explicit
    /// `xdg_toplevel_icon_v1` / `_NET_WM_ICON` and matched no installed
    /// app with an icon: checks the icon themes by `app_id` (and its
    /// reverse-DNS tail), then looks up the client's portable bundle
    /// directory via its `SO_PEERCRED` PID (`/proc/<pid>/exe`). Results
    /// (including misses) are cached in `portable_icons`.
    fn resolve_window_fallback_icon(
        &mut self,
        surface: Option<&WlSurface>,
        app_id: &str,
    ) -> Option<Arc<Pixmap>> {
        if self.wm.has_app_icon_for_id(app_id) {
            return None;
        }
        let sources = self.app_sources.as_ref()?;
        let exe_and_uid = surface.and_then(|surface| client_exe_and_uid(&self.dh, surface));
        let key = (
            exe_and_uid.as_ref().map(|(exe, _)| exe.clone()),
            app_id.to_owned(),
        );
        if let Some(cached) = self.portable_icons.get(&key) {
            return cached.clone();
        }
        let mut icon = None;
        if !app_id.is_empty() {
            let stripped = app_id.strip_suffix(".desktop").unwrap_or(app_id);
            icon = sources.icon_named(stripped).or_else(|| {
                stripped
                    .rsplit_once('.')
                    .and_then(|(_, tail)| sources.icon_named(tail))
            });
        }
        if icon.is_none()
            && let Some((exe, uid)) = &exe_and_uid
        {
            icon = crate::apps::bundle_icon(exe, app_id, &sources.home, Some(*uid));
        }
        if self.portable_icons.len() >= MAX_PORTABLE_ICONS {
            self.portable_icons.clear();
        }
        self.portable_icons.insert(key, icon.clone());
        icon
    }

    /// Re-evaluates fallback icons for already-mapped Wayland and X11
    /// windows without an explicit icon after apps are reloaded, so a
    /// newly installed Start menu app's icon isn't shadowed by an older
    /// fallback.
    fn refresh_window_fallback_icons(&mut self) {
        let toplevels: Vec<(WindowId, WlSurface, String)> = self
            .surfaces
            .values()
            .filter_map(|surface| match &surface.role {
                Role::Xdg(Xdg {
                    kind: XdgKind::Toplevel(toplevel),
                    ..
                }) if toplevel.icon.is_none() => Some((
                    toplevel.window?,
                    surface.resource.clone(),
                    toplevel.app_id.clone(),
                )),
                _ => None,
            })
            .collect();
        for (window, surface, app_id) in toplevels {
            let fallback = self.resolve_window_fallback_icon(Some(&surface), &app_id);
            self.wm.set_window_icon(window, fallback);
            self.wm_has_damage = true;
        }
        self.x11_refresh_fallback_icons();
    }
}

/// The executable path and user id of the Wayland client owning `surface`,
/// read via kernel `SO_PEERCRED` (`Client::get_credentials`) and
/// `/proc/<pid>/exe`.
#[cfg(target_os = "linux")]
fn client_exe_and_uid(dh: &DisplayHandle, surface: &WlSurface) -> Option<(PathBuf, u32)> {
    use std::os::unix::ffi::OsStrExt;
    let client = surface.client()?;
    let creds = client.get_credentials(dh).ok()?;
    if creds.pid <= 0 {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{}/exe", creds.pid)).ok()?;
    if !exe.is_absolute() || exe.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return None;
    }
    Some((exe, creds.uid))
}

#[cfg(not(target_os = "linux"))]
fn client_exe_and_uid(_dh: &DisplayHandle, _surface: &WlSurface) -> Option<(PathBuf, u32)> {
    None
}

impl State {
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
        self.pointer.press_serial = None;
        self.pointer_leave();
    }

    /// Whether `client` may drag from `origin` in answer to the input
    /// event with `serial`: only while the primary button pressed in that
    /// window is held, naming that very press, and while no other drag
    /// runs. So an app can't start a drag the person never made.
    fn may_start_drag(&self, client: &Client, origin: &WlSurface, serial: u32) -> bool {
        let window = self.window_of(&origin.id());
        self.app_drag.is_none()
            && window.is_some()
            && origin.client().is_some_and(|owner| owner == *client)
            && self.pointer.press_serial == Some(serial)
            && self
                .pointer
                .buttons
                .contains(&evdev_button(MouseButton::Left))
            && self
                .pointer
                .grab
                .as_ref()
                .is_some_and(|grab| self.window_of(&grab.id()) == window)
            && self.is_input_serial(client, serial)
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
    fn root_of(&self, id: ObjectId) -> Option<ObjectId> {
        self.surface_view().root_of(id)
    }

    /// Whether a surface is `window`'s root surface or hangs off it through
    /// subsurfaces and popups. It reads only the window's root id, so it
    /// still answers once the root has lost its toplevel role or is gone,
    /// as it has by the time its window unmaps.
    fn surface_in_window(&self, surface: &ObjectId, window: WindowId) -> bool {
        let Some(root) = self.windows.get(&window) else {
            return false;
        };
        let mut id = surface.clone();
        for _ in 0..MAX_TREE_DEPTH {
            if id == *root {
                return true;
            }
            match self.surfaces.get(&id).map(|surface| &surface.role) {
                Some(Role::Subsurface(sub)) => id = sub.parent.clone(),
                Some(Role::Xdg(Xdg {
                    kind: XdgKind::Popup(popup),
                    ..
                })) => id = popup.parent.clone(),
                _ => return false,
            }
        }
        false
    }

    /// The window a surface draws in when nothing of it shows, whose
    /// frame callbacks are held until it shows again ([`Self::is_hidden`]).
    fn hidden_window_of(&self, surface: &ObjectId) -> Option<WindowId> {
        self.window_of(surface)
            .filter(|&window| self.is_hidden(window))
    }

    /// Whether nothing of a window shows ([`WindowManager::is_hidden`]): a
    /// popup it has open may reach past the window over it, so only a
    /// minimized one with a popup counts.
    fn is_hidden(&self, window: WindowId) -> bool {
        let minimized = self
            .wm
            .window(window)
            .is_some_and(crate::shell::Window::is_minimized);
        let popup = self.windows.get(&window).is_some_and(|root| {
            self.popups
                .iter()
                .any(|popup| self.root_of(popup.clone()).as_ref() == Some(root))
        });
        (minimized || !popup) && self.wm.is_hidden(window, self.scale())
    }

    /// Hands the held frame callbacks of windows shown again, or gone, to
    /// the next frame, which they then draw for.
    fn release_held_callbacks(&mut self) {
        if self.held_callbacks.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held_callbacks);
        let (released, held): (Vec<_>, Vec<_>) = held
            .into_iter()
            .filter(|(_, callback)| callback.is_alive())
            .partition(|&(window, _)| !self.is_hidden(window));
        self.held_callbacks = held;
        self.frame_callbacks
            .extend(released.into_iter().map(|(_, callback)| callback));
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
        self.surface_view().geometry_offset(id)
    }

    /// Where a surface's top-left corner is in its window's client area.
    fn surface_origin(&self, id: &ObjectId, depth: usize) -> Option<(i32, i32)> {
        self.surface_view().surface_origin(id, depth)
    }

    /// Every surface of a window, top to bottom, with its origin in the
    /// client area: popups first, then the toplevel's tree.
    fn window_surfaces(&self, root: &ObjectId) -> Vec<(ObjectId, (i32, i32))> {
        self.surface_view().window_surfaces(root)
    }

    /// Presents `window` as the next frame is drawn, `damage` being what
    /// changed in its client area's screen pixels, empty for all of it.
    fn present_later(&mut self, window: WindowId, damage: Vec<Rect>) {
        /// Past this many rectangles, all of it is presented.
        const MAX_RECTS: usize = 32;
        match self.unpresented.iter_mut().find(|(id, _)| *id == window) {
            Some((_, pending)) if pending.is_empty() => {}
            Some((_, pending)) if damage.is_empty() || pending.len() + damage.len() > MAX_RECTS => {
                pending.clear();
            }
            Some((_, pending)) => pending.extend(damage),
            None => self.unpresented.push((window, damage)),
        }
    }

    /// Presents every window whose apps committed since the last frame.
    fn present_committed(&mut self) {
        for (window, damage) in std::mem::take(&mut self.unpresented) {
            self.present(window, &damage);
        }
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
        let single = single_plain_surface(&self.surfaces, &surfaces, scale, (width, height));
        if let Some((pixels, opaque)) = single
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
            self.wm.set_client_opaque(window, opaque);
            self.wm.damage_client_buffer(window, damage);
            self.wm_has_damage = true;
            return;
        }
        let plain_opaque = single.is_some_and(|(_, opaque)| opaque);
        // Otherwise the window's pixels, kept between commits, are drawn
        // again where damaged: cleared there and every surface drawn over
        // it. A smoothly scaled surface blends each pixel with its
        // neighbors, so its damage reaches one pixel further. New pixels,
        // for a window that has none of this size, are drawn whole.
        let mut drawn = None;
        let (canvas, redraw) = match self.wm.client_buffer_mut(window) {
            Some(buffer) if (buffer.width(), buffer.height()) == (width, height) => {
                let redraw: Vec<Rect> = if damage.is_empty() {
                    vec![area]
                } else {
                    damage
                        .iter()
                        .filter_map(|rect| rect.outset(1).intersect(area))
                        .collect()
                };
                (buffer, redraw)
            }
            _ => {
                let Some(canvas) = Pixmap::new(width, height) else {
                    return;
                };
                (drawn.insert(canvas), vec![area])
            }
        };
        if redraw.is_empty() {
            return;
        }
        for rect in &redraw {
            let clip = rect.scale(scale);
            draw::clear_rect(canvas, clip);
            for (id, origin) in surfaces.iter().rev() {
                if let Some(surface) = self.surfaces.get(id)
                    && let Some(pixels) = &surface.pixels
                {
                    surface
                        .mapping
                        .draw(canvas, pixels, surface.opaque, *origin, scale, clip);
                }
            }
        }
        match drawn {
            Some(canvas) => {
                self.wm.commit_client_buffer(window, canvas, damage);
            }
            None => self.wm.damage_client_buffer(window, &redraw),
        }
        // Only a single plain opaque surface covering the whole client area
        // is guaranteed opaque; composite or partial surfaces may show through.
        self.wm.set_client_opaque(window, plain_opaque);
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
            let minimized = frame.is_minimized();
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
            let version = toplevel.resource.version();
            let states = xdg::toplevel_states(placement, activated, resizing, minimized, version);
            let wanted = (client.width(), client.height(), states);
            if !force_configure && toplevel.configured.as_ref() == Some(&wanted) {
                continue;
            }
            if toplevel.configured.is_none() && version >= 5 {
                toplevel.resource.wm_capabilities(xdg::wm_capabilities());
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
            .is_some_and(|surface| self.surface_in_window(&surface.id(), window));
        if grab_belongs {
            self.pointer.grab = None;
            self.pointer.buttons.clear();
            self.pointer.press_serial = None;
        }
        let focus_belongs = self
            .pointer
            .focus
            .as_ref()
            .is_some_and(|surface| self.surface_in_window(&surface.id(), window));
        if focus_belongs {
            self.pointer_leave();
        }
        let drag_over = self
            .held_drag_over()
            .is_some_and(|surface| self.surface_in_window(&surface.id(), window));
        if drag_over {
            self.drag_leave();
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
            self.pointer.press_serial = None;
        }
        if self
            .pointer
            .focus
            .as_ref()
            .is_some_and(|focus| focus.id() == *surface_id)
        {
            self.pointer_leave();
        }
        if self
            .held_drag_over()
            .is_some_and(|surface| surface.id() == *surface_id)
        {
            self.drag_leave();
        }
    }

    // ---- Input -------------------------------------------------------------

    /// The topmost surface of `window` that takes the pointer at
    /// client-area point `x`, `y`, with the point in that surface: one
    /// whose input region leaves the point out passes it to what is under
    /// it.
    fn surface_at(&self, window: WindowId, x: i32, y: i32) -> Option<(WlSurface, f64, f64)> {
        self.surface_view().surface_at(window, x, y)
    }

    fn surface_view(&self) -> SurfaceView<'_> {
        SurfaceView {
            surfaces: &self.surfaces,
            popups: &self.popups,
            windows: &self.windows,
        }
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
                    if code == evdev_button(MouseButton::Left) {
                        self.pointer.press_serial = None;
                    }
                    if self.pointer.buttons.is_empty() {
                        self.pointer.grab = None;
                    }
                }
                let serial = self.input_serial(&surface);
                if pressed && code == evdev_button(MouseButton::Left) {
                    self.pointer.press_serial = Some(serial);
                }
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
                scroll(&pointers, time, (*dx, *dy), *continuous);
            }
            InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. } => {}
        }
        for pointer in &pointers {
            if pointer.version() >= 5 {
                pointer.frame();
            }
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

    /// Releases held keys and buttons in the apps that got their presses,
    /// and cancels an app's drag held, so no press is left for an app to
    /// start one from.
    fn release_input(&mut self) {
        self.cancel_held_drag();
        self.pointer.press_serial = None;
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
        let whole = Rect::new_clamped(0, 0, i32::from(width), i32::from(height));
        surface
            .mapping
            .draw(&mut image, pixels, surface.opaque, (0, 0), 1, whole);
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

/// Read-only view of Wayland surfaces, popups, and window bindings so the
/// shell can query surface input regions while holding `&mut WindowManager`.
struct SurfaceView<'a> {
    surfaces: &'a HashMap<ObjectId, Surface>,
    popups: &'a [ObjectId],
    windows: &'a HashMap<WindowId, ObjectId>,
}

impl SurfaceView<'_> {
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

    fn geometry_offset(&self, id: &ObjectId) -> (i32, i32) {
        match self.surfaces.get(id).map(|surface| &surface.role) {
            Some(Role::Xdg(xdg)) => xdg.geometry.map_or((0, 0), |rect| (rect.x(), rect.y())),
            _ => (0, 0),
        }
    }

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

    /// Topmost surface of `window` accepting pointer input at client-local
    /// `x`, `y`. When the root surface has no explicit input region, points
    /// outside its buffer still reach the toplevel (e.g. during resize); when
    /// an explicit input region excludes the point, returns `None` so input
    /// passes through to windows underneath.
    fn surface_at(&self, window: WindowId, x: i32, y: i32) -> Option<(WlSurface, f64, f64)> {
        let root = self.windows.get(&window)?;
        for (id, (sx, sy)) in self.window_surfaces(root) {
            let surface = self.surfaces.get(&id)?;
            if surface.accepts_input(x.saturating_sub(sx), y.saturating_sub(sy)) {
                return Some((surface.resource.clone(), offset(x, sx), offset(y, sy)));
            }
        }
        let surface = self.surfaces.get(root)?;
        if surface.input_region.is_some() {
            return None;
        }
        let (sx, sy) = self.surface_origin(root, 0)?;
        Some((surface.resource.clone(), offset(x, sx), offset(y, sy)))
    }

    fn accepts_window_input(&self, window: WindowId, x: i32, y: i32) -> bool {
        if !self.windows.contains_key(&window) {
            return true;
        }
        self.surface_at(window, x, y).is_some()
    }
}

/// When a window is drawn from one uncropped, unrotated surface covering its
/// entire client area at `scale`, returns that surface's pixels and opacity.
fn single_plain_surface<'a>(
    all: &'a HashMap<ObjectId, Surface>,
    surfaces: &[(ObjectId, (i32, i32))],
    scale: i32,
    size: (u32, u32),
) -> Option<(&'a Pixmap, bool)> {
    let [(id, (0, 0))] = surfaces else {
        return None;
    };
    let surface = all.get(id)?;
    let plain = Mapping {
        scale,
        ..Mapping::default()
    };
    let pixels = surface.pixels.as_ref()?;
    (surface.mapping == plain && (pixels.width(), pixels.height()) == size)
        .then_some((pixels, surface.opaque))
}

/// What share of `whole` `part` is, in whole percent.
fn percent(part: u64, whole: u64) -> u8 {
    let share = u128::from(part) * 100 / u128::from(whole.max(1));
    u8::try_from(share.min(100)).unwrap_or(100)
}

/// `name` in curly quotes, as a toast names a file.
fn quoted(name: &str) -> String {
    format!("\u{201c}{name}\u{201d}")
}

/// The file `path` names, in curly quotes.
fn quoted_file(path: &Path) -> String {
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy());
    quoted(&name)
}

/// The desktop's icons `names`, as a toast names them: the one in curly
/// quotes, or how many.
fn items(names: &[String]) -> String {
    match names {
        [name] => quoted(name),
        _ => format!("{} items", names.len()),
    }
}

/// Does `change` to each of `names`, every one tried: the first error, if
/// any.
fn each(names: &[String], mut change: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    names
        .iter()
        .map(|name| change(name))
        .fold(Ok(()), Result::and)
}

/// The taskbar clock at `now` in `zone`: its time, such as `14:05`, the
/// full date its tooltip shows, such as `Friday, 11 December 2026`, the
/// day, counted from 1 January 1970, and how long until the next minute.
fn wall_clock(now: SystemTime, zone: &TimeZone) -> (String, String, i64, Duration) {
    let now = zone.wall_time(now);
    let (days, second) = calendar::day_and_second(now);
    let text = format!("{:02}:{:02}", second / 3600, second / 60 % 60);
    let nanos = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let into_minute = Duration::new(u64::try_from(second % 60).unwrap_or(0), nanos);
    (
        text,
        civil_date(days),
        days,
        Duration::from_secs(60).saturating_sub(into_minute),
    )
}

/// A screenshot's name at `now` in `zone`: `Screenshot 2026-12-11 at
/// 14.05.09`.
fn screenshot_name(now: SystemTime, zone: &TimeZone) -> String {
    let (date, [hours, minutes, seconds]) = calendar::utc_stamp(zone.wall_time(now));
    format!("Screenshot {date} at {hours}.{minutes}.{seconds}")
}

/// The date `days` after 1 January 1970, such as `Friday, 11 December
/// 2026`.
fn civil_date(days: i64) -> String {
    let (year, month, day) = calendar::civil_from_days(days);
    let weekday = calendar::WEEKDAY_NAMES
        .get(calendar::weekday(days))
        .copied()
        .unwrap_or_default();
    format!("{weekday}, {day} {} {year}", calendar::month_name(month))
}

/// A point relative to an origin, without overflowing however far apart
/// an app put them.
fn offset(at: i32, origin: i32) -> f64 {
    f64::from(at) - f64::from(origin)
}

/// Scrolls the apps behind `pointers` by `dx`, `dy`: pixel for pixel as a
/// continuous source when `continuous`, in axis units of
/// [`CONTINUOUS_AXIS_DIVISOR`] pixels, which a viewer's touchpad or Magic
/// Mouse already gave its own momentum, so apps add none; else as a wheel,
/// by notches of 120.
fn scroll(pointers: &[WlPointer], time: u32, (dx, dy): (i32, i32), continuous: bool) {
    let source = if continuous {
        wl_pointer::AxisSource::Continuous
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
                pointer.axis(time, axis, f64::from(delta) / CONTINUOUS_AXIS_DIVISOR);
                continue;
            }
            if pointer.version() >= 8 {
                pointer.axis_value120(axis, delta);
            }
            pointer.axis(time, axis, f64::from(delta) * NOTCH_PIXELS / 120.0);
        }
    }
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
    fn only_an_executable_elf_file_in_home_is_a_program_to_run() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("hotseat-elf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let nested = home.join("apps");
        let outside = root.join("outside");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::create_dir_all(&outside).expect("outside");
        let desktop = DesktopDir::new(&home, None, Vec::new(), "chromium".into());
        let file = |base: &Path, name: &str, bytes: &[u8], mode: u32| {
            let path = base.join(name);
            std::fs::write(&path, bytes).expect("writes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("mode");
            path
        };
        let elf = &crate::elf::testing::image(true, false, 3, &[6, 3], 0);
        let library = &crate::elf::testing::image(true, false, 3, &[1, 2], 0);
        let app = file(&home, "app", elf, 0o755);
        let nested_app = file(&nested, "tool", elf, 0o755);
        let owner_only = file(&home, "owner-only", elf, 0o700);
        let unmarked = file(&home, "unmarked", elf, 0o644);
        let shared = file(&home, "libtool.so", library, 0o755);
        let script = file(&home, "run.sh", b"#!/bin/sh\necho hi\n", 0o755);
        let short = file(&home, "short", b"\x7fEL", 0o755);
        let link = home.join("link");
        symlink(&app, &link).expect("link");
        let outside_app = file(&outside, "outside-app", elf, 0o755);
        let link_dir = home.join("link-dir");
        symlink(&outside, &link_dir).expect("link dir");
        let via_link_dir = link_dir.join("outside-app");
        let via_parent = nested.join("../../outside/outside-app");
        let folder = home.join("folder");
        std::fs::create_dir(&folder).expect("folder");
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let fifo = home.join("pipe");
        #[cfg(target_os = "linux")]
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o755),
            0,
        )
        .expect("fifo");
        #[cfg(not(target_os = "linux"))]
        {
            let status = std::process::Command::new("mkfifo")
                .args(["-m", "755"])
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
        }

        assert!(is_elf_program(&desktop, &app));
        assert!(is_elf_program(&desktop, &nested_app));
        assert!(is_elf_program(&desktop, &owner_only), "any execute bit");
        for not in [
            &unmarked,
            &shared,
            &script,
            &short,
            &link,
            &outside_app,
            &via_link_dir,
            &via_parent,
            &folder,
            &fifo,
            &home.join("missing"),
        ] {
            assert!(!is_elf_program(&desktop, not), "{}", not.display());
        }
        std::fs::remove_dir_all(&root).expect("cleans up");
    }

    #[test]
    fn a_screen_is_drawn_at_2x_when_asked_and_small_enough() {
        let scale = |width, height, dpr| effective_scale(Viewport { width, height, dpr });
        assert_eq!(scale(1440, 900, 1.0), 1);
        assert_eq!(scale(1440, 900, 1.25), 1);
        assert_eq!(scale(1440, 900, 1.5), 2);
        assert_eq!(scale(1440, 900, 2.0), 2);
        assert_eq!(scale(1280, 800, 2.0), 2);
        assert_eq!(scale(1440, 900, 3.0), 2, "never more than 2x");
        // Up to 3840 by 2160 at 2x, either way round, as the video takes.
        assert_eq!(scale(1728, 1030, 2.0), 2);
        assert_eq!(scale(1920, 1050, 2.0), 2);
        assert_eq!(scale(1920, 1080, 2.0), 2);
        assert_eq!(scale(1080, 1920, 2.0), 2);
        // Past it, the screen is drawn at 1x.
        assert_eq!(scale(1921, 1080, 2.0), 1);
        assert_eq!(scale(1920, 1081, 2.0), 1);
        assert_eq!(scale(1081, 1920, 2.0), 1);
        assert_eq!(scale(2000, 600, 2.0), 1);
    }

    #[test]
    fn the_clock_shows_its_zones_hours_and_minutes_until_the_next_minute_and_the_date() {
        let utc = TimeZone::default();
        let wall_clock = |now| wall_clock(now, &utc);
        let at = |seconds: u64, nanos: u32| SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
        let afternoon = 20_000 * 86_400 + 14 * 3600 + 5 * 60;
        let date = "Friday, 4 October 2024".to_owned();
        assert_eq!(
            wall_clock(at(afternoon + 30, 250_000_000)),
            (
                "14:05".to_owned(),
                date.clone(),
                20_000,
                Duration::from_millis(29_750)
            )
        );
        assert_eq!(
            wall_clock(at(afternoon, 0)),
            (
                "14:05".to_owned(),
                date.clone(),
                20_000,
                Duration::from_secs(60)
            )
        );
        assert_eq!(
            wall_clock(at(afternoon + 9 * 3600 + 54 * 60 + 59, 0)),
            ("23:59".to_owned(), date, 20_000, Duration::from_secs(1))
        );
        assert_eq!(
            wall_clock(at(0, 0)),
            (
                "00:00".to_owned(),
                "Thursday, 1 January 1970".to_owned(),
                0,
                Duration::from_secs(60)
            )
        );
        // Leap days, and a century year that has none.
        assert_eq!(civil_date(11_016), "Tuesday, 29 February 2000");
        assert_eq!(civil_date(789), "Tuesday, 29 February 1972");
        assert_eq!(civil_date(47_541), "Monday, 1 March 2100");
        assert_eq!(civil_date(20_798), "Friday, 11 December 2026");

        // Five and a half hours east, the same moment is the next day.
        let east = TimeZone::load("", Some(330));
        assert_eq!(
            super::wall_clock(at(afternoon + 9 * 3600 + 54 * 60 + 59, 0), &east),
            (
                "05:29".to_owned(),
                "Saturday, 5 October 2024".to_owned(),
                20_001,
                Duration::from_secs(1)
            )
        );
    }

    #[test]
    fn a_screenshot_is_named_for_when_it_was_taken_in_its_zone() {
        let at =
            SystemTime::UNIX_EPOCH + Duration::from_secs(20_798 * 86_400 + 14 * 3600 + 5 * 60 + 9);
        assert_eq!(
            screenshot_name(at, &TimeZone::default()),
            "Screenshot 2026-12-11 at 14.05.09"
        );
        assert_eq!(
            screenshot_name(at, &TimeZone::load("", Some(-600))),
            "Screenshot 2026-12-11 at 04.05.09"
        );
    }
}
