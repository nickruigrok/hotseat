//! What `hotseat-guest` does as PID 1 inside a Seat's VM: mounts the
//! pseudo-filesystems and the system directories' writable layers, reaps
//! orphaned processes, powers the VM off on shutdown, and starts apps as
//! the unprivileged `seat` user, in the app container when there is one
//! ([`crate::contain`]).
//!
//! The PID 1 duties are Linux-only. [`SeatUser`], [`AppLauncher`],
//! [`OwnedChild`] and [`reap_zombies`] work on any Unix, so a guest run by
//! hand for development starts apps as itself.

use std::ffi::{CStr, OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, fchown};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hotseat_proto::is_time_zone_name;
use rustix::fs::{CWD, FileType, Mode, OFlags, RawMode, fchmod, fstat, mkdirat, openat};
use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, wait};

use crate::contain::SpawnRequest;
use crate::files_app::{HOME_SKELETON, home_folders};
use crate::time_zone::{LOCALTIME, ZONE_DATABASE};

/// The unprivileged account apps run as.
pub const SEAT_USER: &str = "seat";
/// The account's home, where its browser profile lives.
pub const SEAT_HOME: &str = "/home/seat";
pub(crate) use crate::apps::APP_PATH;
/// The mode a home directory is made with.
const DIR_MODE: RawMode = 0o755;
/// The apps' session bus's socket in the runtime directory.
pub const SESSION_BUS: &str = "bus";
/// Where AT-SPI2 installs the accessibility registry's service, which the
/// bus starts when it is first asked for.
const ACCESSIBILITY_SERVICES: &str = "/usr/share/dbus-1/accessibility-services";

/// A user and group id to run apps as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeatUser {
    /// User id.
    pub uid: u32,
    /// Primary group id.
    pub gid: u32,
}

impl SeatUser {
    /// The account `name` in `passwd`, which has `/etc/passwd`'s format.
    #[must_use]
    pub fn lookup(passwd: &str, name: &str) -> Option<Self> {
        passwd.lines().find_map(|line| {
            let mut fields = line.split(':');
            if fields.next()? != name {
                return None;
            }
            let _password = fields.next()?;
            let uid = fields.next()?.parse().ok()?;
            let gid = fields.next()?.parse().ok()?;
            Some(Self { uid, gid })
        })
    }

    /// The `seat` account, when the guest runs as root and the image has
    /// one; `None` otherwise, and apps then run as the guest's own user.
    #[must_use]
    pub fn from_system() -> Option<Self> {
        if !rustix::process::getuid().is_root() {
            return None;
        }
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        let user = Self::lookup(&passwd, SEAT_USER);
        if user.is_none() {
            tracing::warn!("the image has no `seat` user; apps run as root");
        }
        user
    }

    /// Makes `command` run as this user, with no supplementary groups,
    /// unable ever to gain privileges and under the same seccomp filter as
    /// the app container: it starts outside the container, where neither
    /// setuid `sudo` nor an uncontained helper may raise it or reach vsock.
    pub fn apply(self, command: &mut Command) {
        command.uid(self.uid).gid(self.gid);
        #[cfg(target_os = "linux")]
        crate::contain::confine_unprivileged(command);
    }
}

/// The home apps run with: [`SEAT_HOME`] for the `seat` user, the
/// guest's own `HOME` otherwise.
#[must_use]
pub fn seat_home(user: Option<SeatUser>) -> PathBuf {
    if user.is_some() {
        PathBuf::from(SEAT_HOME)
    } else {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from(SEAT_HOME), PathBuf::from)
    }
}

/// Makes [`SEAT_HOME`] and its own folders, those of the image's home
/// skeleton ([`HOME_SKELETON`]), the `seat` user's to write, when the guest
/// runs as root and apps run as `user`.
///
/// A root file system shared from the host by an unprivileged user, as
/// libkrun's is, can show the home owned by root and refuse to change
/// that; the browser, which keeps its profile there, then can't start. A
/// home that stays someone else's is replaced by an empty one in memory,
/// for the life of the Seat, unless the home is a mount point of its own,
/// such as the data disk's home ([`DATA_DIR`]): an empty home in memory
/// would hide what the person kept there. Run it after the data disk is
/// mounted. A failure is logged: the Seat still draws.
pub fn ensure_seat_home(user: Option<SeatUser>) {
    let Some(user) = user else {
        return;
    };
    if !rustix::process::getuid().is_root() {
        return;
    }
    #[cfg(target_os = "linux")]
    let mounted = is_mounted(SEAT_HOME);
    #[cfg(not(target_os = "linux"))]
    let mounted = false;
    let folders = home_folders(Path::new(HOME_SKELETON));
    match prepare_home(
        Path::new(SEAT_HOME),
        (user, &folders),
        !mounted,
        mount_memory_home,
    ) {
        Ok(()) => {}
        Err(error) if mounted => {
            tracing::error!(%error, home = SEAT_HOME, "the Seat's mounted home isn't writable by its user");
        }
        Err(error) => {
            tracing::warn!(%error, home = SEAT_HOME, "the Seat's home isn't writable by its user");
        }
    }
}

/// Makes `home` and its own `folders`, by name, `user`'s: by changing
/// their owner and mode, or, when `home`'s owner can't be changed and
/// `allow_replace` holds, through `replace`, which puts an empty directory
/// over it.
///
/// `user` may write to `home`, so anything in it may be a trap: each folder
/// is opened from `home`'s descriptor without following a symbolic link,
/// and owner and mode change only on the descriptors, never by path, so
/// root never hands `user` a directory a link points to.
fn prepare_home(
    home: &Path,
    (user, folders): (SeatUser, &[OsString]),
    allow_replace: bool,
    replace: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut home_fd = open_home(home)?;
    if !make_owned(&home_fd, user)? {
        if !allow_replace {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the home's owner can't change",
            ));
        }
        replace(home)?;
        home_fd = open_home(home)?;
        if !make_owned(&home_fd, user)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the replaced home's owner can't change",
            ));
        }
    }
    for name in folders {
        let name = name.as_os_str();
        let shown = name.to_string_lossy();
        match mkdirat(&home_fd, name, Mode::from_raw_mode(DIR_MODE)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
        let folder_fd = match open_dir_nofollow(&home_fd, name) {
            Ok(fd) => fd,
            Err(errno @ (Errno::LOOP | Errno::NOTDIR | Errno::MLINK)) => {
                tracing::warn!(home = %home.display(), name = %shown, "a folder of the home is not a directory; it stays as it is");
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "the home's `{shown}` is a symbolic link or no directory: {}",
                        io::Error::from(errno)
                    ),
                ));
            }
            Err(errno) => return Err(errno.into()),
        };
        if !make_owned(&folder_fd, user)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("the home's `{shown}` owner can't change"),
            ));
        }
    }
    Ok(())
}

/// Opens the directory `home`, making it if it's missing and refusing a
/// symbolic link in its place. Opening before `mkdirat` avoids `EROFS`
/// when `home` is mounted under a read-only parent such as Firecracker's
/// squashfs root.
fn open_home(home: &Path) -> io::Result<OwnedFd> {
    match open_dir_nofollow(CWD, home) {
        Ok(fd) => return Ok(fd),
        Err(Errno::NOENT) => {}
        Err(errno) => return Err(errno.into()),
    }
    if let Some(parent) = home.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match mkdirat(CWD, home, Mode::from_raw_mode(DIR_MODE)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(errno) => return Err(errno.into()),
    }
    open_dir_nofollow(CWD, home).map_err(io::Error::from)
}

