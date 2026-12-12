//! X11 apps on the Seat, through Xwayland started only when one connects.
//!
//! The Seat binds an X11 display ([`X11Socket`]) when it starts, and apps
//! find it in `DISPLAY`, but no X server runs: an idle Seat pays nothing
//! for X11. The compositor watches the display's socket, and when the
//! first X11 app connects it starts `Xwayland` with:
//!
//! - the listening socket, so Xwayland accepts that app and the next;
//! - one end of a Wayland connection (`WAYLAND_SOCKET`), the only client
//!   whose surfaces X11 windows may take;
//! - one end of the window manager's X11 connection (`-wm`);
//! - a socket it writes its display number to once ready (`-displayfd`).
//!
//! Xwayland exits with its last X11 app (`-terminate`); the compositor
//! drops its windows and watches the socket again.
//!
//! The window manager ([`Xwm`]) speaks X11 through `x11rb`'s pure Rust
//! connection on the compositor's thread. It reads events only as they
//! arrive, and any reply it waits for is bounded by [`REPLY_TIMEOUT`]: an
//! Xwayland that stops answering is stopped, never the desktop.

mod spawn;

use std::cell::Cell;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use thiserror::Error;
use x11rb::connection::Connection as _;
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigWindow, ConfigureNotifyEvent,
    ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply,
    InputFocus, PropMode, Setup, StackMode, WindowClass,
};
use x11rb::protocol::{Event, composite, xfixes};
use x11rb::reexports::x11rb_protocol::connect::Connect;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

use tiny_skia::Pixmap;

use crate::damage::Rect;
use crate::init::{APP_PATH, OwnedChild, SEAT_HOME, SeatUser};
use crate::ui::icons;
use crate::wayland::{State, X11Properties, X11Request, X11WindowType};

/// Where X11 display sockets go.
pub const DEFAULT_SOCKET_DIR: &str = "/tmp/.X11-unix";
/// The X server started for X11 apps.
pub const DEFAULT_BINARY: &str = "Xwayland";
/// The highest display number tried.
const MAX_DISPLAY: u32 = 63;
/// How long Xwayland may take from starting to answering its window
/// manager.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the window manager waits on the X server for a reply or room
/// to write, before it gives up on that Xwayland.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// The most X11 events handled in one turn of the compositor's loop; the
/// rest wait for the next, so drawing and input go on.
const MAX_EVENTS_PER_TURN: usize = 256;
/// The most bytes the window manager reads from the X server in one turn.
/// Events and property replies are small (pixels go over Wayland), so only
/// an X server flooding the connection reaches it, and it is stopped.
const MAX_READ_BYTES_PER_TURN: usize = 4 * 1024 * 1024;
/// The most of a property read, in 32-bit units: 1 KiB of a title.
const MAX_PROPERTY_LONGS: u32 = 256;
/// The most of `_NET_WM_ICON` read, in 32-bit units: 512 KiB, its icons up
/// to the largest read ([`crate::ui::icons::MAX_WINDOW_ICON_SIDE`]) at the
/// sizes apps give.
const MAX_ICON_LONGS: u32 = 128 * 1024;
/// `_MOTIF_WM_HINTS`' flag saying it sets the decorations.
const MWM_HINTS_DECORATIONS: u32 = 1 << 1;
/// The most bytes Xwayland may write to say it is ready.
const MAX_READY_BYTES: usize = 16;
/// ICCCM's `WM_STATE` of a shown window.
const NORMAL_STATE: u32 = 1;
/// X11's flag on an event a client sent with `SendEvent`.
const SENT_EVENT: u8 = 0x80;

/// How the Seat runs X11 apps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XWaylandConfig {
    /// The `Xwayland` binary, by path or found on `PATH`.
    pub binary: OsString,
    /// Where the display's socket goes: `/tmp/.X11-unix`, where X11 apps
    /// look.
    pub socket_dir: PathBuf,
}

impl Default for XWaylandConfig {
    fn default() -> Self {
        Self {
            binary: OsString::from(DEFAULT_BINARY),
            socket_dir: PathBuf::from(DEFAULT_SOCKET_DIR),
        }
    }
}

// ---- The display's socket ---------------------------------------------------

/// An X11 display's listening socket, `<dir>/X<n>`, and its lock file,
/// `.X<n>-lock`, both removed when dropped.
#[derive(Debug)]
pub struct X11Socket {
    listener: UnixListener,
    number: u32,
    socket_path: PathBuf,
    lock_path: PathBuf,
}

