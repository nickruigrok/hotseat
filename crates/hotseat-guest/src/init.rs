//! What `hotseat-guest` does as PID 1 inside a Seat's VM: mounts the
//! pseudo-filesystems and the system directories' writable layers, reaps
//! orphaned processes, powers the VM off on shutdown, and starts apps as
//! the unprivileged `seat` user, in the app container when there is one
//! ([`crate::contain`]).
//!
//! The PID 1 duties are Linux-only. [`SeatUser`], [`AppLauncher`],
//! [`OwnedChild`] and [`reap_zombies`] work on any Unix, so a guest run by
//! hand for development starts apps as itself.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::fchown;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustix::fs::{CWD, FileType, Mode, OFlags, RawMode, fchmod, fstat, mkdirat, openat};
use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, wait};

use crate::contain::SpawnRequest;

/// The unprivileged account apps run as.
pub const SEAT_USER: &str = "seat";
/// The account's home, where its browser profile lives.
pub const SEAT_HOME: &str = "/home/seat";
pub(crate) use crate::apps::APP_PATH;
/// Where files put on the Seat go in its home, as [`crate::files`] has it.
const HOME_FILES: &str = "files";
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

/// Makes [`SEAT_HOME`] and its `files` the `seat` user's to write, when
/// the guest runs as root and apps run as `user`.
///
/// A root file system shared from the host by an unprivileged user, as
/// libkrun's is, can show the home owned by root and refuse to change
/// that; the browser, which keeps its profile there, then can't start. A
/// home that stays someone else's is replaced by an empty one in memory,
/// for the life of the Seat, unless the home is a mount point of its own,
/// such as Firecracker's home disk: an empty home in memory would hide what
/// the person kept there. Run it after the home disk is mounted. A failure
/// is logged: the Seat still draws.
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
    match prepare_home(Path::new(SEAT_HOME), user, !mounted, mount_memory_home) {
        Ok(()) => {}
        Err(error) if mounted => {
            tracing::error!(%error, home = SEAT_HOME, "the Seat's mounted home isn't writable by its user");
        }
        Err(error) => {
            tracing::warn!(%error, home = SEAT_HOME, "the Seat's home isn't writable by its user");
        }
    }
}