/// Opens the directory `path` names in `dir`, refusing a symbolic link.
fn open_dir_nofollow(dir: impl AsFd, path: impl rustix::path::Arg) -> Result<OwnedFd, Errno> {
    openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Makes the open directory `dir` `user`'s, with its owner's read, write
/// and search bits; whether it is writable and owned by `user` now.
fn make_owned(dir: &OwnedFd, user: SeatUser) -> io::Result<bool> {
    let mut stat = fstat(dir)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    // On a read-only root (shared virtiofs or squashfs without a data disk),
    // `/home/seat` may already match `user.uid` and `0755`, so check the
    // mount's flags before accepting it and let `prepare_home` mount a
    // writable `tmpfs` over it.
    #[cfg(target_os = "linux")]
    if rustix::fs::fstatvfs(dir)?
        .f_flag
        .contains(rustix::fs::StatVfsMountFlags::RDONLY)
    {
        return Ok(false);
    }
    if stat.st_uid != user.uid {
        if let Err(error) = fchown(dir, Some(user.uid), Some(user.gid)) {
            tracing::debug!(%error, "a home directory's owner can't change");
            return Ok(false);
        }
        stat = fstat(dir)?;
        if stat.st_uid != user.uid {
            return Ok(false);
        }
    }
    // Unconditionally `fchmod` (not only when bits are missing): on a
    // host-enforced read-only virtiofs mount (`PassthroughFsRo`), the guest
    // kernel mounts `/` `rw` and `fuse_kstatfs` carries no `ST_RDONLY` flag,
    // so `fchmod` is what hits `FUSE_SETATTR` and surfaces `EROFS`.
    let mode = Mode::from_raw_mode(stat.st_mode);
    match fchmod(dir, mode | Mode::RWXU) {
        Ok(()) => Ok(true),
        Err(Errno::ROFS) => Ok(false),
        Err(errno) => Err(errno.into()),
    }
}

/// Mounts an empty file system in memory over `home`.
#[cfg(target_os = "linux")]
fn mount_memory_home(home: &Path) -> io::Result<()> {
    use rustix::mount::{MountFlags, mount};
    mount(
        "tmpfs",
        home,
        "tmpfs",
        MountFlags::NOSUID.union(MountFlags::NODEV),
        c"mode=0755",
    )
    .map_err(io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn mount_memory_home(_home: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a home in memory needs Linux",
    ))
}

/// The zone apps are told in `TZ`, shared by an [`AppLauncher`] and its
/// clones with whoever learns the Seat's zone: none, until then, for apps
/// to read the system's.
/// The `TZ` value apps are told when started, plus the runtime directory
/// where the live zone file is written for already-running built-in apps.
#[derive(Debug, Clone, Default)]
pub struct AppTimeZone {
    value: Arc<Mutex<Option<OsString>>>,
    runtime_dir: Option<PathBuf>,
}

impl AppTimeZone {
    fn in_runtime_dir(runtime_dir: PathBuf) -> Self {
        Self {
            value: Arc::new(Mutex::new(None)),
            runtime_dir: Some(runtime_dir),
        }
    }

    /// Tells apps started from now on (and already-running built-in apps via
    /// `XDG_RUNTIME_DIR/time_zone`) that they are in the zone `value`.
    pub fn set(&self, value: Option<&str>) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = value.map(OsString::from);
        if let Some(dir) = &self.runtime_dir
            && let Some(text) = value
        {
            write_runtime_time_zone(dir, text);
        }
    }

    fn get(&self) -> Option<OsString> {
        self.value
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Atomically writes the Seat's current `TZ` string into `runtime_dir` so
/// already-running built-in apps observe zone changes immediately.
fn write_runtime_time_zone(runtime_dir: &Path, value: &str) {
    let target = runtime_dir.join(crate::time_zone::RUNTIME_TIME_ZONE);
    let staged = runtime_dir.join(".time_zone.new");
    if std::fs::write(&staged, value.as_bytes()).is_ok() {
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::rename(&staged, &target);
    }
}

/// Starts apps on the Seat's desktop: the browser, at a page or blank, or
/// any other app.
#[derive(Debug, Clone)]
pub struct AppLauncher {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(&'static str, OsString)>,
    time_zone: AppTimeZone,
    user: Option<SeatUser>,
    /// Where apps start, such as a terminal's first directory.
    home: PathBuf,
    /// Where apps start, if not beside the guest.
    #[cfg(target_os = "linux")]
    container: Option<Arc<crate::contain::AppContainer>>,
}

impl AppLauncher {
    /// Starts `program` with `args`, connected to the compositor at
    /// `wayland_display` and, when there is one, the speaker at
    /// `pulse_server`. A Wayland socket in `runtime_dir` is named by its
    /// file name, as `WAYLAND_DISPLAY` expects.
    #[must_use]
    pub fn new(
        program: impl Into<OsString>,
        args: Vec<OsString>,
        wayland_display: &Path,
        runtime_dir: &Path,
        pulse_server: Option<String>,
        user: Option<SeatUser>,
    ) -> Self {
        let home = seat_home(user);
        let display = match (wayland_display.parent(), wayland_display.file_name()) {
            (Some(parent), Some(name)) if parent == runtime_dir => name.to_owned(),
            _ => wayland_display.as_os_str().to_owned(),
        };
        let mut env = vec![
            ("WAYLAND_DISPLAY", display),
            ("XDG_RUNTIME_DIR", runtime_dir.as_os_str().to_owned()),
            ("XDG_SESSION_TYPE", OsString::from("wayland")),
            ("HOME", home.clone().into_os_string()),
            ("PATH", OsString::from(APP_PATH)),
            // UTF-8 text without a locale installed, which a terminal
            // otherwise warns about.
            ("LANG", OsString::from("C.UTF-8")),
            // Apps expose their accessibility trees, which `a11y_tree`
            // reads, without waiting for a screen reader to ask. GTK 3 and
            // 4 bridge to AT-SPI2 themselves; Chromium and Qt need asking.
            ("ACCESSIBILITY_ENABLED", OsString::from("1")),
            ("QT_ACCESSIBILITY", OsString::from("1")),
            ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", OsString::from("1")),
            // The image's cursor theme, which apps draw their own
            // pointers from, as the portal says too.
            (
                "XCURSOR_THEME",
                OsString::from(crate::portal::CURSOR_THEME_NAME),
            ),
            (
                "XCURSOR_SIZE",
                OsString::from(crate::portal::CURSOR_SIZE_PIXELS.to_string()),
            ),
            // Two glibc malloc arenas, not eight per processor: a
            // threaded app's idle arenas would hold a small VM's memory.
            ("MALLOC_ARENA_MAX", OsString::from("2")),
        ];
        if let Some(server) = pulse_server {
            env.push(("PULSE_SERVER", OsString::from(server)));
        }
        Self {
            program: program.into(),
            args,
            env,
            time_zone: AppTimeZone::in_runtime_dir(runtime_dir.to_path_buf()),
            user,
            home,
            #[cfg(target_os = "linux")]
            container: None,
        }
    }

    /// Starts apps in `container`, where they may gain privileges through
    /// `sudo`, which only the container's limits bound. Without one, apps
    /// start beside the guest and never gain privileges.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn with_container(mut self, container: Arc<crate::contain::AppContainer>) -> Self {
        self.container = Some(container);
        self
    }

    /// Points X11 apps at the Seat's X11 `display`, such as `:0`.
    #[must_use]
    pub fn with_x11_display(mut self, display: &str) -> Self {
        self.env.push(("DISPLAY", OsString::from(display)));
        self
    }

    /// Connects apps to the session bus at `address`, as their
    /// accessibility bus too ([`start_session_bus`]). GTK 3, Chromium's
    /// toolkit, reads the desktop's color scheme from the desktop portal
    /// on it ([`crate::portal`]) only when `GTK_USE_PORTAL` asks it to.
    #[must_use]
    pub fn with_session_bus(mut self, address: &str) -> Self {
        for name in ["DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"] {
            self.env.push((name, OsString::from(address)));
        }
        self.env.push(("GTK_USE_PORTAL", OsString::from("1")));
        self
    }

    /// Sends the apps' traffic through the HTTP proxy at `url`, by the
    /// variables command-line tools and libraries read, in both cases,
    /// except to the Seat itself ([`crate::egress::NO_PROXY`]).
    #[must_use]
    pub fn with_proxy(mut self, url: &str) -> Self {
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            self.env.push((name, OsString::from(url)));
        }
        for name in ["NO_PROXY", "no_proxy"] {
            self.env
                .push((name, OsString::from(crate::egress::NO_PROXY)));
        }
        self
    }

    /// Starts the app, at `url` when given. The app runs on its own; as PID
    /// 1 the guest reaps it when it exits.
    ///
    /// The page follows `--`, so it is never read as one of the app's
    /// flags.
    ///
    /// # Errors
    ///
    /// When the program can't be started, or `url` is not a page: empty,
    /// starting with `-`, or holding control characters.
    pub fn launch(&self, url: Option<&str>) -> io::Result<()> {
        if let Some(url) = url
            && (url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a page must not be empty, start with `-` or hold control characters",
            ));
        }
        let page = url.map(|url| [OsStr::new("--"), OsStr::new(url)]);
        self.spawn(
            &self.program,
            self.args
                .iter()
                .map(OsString::as_os_str)
                .chain(page.into_iter().flatten()),
        )
    }

    /// Starts `program` with `args`, directly, never through a shell, as
    /// [`AppLauncher::launch`] starts the browser. The browser itself,
    /// named by its file name, starts as `launch` starts it, with its own
    /// arguments instead of `args`.
    ///
    /// # Errors
    ///
    /// When the program can't be started or is empty.
    pub fn launch_command(&self, program: &OsStr, args: &[OsString]) -> io::Result<()> {
        if program.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an app needs a program",
            ));
        }
        if self.is_browser(program) {
            return self.launch(None);
        }
        self.spawn(program, args.iter().map(OsString::as_os_str))
    }

    /// The zone apps it starts are told, to set as the Seat's changes.
    #[must_use]
    pub fn time_zone(&self) -> AppTimeZone {
        self.time_zone.clone()
    }

    /// Whether `program` is the browser, by its file name.
    #[must_use]
    pub fn is_browser(&self, program: &OsStr) -> bool {
        Path::new(program).file_name() == self.browser_name()
    }

    /// The browser binary's file name, if any.
    #[must_use]
    pub fn browser_name(&self) -> Option<&OsStr> {
        Path::new(&self.program).file_name()
    }

    /// Spawns `program` on its own, with only the Seat's environment, as
    /// the apps' user, in its home: in the container if there is one.
    fn spawn<'a>(&self, program: &OsStr, args: impl Iterator<Item = &'a OsStr>) -> io::Result<()> {
        let request = SpawnRequest {
            program: program.to_owned(),
            args: args.map(OsStr::to_owned).collect(),
            env: self
                .env
                .iter()
                .map(|(key, value)| (OsString::from(key), value.clone()))
                .chain(
                    self.time_zone
                        .get()
                        .map(|zone| (OsString::from("TZ"), zone)),
                )
                .collect(),
            cwd: self.home.is_dir().then(|| self.home.clone()),
            uid: self.user.map(|user| user.uid),
            gid: self.user.map(|user| user.gid),
        };
        #[cfg(target_os = "linux")]
        if let Some(container) = &self.container {
            return container.spawn(&request);
        }
        #[cfg(target_os = "linux")]
        {
            crate::contain::spawn_app(&request, self.user.is_some()).map(drop)
        }
        #[cfg(not(target_os = "linux"))]
        {
            request.command().spawn().map(drop)
        }
    }
}

/// The apps' session bus, running until it is dropped.
#[derive(Debug)]
pub struct SessionBus {
    _daemon: OwnedChild,
    address: String,
}

impl SessionBus {
    /// Its D-Bus address.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }
}

/// Starts `dbus-daemon` as the apps' session bus at [`SESSION_BUS`] in
/// `runtime_dir`, as the apps' user. It is their accessibility bus too:
/// apps register their trees on it, it starts the AT-SPI2 registry when
/// first asked, and the guest, as root or as the apps' user, reads it.
///
/// # Errors
///
/// When its configuration can't be written or it can't be started.
pub fn start_session_bus(
    program: &OsStr,
    runtime_dir: &Path,
    user: Option<SeatUser>,
) -> io::Result<SessionBus> {
    let address = bus_address(&runtime_dir.join(SESSION_BUS));
    // The address is escaped to D-Bus's few safe characters, none of which
    // XML escapes.
    let config = format!(
        "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN\"
 \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{ACCESSIBILITY_SERVICES}</servicedir>
  <policy context=\"default\">
    <allow user=\"root\"/>
    <allow send_destination=\"*\" eavesdrop=\"true\"/>
    <allow eavesdrop=\"true\"/>
    <allow own=\"*\"/>
  </policy>
</busconfig>
"
    );
    let config_path = runtime_dir.join("bus.conf");
    std::fs::write(&config_path, config)?;
    let mut config_flag = OsString::from("--config-file=");
    config_flag.push(&config_path);
    let mut command = Command::new(program);
    command
        .arg(config_flag)
        .args(["--nofork", "--nopidfile"])
        .env_clear()
        .env("PATH", APP_PATH)
        .env("HOME", seat_home(user))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        // The registry it starts finds its bus by this.
        .env("AT_SPI_BUS_ADDRESS", &address)
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0);
    if let Some(user) = user {
        user.apply(&mut command);
    }
    let daemon = OwnedChild::spawn(&mut command)?;
    Ok(SessionBus {
        _daemon: daemon,
        address,
    })
}

/// The D-Bus address of the Unix socket at `path`, escaped as the D-Bus
/// specification's address grammar asks.
fn bus_address(path: &Path) -> String {
    let mut address = String::from("unix:path=");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_/.\\*".contains(&byte) {
            address.push(char::from(byte));
        } else {
            let _ = write!(address, "%{byte:02x}");
        }
    }
    address
}

/// Children an owner stops itself, by a token of their own: their PID, and
/// whether [`reap_zombies`] already collected them, so the owner never
/// signals a PID that may since belong to another process.
static OWNED: Mutex<Vec<(u64, u32, bool)>> = Mutex::new(Vec::new());
static NEXT_OWNED: AtomicU64 = AtomicU64::new(0);

fn owned() -> MutexGuard<'static, Vec<(u64, u32, bool)>> {
    OWNED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A child process its owner stops, safe beside PID 1's reaper.
///
/// [`reap_zombies`] collects every exited child, these too. A plain
/// [`Child`] killed after that would signal its PID, which may by then be
/// another process's. An owned child is spawned, collected and killed
/// under one lock, so its owner kills it only while it is still its own,
/// and otherwise knows it is gone. Dropping it kills and collects it.
#[derive(Debug)]
pub struct OwnedChild {
    token: u64,
    child: Child,
}