impl X11Socket {
    /// Binds the first free display from `:0` to `:63` in `socket_dir`,
    /// creating the directory sticky and world-writable, as X servers do,
    /// when it is missing. The lock file goes beside `socket_dir` when that
    /// is `.X11-unix`, otherwise inside it. With `user`, the socket is that
    /// user's, so apps running as them connect.
    ///
    /// # Errors
    ///
    /// When `socket_dir` is a symlink, not a directory, or another user's;
    /// when every display is taken; or when the socket can't be bound.
    pub fn bind(socket_dir: &Path, user: Option<SeatUser>) -> io::Result<Self> {
        prepare_dir(socket_dir)?;
        let lock_dir = match (socket_dir.file_name(), socket_dir.parent()) {
            (Some(name), Some(parent)) if name == ".X11-unix" => parent,
            _ => socket_dir,
        };
        for number in 0..=MAX_DISPLAY {
            let lock_path = lock_dir.join(format!(".X{number}-lock"));
            // `create_new` never follows a symlink: one planted at the
            // path counts as taken.
            let mut lock = match File::options()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&lock_path)
            {
                Ok(lock) => lock,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let socket_path = socket_dir.join(format!("X{number}"));
            let bound = writeln!(lock, "{:>10}", std::process::id())
                .and_then(|()| listen(&socket_path, user));
            match bound {
                Ok(listener) => {
                    return Ok(Self {
                        listener,
                        number,
                        socket_path,
                        lock_path,
                    });
                }
                Err(error) => {
                    let _ = fs::remove_file(&lock_path);
                    return Err(error);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("every X11 display from :0 to :{MAX_DISPLAY} is taken"),
        ))
    }

    /// The display apps name in `DISPLAY`, such as `:0`.
    #[must_use]
    pub fn display(&self) -> String {
        format!(":{}", self.number)
    }

    /// The socket's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for X11Socket {
    fn drop(&mut self) {
        // Unlinking never follows a symlink.
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Makes sure `dir` is a real directory of this user or root, creating it
/// sticky and world-writable when missing. One anybody may write to must be
/// sticky, so nobody else can unlink or replace the socket in it.
fn prepare_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_dir() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        )),
        Ok(meta) if meta.mode() & 0o002 != 0 && meta.mode() & 0o1000 == 0 => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is world-writable but not sticky", dir.display()),
        )),
        Ok(meta) => {
            let owner = meta.uid();
            if owner == 0 || owner == rustix::process::geteuid().as_raw() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} belongs to another user", dir.display()),
                ))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o1777))
        }
        Err(error) => Err(error),
    }
}

/// Binds the display's socket, replacing a stale one whose lock is gone,
/// and makes it `user`'s alone.
fn listen(path: &Path, user: Option<SeatUser>) -> io::Result<UnixListener> {
    if fs::symlink_metadata(path).is_ok() {
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    // Narrowed while it is still ours: once it is `user`'s, they could
    // replace it with a symlink, which `chmod` would follow.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    if let Some(user) = user {
        std::os::unix::fs::lchown(path, Some(user.uid), Some(user.gid))?;
    }
    Ok(listener)
}

// ---- Starting Xwayland ------------------------------------------------------

/// The Seat's X11 display, and how to start Xwayland for it.
#[derive(Debug)]
pub struct XWayland {
    socket: X11Socket,
    binary: OsString,
    user: Option<SeatUser>,
    home: PathBuf,
    runtime_dir: PathBuf,
}

impl XWayland {
    /// Starts `binary` for `socket`'s display when an app connects, as
    /// `user` when given, with `runtime_dir` as its `XDG_RUNTIME_DIR`.
    #[must_use]
    pub fn new(
        socket: X11Socket,
        binary: OsString,
        user: Option<SeatUser>,
        runtime_dir: &Path,
    ) -> Self {
        let home = if user.is_some() {
            PathBuf::from(SEAT_HOME)
        } else {
            std::env::var_os("HOME").map_or_else(|| PathBuf::from(SEAT_HOME), PathBuf::from)
        };
        Self {
            socket,
            binary,
            user,
            home,
            runtime_dir: runtime_dir.to_path_buf(),
        }
    }

    /// The display apps name in `DISPLAY`.
    #[must_use]
    pub fn display(&self) -> String {
        self.socket.display()
    }

