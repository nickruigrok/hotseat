//! What `hotseat-guest` does as PID 1 inside a Seat's VM: mounts the
//! pseudo-filesystems, reaps orphaned processes, powers the VM off on
//! shutdown, and starts apps as the unprivileged `seat` user.
//!
//! The PID 1 duties are Linux-only. [`SeatUser`], [`AppLauncher`],
//! [`OwnedChild`] and [`reap_zombies`] work on any Unix, so a guest run by
//! hand for development starts apps as itself.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, wait};

/// The unprivileged account apps run as.
pub const SEAT_USER: &str = "seat";
/// The account's home, where its browser profile lives.
pub const SEAT_HOME: &str = "/home/seat";
/// The programs apps find, and nothing from the guest's own environment.
pub(crate) const APP_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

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

    /// Makes `command` run as this user, with no supplementary groups.
    pub fn apply(self, command: &mut Command) {
        command.uid(self.uid).gid(self.gid);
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

/// Starts apps on the Seat's desktop: the browser, at a page or blank.
#[derive(Debug, Clone)]
pub struct AppLauncher {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(&'static str, OsString)>,
    user: Option<SeatUser>,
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
            ("HOME", home.into_os_string()),
            ("PATH", OsString::from(APP_PATH)),
        ];
        if let Some(server) = pulse_server {
            env.push(("PULSE_SERVER", OsString::from(server)));
        }
        Self {
            program: program.into(),
            args,
            env,
            user,
        }
    }

    /// Points X11 apps at the Seat's X11 `display`, such as `:0`.
    #[must_use]
    pub fn with_x11_display(mut self, display: &str) -> Self {
        self.env.push(("DISPLAY", OsString::from(display)));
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
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .args(url.map(|url| ["--", url]).into_iter().flatten())
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0);
        if let Some(user) = self.user {
            user.apply(&mut command);
        }
        command.spawn().map(drop)
    }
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
mod pid1 {
    use std::ffi::CStr;
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::mount::{MountFlags, mount};
    use rustix::process::{Pid, Signal, kill_process};
    use rustix::system::{RebootCommand, reboot};

    use super::reap_exited;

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
    fn is_mounted(target: &str) -> bool {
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
    fn apps_start_with_only_the_seat_environment() {
        let out = std::env::temp_dir().join(format!("hotseat-launch-{}", std::process::id()));
        let _ = fs::remove_file(&out);
        let script = format!("env > {}", out.display());
        let launcher = AppLauncher::new(
            "/bin/sh",
            vec!["-c".into(), script.into()],
            Path::new("/run/hotseat/wayland-0"),
            Path::new("/run/hotseat"),
            Some("unix:/run/hotseat/pulse/native".to_owned()),
            None,
        );
        launcher.launch(None).expect("starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        let env = loop {
            if let Ok(env) = fs::read_to_string(&out)
                && env.contains("PULSE_SERVER")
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
            .filter(|name| !matches!(*name, "PWD" | "SHLVL" | "_" | "OLDPWD"))
            .collect();
        vars.sort_unstable();
        assert_eq!(
            vars,
            [
                "HOME",
                "PATH",
                "PULSE_SERVER",
                "WAYLAND_DISPLAY",
                "XDG_RUNTIME_DIR",
                "XDG_SESSION_TYPE"
            ]
        );
        assert!(env.contains("WAYLAND_DISPLAY=wayland-0\n"));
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