impl OwnedChild {
    /// Spawns `command`.
    ///
    /// # Errors
    ///
    /// When it can't be started.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut owned = owned();
        let child = command.spawn()?;
        let token = NEXT_OWNED.fetch_add(1, Ordering::Relaxed);
        owned.push((token, child.id(), false));
        Ok(Self { token, child })
    }

    /// Its piped stdout, once.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Whether the child exited, collecting it if so, without blocking.
    #[cfg(target_os = "linux")]
    pub(crate) fn has_exited(&mut self) -> bool {
        let mut owned = owned();
        let Some(entry) = owned.iter_mut().find(|entry| entry.0 == self.token) else {
            return true;
        };
        if !entry.2 && !matches!(self.child.try_wait(), Ok(None)) {
            entry.2 = true;
        }
        entry.2
    }

    /// Kills and collects the child, unless the reaper already collected
    /// it.
    ///
    /// # Errors
    ///
    /// When it can't be killed or collected.
    pub fn stop(mut self) -> io::Result<()> {
        self.stop_now()
    }

    fn stop_now(&mut self) -> io::Result<()> {
        let mut owned = owned();
        let Some(index) = owned.iter().position(|entry| entry.0 == self.token) else {
            return Ok(());
        };
        let (_, _, reaped) = owned.swap_remove(index);
        if reaped {
            return Ok(());
        }
        // Not collected yet, so the PID is still this child's, alive or a
        // zombie, and stays so while the lock keeps the reaper out.
        self.child.kill()?;
        self.child.wait().map(drop)
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Err(error) = self.stop_now() {
            tracing::warn!(%error, pid = self.child.id(), "a child couldn't be stopped");
        }
    }
}

/// Names this process as the kernel shows it, in `/proc/<pid>/comm` and so
/// in Activity Monitor: `name`, cut to the kernel's 15 bytes. Elsewhere
/// it keeps its name.
pub fn name_process(name: &CStr) {
    #[cfg(target_os = "linux")]
    if let Err(error) = rustix::thread::set_name(name) {
        tracing::debug!(%error, "couldn't name the process");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = name;
}

/// Per-Seat writable localtime target in `/run` (root-owned `tmpfs`, visible
/// inside both the root mount namespace and the app container). `/etc/localtime`
/// inside the app container (and on writable roots) points here so timezone
/// updates work even when `/` is a read-only squashfs or shared directory.
pub const SEAT_LOCALTIME: &str = "/run/hotseat-localtime";

/// Points [`SEAT_LOCALTIME`] at `zone` (symlinking into the zone database when
/// `zone` has an IANA name, else writing a minimal fixed-offset `TZif` file),
/// and ensures [`LOCALTIME`] points to [`SEAT_LOCALTIME`] when `/etc` is
/// writable.
///
/// # Errors
///
/// When [`SEAT_LOCALTIME`] cannot be updated.
pub fn set_localtime_zone(zone: &crate::time_zone::TimeZone) -> io::Result<()> {
    let target = Path::new(SEAT_LOCALTIME);
    if let Some(name) = zone.name() {
        link_localtime(Path::new(ZONE_DATABASE), target, name)?;
    } else {
        write_fixed_localtime(target, &zone.fixed_tzif())?;
    }
    // On writable roots without an app container (such as gVisor), point
    // `/etc/localtime` at `SEAT_LOCALTIME` too; read-only roots expect the
    // app container's writable `/etc` overlay to hold that link.
    let _ = point_etc_localtime(Path::new(LOCALTIME), target);
    Ok(())
}

/// Points `etc_localtime` at `seat_localtime` atomically if it does not
/// already point there, initializing `seat_localtime` to `Etc/UTC` first if
/// it does not exist yet so `/etc/localtime` is never a dangling link.
#[cfg(target_os = "linux")]
pub(crate) fn ensure_container_localtime() {
    let target = Path::new(SEAT_LOCALTIME);
    if std::fs::symlink_metadata(target).is_err() {
        let _ = link_localtime(Path::new(ZONE_DATABASE), target, "Etc/UTC");
    }
    if std::fs::symlink_metadata(target).is_ok()
        && let Err(error) = point_etc_localtime(Path::new(LOCALTIME), target)
    {
        tracing::warn!(%error, "couldn't point /etc/localtime at {SEAT_LOCALTIME}");
    }
}

/// Atomically symlinks `localtime` -> `target` if it does not already match.
fn point_etc_localtime(localtime: &Path, target: &Path) -> io::Result<()> {
    if std::fs::read_link(localtime).ok().as_deref() == Some(target) {
        return Ok(());
    }
    let staged = localtime.with_file_name(".localtime.new");
    match std::fs::remove_file(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::os::unix::fs::symlink(target, &staged)?;
    std::fs::rename(&staged, localtime)
}

/// Atomically replaces `localtime` with a fixed-offset `TZif` file.
fn write_fixed_localtime(localtime: &Path, tzif: &[u8]) -> io::Result<()> {
    let staged = localtime.with_file_name(".localtime.new");
    match std::fs::remove_file(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::write(&staged, tzif)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&staged, localtime)
}

/// Points [`LOCALTIME`] at the zone `name` in the zone database, for apps
/// not told `TZ` to read: a new link moved over the old one, so no app
/// finds it missing.
///
/// # Errors
///
/// When `name` names no zone of the database, or the link can't be made
/// or moved into place.
pub fn set_localtime(name: &str) -> io::Result<()> {
    link_localtime(Path::new(ZONE_DATABASE), Path::new(LOCALTIME), name)
}

/// [`set_localtime`] with the database at `database` and the link at
/// `localtime`.
fn link_localtime(database: &Path, localtime: &Path, name: &str) -> io::Result<()> {
    let zone = database.join(name);
    if !is_time_zone_name(name) || !zone.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no zone of that name in the database",
        ));
    }
    let staged = localtime.with_file_name(".localtime.new");
    match std::fs::remove_file(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::os::unix::fs::symlink(zone, &staged)?;
    std::fs::rename(&staged, localtime)
}

/// Reaps every exited child, orphans included, without blocking.
pub fn reap_zombies() {
    reap_exited();
}

/// Reaps every exited child; whether any child is still running.
fn reap_exited() -> bool {
    let mut owned = owned();
    loop {
        match wait(WaitOptions::NOHANG) {
            Ok(Some((pid, _))) => {
                let pid = u32::try_from(Pid::as_raw(Some(pid))).unwrap_or(0);
                if let Some(entry) = owned
                    .iter_mut()
                    .find(|(_, owned_pid, reaped)| *owned_pid == pid && !reaped)
                {
                    entry.2 = true;
                }
            }
            Ok(None) => return true,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// Names the sandbox the host runs the Seat in, when it isn't Firecracker:
/// [`GVISOR`] or [`LIBKRUN`].
pub const SANDBOX_ENV: &str = "HOTSEAT_SANDBOX";
/// The sandbox that runs the guest in gVisor without nested namespaces.
pub const GVISOR: &str = "gvisor";
/// The sandbox that boots the guest under its own init (so the guest is not
/// PID 1, but still owns the VM).
pub const LIBKRUN: &str = "libkrun";

/// Whether the guest sets up and owns the sandboxed environment: as PID 1,
/// or as the one child of [`LIBKRUN`]'s built-in init.
#[must_use]
pub fn sets_up_vm(pid1: bool, sandbox: Option<&OsStr>) -> bool {
    pid1 || sandbox == Some(OsStr::new(LIBKRUN))
}

/// Whether the guest runs inside a microVM (Firecracker or [`LIBKRUN`]),
/// where it owns a Linux kernel with its own VM sysctls and app container
/// rather than gVisor's fixed sandbox.
#[must_use]
pub fn is_microvm(pid1: bool, sandbox: Option<&OsStr>) -> bool {
    sets_up_vm(pid1, sandbox) && sandbox != Some(OsStr::new(GVISOR))
}

#[cfg(target_os = "linux")]
pub use pid1::{
    bring_up_loopback, enable_zram_swap, is_pid1, mount_data_disk, mount_pseudo_filesystems,
    owns_vm, power_off, protect_from_oom_killer, reclaim_memory, runs_in_microvm,
    stop_all_processes, tune_memory,
};

/// Gives the host back memory the Seat holds without need: only inside a
/// Linux microVM.
#[cfg(not(target_os = "linux"))]
pub fn reclaim_memory() {}
#[cfg(target_os = "linux")]
pub(crate) use pid1::{is_mounted, mount_system_layers};

/// Where a microVM Seat's data disk is mounted: root's alone, never seen in
/// the app container. It holds the Seat's home, bound to [`SEAT_HOME`], and
/// the system directories' writable layers, so what apps install takes no
/// memory and lasts as long as the disk, a profile's across restarts.
pub const DATA_DIR: &str = "/run/hotseat-data";
/// The data disk's directory of the system directories' writable layers:
/// each directory's `upper` holds what root in the app container wrote to
/// it, such as the desktop entries of the apps it installed.
pub const DATA_LAYERS: &str = "overlay";

/// The Seat's data disk, by the kernel's mount table (`/proc/self/mounts`)
/// and which of the first two virtio disks exist: the second one under
/// Firecracker, whose first is the root file system; the first one under
/// libkrun, whose root file system is shared over `virtiofs` and which has
/// no other disk. A first disk under any other root is never taken for
/// data.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn find_data_disk_from(mounts: &str, first_disk: bool, second_disk: bool) -> Option<&'static str> {
    if second_disk {
        return Some("/dev/vdb");
    }
    // The last entry for `/` is the one on top.
    let root_type = mounts.lines().rev().find_map(|line| {
        let mut fields = line.split_whitespace();
        let _source = fields.next()?;
        (fields.next()? == "/").then(|| fields.next()).flatten()
    });
    (first_disk && root_type == Some("virtiofs")).then_some("/dev/vda")
}

/// How much of a disk's start [`is_blank_header`] reads: past ext4's
/// superblock, at 1024, and any other format's signature.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DISK_HEADER_LEN: usize = 4096;

/// Whether a disk starting with `header` is blank, as the host makes a new
/// data disk: every byte zero. Anything else, a file system or not, is
/// never formatted.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_blank_header(header: &[u8]) -> bool {
    !header.is_empty() && header.iter().all(|&byte| byte == 0)
}

/// The zram device the kernel makes at boot, a block device that keeps
/// what is written to it compressed in memory: the Seat's swap.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ZRAM: &str = "/sys/block/zram0";
/// The smallest and largest swap on [`ZRAM`], in bytes, before
/// compression.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ZRAM_SIZES: (u64, u64) = (256 << 20, 8 << 30);
/// The compressors [`ZRAM`] is set to, best first: `zstd` compresses
/// most, `lz4` fastest.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const ZRAM_COMPRESSORS: &[&str] = &["zstd", "lz4"];
/// Where a Linux swap area's header keeps its version, last page and
/// count of bad pages, past room for a boot sector.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SWAP_INFO_OFFSET: usize = 1024;
/// The signature that ends a version 1 swap area's first page.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SWAP_MAGIC: &[u8] = b"SWAPSPACE2";

/// How large [`ZRAM`]'s swap is for a VM of `memory` bytes: as large as
/// its memory, within [`ZRAM_SIZES`], in whole pages of `page_size`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn zram_size(memory: u64, page_size: usize) -> u64 {
    let size = memory.clamp(ZRAM_SIZES.0, ZRAM_SIZES.1);
    let page_size = u64::try_from(page_size).unwrap_or(1);
    size.checked_rem(page_size).map_or(size, |rest| size - rest)
}

/// The compressor to set [`ZRAM`] to, by its `comp_algorithm`, which lists
/// those it has and brackets the one it uses, as `lzo [lzo-rle] lz4 zstd`:
/// the first of [`ZRAM_COMPRESSORS`] it has, if any.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn zram_compressor(listed: &str) -> Option<&'static str> {
    ZRAM_COMPRESSORS.iter().copied().find(|wanted| {
        listed
            .split_ascii_whitespace()
            .any(|name| name.trim_matches(['[', ']']) == *wanted)
    })
}