    /// The listening socket, which the compositor watches while no
    /// Xwayland runs.
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener().as_fd()
    }

    fn listener(&self) -> &UnixListener {
        &self.socket.listener
    }

    /// Starts Xwayland for the app waiting on the socket. When it can't
    /// start, the apps waiting are turned away, so the socket doesn't wake
    /// the compositor again for them.
    pub(crate) fn start(&mut self, state: &mut State) -> Option<Server> {
        match self.spawn(state) {
            Ok(server) => {
                tracing::info!(display = %self.display(), "an X11 app connected; Xwayland starts");
                Some(server)
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    binary = %self.binary.to_string_lossy(),
                    "Xwayland couldn't start; X11 apps waiting for it are turned away"
                );
                state.x11_reset();
                self.turn_away();
                None
            }
        }
    }

    /// Accepts and closes the apps waiting on the socket, up to
    /// [`MAX_EVENTS_PER_TURN`]: an app reconnecting in a loop can't hold
    /// the compositor, and the socket wakes it again for the rest.
    pub(crate) fn turn_away(&self) {
        for _ in 0..MAX_EVENTS_PER_TURN {
            match self.listener().accept() {
                Ok((stream, _)) => drop(stream),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    fn spawn(&self, state: &mut State) -> io::Result<Server> {
        let (wayland, wayland_theirs) = UnixStream::pair()?;
        let (wm, wm_theirs) = UnixStream::pair()?;
        let (ready, ready_theirs) = UnixStream::pair()?;
        // Copies above stdio: a socket that took a free 0, 1 or 2 would be
        // replaced by `/dev/null` or stderr in Xwayland. Like the sockets,
        // they are close-on-exec but in Xwayland.
        let above_stdio = |fd: BorrowedFd<'_>| -> io::Result<OwnedFd> {
            Ok(rustix::io::fcntl_dupfd_cloexec(fd, 3)?)
        };
        let theirs = [
            above_stdio(self.listener().as_fd())?,
            above_stdio(wayland_theirs.as_fd())?,
            above_stdio(wm_theirs.as_fd())?,
            above_stdio(ready_theirs.as_fd())?,
        ];
        drop((wayland_theirs, wm_theirs, ready_theirs));
        let [listen, wayland_fd, wm_fd, ready_fd] = theirs.each_ref().map(AsRawFd::as_raw_fd);
        let mut command = Command::new(&self.binary);
        command
            .arg(self.display())
            // Headless Seats have no GPU or DMA-BUF; `-shm` skips glamor/EGL
            // probing and sends buffers straight over `wl_shm`.
            .args(["-rootless", "-terminate", "-shm"])
            .arg("-listenfd")
            .arg(listen.to_string())
            .arg("-wm")
            .arg(wm_fd.to_string())
            .arg("-displayfd")
            .arg(ready_fd.to_string())
            .env_clear()
            .env("PATH", APP_PATH)
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("WAYLAND_SOCKET", wayland_fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0);
        if let Some(user) = self.user {
            user.apply(&mut command);
        }
        spawn::inherit(&mut command, [listen, wayland_fd, wm_fd, ready_fd])?;
        let child = OwnedChild::spawn(&mut command)?;
        // Only Xwayland holds its ends now: when it exits, they close.
        drop(theirs);
        Server::start(state, Some(child), Some(ready), wayland, wm)
    }
}

// ---- A running Xwayland -----------------------------------------------------

/// Why an Xwayland was let go.
#[derive(Debug)]
pub(crate) struct Stopped {
    why: String,
    /// It never got as far as serving its window manager.
    failed_start: bool,
}

impl Stopped {
    fn new(why: impl Into<String>, failed_start: bool) -> Self {
        Self {
            why: why.into(),
            failed_start,
        }
    }

    pub(crate) const fn failed_start(&self) -> bool {
        self.failed_start
    }
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

/// An Xwayland: started, connecting, or serving X11 apps.
#[derive(Debug)]
pub(crate) struct Server {
    /// Killed and collected when dropped; `None` for one started
    /// elsewhere.
    #[expect(dead_code, reason = "held for its drop, which stops Xwayland")]
    child: Option<OwnedChild>,
    /// Set when its Wayland connection closes.
    gone: Arc<AtomicBool>,
    /// When it must be serving its window manager.
    deadline: Instant,
    phase: Phase,
}

#[derive(Debug)]
enum Phase {
    /// Waiting for it to write its display number.
    Starting {
        ready: UnixStream,
        said: Vec<u8>,
        wm: UnixStream,
    },
    /// Reading its setup on the window manager's connection.
    Connecting {
        wm: UnixStream,
        connect: Box<Connect>,
    },
    /// Serving X11 apps.
    Running(Box<Xwm>),
}

impl Phase {
    /// Sends the window manager's setup request; the reply is read as it
    /// arrives.
    fn connect(wm: UnixStream) -> io::Result<Self> {
        let (connect, request) = Connect::with_authorization(Vec::new(), Vec::new());
        // A few bytes into a new connection: they fit at once.
        (&wm).write_all(&request)?;
        wm.set_nonblocking(true)?;
        Ok(Self::Connecting {
            wm,
            connect: Box::new(connect),
        })
    }
}

impl Server {
    /// Serves the Xwayland whose Wayland connection is `wayland` and whose
    /// window manager's connection is `wm`. With `ready`, it is still
    /// starting and says when it is ready there; without, it is ready.
    pub(crate) fn start(
        state: &mut State,
        child: Option<OwnedChild>,
        ready: Option<UnixStream>,
        wayland: UnixStream,
        wm: UnixStream,
    ) -> io::Result<Self> {
        let gone = Arc::new(AtomicBool::new(false));
        state.x11_connect(wayland, Arc::clone(&gone))?;
        let phase = match ready {
            Some(ready) => ready.set_nonblocking(true).map(|()| Phase::Starting {
                ready,
                said: Vec::new(),
                wm,
            }),
            None => Phase::connect(wm),
        };
        match phase {
            Ok(phase) => Ok(Self {
                child,
                gone,
                deadline: Instant::now() + START_TIMEOUT,
                phase,
            }),
            Err(error) => {
                state.x11_reset();
                Err(error)
            }
        }
    }

    /// What the compositor watches: the readiness socket, then the window
    /// manager's connection.
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        match &self.phase {
            Phase::Starting { ready, .. } => ready.as_fd(),
            Phase::Connecting { wm, .. } => wm.as_fd(),
            Phase::Running(xwm) => xwm.as_fd(),
        }
    }

    /// When the compositor must look again without the socket waking it:
    /// the start's deadline, or now for events already read.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        match &self.phase {
            Phase::Starting { .. } | Phase::Connecting { .. } => Some(self.deadline),
            Phase::Running(xwm) => xwm.stash.is_some().then(Instant::now),
        }
    }

    const fn running(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
    }

    /// Moves the start along, or hands the X server's events to the window
    /// manager; `readable` says the watched socket woke the compositor.
    ///
    /// # Errors
    ///
    /// When Xwayland stopped, or must be stopped.
    pub(crate) fn pump(mut self, readable: bool, state: &mut State) -> Result<Self, Stopped> {
        let running = self.running();
        if self.gone.load(Ordering::Relaxed) {
            return Err(Stopped::new("its Wayland connection closed", !running));
        }
        if !running && Instant::now() >= self.deadline {
            return Err(Stopped::new("it didn't start in time", true));
        }
        self.phase = match self.phase {
            Phase::Starting { ready, said, wm } if readable => read_ready(ready, said, wm)?,
            Phase::Connecting { wm, connect } if readable => read_setup(wm, connect, state)?,
            Phase::Running(mut xwm) => {
                if readable || xwm.stash.is_some() {
                    xwm.dispatch(state)
                        .map_err(|error| Stopped::new(error.to_string(), false))?;
                }
                Phase::Running(xwm)
            }
            phase => phase,
        };
        Ok(self)
    }

    /// Sends the X server what the shell asked of it.
    ///
    /// # Errors
    ///
    /// When the X server is gone or stopped answering.
    pub(crate) fn apply(&mut self, state: &mut State) -> Result<(), Stopped> {
        let requests = state.take_x11_requests();
        let Phase::Running(xwm) = &mut self.phase else {
            return Ok(());
        };
        if requests.is_empty() {
            return Ok(());
        }
        xwm.apply(requests)
            .map_err(|error| Stopped::new(error.to_string(), false))
    }
}