/// Makes `home` and its `files` `user`'s: by changing their owner and
/// mode, or, when `home`'s owner can't be changed and `allow_replace`
/// holds, through `replace`, which puts an empty directory over it.
///
/// `user` may write to `home`, so anything in it may be a trap: `files`
/// is opened from `home`'s descriptor without following a symbolic link,
/// and owner and mode change only on the descriptors, never by path, so
/// root never hands `user` a directory a link points to.
fn prepare_home(
    home: &Path,
    user: SeatUser,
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
    match mkdirat(&home_fd, HOME_FILES, Mode::from_raw_mode(DIR_MODE)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(errno) => return Err(errno.into()),
    }
    let files_fd = match open_dir_nofollow(&home_fd, HOME_FILES) {
        Ok(fd) => fd,
        Err(errno @ (Errno::LOOP | Errno::NOTDIR | Errno::MLINK)) => {
            tracing::warn!(home = %home.display(), "the home's `files` is not a directory; it stays as it is");
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the home's `files` is a symbolic link or no directory: {}",
                    io::Error::from(errno)
                ),
            ));
        }
        Err(errno) => return Err(errno.into()),
    };
    if make_owned(&files_fd, user)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the home's `files` owner can't change",
        ))
    }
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
/// and search bits; whether it is so now.
fn make_owned(dir: &OwnedFd, user: SeatUser) -> io::Result<bool> {
    let mut stat = fstat(dir)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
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
    let mode = Mode::from_raw_mode(stat.st_mode);
    if !mode.contains(Mode::RWXU) {
        fchmod(dir, mode | Mode::RWXU)?;
    }
    Ok(true)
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

/// Starts apps on the Seat's desktop: the browser, at a page or blank, or
/// any other app.
#[derive(Debug, Clone)]
pub struct AppLauncher {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(&'static str, OsString)>,
    user: Option<SeatUser>,
    /// Where apps start, such as a terminal's first directory.
    home: PathBuf,
    /// Where apps start, if not beside the guest.
    #[cfg(target_os = "linux")]
    container: Option<std::sync::Arc<crate::contain::AppContainer>>,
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
        ];
        if let Some(server) = pulse_server {
            env.push(("PULSE_SERVER", OsString::from(server)));
        }
        Self {
            program: program.into(),
            args,
            env,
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
    pub fn with_container(
        mut self,
        container: std::sync::Arc<crate::contain::AppContainer>,
    ) -> Self {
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
    /// accessibility bus too ([`start_session_bus`]).
    #[must_use]
    pub fn with_session_bus(mut self, address: &str) -> Self {
        for name in ["DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"] {
            self.env.push((name, OsString::from(address)));
        }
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

    /// Whether `program` is the browser, by its file name.
    fn is_browser(&self, program: &OsStr) -> bool {
        Path::new(program).file_name() == Path::new(&self.program).file_name()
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
                .collect(),
            cwd: self.home.is_dir().then(|| self.home.clone()),
            uid: self.user.map(|user| user.uid),
            gid: self.user.map(|user| user.gid),
        };
        #[cfg(target_os = "linux")]
        if let Some(container) = &self.container {
            return container.spawn(&request);
        }
        let mut command = request.command();
        #[cfg(target_os = "linux")]
        if self.user.is_some() {
            crate::contain::confine_unprivileged(&mut command);
        }
        command.spawn().map(drop)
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

#[cfg(target_os = "linux")]
pub use pid1::{
    bring_up_loopback, is_pid1, mount_home_disk, mount_pseudo_filesystems, power_off,
    stop_all_processes,
};
#[cfg(target_os = "linux")]
pub(crate) use pid1::{is_mounted, mount_system_layers};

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
    use std::ffi::{CStr, CString};
    use std::fs::{self, DirBuilder, Permissions};
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, chown, fchown};
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::fs::{CWD, Dir, FileType, Mode, OFlags, RawMode, fchmod, fstat, openat};
    use rustix::io::Errno;
    use rustix::mount::{MountFlags, mount};
    use rustix::process::{Pid, Signal, kill_process};
    use rustix::system::{RebootCommand, reboot};

    use super::{overlay_options, reap_exited};
    use crate::contain::PRIVATE_DIR;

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

    /// The disk a microVM gives the Seat for `/home/seat`, its second drive.
    const HOME_DISK: &str = "/dev/vdb";

    /// Mounts the Seat's home disk at `/home/seat` when the VM has one, as
    /// Firecracker's Seats do: their root file system is read-only.
    pub fn mount_home_disk() {
        if !Path::new(HOME_DISK).exists() || is_mounted(super::SEAT_HOME) {
            return;
        }
        let mounted = fs::create_dir_all(super::SEAT_HOME).and_then(|()| {
            mount(
                HOME_DISK,
                super::SEAT_HOME,
                "ext4",
                MountFlags::NOSUID.union(MountFlags::NODEV),
                c"",
            )
            .map_err(io::Error::from)
        });
        if let Err(error) = mounted {
            tracing::error!(%error, "mounting the home disk failed");
        }
    }

    /// The system directories installing packages writes to, with their
    /// mount flags and canonical root-owned modes: `/usr` keeps setuid
    /// programs, as `sudo`, and explicit `0:0` modes prevent an
    /// unprivileged host virtiofs share from making `/usr` or `/etc`
    /// non-root or group-writable (which `sudo` refuses to trust).
    const SYSTEM_LAYERS: &[(&str, MountFlags, u32)] = &[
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

    /// Mounts a fresh container-private `tmpfs` (without `nosuid`, so
    /// `/usr/bin/sudo` stays setuid) at [`PRIVATE_DIR`] inside the
    /// container's private mount namespace, puts a writable `overlay` in it
    /// over each system directory installing packages writes to, restores
    /// `sudo`'s ownership and modes through file descriptors, and ensures
    /// `apt`'s `partial` directories exist. Because the `tmpfs` belongs
    /// solely to this mount namespace, a restarted container always starts
    /// from clean layers with no `EBUSY` race and no state from an earlier
    /// instance, and the kernel reclaims its memory when the namespace ends.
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
        for &(dir, flags, mode) in SYSTEM_LAYERS {
            if let Err(error) = mount_layer(Path::new(PRIVATE_DIR), dir, flags, mode) {
                tracing::warn!(%error, dir, "a system directory stays read-only");
            }
        }
        for &(path, mode) in SUDO_FILES {
            if let Err(error) = own_by_root(CWD, path, mode, false) {
                tracing::warn!(%error, path, "sudo may not trust a file it needs");
            }
        }
        if let Err(error) = own_sudoers_rules() {
            tracing::warn!(%error, "sudo may not trust its rules");
        }
        for dir in APT_PARTIAL_DIRS {
            let made = Path::new(dir)
                .parent()
                .map_or(Ok(()), |parent| {
                    DirBuilder::new().recursive(true).mode(0o755).create(parent)
                })
                .and_then(|()| DirBuilder::new().recursive(true).mode(0o700).create(dir));
            if let Err(error) = made {
                tracing::debug!(%error, dir, "apt's download directory couldn't be made");
            }
        }
    }

    /// Mounts an `overlay` over `dir` whose writable layer is in `private`,
    /// owned by `0:0` with `mode`. A missing `dir` is made, unless the
    /// root file system is read-only, when it is skipped.
    fn mount_layer(private: &Path, dir: &str, flags: MountFlags, mode: u32) -> io::Result<()> {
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
        let layer = private.join("overlay").join(dir.trim_start_matches('/'));
        let (upper, work) = (layer.join("upper"), layer.join("work"));
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&work)?;
        // The merged directory shows the upper one's owner and mode.
        chown(&upper, Some(0), Some(0))?;
        fs::set_permissions(&upper, Permissions::from_mode(mode))?;
        let options = CString::new(overlay_options(target, &upper, &work))?;
        mount("overlay", target, "overlay", flags, options.as_c_str()).map_err(io::Error::from)
    }

    /// Makes `path` in `dir` root's, with `mode`, if it exists as a regular
    /// file (or directory, unless `regular_only`) and isn't so already,
    /// through its descriptor and never through a symbolic link. The owner
    /// changes first, which clears a setuid bit, then the mode.
    fn own_by_root(
        dir: impl AsFd,
        path: impl rustix::path::Arg,
        mode: RawMode,
        regular_only: bool,
    ) -> io::Result<()> {
        let fd = match openat(
            dir,
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::LOOP) => return Ok(()),
            Err(errno) => return Err(errno.into()),
        };
        let stat = fstat(&fd)?;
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
            fchown(&fd, Some(0), Some(0))?;
        }
        if !owned || stat.st_mode & 0o7777 != mode {
            fchmod(&fd, Mode::from_raw_mode(mode))?;
        }
        Ok(())
    }

    /// Makes every regular file in [`SUDOERS_DIR`] root's, mode `0440`,
    /// iterating directly through the opened directory descriptor so a
    /// symlink planted in place of the directory can never be followed.
    fn own_sudoers_rules() -> io::Result<()> {
        let fd = match openat(
            CWD,
            SUDOERS_DIR,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(()),
            Err(errno) => return Err(errno.into()),
        };
        for entry in Dir::read_from(&fd)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            if matches!(entry.file_type(), FileType::RegularFile | FileType::Unknown) {
                own_by_root(&fd, name, 0o440, true)?;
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
                "HOME",
                "LANG",
                "PATH",
                "PULSE_SERVER",
                "QT_ACCESSIBILITY",
                "QT_LINUX_ACCESSIBILITY_ALWAYS_ON",
                "WAYLAND_DISPLAY",
                "XDG_RUNTIME_DIR",
                "XDG_SESSION_TYPE"
            ]
        );
        assert!(env.contains("WAYLAND_DISPLAY=wayland-0\n"));
        assert!(env.contains("AT_SPI_BUS_ADDRESS=unix:path=/run/hotseat/bus\n"));
        assert!(env.contains("LANG=C.UTF-8\n"));
        let home = seat_home(None).canonicalize().expect("a home");
        assert!(
            env.contains(&format!("CWD={}\n", home.display())),
            "starts in {}: {env}",
            home.display()
        );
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
        fs::set_permissions(
            &browser,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("chmod");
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
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
            .expect("chmod");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hotseat-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn a_home_its_user_owns_is_kept_and_gets_its_files() {
        let dir = scratch("home");
        let home = dir.join("seat");
        prepare_home(&home, me(), true, |_| panic!("an owned home stays")).expect("prepares");
        assert_eq!(owner_and_mode(&home).0, me().uid);
        assert_eq!(owner_and_mode(&home.join("files")).0, me().uid);
        // Again, with everything there already.
        prepare_home(&home, me(), true, |_| panic!("an owned home stays")).expect("prepares");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_owned_home_its_user_cant_write_gets_its_owners_bits_back() {
        let dir = scratch("readonly-home");
        let home = dir.join("seat");
        fs::create_dir_all(home.join("files")).expect("mkdir");
        set_mode(&home.join("files"), 0o500);
        set_mode(&home, 0o555);
        prepare_home(&home, me(), false, |_| {
            panic!("an owned home is never replaced")
        })
        .expect("prepares");
        assert_eq!(owner_and_mode(&home), (me().uid, 0o755));
        assert_eq!(owner_and_mode(&home.join("files")), (me().uid, 0o700));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_files_link_out_of_the_home_is_refused_and_its_target_left_alone() {
        let dir = scratch("files-link");
        let home = dir.join("seat");
        let target = dir.join("target");
        fs::create_dir_all(&home).expect("mkdir");
        fs::create_dir_all(&target).expect("mkdir");
        set_mode(&target, 0o500);
        std::os::unix::fs::symlink(&target, home.join("files")).expect("symlink");
        let before = owner_and_mode(&target);

        prepare_home(&home, me(), true, |_| panic!("an owned home stays"))
            .expect_err("a link in place of `files` is refused");

        assert_eq!(
            owner_and_mode(&target),
            before,
            "the link's target is untouched"
        );
        assert!(
            fs::symlink_metadata(home.join("files"))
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

        prepare_home(&home, me(), false, |_| {
            panic!("an owned home is never replaced")
        })
        .expect("prepares under a read-only parent");
        assert_eq!(owner_and_mode(&home), (me().uid, 0o755));
        assert_eq!(owner_and_mode(&home.join("files")).0, me().uid);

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

        prepare_home(&home, me(), true, |_| panic!("a link is never replaced"))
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
        let result = prepare_home(&home, other, true, |path| {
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
        prepare_home(&home, other, false, |_| {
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
}