/// The first page of a Linux swap area of `size` bytes in pages of
/// `page_size`, as `mkswap` writes it: version 1, its last page and no bad
/// pages, then [`SWAP_MAGIC`] at the page's end, in the kernel's byte
/// order. `None` when the area has no page past the header or more than
/// the header counts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn swap_header(size: u64, page_size: usize) -> Option<Vec<u8>> {
    let pages = size.checked_div(u64::try_from(page_size).ok()?)?;
    let last_page = u32::try_from(pages.checked_sub(1)?)
        .ok()
        .filter(|&last| last > 0)?;
    let info = [1, last_page, 0].map(u32::to_ne_bytes).concat();
    let info_end = SWAP_INFO_OFFSET.checked_add(info.len())?;
    let magic_start = page_size.checked_sub(SWAP_MAGIC.len())?;
    if magic_start < info_end {
        return None;
    }
    let mut header = vec![0; page_size];
    header[SWAP_INFO_OFFSET..info_end].copy_from_slice(&info);
    header[magic_start..].copy_from_slice(SWAP_MAGIC);
    Some(header)
}

/// The flags every directory on a no-follow walk is opened with.
const WALK_DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The names along `path`, which must name something below where it
/// starts: a `..` is refused.
fn walk_names(path: &Path) -> io::Result<Vec<&OsStr>> {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} leaves where it starts", path.display()),
                ));
            }
        }
    }
    Ok(names)
}

/// Opens `name` in `dir` with `flags`, never following a symbolic link;
/// `None` when it is missing, a link, or under something that is no
/// directory.
fn open_child_nofollow(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    flags: OFlags,
) -> io::Result<Option<OwnedFd>> {
    match openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Opens `path` below `base` with `final_flags`, one name at a time, never
/// following a symbolic link anywhere along it: what root opens in a
/// directory someone else wrote, such as a persistent writable layer
/// container root changed, can never lead it elsewhere. `None` when
/// anything along it is missing, a link, or no directory. A FIFO in its
/// place doesn't block the open.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn open_nofollow_in(
    base: BorrowedFd<'_>,
    path: &Path,
    final_flags: OFlags,
) -> io::Result<Option<OwnedFd>> {
    let names = walk_names(path)?;
    let Some((last, dirs)) = names.split_last() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an empty path"));
    };
    let mut current: Option<OwnedFd> = None;
    for name in dirs {
        let dir = current.as_ref().map_or(base, AsFd::as_fd);
        match open_child_nofollow(dir, name, WALK_DIR_FLAGS)? {
            Some(fd) => current = Some(fd),
            None => return Ok(None),
        }
    }
    let dir = current.as_ref().map_or(base, AsFd::as_fd);
    open_child_nofollow(dir, last, final_flags | OFlags::NONBLOCK)
}

/// [`open_nofollow_in`] from `/`, for the absolute `path`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn open_nofollow_from_root(path: &str, final_flags: OFlags) -> io::Result<Option<OwnedFd>> {
    let root = openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    open_nofollow_in(root.as_fd(), Path::new(path), final_flags)
}

/// Makes the directory `path` below `base` and any missing directory along
/// it, the last with `leaf_mode` and the others with `parent_mode`, one
/// name at a time, never following a symbolic link: a link along it is
/// refused, and nothing is made where it points. Returns the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn ensure_dir_nofollow_in(
    base: BorrowedFd<'_>,
    path: &Path,
    parent_mode: RawMode,
    leaf_mode: RawMode,
) -> io::Result<OwnedFd> {
    let names = walk_names(path)?;
    let mut current: Option<OwnedFd> = None;
    for (index, name) in names.iter().enumerate() {
        let mode = if index + 1 == names.len() {
            leaf_mode
        } else {
            parent_mode
        };
        let dir = current.as_ref().map_or(base, AsFd::as_fd);
        // Open before `mkdirat`: creating an existing entry under a
        // read-only parent (such as squashfs `/` or the container's
        // remounted read-only `/`) returns `EROFS` rather than `EEXIST`.
        let next = match open_dir_nofollow(dir, *name) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                match mkdirat(dir, *name, Mode::from_raw_mode(mode)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(errno) => return Err(errno.into()),
                }
                open_dir_nofollow(dir, *name)?
            }
            Err(errno) => return Err(errno.into()),
        };
        current = Some(next);
    }
    current.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an empty path"))
}

/// [`ensure_dir_nofollow_in`] from `/`, for the absolute `path`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn ensure_dir_nofollow(
    path: &Path,
    parent_mode: RawMode,
    leaf_mode: RawMode,
) -> io::Result<OwnedFd> {
    let root = openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    ensure_dir_nofollow_in(root.as_fd(), path, parent_mode, leaf_mode)
}

/// The options of an `overlay` mount that puts the writable `upper` over
/// `lower`, with `work` its scratch directory. The index and metadata-only
/// copies stay off: they need file handles and extended attributes a
/// shared or squashfs `lower` may lack.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn overlay_options(lower: &Path, upper: &Path, work: &Path) -> String {
    format!(
        "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
        lower.display(),
        upper.display(),
        work.display()
    )
}