/// Reads what Xwayland says on its readiness socket: its display number
/// and a newline once ready.
fn read_ready(ready: UnixStream, mut said: Vec<u8>, wm: UnixStream) -> Result<Phase, Stopped> {
    let mut chunk = [0; MAX_READY_BYTES];
    loop {
        match (&ready).read(&mut chunk) {
            Ok(0) => return Err(Stopped::new("it exited before it was ready", true)),
            Ok(read) => {
                said.extend_from_slice(&chunk[..read]);
                if said.contains(&b'\n') {
                    tracing::debug!(display = %String::from_utf8_lossy(&said).trim(), "Xwayland is ready");
                    return Phase::connect(wm).map_err(|error| {
                        Stopped::new(
                            format!("its window manager couldn't connect: {error}"),
                            true,
                        )
                    });
                }
                if said.len() > MAX_READY_BYTES {
                    return Err(Stopped::new("it said something else than ready", true));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Phase::Starting { ready, said, wm });
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Stopped::new(error.to_string(), true)),
        }
    }
}

/// Reads the X server's setup as it arrives, then starts the window
/// manager.
fn read_setup(
    wm: UnixStream,
    mut connect: Box<Connect>,
    state: &mut State,
) -> Result<Phase, Stopped> {
    let failed = |why: String| Stopped::new(why, true);
    loop {
        match (&wm).read(connect.buffer()) {
            Ok(0) => {
                return Err(failed(
                    "it closed its window manager's connection".to_owned(),
                ));
            }
            Ok(read) => {
                if connect.advance(read) {
                    let setup = connect
                        .into_setup()
                        .map_err(|error| failed(error.to_string()))?;
                    let xwm =
                        Xwm::new(wm, setup, state).map_err(|error| failed(error.to_string()))?;
                    return Ok(Phase::Running(Box::new(xwm)));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Phase::Connecting { wm, connect });
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(failed(error.to_string())),
        }
    }
}

// ---- The window manager -----------------------------------------------------

/// Why the window manager gave up on its X server.
#[derive(Debug, Error)]
enum XwmError {
    #[error("the X server's connection failed: {0}")]
    Connection(#[from] ConnectionError),
    #[error("the X server's setup was refused: {0}")]
    Connect(#[from] ConnectError),
    #[error("the X server refused the window manager: {0}")]
    Reply(#[from] ReplyError),
    #[error("the X server ran out of window ids: {0}")]
    Id(#[from] ReplyOrIdError),
    #[error("the X server has no screen")]
    NoScreen,
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_STATE,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_ICON,
        _MOTIF_WM_HINTS,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_MENU,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_ACTIVE_WINDOW,
        _NET_SUPPORTING_WM_CHECK,
        _NET_SUPPORTED,
        UTF8_STRING,
        WL_SURFACE_ID,
        WM_S0,
    }
}

/// The window manager's connection. Each turn of the compositor's loop
/// may wait on the X server at most [`REPLY_TIMEOUT`] in all, however the
/// waits add up, and read at most [`MAX_READ_BYTES_PER_TURN`]: an X server
/// that answers a byte at a time, or floods the connection, is given up on
/// rather than holding the desktop.
#[derive(Debug)]
struct WmStream {
    stream: DefaultStream,
    /// When this turn's waiting ends.
    deadline: Cell<Instant>,
    /// What this turn read so far.
    read_bytes: Cell<usize>,
}

impl WmStream {
    fn new(stream: DefaultStream) -> Self {
        Self {
            stream,
            deadline: Cell::new(Instant::now() + REPLY_TIMEOUT),
            read_bytes: Cell::new(0),
        }
    }

    /// Starts a turn of the compositor's loop.
    fn start_turn(&self) {
        self.deadline.set(Instant::now() + REPLY_TIMEOUT);
        self.read_bytes.set(0);
    }

    /// How long this turn may still wait.
    fn time_left(&self) -> io::Result<Duration> {
        let left = self
            .deadline
            .get()
            .saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the X server stopped answering",
            ));
        }
        Ok(left)
    }
}

impl Stream for WmStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::IN;
        }
        if mode.writable() {
            flags |= PollFlags::OUT;
        }
        loop {
            let left = self.time_left()?;
            let timeout = Timespec {
                tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let mut fds = [PollFd::new(&self.stream, flags)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => {}
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.time_left()?;
        let read_bytes = self.read_bytes.get();
        let room = MAX_READ_BYTES_PER_TURN.saturating_sub(read_bytes);
        if room == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the X server flooded its window manager",
            ));
        }
        let len = buf.len().min(room);
        let read = self.stream.read(&mut buf[..len], fd_storage)?;
        self.read_bytes.set(read_bytes + read);
        Ok(read)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.time_left()?;
        self.stream.write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[io::IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.time_left()?;
        self.stream.write_vectored(bufs, fds)
    }
}

type PropertyCookie<'a> = Cookie<'a, RustConnection<WmStream>, GetPropertyReply>;

/// The X11 window manager: redirects the root window's children, so every
/// top-level window asks it before it maps or moves, and pairs them with
/// the compositor's windows.
#[derive(Debug)]
struct Xwm {
    conn: RustConnection<WmStream>,
    root: u32,
    /// The EWMH `_NET_SUPPORTING_WM_CHECK` window.
    check: u32,
    atoms: Atoms,
    /// An event read but not handled yet.
    stash: Option<Event>,
}

impl Xwm {
    /// Takes over the root window of the X server on `stream`, which sent
    /// `setup`.
    fn new(stream: UnixStream, setup: Setup, state: &mut State) -> Result<Self, XwmError> {
        let (stream, _) = DefaultStream::from_unix_stream(stream).map_err(ConnectionError::from)?;
        let conn = RustConnection::for_connected_stream(WmStream::new(stream), setup)?;
        let root = conn.setup().roots.first().ok_or(XwmError::NoScreen)?.root;
        let atoms = Atoms::new(&conn)?.reply()?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        // Top-level windows draw offscreen, into the surfaces Xwayland
        // hands the compositor.
        composite::query_version(&conn, 0, 4)?.reply()?;
        composite::redirect_subwindows(&conn, root, composite::Redirect::MANUAL)?.check()?;
        // The window manager's own connection doesn't keep Xwayland running
        // past its last app (`-terminate`). An X server without XFixes 6
        // has no such mode, and lives on.
        let xfixes = match xfixes::query_version(&conn, 6, 0) {
            Ok(cookie) => Some(cookie.reply()?),
            Err(ConnectionError::UnsupportedExtension) => None,
            Err(error) => return Err(error.into()),
        };
        if xfixes.is_some_and(|version| version.major_version >= 6) {
            xfixes::set_client_disconnect_mode(&conn, xfixes::ClientDisconnectFlags::TERMINATE)?
                .check()?;
        }
        let check = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            check,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )?;
        for window in [root, check] {
            conn.change_property32(
                PropMode::REPLACE,
                window,
                atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW,
                &[check],
            )?;
        }
        conn.change_property8(
            PropMode::REPLACE,
            check,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            b"hotseat",
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_SUPPORTED,
            AtomEnum::ATOM,
            &[
                atoms._NET_SUPPORTED,
                atoms._NET_SUPPORTING_WM_CHECK,
                atoms._NET_ACTIVE_WINDOW,
                atoms._NET_WM_NAME,
                atoms._NET_WM_STATE,
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                atoms._NET_WM_STATE_HIDDEN,
                atoms._NET_WM_STATE_FULLSCREEN,
                atoms._NET_WM_ICON,
                atoms._NET_WM_WINDOW_TYPE,
                atoms._NET_WM_WINDOW_TYPE_NORMAL,
                atoms._NET_WM_WINDOW_TYPE_DIALOG,
                atoms._NET_WM_WINDOW_TYPE_UTILITY,
                atoms._NET_WM_WINDOW_TYPE_MENU,
                atoms._NET_WM_WINDOW_TYPE_POPUP_MENU,
                atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
                atoms._NET_WM_WINDOW_TYPE_TOOLTIP,
            ],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW,
            &[NONE],
        )?;
        // Last: owning `WM_S0` tells Xwayland its window manager is ready,
        // and only then does it take apps from its listening socket, so
        // every window they make is redirected.
        conn.set_selection_owner(check, atoms.WM_S0, CURRENT_TIME)?
            .check()?;
        let mut xwm = Self {
            conn,
            root,
            check,
            atoms,
            stash: None,
        };
        // Events that came with the replies are handled now: the socket
        // won't wake the compositor for them.
        xwm.dispatch(state)?;
        tracing::info!("the X11 window manager is running");
        Ok(xwm)
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        self.conn.stream().stream.as_fd()
    }

    /// Handles the events the X server sent, up to
    /// [`MAX_EVENTS_PER_TURN`].
    fn dispatch(&mut self, state: &mut State) -> Result<(), XwmError> {
        self.conn.stream().start_turn();
        for _ in 0..MAX_EVENTS_PER_TURN {
            let event = if let Some(event) = self.stash.take() {
                event
            } else if let Some(event) = self.conn.poll_for_event()? {
                event
            } else {
                break;
            };
            self.handle(event, state)?;
        }
        self.end_turn()
    }

    /// Sends what this turn asked, then keeps an event that waits: one
    /// read while writing, or past [`MAX_EVENTS_PER_TURN`]. The socket
    /// won't wake the compositor for it, so the next turn comes back for it
    /// at once.
    fn end_turn(&mut self) -> Result<(), XwmError> {
        self.conn.flush()?;
        if self.stash.is_none() {
            self.stash = self.conn.poll_for_event()?;
        }
        Ok(())
    }

    fn handle(&self, event: Event, state: &mut State) -> Result<(), XwmError> {
        match event {
            Event::CreateNotify(event) => {
                if event.parent != self.root || event.window == self.check {
                    return Ok(());
                }
                let rect = rect(event.x, event.y, event.width, event.height);
                if state.x11_created(event.window, event.override_redirect, rect)
                    && !event.override_redirect
                {
                    self.conn.change_window_attributes(
                        event.window,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                    )?;
                }
            }
            Event::DestroyNotify(event) => state.x11_destroyed(event.window),
            Event::MapRequest(event) => {
                if !state.x11_tracks(event.window) {
                    return Ok(());
                }
                let properties = self.properties(event.window)?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    event.window,
                    self.atoms.WM_STATE,
                    self.atoms.WM_STATE,
                    &[NORMAL_STATE, NONE],
                )?;
                self.conn.map_window(event.window)?;
                state.x11_map_request(event.window, properties);
            }
            Event::MapNotify(event) => state.x11_mapped(event.window),
            Event::UnmapNotify(event) => state.x11_unmapped(event.window),
            Event::ConfigureRequest(event) => {
                if !state.x11_tracks(event.window) {
                    self.conn.configure_window(
                        event.window,
                        &ConfigureWindowAux::from_configure_request(&event),
                    )?;
                    return Ok(());
                }
                let asked = |flag: ConfigWindow, value: i32| {
                    event.value_mask.contains(flag).then_some(value)
                };
                state.x11_configure_request(
                    event.window,
                    (
                        asked(ConfigWindow::X, i32::from(event.x)),
                        asked(ConfigWindow::Y, i32::from(event.y)),
                    ),
                    (
                        asked(ConfigWindow::WIDTH, i32::from(event.width)),
                        asked(ConfigWindow::HEIGHT, i32::from(event.height)),
                    ),
                );
            }
            Event::ConfigureNotify(event) => state.x11_moved(
                event.window,
                rect(event.x, event.y, event.width, event.height),
            ),
            Event::PropertyNotify(event) => {
                if state.x11_tracks(event.window) {
                    self.property_changed(event.window, event.atom, state)?;
                }
            }
            Event::ClientMessage(event) => self.client_message(&event, state),
            Event::Error(error) => {
                // A window gone before its request arrived, mostly.
                tracing::debug!(?error, "the X server refused a window manager request");
            }
            _ => {}
        }
        Ok(())
    }

    fn property_changed(&self, window: u32, atom: u32, state: &mut State) -> Result<(), XwmError> {
        if atom == self.atoms._NET_WM_NAME || atom == u32::from(AtomEnum::WM_NAME) {
            let title = self.read_title(window)?;
            state.x11_set_title(window, title);
        } else if atom == u32::from(AtomEnum::WM_CLASS) {
            let app_id = app_id(property(self.get(window, AtomEnum::WM_CLASS.into())?)?);
            state.x11_set_app_id(window, app_id);
        } else if atom == self.atoms.WM_PROTOCOLS {
            let protocols = property(self.get(window, self.atoms.WM_PROTOCOLS)?)?;
            let delete = self.takes_delete(protocols.as_ref());
            state.x11_set_delete(window, delete);
        } else if atom == self.atoms._MOTIF_WM_HINTS {
            let hints = property(self.get(window, self.atoms._MOTIF_WM_HINTS)?)?;
            state.x11_set_decorated(window, motif_decorated(&values32(hints.as_ref())));
        } else if atom == self.atoms._NET_WM_ICON {
            let icon = property(self.get_icon(window)?)?;
            state.x11_set_icon(window, net_wm_icon(&values32(icon.as_ref())));
        }
        Ok(())
    }

    fn client_message(&self, event: &ClientMessageEvent, state: &mut State) {
        if event.format != 32 {
            return;
        }
        let data = event.data.as_data32();
        if event.type_ == self.atoms.WL_SURFACE_ID {
            // Only the X server itself pairs windows with surfaces: another
            // X11 app's `SendEvent` is refused.
            if event.response_type & SENT_EVENT == 0 {
                state.x11_surface_id(event.window, data[0]);
            }
        } else if event.type_ == self.atoms._NET_WM_STATE {
            // `_NET_WM_STATE_REMOVE`, `_ADD` or `_TOGGLE`.
            let wanted = match data[0] {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            };
            let names = |atoms: &[u32]| atoms.contains(&data[1]) || atoms.contains(&data[2]);
            if names(&[
                self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            ]) {
                state.x11_maximize(event.window, wanted);
            }
            if names(&[self.atoms._NET_WM_STATE_FULLSCREEN]) {
                state.x11_fullscreen(event.window, wanted);
            }
        }
    }

    /// A window's properties, read together.
    fn properties(&self, window: u32) -> Result<X11Properties, XwmError> {
        let net_name = self.get(window, self.atoms._NET_WM_NAME)?;
        let name = self.get(window, AtomEnum::WM_NAME.into())?;
        let class = self.get(window, AtomEnum::WM_CLASS.into())?;
        let protocols = self.get(window, self.atoms.WM_PROTOCOLS)?;
        let kind = self.get(window, self.atoms._NET_WM_WINDOW_TYPE)?;
        let net_state = self.get(window, self.atoms._NET_WM_STATE)?;
        let hints = self.get(window, self.atoms._MOTIF_WM_HINTS)?;
        let icon = self.get_icon(window)?;
        let title = title(property(net_name)?, property(name)?);
        Ok(X11Properties {
            title,
            app_id: app_id(property(class)?),
            delete: self.takes_delete(property(protocols)?.as_ref()),
            window_type: self.window_type(property(kind)?.as_ref()),
            fullscreen: values32(property(net_state)?.as_ref())
                .contains(&self.atoms._NET_WM_STATE_FULLSCREEN),
            decorated: motif_decorated(&values32(property(hints)?.as_ref())),
            icon: net_wm_icon(&values32(property(icon)?.as_ref())),
        })
    }

    fn read_title(&self, window: u32) -> Result<String, XwmError> {
        let net_name = self.get(window, self.atoms._NET_WM_NAME)?;
        let name = self.get(window, AtomEnum::WM_NAME.into())?;
        Ok(title(property(net_name)?, property(name)?))
    }

    fn get(&self, window: u32, property: u32) -> Result<PropertyCookie<'_>, ConnectionError> {
        self.conn.get_property(
            false,
            window,
            property,
            AtomEnum::ANY,
            0,
            MAX_PROPERTY_LONGS,
        )
    }

    /// `_NET_WM_ICON`, as much as [`MAX_ICON_LONGS`] of it.
    fn get_icon(&self, window: u32) -> Result<PropertyCookie<'_>, ConnectionError> {
        self.conn.get_property(
            false,
            window,
            self.atoms._NET_WM_ICON,
            AtomEnum::CARDINAL,
            0,
            MAX_ICON_LONGS,
        )
    }

    fn takes_delete(&self, protocols: Option<&GetPropertyReply>) -> bool {
        protocols
            .and_then(GetPropertyReply::value32)
            .is_some_and(|mut atoms| atoms.any(|atom| atom == self.atoms.WM_DELETE_WINDOW))
    }

    /// What `_NET_WM_WINDOW_TYPE` makes a window: a menu or a tooltip
    /// shows unframed.
    fn window_type(&self, kind: Option<&GetPropertyReply>) -> X11WindowType {
        let popups = [
            self.atoms._NET_WM_WINDOW_TYPE_MENU,
            self.atoms._NET_WM_WINDOW_TYPE_POPUP_MENU,
            self.atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
            self.atoms._NET_WM_WINDOW_TYPE_TOOLTIP,
        ];
        let popup = kind
            .and_then(GetPropertyReply::value32)
            .and_then(|mut kinds| kinds.next())
            .is_some_and(|kind| popups.contains(&kind));
        if popup {
            X11WindowType::Popup
        } else {
            X11WindowType::Normal
        }
    }

    /// Sends the X server what the shell asked of it.
    fn apply(&mut self, requests: Vec<X11Request>) -> Result<(), XwmError> {
        self.conn.stream().start_turn();
        for request in requests {
            self.send(request)?;
        }
        self.end_turn()
    }

    fn send(&self, request: X11Request) -> Result<(), XwmError> {
        let atoms = self.atoms;
        {
            match request {
                X11Request::Configure { window, rect } => {
                    self.conn.configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .x(rect.x())
                            .y(rect.y())
                            .width(rect.width().unsigned_abs())
                            .height(rect.height().unsigned_abs())
                            .border_width(0),
                    )?;
                }
                X11Request::Notify { window, rect } => {
                    self.conn.send_event(
                        false,
                        window,
                        EventMask::STRUCTURE_NOTIFY,
                        configure_notify(window, rect),
                    )?;
                }
                X11Request::Focus(Some(window)) => {
                    self.conn
                        .set_input_focus(InputFocus::POINTER_ROOT, window, CURRENT_TIME)?;
                    self.conn.configure_window(
                        window,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    )?;
                    self.conn.change_property32(
                        PropMode::REPLACE,
                        self.root,
                        atoms._NET_ACTIVE_WINDOW,
                        AtomEnum::WINDOW,
                        &[window],
                    )?;
                }
                X11Request::Focus(None) => {
                    self.conn
                        .set_input_focus(InputFocus::POINTER_ROOT, NONE, CURRENT_TIME)?;
                    self.conn.change_property32(
                        PropMode::REPLACE,
                        self.root,
                        atoms._NET_ACTIVE_WINDOW,
                        AtomEnum::WINDOW,
                        &[NONE],
                    )?;
                }
                X11Request::Close {
                    window,
                    delete: true,
                } => {
                    let message = ClientMessageEvent::new(
                        32,
                        window,
                        atoms.WM_PROTOCOLS,
                        [atoms.WM_DELETE_WINDOW, CURRENT_TIME, 0, 0, 0],
                    );
                    self.conn
                        .send_event(false, window, EventMask::NO_EVENT, message)?;
                }
                X11Request::Close {
                    window,
                    delete: false,
                } => {
                    self.conn.destroy_window(window)?;
                }
                X11Request::NetState {
                    window,
                    maximized,
                    fullscreen,
                    hidden,
                } => {
                    let maximized = [
                        atoms._NET_WM_STATE_MAXIMIZED_VERT,
                        atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                    ]
                    .into_iter()
                    .filter(|_| maximized);
                    let fullscreen = [atoms._NET_WM_STATE_FULLSCREEN]
                        .into_iter()
                        .filter(|_| fullscreen);
                    let hidden = [atoms._NET_WM_STATE_HIDDEN].into_iter().filter(|_| hidden);
                    let states: Vec<u32> = maximized.chain(fullscreen).chain(hidden).collect();
                    self.conn.change_property32(
                        PropMode::REPLACE,
                        window,
                        atoms._NET_WM_STATE,
                        AtomEnum::ATOM,
                        &states,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// A property's value; `None` when its window is gone.
fn property(cookie: PropertyCookie<'_>) -> Result<Option<GetPropertyReply>, XwmError> {
    match cookie.reply() {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(ReplyError::ConnectionError(error)) => Err(error.into()),
    }
}

/// ICCCM's synthetic `ConfigureNotify`, telling `window` it is at `rect`.
fn configure_notify(window: u32, rect: Rect) -> ConfigureNotifyEvent {
    let short = |value: i32| {
        i16::try_from(value.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).unwrap_or_default()
    };
    let side = |value: i32| u16::try_from(value).unwrap_or(u16::MAX);
    ConfigureNotifyEvent {
        response_type: x11rb::protocol::xproto::CONFIGURE_NOTIFY_EVENT,
        sequence: 0,
        event: window,
        window,
        above_sibling: NONE,
        x: short(rect.x()),
        y: short(rect.y()),
        width: side(rect.width()),
        height: side(rect.height()),
        border_width: 0,
        override_redirect: false,
    }
}

/// An X11 window's rectangle, each side at least 1.
fn rect(x: i16, y: i16, width: u16, height: u16) -> Rect {
    Rect::new_clamped(
        i32::from(x),
        i32::from(y),
        i32::from(width).max(1),
        i32::from(height).max(1),
    )
}

/// A window's title: `_NET_WM_NAME` in UTF-8, or `WM_NAME`, in Latin-1
/// when it is a `STRING`.
fn title(net_name: Option<GetPropertyReply>, name: Option<GetPropertyReply>) -> String {
    if let Some(net_name) = net_name.filter(|reply| reply.format == 8 && !reply.value.is_empty()) {
        return String::from_utf8_lossy(&net_name.value).into_owned();
    }
    match name.filter(|reply| reply.format == 8) {
        Some(name) if name.type_ == u32::from(AtomEnum::STRING) => {
            name.value.iter().copied().map(char::from).collect()
        }
        Some(name) => String::from_utf8_lossy(&name.value).into_owned(),
        None => String::new(),
    }
}

/// A 32-bit property's values, none when it is gone or of another format.
fn values32(reply: Option<&GetPropertyReply>) -> Vec<u32> {
    reply
        .and_then(GetPropertyReply::value32)
        .map(Iterator::collect)
        .unwrap_or_default()
}

/// Whether the shell frames a window by its `_MOTIF_WM_HINTS`: `flags`,
/// `functions`, `decorations` and more. Not when its flags say it sets the
/// decorations (`MWM_HINTS_DECORATIONS`) and it sets none: its app draws
/// its own frame.
fn motif_decorated(hints: &[u32]) -> bool {
    !matches!(hints, [flags, _, 0, ..] if flags & MWM_HINTS_DECORATIONS != 0)
}

/// The icon to show of those `_NET_WM_ICON` holds, each a width, a height
/// and that many pixels in turn ([`icons::best_window_icon`]), made no
/// larger than an app's icon is kept. Reading stops at the first that
/// doesn't fit what is left.
fn net_wm_icon(values: &[u32]) -> Option<Arc<Pixmap>> {
    let mut found = Vec::new();
    let mut rest = values;
    while let [width, height, pixels @ ..] = rest {
        let Ok(count) = usize::try_from(u64::from(*width) * u64::from(*height)) else {
            break;
        };
        if count == 0 || count > pixels.len() {
            break;
        }
        let (icon, after) = pixels.split_at(count);
        found.push(((*width).max(*height), (*width, *height, icon)));
        rest = after;
    }
    let (width, height, pixels) = icons::best_window_icon(found)?;
    icons::shrink(icons::argb_icon(width, height, pixels)?).map(Arc::new)
}

/// A window's app id: `WM_CLASS`'s class, or its instance without one.
fn app_id(class: Option<GetPropertyReply>) -> String {
    let Some(class) = class.filter(|reply| reply.format == 8) else {
        return String::new();
    };
    let mut parts = class
        .value
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty());
    let instance = parts.next();
    parts
        .next()
        .or(instance)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod fake_server;
#[cfg(test)]
mod tests;