#[cfg(target_os = "linux")]
mod pid1 {
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::{self, Permissions};
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, fchown};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use rustix::fs::{CWD, Dir, FileType, Mode, OFlags, RawMode, fchmod, fstat, renameat};
    use rustix::io::Errno;
    use rustix::mount::{MountFlags, UnmountFlags, mount, mount_bind, mount_remount, unmount};
    use rustix::process::{Pid, Signal, kill_process};
    use rustix::system::{RebootCommand, reboot};

    use super::{
        DATA_DIR, DATA_LAYERS, DISK_HEADER_LEN, SEAT_HOME, ZRAM, ensure_dir_nofollow,
        ensure_dir_nofollow_in, find_data_disk_from, is_blank_header, open_child_nofollow,
        open_dir_nofollow, open_nofollow_from_root, overlay_options, reap_exited, swap_header,
        zram_compressor, zram_size,
    };
    use crate::contain::PRIVATE_DIR;
    use crate::monitor_app::system::parse_meminfo;

    /// What PID 1 mounts: target, filesystem, flags and options.
    const MOUNTS: &[(&str, &str, MountFlags, &CStr)] = &[
        (
            "/proc",
            "proc",
            MountFlags::NOSUID
                .union(MountFlags::NODEV)
                .union(MountFlags::NOEXEC),
            c"",
        ),
        (
            "/sys",
            "sysfs",
            MountFlags::NOSUID
                .union(MountFlags::NODEV)
                .union(MountFlags::NOEXEC),
            c"",
        ),
        ("/dev", "devtmpfs", MountFlags::NOSUID, c"mode=0755"),
        (
            "/dev/pts",
            "devpts",
            MountFlags::NOSUID.union(MountFlags::NOEXEC),
            c"gid=5,mode=620,ptmxmode=666",
        ),
        (
            "/dev/shm",
            "tmpfs",
            MountFlags::NOSUID.union(MountFlags::NODEV),
            c"mode=1777",
        ),
        (
            "/tmp",
            "tmpfs",
            MountFlags::NOSUID.union(MountFlags::NODEV),
            c"mode=1777",
        ),
        (
            "/run",
            "tmpfs",
            MountFlags::NOSUID.union(MountFlags::NODEV),
            c"mode=0755",
        ),
    ];

    /// Whether the guest is the VM's init process.
    #[must_use]
    pub fn is_pid1() -> bool {
        std::process::id() == 1
    }

    /// Whether the guest owns the Seat's environment (PID 1 in Firecracker or
    /// gVisor, or the child of `libkrun`'s built-in init).
    #[must_use]
    pub fn owns_vm() -> bool {
        let sandbox = std::env::var_os(super::SANDBOX_ENV);
        super::sets_up_vm(is_pid1(), sandbox.as_deref())
    }

    /// Whether the guest owns a microVM kernel (Firecracker or `libkrun`, not
    /// gVisor or local development).
    #[must_use]
    pub fn runs_in_microvm() -> bool {
        let sandbox = std::env::var_os(super::SANDBOX_ENV);
        super::is_microvm(is_pid1(), sandbox.as_deref())
    }

    /// Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/tmp` and
    /// `/run`, skipping any already mounted, as by an initramfs. One that
    /// fails is logged and the rest are still mounted: a Seat without
    /// `/dev/pts` still draws.
    pub fn mount_pseudo_filesystems() {
        for &(target, fstype, flags, options) in MOUNTS {
            if is_mounted(target) {
                continue;
            }
            let mounted = fs::create_dir_all(target).and_then(|()| {
                mount(fstype, target, fstype, flags, options).map_err(io::Error::from)
            });
            if let Err(error) = mounted {
                tracing::error!(%error, target, "mounting a pseudo-filesystem failed");
            }
        }
    }

    /// Keeps the kernel's OOM killer off the guest, its compositor
    /// included, and off what it starts but apps (`crate::contain::spawn_app`),
    /// such as the app container's init, which inherit it: when the VM runs
    /// out of memory, an app goes, never the desktop. A failure is logged.
    pub fn protect_from_oom_killer() {
        if let Err(error) = fs::write("/proc/self/oom_score_adj", "-1000") {
            tracing::warn!(%error, "the desktop isn't kept from the OOM killer");
        }
    }

    /// How the VM's memory is tuned, swap or not: dirty pages written out
    /// from 16 MiB and writers held at 64 MiB, rather than at shares of a
    /// memory that may grow; files' metadata let go of sooner; free memory
    /// kept up a little ahead of need; and no boost of it after
    /// fragmenting, which would hold memory the host could have back.
    const MEMORY_TUNING: &[(&str, &str)] = &[
        ("/proc/sys/vm/dirty_background_bytes", "16777216"),
        ("/proc/sys/vm/dirty_bytes", "67108864"),
        ("/proc/sys/vm/vfs_cache_pressure", "150"),
        ("/proc/sys/vm/watermark_scale_factor", "50"),
        ("/proc/sys/vm/watermark_boost_factor", "0"),
    ];

    /// Tunes the VM's memory ([`MEMORY_TUNING`]). A setting the kernel
    /// lacks is logged.
    pub fn tune_memory() {
        for &(path, value) in MEMORY_TUNING {
            if let Err(error) = fs::write(path, value) {
                tracing::warn!(%error, path, "tuning memory failed");
            }
        }
    }

    /// The least time between two [`reclaim_memory`] runs.
    const RECLAIM_INTERVAL: Duration = Duration::from_secs(60);

    /// Gives the host back what the Seat's memory holds only as a cache,
    /// as once nobody watches it: on its own thread, so nothing waits on
    /// it, and at most once a [`RECLAIM_INTERVAL`]. It drops clean cached
    /// files' pages, never data not yet written, and compacts what is left,
    /// so whole free blocks go back through the balloon's free page
    /// reporting. Runs inside microVMs (Firecracker and `libkrun`).
    pub fn reclaim_memory() {
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        if !runs_in_microvm() {
            return;
        }
        {
            let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            if last.is_some_and(|at| now < at + RECLAIM_INTERVAL) {
                return;
            }
            *last = Some(now);
        }
        let spawned = thread::Builder::new()
            .name("hotseat-reclaim".to_owned())
            .spawn(|| {
                for path in ["/proc/sys/vm/drop_caches", "/proc/sys/vm/compact_memory"] {
                    if let Err(error) = fs::write(path, "1") {
                        tracing::debug!(%error, path, "reclaiming memory failed");
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::debug!(%error, "the memory reclaim thread couldn't start");
        }
    }

    /// [`ZRAM`]'s block device.
    const ZRAM_DEVICE: &CStr = c"/dev/zram0";
    /// Swap on [`ZRAM`] is used before any other.
    const ZRAM_PRIORITY: u16 = 100;
    /// What the kernel is tuned to for swap in memory: swapping more
    /// readily than dropping files' pages, as a compressed page in memory
    /// comes back faster than a file's from disk, and a page at a time, as
    /// reading ahead gains nothing there.
    const ZRAM_TUNING: &[(&str, &str)] = &[
        ("/proc/sys/vm/swappiness", "160"),
        ("/proc/sys/vm/page-cluster", "0"),
    ];

    /// Swaps to compressed memory, [`ZRAM`], when the kernel has it and no
    /// swap is on yet, so the VM holds more before running out. A failure
    /// is logged; the Seat runs without swap.
    pub fn enable_zram_swap() {
        // A header line, then one line per swap area.
        let swapping =
            fs::read_to_string("/proc/swaps").is_ok_and(|swaps| swaps.lines().nth(1).is_some());
        if swapping || !Path::new(ZRAM).exists() {
            return;
        }
        if let Err(error) = swap_on_zram() {
            tracing::warn!(%error, "swapping to compressed memory failed");
        }
    }

    /// Sizes [`ZRAM`] by the VM's memory, formats it as swap and turns it
    /// on.
    fn swap_on_zram() -> io::Result<()> {
        let page_size = rustix::param::page_size();
        let memory = parse_meminfo(&fs::read_to_string("/proc/meminfo")?)
            .ok_or_else(|| io::Error::other("/proc/meminfo has no memory total"))?
            .total;
        let size = zram_size(memory, page_size);
        let header = swap_header(size, page_size)
            .ok_or_else(|| io::Error::other(format!("{size} bytes can't be swap")))?;
        let _ = fs::write(format!("{ZRAM}/reset"), "1");
        let algorithm = format!("{ZRAM}/comp_algorithm");
        if let Some(compressor) = zram_compressor(&fs::read_to_string(&algorithm)?) {
            fs::write(&algorithm, compressor)?;
        }
        fs::write(format!("{ZRAM}/disksize"), size.to_string())?;
        fs::OpenOptions::new()
            .write(true)
            .open(OsStr::from_bytes(ZRAM_DEVICE.to_bytes()))?
            .write_all(&header)?;
        crate::swap::swap_on(ZRAM_DEVICE, ZRAM_PRIORITY)?;
        for &(path, value) in ZRAM_TUNING {
            if let Err(error) = fs::write(path, value) {
                tracing::warn!(%error, path, "tuning compressed swap failed");
            }
        }
        Ok(())
    }

    /// The data disk's home, bound to [`SEAT_HOME`].
    const DATA_HOME: &str = "home";
    /// Where the image installs `mke2fs` (`e2fsprogs`); else it is looked
    /// for on `PATH`.
    const MKE2FS: &str = "/sbin/mke2fs";
    /// How a blank data disk is formatted. The host made it sparse and all
    /// zeros, so neither the journal nor the inode tables need zeroing,
    /// which would take up the whole of them on the host.
    const MKE2FS_ARGS: &[&str] = &[
        "-t",
        "ext4",
        "-q",
        "-F",
        "-m",
        "0",
        "-E",
        "lazy_itable_init=1,lazy_journal_init=1",
    ];
    /// How the data disk is mounted: `noinit_itable`, as its inode tables
    /// started as zeros on the host, and `discard`, so what is deleted on
    /// it frees the host's sparse file again where the disk passes that
    /// on. No `nosuid`: `/usr`'s writable layer, on it, keeps `sudo`
    /// setuid.
    const DATA_MOUNT_OPTIONS: &CStr = c"noinit_itable,discard";
    /// The data disk's directory bound to `/tmp`, empty at each boot, so
    /// temporary files take disk rather than memory.
    const DATA_TMP: &str = "tmp";
    /// Where an earlier boot's [`DATA_TMP`] goes to be emptied, off the
    /// boot's path.
    const DATA_TMP_TRASH: &str = "tmp-trash";

    /// Mounts the Seat's data disk at [`DATA_DIR`] when the VM has one,
    /// formatting it first if it is blank, and binds its home to
    /// [`SEAT_HOME`]: a Firecracker Seat always has one, as its root file
    /// system is read-only, and a libkrun Seat when `libkrun` attaches
    /// disks. A failure is logged: the Seat still draws, with its home and
    /// installed packages in memory.
    pub fn mount_data_disk() {
        if is_mounted(DATA_DIR) {
            return;
        }
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let Some(device) = find_data_disk_from(
            &mounts,
            Path::new("/dev/vda").exists(),
            Path::new("/dev/vdb").exists(),
        ) else {
            return;
        };
        if let Err(error) = mount_data(device) {
            tracing::error!(%error, device, "mounting the data disk failed");
        }
    }

    /// Formats `device` if it is blank, mounts it at [`DATA_DIR`], root's
    /// alone, makes its home and layers' directories, never through a
    /// link, and binds the home to [`SEAT_HOME`] by its descriptor, so
    /// `ensure_seat_home` gives the `seat` user that very directory. Any
    /// failure after mounting tears down the partial mounts so neither
    /// a broken [`DATA_DIR`] nor a SUID-enabled [`SEAT_HOME`] is left behind.
    fn mount_data(device: &str) -> io::Result<()> {
        if is_blank_disk(device)? {
            format_disk(device)?;
        }
        fs::create_dir_all(DATA_DIR)?;
        fs::set_permissions(DATA_DIR, Permissions::from_mode(0o700))?;
        mount(
            device,
            DATA_DIR,
            "ext4",
            MountFlags::NODEV,
            DATA_MOUNT_OPTIONS,
        )?;
        if let Err(error) = prepare_data_mounts() {
            if unmount(DATA_DIR, UnmountFlags::empty()).is_err() {
                let _ = unmount(DATA_DIR, UnmountFlags::DETACH);
            }
            return Err(error);
        }
        Ok(())
    }

    fn prepare_data_mounts() -> io::Result<()> {
        let root = open_dir_nofollow(CWD, DATA_DIR)?;
        own_dir_by_root(&root, 0o700)?;
        let home = ensure_dir_nofollow_in(root.as_fd(), Path::new(DATA_HOME), 0o755, 0o755)?;
        let layers = ensure_dir_nofollow_in(root.as_fd(), Path::new(DATA_LAYERS), 0o700, 0o700)?;
        own_dir_by_root(&layers, 0o700)?;
        if !is_mounted(SEAT_HOME) {
            if !Path::new(SEAT_HOME).is_dir() {
                fs::create_dir_all(SEAT_HOME)?;
            }
            mount_bind(format!("/proc/self/fd/{}", home.as_raw_fd()), SEAT_HOME)?;
            if let Err(errno) = mount_remount(
                SEAT_HOME,
                MountFlags::BIND | MountFlags::NOSUID | MountFlags::NODEV,
                "",
            ) {
                drop(home);
                if unmount(SEAT_HOME, UnmountFlags::empty()).is_err() {
                    let _ = unmount(SEAT_HOME, UnmountFlags::DETACH);
                }
                return Err(errno.into());
            }
        }
        if let Err(error) = bind_tmp(&root) {
            tracing::warn!(%error, "/tmp stays in memory");
        }
        Ok(())
    }

    /// Binds a fresh, empty [`DATA_TMP`] of the data disk at `root` to
    /// `/tmp`, in place of the `tmpfs` there, sticky and open to all as
    /// `/tmp` is. What an earlier boot left in it is emptied on a thread of
    /// its own.
    fn bind_tmp(root: &OwnedFd) -> io::Result<()> {
        let trash = ensure_dir_nofollow_in(root.as_fd(), Path::new(DATA_TMP_TRASH), 0o700, 0o700)?;
        own_dir_by_root(&trash, 0o700)?;
        // Named by the time (plus a suffix if an earlier boot's clock matched).
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let mut renamed = false;
        for attempt in 0u32..16 {
            let gone = if attempt == 0 {
                stamp.to_string()
            } else {
                format!("{stamp}-{attempt}")
            };
            match renameat(root, DATA_TMP, &trash, gone.as_str()) {
                Ok(()) | Err(Errno::NOENT) => {
                    renamed = true;
                    break;
                }
                Err(Errno::EXIST | Errno::NOTEMPTY) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
        if !renamed {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "couldn't pick a unique name in tmp-trash",
            ));
        }
        let tmp = ensure_dir_nofollow_in(root.as_fd(), Path::new(DATA_TMP), 0o700, 0o700)?;
        own_dir_by_root(&tmp, 0o1777)?;
        let had_tmp_mount = is_mounted("/tmp");
        if had_tmp_mount && unmount("/tmp", UnmountFlags::empty()).is_err() {
            let _ = unmount("/tmp", UnmountFlags::DETACH);
        }
        let restore_tmpfs = || {
            if had_tmp_mount {
                let _ = mount(
                    "tmpfs",
                    "/tmp",
                    "tmpfs",
                    MountFlags::NOSUID.union(MountFlags::NODEV),
                    c"mode=1777",
                );
            }
        };
        if let Err(errno) = mount_bind(format!("/proc/self/fd/{}", tmp.as_raw_fd()), "/tmp") {
            restore_tmpfs();
            return Err(errno.into());
        }
        if let Err(errno) = mount_remount(
            "/tmp",
            MountFlags::BIND | MountFlags::NOSUID | MountFlags::NODEV,
            "",
        ) {
            drop(tmp);
            if unmount("/tmp", UnmountFlags::empty()).is_err() {
                let _ = unmount("/tmp", UnmountFlags::DETACH);
            }
            restore_tmpfs();
            return Err(errno.into());
        }
        let emptied = thread::Builder::new()
            .name("hotseat-tmp".to_owned())
            .spawn(|| {
                let trash = Path::new(DATA_DIR).join(DATA_TMP_TRASH);
                if let Err(error) = fs::remove_dir_all(&trash) {
                    tracing::warn!(%error, "an earlier boot's /tmp stays on the data disk");
                }
            });
        if let Err(error) = emptied {
            tracing::warn!(%error, "an earlier boot's /tmp stays on the data disk");
        }
        Ok(())
    }

    /// Whether `device` starts with only zeros ([`is_blank_header`]); a
    /// disk too short to tell is not.
    fn is_blank_disk(device: &str) -> io::Result<bool> {
        let mut header = [0; DISK_HEADER_LEN];
        match fs::File::open(device)?.read_exact(&mut header) {
            Ok(()) => Ok(is_blank_header(&header)),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Formats the blank `device` as ext4 with the image's `mke2fs`.
    fn format_disk(device: &str) -> io::Result<()> {
        let program = if Path::new(MKE2FS).exists() {
            MKE2FS
        } else {
            "mke2fs"
        };
        let output = Command::new(program)
            .args(MKE2FS_ARGS)
            .arg(device)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()?;
        if output.status.success() {
            tracing::info!(device, "formatted a new data disk");
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    /// Makes the open directory `dir` root's, with `mode`.
    fn own_dir_by_root(dir: &OwnedFd, mode: RawMode) -> io::Result<()> {
        fchown(dir, Some(0), Some(0))?;
        fchmod(dir, Mode::from_raw_mode(mode))?;
        Ok(())
    }

    /// The system directories installing packages writes to, with their
    /// mount flags and canonical root-owned modes: `/usr` keeps setuid
    /// programs, as `sudo`, and explicit `0:0` modes prevent an
    /// unprivileged host virtiofs share from making `/usr` or `/etc`
    /// non-root or group-writable (which `sudo` refuses to trust).
    const SYSTEM_LAYERS: &[(&str, MountFlags, RawMode)] = &[
        ("/usr", MountFlags::NODEV, 0o755),
        ("/etc", MountFlags::NOSUID.union(MountFlags::NODEV), 0o755),
        ("/var", MountFlags::NOSUID.union(MountFlags::NODEV), 0o755),
        ("/opt", MountFlags::NOSUID.union(MountFlags::NODEV), 0o755),
        ("/root", MountFlags::NOSUID.union(MountFlags::NODEV), 0o700),
    ];

    /// What `sudo` trusts only when root owns it and nobody else may write
    /// it, with its mode: `sudo` itself setuid root, its policy plugin,
    /// its parent directories, its configuration and its rules.
    const SUDO_FILES: &[(&str, RawMode)] = &[
        ("/usr/bin/sudo", 0o4755),
        ("/usr/libexec", 0o755),
        ("/usr/libexec/sudo", 0o755),
        ("/usr/libexec/sudo/sudoers.so", 0o644),
        ("/usr/lib", 0o755),
        ("/usr/lib/sudo", 0o755),
        ("/usr/lib/sudo/sudoers.so", 0o644),
        ("/etc/sudo.conf", 0o644),
        ("/etc/sudoers", 0o440),
        ("/etc/sudoers.d", 0o755),
    ];
    /// The drop-in rules' directory, each file in it mode `0440`.
    const SUDOERS_DIR: &str = "/etc/sudoers.d";

    /// The directories `apt` downloads into.
    const APT_PARTIAL_DIRS: &[&str] = &[
        "/var/lib/apt/lists/partial",
        "/var/cache/apt/archives/partial",
    ];
    /// How many times a layer's mount is tried again while an earlier
    /// container's mount of it is still going away, and how long apart:
    /// half a second in all.
    const LAYER_BUSY_RETRIES: u32 = 25;
    const LAYER_BUSY_WAIT: Duration = Duration::from_millis(20);

    /// Mounts a fresh container-private `tmpfs` (without `nosuid`, so
    /// `/usr/bin/sudo` stays setuid) at [`PRIVATE_DIR`] inside the
    /// container's private mount namespace, puts a writable `overlay` over
    /// each system directory installing packages writes to, restores
    /// `sudo`'s ownership and modes through file descriptors, and ensures
    /// `apt`'s `partial` directories exist.
    ///
    /// The layers are on the data disk when the Seat has one
    /// ([`DATA_DIR`]): they take no memory and last as long as the disk,
    /// across container restarts and, with a profile, Seat restarts. Root
    /// in an earlier container wrote them, so everything here walks them
    /// one name at a time and never follows a symbolic link: a directory
    /// such as `/usr/libexec` replaced by a link can't lead root elsewhere.
    /// Without a data disk the layers are in the `tmpfs`, which belongs
    /// solely to this mount namespace: a restarted container starts from
    /// clean layers, and the kernel reclaims their memory when it ends.
    /// The `tmpfs` stages the container's `/dev` either way.
    pub(crate) fn mount_system_layers() {
        let mounted = fs::create_dir_all(PRIVATE_DIR).and_then(|()| {
            mount(
                "tmpfs",
                PRIVATE_DIR,
                "tmpfs",
                MountFlags::NODEV,
                c"mode=0700",
            )
            .map_err(io::Error::from)
        });
        if let Err(error) = mounted {
            tracing::error!(%error, "the app container's private tmpfs couldn't be mounted");
            return;
        }
        let backing = if is_mounted(DATA_DIR) {
            DATA_DIR
        } else {
            PRIVATE_DIR
        };
        let layers = Path::new(backing).join(DATA_LAYERS);
        match ensure_dir_nofollow(&layers, 0o700, 0o700) {
            Ok(layers_fd) => {
                for &(dir, flags, mode) in SYSTEM_LAYERS {
                    if let Err(error) = mount_layer(&layers, &layers_fd, dir, flags, mode) {
                        tracing::warn!(%error, dir, "a system directory stays read-only");
                    }
                }
            }
            Err(error) => {
                tracing::error!(%error, "the system directories' writable layers couldn't be made");
            }
        }
        for &(path, mode) in SUDO_FILES {
            let owned = open_nofollow_from_root(path, OFlags::RDONLY)
                .and_then(|fd| fd.map_or(Ok(()), |fd| own_by_root(&fd, mode, false)));
            if let Err(error) = owned {
                tracing::warn!(%error, path, "sudo may not trust a file it needs");
            }
        }
        if let Err(error) = own_sudoers_rules() {
            tracing::warn!(%error, "sudo may not trust its rules");
        }
        for dir in APT_PARTIAL_DIRS {
            if let Err(error) = ensure_dir_nofollow(Path::new(dir), 0o755, 0o700) {
                tracing::debug!(%error, dir, "apt's download directory couldn't be made");
            }
        }
    }

    /// Mounts an `overlay` over `dir` whose writable layer is in `layers`
    /// (open as `layers_fd`), its upper directory always owned by `0:0`
    /// with `mode`, which the merged directory shows. A missing `dir` is
    /// made, unless the root file system is read-only, when it is skipped.
    /// A mount an earlier container still holds is waited for.
    fn mount_layer(
        layers: &Path,
        layers_fd: &OwnedFd,
        dir: &str,
        flags: MountFlags,
        mode: RawMode,
    ) -> io::Result<()> {
        if is_mounted(dir) {
            return Ok(());
        }
        let target = Path::new(dir);
        if !target.is_dir() {
            match fs::create_dir(target) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::ReadOnlyFilesystem => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let name = Path::new(dir.trim_start_matches('/'));
        let layer = ensure_dir_nofollow_in(layers_fd.as_fd(), name, 0o700, 0o700)?;
        let upper = ensure_dir_nofollow_in(layer.as_fd(), Path::new("upper"), 0o700, 0o700)?;
        ensure_dir_nofollow_in(layer.as_fd(), Path::new("work"), 0o700, 0o700)?;
        own_dir_by_root(&upper, mode)?;
        let layer = layers.join(name);
        let options = CString::new(overlay_options(
            target,
            &layer.join("upper"),
            &layer.join("work"),
        ))?;
        let mut retries = 0;
        loop {
            match mount("overlay", target, "overlay", flags, options.as_c_str()) {
                Err(Errno::BUSY) if retries < LAYER_BUSY_RETRIES => {
                    retries += 1;
                    thread::sleep(LAYER_BUSY_WAIT);
                }
                result => return result.map_err(io::Error::from),
            }
        }
    }

    /// Makes the open `fd` root's, with `mode`, if it is a regular file (or
    /// directory, unless `regular_only`) and isn't so already, through the
    /// descriptor. The owner changes first, which clears a setuid bit,
    /// then the mode.
    fn own_by_root(fd: &OwnedFd, mode: RawMode, regular_only: bool) -> io::Result<()> {
        let stat = fstat(fd)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        let allowed = match kind {
            FileType::RegularFile => true,
            FileType::Directory => !regular_only,
            _ => false,
        };
        if !allowed {
            return Ok(());
        }
        let owned = stat.st_uid == 0 && stat.st_gid == 0;
        if !owned {
            fchown(fd, Some(0), Some(0))?;
        }
        if !owned || stat.st_mode & 0o7777 != mode {
            fchmod(fd, Mode::from_raw_mode(mode))?;
        }
        Ok(())
    }

    /// Makes every regular file in [`SUDOERS_DIR`] root's, mode `0440`,
    /// iterating directly through the directory's descriptor, reached
    /// without following a symbolic link anywhere along its path, and
    /// opening each file in it without following one either.
    fn own_sudoers_rules() -> io::Result<()> {
        let Some(fd) = open_nofollow_from_root(SUDOERS_DIR, OFlags::RDONLY | OFlags::DIRECTORY)?
        else {
            return Ok(());
        };
        for entry in Dir::read_from(&fd)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            if !matches!(entry.file_type(), FileType::RegularFile | FileType::Unknown) {
                continue;
            }
            let name = OsStr::from_bytes(name.to_bytes());
            if let Some(file) =
                open_child_nofollow(fd.as_fd(), name, OFlags::RDONLY | OFlags::NONBLOCK)?
            {
                own_by_root(&file, 0o440, true)?;
            }
        }
        Ok(())
    }

    /// Brings up the loopback interface, which a microVM's kernel leaves
    /// down: the apps' proxy listens on it. A failure is logged; the Seat
    /// still draws, without a way out.
    pub fn bring_up_loopback() {
        if let Err(error) = crate::netdev::bring_up_loopback() {
            tracing::error!(%error, "bringing up the loopback interface failed");
        }
    }

    /// Whether `target` is a mount point, by the kernel's mount table; a
    /// mounted `/proc` is known by its own entries.
    pub(crate) fn is_mounted(target: &str) -> bool {
        if target == "/proc" {
            return Path::new("/proc/self/mounts").exists();
        }
        fs::read_to_string("/proc/self/mounts").is_ok_and(|mounts| {
            mounts
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(target))
        })
    }

    /// How often shutting down checks whether every process exited.
    const STOP_POLL: Duration = Duration::from_millis(20);

    /// Stops every other process before the VM powers off: `SIGTERM`, up
    /// to `grace` for them to exit (so the browser saves its profile),
    /// then `SIGKILL` for the rest, reaping as they go.
    pub fn stop_all_processes(grace: Duration) {
        signal_all(Signal::TERM);
        let deadline = Instant::now() + grace;
        while reap_exited() && Instant::now() < deadline {
            thread::sleep(STOP_POLL);
        }
        signal_all(Signal::KILL);
        let deadline = Instant::now() + grace;
        while reap_exited() && Instant::now() < deadline {
            thread::sleep(STOP_POLL);
        }
    }

    /// Sends `signal` to every process but PID 1, by `/proc`.
    fn signal_all(signal: Signal) {
        let Ok(entries) = fs::read_dir("/proc") else {
            return;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            if !pid.is_init() {
                // Kernel threads ignore it; one that already exited is gone.
                let _ = kill_process(pid, signal);
            }
        }
    }

    /// Flushes the disks and powers the VM off: PID 1 never just exits,
    /// which would panic the kernel.
    ///
    /// # Errors
    ///
    /// When the kernel refuses, as when the guest is not PID 1.
    pub fn power_off() -> io::Result<()> {
        rustix::fs::sync();
        reboot(RebootCommand::PowerOff).map_err(io::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use rustix::io::Errno;
    use rustix::process::Pid;

    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
        seat:x:1000:1000::/home/seat:/bin/sh\n\
        broken:x:abc:1:::\n";

    #[test]
    fn finds_the_seat_user_in_passwd() {
        assert_eq!(
            SeatUser::lookup(PASSWD, "seat"),
            Some(SeatUser {
                uid: 1000,
                gid: 1000
            })
        );
        assert_eq!(SeatUser::lookup(PASSWD, "nobody"), None);
        assert_eq!(SeatUser::lookup(PASSWD, "broken"), None);
        assert_eq!(SeatUser::lookup("seat", "seat"), None);
    }

    #[test]
    fn apps_start_in_their_home_with_only_the_seat_environment() {
        let out = std::env::temp_dir().join(format!("hotseat-launch-{}", std::process::id()));
        let _ = fs::remove_file(&out);
        let script = format!("env > {}; echo \"CWD=$(pwd -P)\" >> {0}", out.display());
        let launcher = AppLauncher::new(
            "/bin/sh",
            vec!["-c".into(), script.into()],
            Path::new("/run/hotseat/wayland-0"),
            Path::new("/run/hotseat"),
            Some("unix:/run/hotseat/pulse/native".to_owned()),
            None,
        )
        .with_session_bus("unix:path=/run/hotseat/bus");
        // The zone is set on a clone, as the session sets it.
        launcher.time_zone().set(Some("Europe/Amsterdam"));
        launcher.launch(None).expect("starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        let env = loop {
            if let Ok(env) = fs::read_to_string(&out)
                && env.contains("CWD=")
            {
                break env;
            }
            assert!(Instant::now() < deadline, "the app never ran");
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = fs::remove_file(&out);
        let mut vars: Vec<&str> = env
            .lines()
            .filter_map(|line| line.split('=').next())
            .filter(|name| !matches!(*name, "PWD" | "SHLVL" | "_" | "OLDPWD" | "CWD"))
            .collect();
        vars.sort_unstable();
        assert_eq!(
            vars,
            [
                "ACCESSIBILITY_ENABLED",
                "AT_SPI_BUS_ADDRESS",
                "DBUS_SESSION_BUS_ADDRESS",
                "GTK_USE_PORTAL",
                "HOME",
                "LANG",
                "MALLOC_ARENA_MAX",
                "PATH",
                "PULSE_SERVER",
                "QT_ACCESSIBILITY",
                "QT_LINUX_ACCESSIBILITY_ALWAYS_ON",
                "TZ",
                "WAYLAND_DISPLAY",
                "XCURSOR_SIZE",
                "XCURSOR_THEME",
                "XDG_RUNTIME_DIR",
                "XDG_SESSION_TYPE"
            ]
        );
        assert!(env.contains("WAYLAND_DISPLAY=wayland-0\n"));
        assert!(env.contains("AT_SPI_BUS_ADDRESS=unix:path=/run/hotseat/bus\n"));
        assert!(env.contains("GTK_USE_PORTAL=1\n"));
        assert!(env.contains("LANG=C.UTF-8\n"));
        assert!(env.contains("MALLOC_ARENA_MAX=2\n"));
        assert!(env.contains("XCURSOR_THEME=Adwaita\n"));
        assert!(env.contains("XCURSOR_SIZE=24\n"));
        assert!(env.contains("TZ=Europe/Amsterdam\n"));
        let home = seat_home(None).canonicalize().expect("a home");
        assert!(
            env.contains(&format!("CWD={}\n", home.display())),
            "starts in {}: {env}",
            home.display()
        );
    }

    #[test]
    fn localtime_links_to_a_zone_of_the_database_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("hotseat-localtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let database = root.join("zoneinfo");
        fs::create_dir_all(database.join("Europe")).expect("database");
        fs::write(database.join("Europe/Amsterdam"), b"TZif").expect("zone");
        fs::write(root.join("secret"), b"TZif").expect("file");
        let localtime = root.join("localtime");
        fs::write(&localtime, b"the old zone").expect("localtime");

        link_localtime(&database, &localtime, "Europe/Amsterdam").expect("links");
        assert_eq!(
            fs::read_link(&localtime).expect("a link"),
            database.join("Europe/Amsterdam")
        );
        for refused in ["Mars/Olympus", "../secret", "Europe"] {
            assert!(
                link_localtime(&database, &localtime, refused).is_err(),
                "{refused}"
            );
        }
        assert_eq!(
            fs::read_link(&localtime).expect("a link"),
            database.join("Europe/Amsterdam"),
            "kept"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_system_layer_overlays_its_directory_without_index_or_metadata_copies() {
        assert_eq!(
            overlay_options(
                Path::new("/usr"),
                Path::new("/run/hotseat-private/overlay/usr/upper"),
                Path::new("/run/hotseat-private/overlay/usr/work"),
            ),
            "lowerdir=/usr,upperdir=/run/hotseat-private/overlay/usr/upper,\
             workdir=/run/hotseat-private/overlay/usr/work,index=off,metacopy=off"
        );
    }

    #[test]
    fn the_data_disk_is_the_disk_that_isnt_the_root() {
        let firecracker = "/dev/root / squashfs ro,relatime 0 0\nproc /proc proc rw 0 0\n";
        let libkrun = "/dev/root / virtiofs rw,relatime 0 0\ntmpfs /run tmpfs rw 0 0\n";
        // Firecracker: the first disk is the root, the second the data.
        assert_eq!(
            find_data_disk_from(firecracker, true, true),
            Some("/dev/vdb")
        );
        // libkrun: the root is shared over virtiofs, the one disk is data.
        assert_eq!(find_data_disk_from(libkrun, true, false), Some("/dev/vda"));
        // No disk, as with a libkrun without block devices, or gVisor.
        assert_eq!(find_data_disk_from(libkrun, false, false), None);
        // A first disk that is the root is never data, nor one under an
        // unknown root.
        assert_eq!(find_data_disk_from(firecracker, true, false), None);
        assert_eq!(
            find_data_disk_from("/dev/vda / ext4 rw 0 0\n", true, false),
            None
        );
        assert_eq!(find_data_disk_from("", true, false), None);
        // The entry on top counts.
        assert_eq!(
            find_data_disk_from(
                "rootfs / rootfs rw 0 0\n/dev/root / virtiofs rw 0 0\n",
                true,
                false
            ),
            Some("/dev/vda")
        );
    }

    #[test]
    fn zram_swaps_as_much_as_the_vms_memory_within_bounds_in_whole_pages() {
        const MIB: u64 = 1 << 20;
        assert_eq!(zram_size(2048 * MIB, 4096), 2048 * MIB);
        assert_eq!(zram_size(2048 * MIB + 5000, 16384), 2048 * MIB);
        assert_eq!(zram_size(128 * MIB, 4096), 256 * MIB);
        assert_eq!(zram_size(64 * 1024 * MIB, 4096), 8 * 1024 * MIB);
    }

    #[test]
    fn zram_compresses_with_zstd_else_lz4_else_its_own() {
        assert_eq!(
            zram_compressor("lzo [lzo-rle] lz4 lz4hc zstd"),
            Some("zstd")
        );
        assert_eq!(zram_compressor("lzo-rle [lz4] deflate"), Some("lz4"));
        assert_eq!(zram_compressor("lzo [zstd]"), Some("zstd"));
        assert_eq!(zram_compressor("[lzo-rle] lz4hc zstdx"), None);
        assert_eq!(zram_compressor(""), None);
    }

    /// The `u32` at `offset` in `header`.
    fn word(header: &[u8], offset: usize) -> u32 {
        u32::from_ne_bytes(header[offset..offset + 4].try_into().expect("four bytes"))
    }

    #[test]
    fn a_swap_header_is_linux_version_1_on_one_page() {
        for (page_size, size, last_page) in [(4096, 1 << 30, 262_143), (16384, 1 << 30, 65_535)] {
            let header = swap_header(size, page_size).expect("a header");
            assert_eq!(header.len(), page_size);
            assert!(header[..1024].iter().all(|&byte| byte == 0), "no boot code");
            assert_eq!(word(&header, 1024), 1, "version");
            assert_eq!(word(&header, 1028), last_page, "last page");
            assert_eq!(word(&header, 1032), 0, "bad pages");
            assert_eq!(&header[page_size - 10..], b"SWAPSPACE2");
            assert!(
                header[1036..page_size - 10].iter().all(|&byte| byte == 0),
                "no UUID, label or bad pages"
            );
        }
    }

    #[test]
    fn a_swap_header_needs_a_page_past_itself_and_a_countable_size() {
        assert!(swap_header(4096, 4096).is_none());
        assert!(swap_header(8192, 4096).is_some());
        assert!(swap_header(4096 << 33, 4096).is_none());
        assert!(swap_header(1 << 30, 0).is_none());
    }

    #[test]
    fn only_an_all_zero_disk_is_blank() {
        let mut header = [0_u8; DISK_HEADER_LEN];
        assert!(is_blank_header(&header));
        // ext4's magic, in its superblock at 1024.
        header[1024 + 0x38] = 0x53;
        header[1024 + 0x39] = 0xef;
        assert!(!is_blank_header(&header));
        let mut header = [0_u8; DISK_HEADER_LEN];
        header[DISK_HEADER_LEN - 1] = 1;
        assert!(!is_blank_header(&header));
        assert!(!is_blank_header(&[]));
    }

    /// `dir`, opened.
    fn open_dir(dir: &Path) -> OwnedFd {
        openat(CWD, dir, WALK_DIR_FLAGS, Mode::empty()).expect("opens")
    }

    #[test]
    fn a_no_follow_open_walks_real_directories_only() {
        let dir = scratch("nofollow-open");
        fs::create_dir_all(dir.join("usr/lib/sudo")).expect("mkdir");
        fs::write(dir.join("usr/lib/sudo/sudoers.so"), "plugin").expect("writes");
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("sudo")).expect("mkdir");
        fs::write(outside.join("sudo/sudoers.so"), "outside").expect("writes");
        set_mode(&outside.join("sudo/sudoers.so"), 0o600);
        let base = open_dir(&dir);

        let found = open_nofollow_in(
            base.as_fd(),
            Path::new("usr/lib/sudo/sudoers.so"),
            OFlags::RDONLY,
        )
        .expect("walks")
        .expect("found");
        let mut text = String::new();
        io::Read::read_to_string(&mut fs::File::from(found), &mut text).expect("reads");
        assert_eq!(text, "plugin");
        assert!(
            open_nofollow_in(base.as_fd(), Path::new("usr/missing/x"), OFlags::RDONLY)
                .expect("walks")
                .is_none()
        );

        // A link as the last name is refused.
        std::os::unix::fs::symlink(outside.join("sudo/sudoers.so"), dir.join("usr/link.so"))
            .expect("symlink");
        assert!(
            open_nofollow_in(base.as_fd(), Path::new("usr/link.so"), OFlags::RDONLY)
                .expect("walks")
                .is_none()
        );

        // A link in place of a directory along the way is refused too.
        fs::remove_dir_all(dir.join("usr/lib")).expect("removes");
        std::os::unix::fs::symlink(&outside, dir.join("usr/lib")).expect("symlink");
        assert!(
            open_nofollow_in(
                base.as_fd(),
                Path::new("usr/lib/sudo/sudoers.so"),
                OFlags::RDONLY
            )
            .expect("walks")
            .is_none()
        );
        assert_eq!(owner_and_mode(&outside.join("sudo/sudoers.so")).1, 0o600);
        assert_eq!(
            fs::read_to_string(outside.join("sudo/sudoers.so")).expect("reads"),
            "outside"
        );

        // A path that climbs out is refused outright.
        assert!(
            open_nofollow_in(base.as_fd(), Path::new("usr/../outside"), OFlags::RDONLY).is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_no_follow_mkdir_makes_nothing_through_a_link() {
        let dir = scratch("nofollow-mkdir");
        let base = open_dir(&dir);
        ensure_dir_nofollow_in(
            base.as_fd(),
            Path::new("var/lib/apt/lists/partial"),
            0o755,
            0o700,
        )
        .expect("makes");
        assert_eq!(owner_and_mode(&dir.join("var/lib/apt")).1, 0o755);
        assert_eq!(
            owner_and_mode(&dir.join("var/lib/apt/lists/partial")).1,
            0o700
        );
        // Again, with everything there already.
        ensure_dir_nofollow_in(
            base.as_fd(),
            Path::new("var/lib/apt/lists/partial"),
            0o755,
            0o700,
        )
        .expect("keeps");

        let outside = dir.join("outside");
        fs::create_dir_all(&outside).expect("mkdir");
        fs::remove_dir_all(dir.join("var/lib/apt")).expect("removes");
        std::os::unix::fs::symlink(&outside, dir.join("var/lib/apt")).expect("symlink");
        ensure_dir_nofollow_in(
            base.as_fd(),
            Path::new("var/lib/apt/lists/partial"),
            0o755,
            0o700,
        )
        .expect_err("a link along the way is refused");
        assert!(
            fs::read_dir(&outside).expect("lists").next().is_none(),
            "nothing is made where the link points"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bus_addresses_escape_all_but_the_safe_characters() {
        assert_eq!(
            bus_address(Path::new("/run/hotseat/bus")),
            "unix:path=/run/hotseat/bus"
        );
        assert_eq!(
            bus_address(Path::new("/tmp/a b;c=d/bus")),
            "unix:path=/tmp/a%20b%3bc%3dd/bus"
        );
    }

    #[test]
    fn a_page_is_never_read_as_a_flag() {
        let out = std::env::temp_dir().join(format!("hotseat-args-{}", std::process::id()));
        let _ = fs::remove_file(&out);
        let script = format!(
            "printf '%s\\n' \"$@\" > {}.tmp && mv {0}.tmp {0}",
            out.display()
        );
        let launcher = AppLauncher::new(
            "/bin/sh",
            vec!["-c".into(), script.into(), "sh".into()],
            Path::new("/run/hotseat/wayland-0"),
            Path::new("/run/hotseat"),
            None,
            None,
        );
        for refused in ["--remote-debugging-port=9222", "", "https://a.test/\n--x"] {
            let error = launcher.launch(Some(refused)).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        launcher
            .launch(Some("https://example.test/?q=--flag"))
            .expect("starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        let args = loop {
            if let Ok(args) = fs::read_to_string(&out) {
                break args;
            }
            assert!(Instant::now() < deadline, "the app never ran");
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = fs::remove_file(&out);
        assert_eq!(args, "--\nhttps://example.test/?q=--flag\n");
    }

    /// Waits for `path` to be written, and returns what it holds.
    fn written(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                let _ = fs::remove_file(path);
                break text;
            }
            assert!(Instant::now() < deadline, "the app never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn any_app_starts_directly_and_the_browser_with_its_own_arguments() {
        let dir = std::env::temp_dir().join(format!("hotseat-apps-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        let browser = dir.join("browser");
        let browser_out = dir.join("browser.out");
        fs::write(
            &browser,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {0}.tmp && mv {0}.tmp {0}\n",
                browser_out.display()
            ),
        )
        .expect("writes");
        fs::set_permissions(&browser, PermissionsExt::from_mode(0o755)).expect("chmod");
        let launcher = AppLauncher::new(
            browser.clone(),
            vec!["--ozone-platform=wayland".into()],
            Path::new("/run/hotseat/wayland-0"),
            Path::new("/run/hotseat"),
            None,
            None,
        );

        // An app's arguments reach it as they are: `$HOME` stays text,
        // as no shell reads it.
        let out = dir.join("app.out");
        let script = format!(
            "printf '%s\\n' \"$@\" > {0}.tmp && mv {0}.tmp {0}",
            out.display()
        );
        launcher
            .launch_command(
                OsStr::new("/bin/sh"),
                &[
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    "a b".into(),
                    "$HOME".into(),
                ],
            )
            .expect("starts");
        assert_eq!(written(&out), "a b\n$HOME\n");

        // The browser, named from a desktop entry, gets its own arguments.
        launcher
            .launch_command(OsStr::new("/usr/bin/browser"), &["--from-entry".into()])
            .expect("starts");
        assert_eq!(written(&browser_out), "--ozone-platform=wayland\n");

        let empty = launcher
            .launch_command(OsStr::new(""), &[])
            .expect_err("refused");
        assert_eq!(empty.kind(), io::ErrorKind::InvalidInput);
        let _ = fs::remove_dir_all(&dir);
    }

    fn me() -> SeatUser {
        SeatUser {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        }
    }

    /// The owner and permission bits of `path`, not following a link.
    fn owner_and_mode(path: &Path) -> (u32, u32) {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path).expect("stat");
        (metadata.uid(), metadata.mode() & 0o7777)
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, PermissionsExt::from_mode(mode)).expect("chmod");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hotseat-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// The home's own folders, as the image's home skeleton holds them.
    fn folders() -> Vec<OsString> {
        ["Desktop", "Documents", "Downloads"]
            .map(OsString::from)
            .to_vec()
    }

    #[test]
    fn a_home_its_user_owns_is_kept_and_gets_the_skeletons_folders() {
        let dir = scratch("home");
        let home = dir.join("seat");
        // The skeleton's folders, but not what is hidden, a file or a link.
        let skel = dir.join("skel");
        for folder in ["Desktop", "Documents", "Downloads", ".config"] {
            fs::create_dir_all(skel.join(folder)).expect("mkdir");
        }
        fs::write(skel.join(".bashrc"), "").expect("writes");
        fs::write(skel.join("README"), "").expect("writes");
        std::os::unix::fs::symlink(&dir, skel.join("Linked")).expect("symlink");
        let skeleton = home_folders(&skel);
        assert_eq!(skeleton, folders());
        prepare_home(&home, (me(), &skeleton), true, |_| {
            panic!("an owned home stays")
        })
        .expect("prepares");
        assert_eq!(owner_and_mode(&home).0, me().uid);
        for folder in ["Desktop", "Documents", "Downloads"] {
            assert_eq!(owner_and_mode(&home.join(folder)).0, me().uid, "{folder}");
        }
        for never in [".config", "README", "Linked"] {
            assert!(!home.join(never).exists(), "{never}");
        }
        // Again, with everything there already.
        prepare_home(&home, (me(), &folders()), true, |_| {
            panic!("an owned home stays")
        })
        .expect("prepares");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_owned_home_its_user_cant_write_gets_its_owners_bits_back() {
        let dir = scratch("readonly-home");
        let home = dir.join("seat");
        fs::create_dir_all(home.join("Documents")).expect("mkdir");
        set_mode(&home.join("Documents"), 0o500);
        set_mode(&home, 0o555);
        prepare_home(&home, (me(), &folders()), false, |_| {
            panic!("an owned home is never replaced")
        })
        .expect("prepares");
        assert_eq!(owner_and_mode(&home), (me().uid, 0o755));
        assert_eq!(owner_and_mode(&home.join("Documents")), (me().uid, 0o700));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_documents_link_out_of_the_home_is_refused_and_its_target_left_alone() {
        let dir = scratch("files-link");
        let home = dir.join("seat");
        let target = dir.join("target");
        fs::create_dir_all(&home).expect("mkdir");
        fs::create_dir_all(&target).expect("mkdir");
        set_mode(&target, 0o500);
        std::os::unix::fs::symlink(&target, home.join("Documents")).expect("symlink");
        let before = owner_and_mode(&target);

        prepare_home(&home, (me(), &folders()), true, |_| {
            panic!("an owned home stays")
        })
        .expect_err("a link in place of `Documents` is refused");

        assert_eq!(
            owner_and_mode(&target),
            before,
            "the link's target is untouched"
        );
        assert!(
            fs::symlink_metadata(home.join("Documents"))
                .expect("stat")
                .file_type()
                .is_symlink(),
            "the link stays a link"
        );
        set_mode(&target, 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_home_under_a_read_only_parent_is_opened_without_mkdir() {
        let dir = scratch("ro-parent");
        let parent = dir.join("home");
        let home = parent.join("seat");
        fs::create_dir_all(&home).expect("mkdir");
        set_mode(&home, 0o555);
        set_mode(&parent, 0o555);

        prepare_home(&home, (me(), &folders()), false, |_| {
            panic!("an owned home is never replaced")
        })
        .expect("prepares under a read-only parent");
        assert_eq!(owner_and_mode(&home), (me().uid, 0o755));
        assert_eq!(owner_and_mode(&home.join("Documents")).0, me().uid);

        set_mode(&parent, 0o755);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_home_that_is_a_link_is_refused_and_its_target_left_alone() {
        let dir = scratch("home-link");
        let home = dir.join("seat");
        let target = dir.join("target");
        fs::create_dir_all(&target).expect("mkdir");
        set_mode(&target, 0o500);
        std::os::unix::fs::symlink(&target, &home).expect("symlink");
        let before = owner_and_mode(&target);

        prepare_home(&home, (me(), &folders()), true, |_| {
            panic!("a link is never replaced")
        })
        .expect_err("a link in place of `home` is refused");
        assert_eq!(owner_and_mode(&target), before);

        set_mode(&target, 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_home_whose_owner_cant_change_is_replaced() {
        if rustix::process::getuid().is_root() {
            // Root changes any owner: there is nothing to fall back from.
            return;
        }
        let dir = scratch("other");
        let home = dir.join("seat");
        let other = SeatUser {
            uid: me().uid + 1,
            gid: me().gid,
        };
        let mut replaced = false;
        let result = prepare_home(&home, (other, &folders()), true, |path| {
            assert_eq!(path, home.as_path());
            replaced = true;
            Err(io::Error::other("no memory file system here"))
        });
        assert!(replaced, "the home that stayed someone else's is replaced");
        assert_eq!(
            result.expect_err("the replacement failed").to_string(),
            "no memory file system here"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mounted_home_whose_owner_cant_change_is_never_replaced() {
        if rustix::process::getuid().is_root() {
            return;
        }
        let dir = scratch("mounted");
        let home = dir.join("seat");
        fs::create_dir_all(&home).expect("mkdir");
        fs::write(home.join("kept"), "the person's data").expect("writes");
        let other = SeatUser {
            uid: me().uid + 1,
            gid: me().gid,
        };
        prepare_home(&home, (other, &folders()), false, |_| {
            panic!("a mounted home is never replaced")
        })
        .expect_err("the home stays someone else's");
        assert_eq!(
            fs::read_to_string(home.join("kept")).expect("reads"),
            "the person's data"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_owned_child_is_killed_and_collected_when_stopped() {
        let child = OwnedChild::spawn(Command::new("sleep").arg("30")).expect("spawns");
        let pid = Pid::from_raw(i32::try_from(child.child.id()).expect("pid")).expect("pid");
        reap_zombies();
        child.stop().expect("stops");
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(Errno::SRCH),
            "the child is gone, not a zombie"
        );
    }

    #[test]
    fn an_owned_child_the_reaper_collected_is_never_signalled() {
        let child = OwnedChild::spawn(&mut Command::new("true")).expect("spawns");
        // PID 1's reaper gets there first: its PID is free for reuse, so
        // stopping the child must not kill or wait on it, which would fail.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !owned()
            .iter()
            .any(|&(token, _, reaped)| token == child.token && reaped)
        {
            assert!(Instant::now() < deadline, "the child never exited");
            reap_zombies();
            std::thread::sleep(Duration::from_millis(10));
        }
        child.stop().expect("nothing left to stop");
    }

    #[test]
    fn a_no_follow_mkdir_opens_existing_dirs_under_a_read_only_parent() {
        let dir = scratch("ro-nofollow-mkdir");
        let existing = dir.join("var");
        fs::create_dir_all(&existing).expect("mkdir");
        set_mode(&dir, 0o555);
        let base = open_dir_nofollow(CWD, &dir).expect("opens read-only base");

        let leaf =
            ensure_dir_nofollow_in(base.as_fd(), Path::new("var/lib/apt/partial"), 0o755, 0o700)
                .expect("walks existing dir under read-only parent and creates children");
        assert!(fstat(&leaf).is_ok());
        assert!(existing.join("lib/apt/partial").is_dir());

        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&dir);
    }
}
