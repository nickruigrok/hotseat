//! The libkrun driver: each Seat is a microVM on Hypervisor.framework
//! (macOS) or KVM (Linux), booted by `libkrun`.
//!
//! `krun_start_enter` never returns: it turns the calling process into the
//! VM and exits it when the guest stops. So each Seat runs in its own child
//! process, `hotseat _krun-vm`, which loads `libkrun` at runtime and enters
//! the VM ([`enter_vm`]). One `hotseat serve` then runs many Seats, and
//! destroying a Seat kills and reaps its child and deletes its directory.
//!
//! Each Seat boots its own copy of the root file system, in its directory,
//! copy-on-write where the file system can: what one Seat writes no other
//! sees, and it goes with the Seat.
//!
//! The guest listens on vsock; libkrun bridges that port to a Unix socket in
//! the Seat's directory, which the host dials. The VM gets no network
//! device and no socket impersonation: a Seat on this driver has no egress.
//!
//! `libkrun` is loaded with `dlopen`, so `hotseat` builds, and its other
//! drivers run, where it isn't installed.

use std::convert::Infallible;
use std::ffi::{CString, OsStr, c_char};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use hotseat_proto::SeatSpec;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::driver::{DriverKind, GuestTransport, RunningSeat, SeatDriver};
use crate::tokens::hex;
use crate::{HostError, Result};

/// Overrides where `libkrun` is loaded from.
pub const LIBRARY_ENV: &str = "HOTSEAT_LIBKRUN_PATH";
/// The hidden `hotseat` subcommand that enters one VM.
pub const VM_SUBCOMMAND: &str = "_krun-vm";
/// Where the guest binary sits in the root file system.
pub const GUEST_PATH: &str = "/sbin/hotseat-guest";
/// The vsock port the guest listens on.
pub const GUEST_VSOCK_PORT: u32 = 1024;
/// The socket libkrun bridges the guest's port to, in the Seat's directory.
const SOCKET_NAME: &str = "guest.sock";
/// The Seat's own root file system, in its directory.
const ROOTFS_NAME: &str = "rootfs";

/// How `cp` copies a root file system, tried in order: cloned file by file
/// with `clonefile` on APFS, else copied.
#[cfg(target_os = "macos")]
const COPY_ARGS: &[&[&str]] = &[&["-c", "-a"], &["-a"]];
/// How `cp` copies a root file system: reflinked where the file system
/// can (Btrfs, XFS), else copied.
#[cfg(not(target_os = "macos"))]
const COPY_ARGS: &[&[&str]] = &[&["-a", "--reflink=auto"]];

/// Where `libkrun` is looked for, after [`LIBRARY_ENV`].
#[cfg(target_os = "macos")]
const LIBRARY_CANDIDATES: &[&str] = &[
    "/opt/homebrew/lib/libkrun.dylib",
    "/usr/local/lib/libkrun.dylib",
    "libkrun.dylib",
];
#[cfg(not(target_os = "macos"))]
const LIBRARY_CANDIDATES: &[&str] = &["libkrun.so.1", "libkrun.so"];

/// How to install `libkrun` here.
#[cfg(target_os = "macos")]
pub const INSTALL_GUIDANCE: &str = "install it with `brew tap slp/krun && brew install libkrun`, \
     or set HOTSEAT_LIBKRUN_PATH to libkrun.dylib; `hotseat` needs the \
     com.apple.security.hypervisor entitlement to start VMs";
/// How to install `libkrun` here.
#[cfg(not(target_os = "macos"))]
pub const INSTALL_GUIDANCE: &str = "install libkrun from your distribution or build it from \
     source, or set HOTSEAT_LIBKRUN_PATH to libkrun.so";

/// Whether `libkrun` loads here, for `hotseat doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibkrunStatus {
    /// It loaded from this path.
    Available(PathBuf),
    /// None of these loaded.
    Missing {
        /// Every path tried, in order.
        tried: Vec<PathBuf>,
    },
}

/// The paths `libkrun` is loaded from, in order.
fn candidates() -> Vec<PathBuf> {
    std::env::var_os(LIBRARY_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(LIBRARY_CANDIDATES.iter().map(PathBuf::from))
        .collect()
}

/// Looks for a `libkrun` that loads.
#[must_use]
pub fn probe() -> LibkrunStatus {
    let tried = candidates();
    for path in &tried {
        if ffi::Krun::load(path).is_ok() {
            return LibkrunStatus::Available(path.clone());
        }
    }
    LibkrunStatus::Missing { tried }
}

/// Runs Seats as libkrun microVMs.
#[derive(Debug)]
pub struct LibkrunDriver {
    rootfs: PathBuf,
    helper: PathBuf,
}

impl LibkrunDriver {
    /// A driver booting the root file system directory at `rootfs`, which
    /// holds the guest at [`GUEST_PATH`].
    ///
    /// # Errors
    ///
    /// [`HostError::Driver`] when `libkrun` doesn't load, the root file
    /// system has no guest, or this executable can't be found to start VMs
    /// with.
    pub fn new(rootfs: &Path) -> Result<Self> {
        if let LibkrunStatus::Missing { .. } = probe() {
            return Err(HostError::Driver(format!(
                "libkrun is not installed: {INSTALL_GUIDANCE}"
            )));
        }
        let guest = rootfs.join(GUEST_PATH.trim_start_matches('/'));
        if !guest.is_file() {
            return Err(HostError::Driver(format!(
                "{} is not a Seat root file system: it has no {GUEST_PATH}; build one with \
                 image/rootfs/build.sh --format=dir",
                rootfs.display()
            )));
        }
        let rootfs = rootfs.canonicalize()?;
        let helper = std::env::current_exe()?;
        Ok(Self { rootfs, helper })
    }
}

#[async_trait]
impl SeatDriver for LibkrunDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Libkrun
    }

    fn supports_snapshots(&self) -> bool {
        false
    }

    /// The VM has no network device.
    fn supports_egress(&self) -> bool {
        false
    }

    async fn create(&self, spec: &SeatSpec) -> Result<Box<dyn RunningSeat>> {
        // Deleted with everything in it if the Seat doesn't start.
        let dir = SeatDir::create()?;
        let root = dir.path().join(ROOTFS_NAME);
        clone_rootfs(&self.rootfs, &root).await?;
        let socket = dir.path().join(SOCKET_NAME);
        let child = Command::new(&self.helper)
            .arg(VM_SUBCOMMAND)
            .arg("--root")
            .arg(&root)
            .arg("--socket")
            .arg(&socket)
            .arg("--vcpus")
            .arg(spec.resources.vcpus.to_string())
            .arg("--memory-mb")
            .arg(spec.resources.memory_mb.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Box::new(KrunSeat {
            child: Mutex::new(child),
            transport: GuestTransport::Unix(socket),
            dir,
        }))
    }

    async fn restore(&self, _snapshot: &Path, _spec: &SeatSpec) -> Result<Box<dyn RunningSeat>> {
        Err(HostError::SnapshotsUnsupported(DriverKind::Libkrun))
    }
}

/// Copies the root file system `template` to `target`, which doesn't exist
/// yet, copy-on-write where the file system can.
async fn clone_rootfs(template: &Path, target: &Path) -> Result<()> {
    let mut failure = Vec::new();
    for args in COPY_ARGS {
        let copied = Command::new("cp")
            .args(*args)
            .arg(template)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        if copied.status.success() {
            return Ok(());
        }
        failure = copied.stderr;
        // What a failed copy left, before the next way tries again.
        remove_all(target)?;
    }
    Err(HostError::Driver(format!(
        "couldn't copy the root file system {} for a Seat: {}",
        template.display(),
        String::from_utf8_lossy(&failure).trim()
    )))
}

/// Deletes `path` and everything in it; nothing there is no error.
fn remove_all(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A fresh directory only this user can read, for one Seat's socket and
/// root file system. Deleted, with everything in it, when dropped.
#[derive(Debug)]
struct SeatDir(PathBuf);

impl SeatDir {
    fn create() -> Result<Self> {
        let mut id = [0; 8];
        getrandom::fill(&mut id).map_err(|error| HostError::Random(error.to_string()))?;
        let dir = std::env::temp_dir().join(format!("hotseat-{}", hex(&id)));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SeatDir {
    fn drop(&mut self) {
        if let Err(error) = remove_all(&self.0) {
            tracing::warn!(%error, dir = %self.0.display(), "deleting a Seat's directory failed");
        }
    }
}

/// One Seat's VM process.
#[derive(Debug)]
struct KrunSeat {
    child: Mutex<Child>,
    transport: GuestTransport,
    dir: SeatDir,
}

/// A Seat dropped without being destroyed, such as one whose start was
/// cancelled, still goes: its VM is killed, then its directory deleted.
impl Drop for KrunSeat {
    fn drop(&mut self) {
        // Its result needs no check: a VM already stopped has nothing to
        // kill. `dir` is deleted after this, as it drops.
        let _ = self.child.get_mut().start_kill();
    }
}

#[async_trait]
impl RunningSeat for KrunSeat {
    fn transport(&self) -> &GuestTransport {
        &self.transport
    }

    async fn pause(&self, _target: &Path) -> Result<()> {
        Err(HostError::SnapshotsUnsupported(DriverKind::Libkrun))
    }

    async fn destroy(mut self: Box<Self>) -> Result<()> {
        let child = self.child.get_mut();
        // A VM that already stopped has nothing left to kill.
        let stopped = match child.try_wait() {
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(_) => child.kill().await,
        };
        // Deleted off the async worker even when the VM couldn't be stopped.
        let dir = self.dir.path().to_path_buf();
        let removed = tokio::task::spawn_blocking(move || remove_all(&dir))
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        stopped?;
        removed?;
        Ok(())
    }
}

/// What `hotseat _krun-vm` boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrunVm {
    /// The root file system directory.
    pub root: PathBuf,
    /// The Unix socket the guest's vsock port is bridged to.
    pub socket: PathBuf,
    /// Virtual CPUs.
    pub vcpus: u8,
    /// Memory in MiB.
    pub memory_mb: u32,
}

/// Turns this process into the VM `vm` describes. Returns only on failure;
/// otherwise the process exits when the guest stops.
///
/// # Errors
///
/// [`HostError::Driver`] when `libkrun` doesn't load or refuses the VM.
pub fn enter_vm(vm: &KrunVm) -> Result<Infallible> {
    let krun = candidates()
        .iter()
        .find_map(|path| ffi::Krun::load(path).ok())
        .ok_or_else(|| {
            HostError::Driver(format!("libkrun is not installed: {INSTALL_GUIDANCE}"))
        })?;
    let root = c_path(&vm.root)?;
    let socket = c_path(&vm.socket)?;
    let exec = c_string(GUEST_PATH)?;
    let args = [
        c_string("--vsock-port")?,
        c_string(&GUEST_VSOCK_PORT.to_string())?,
    ];
    let env = [c_string("PATH=/usr/sbin:/usr/bin:/sbin:/bin")?];
    krun.enter(&ffi::VmConfig {
        vcpus: vm.vcpus,
        memory_mb: vm.memory_mb,
        root: &root,
        socket: &socket,
        port: GUEST_VSOCK_PORT,
        exec: &exec,
        args: &args,
        env: &env,
    })
}

fn c_path(path: &Path) -> Result<CString> {
    c_bytes(path.as_os_str())
}

fn c_string(text: &str) -> Result<CString> {
    c_bytes(OsStr::new(text))
}

fn c_bytes(text: &OsStr) -> Result<CString> {
    CString::new(text.as_bytes())
        .map_err(|_| HostError::Driver(format!("{} contains a NUL byte", text.display())))
}

/// A NULL-terminated array of pointers into `strings`, which must outlive
/// it.
fn c_array(strings: &[CString]) -> Vec<*const c_char> {
    strings
        .iter()
        .map(|string| string.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect()
}

mod ffi {
    //! The few `libkrun` calls that boot a VM, through `dlopen`.
    #![allow(unsafe_code)]

    use std::convert::Infallible;
    use std::ffi::{CStr, CString, c_char};
    use std::path::Path;

    use libloading::Library;

    use super::c_array;
    use crate::{HostError, Result};

    type CreateCtx = unsafe extern "C" fn() -> i32;
    type SetVmConfig = unsafe extern "C" fn(u32, u8, u32) -> i32;
    type SetRoot = unsafe extern "C" fn(u32, *const c_char) -> i32;
    type DisableImplicitVsock = unsafe extern "C" fn(u32) -> i32;
    type AddVsock = unsafe extern "C" fn(u32, u32) -> i32;
    type AddVsockPort2 = unsafe extern "C" fn(u32, u32, *const c_char, bool) -> i32;
    type SetExec =
        unsafe extern "C" fn(u32, *const c_char, *const *const c_char, *const *const c_char) -> i32;
    type StartEnter = unsafe extern "C" fn(u32) -> i32;

    /// No transparent socket impersonation: the VM gets no network.
    const NO_TSI_FEATURES: u32 = 0;

    /// What [`Krun::enter`] boots.
    pub(super) struct VmConfig<'a> {
        pub(super) vcpus: u8,
        pub(super) memory_mb: u32,
        pub(super) root: &'a CStr,
        pub(super) socket: &'a CStr,
        pub(super) port: u32,
        pub(super) exec: &'a CStr,
        pub(super) args: &'a [CString],
        pub(super) env: &'a [CString],
    }

    /// A loaded `libkrun`.
    pub(super) struct Krun {
        library: Library,
    }

    impl Krun {
        /// Loads `libkrun` from `path`.
        pub(super) fn load(path: &Path) -> Result<Self, libloading::Error> {
            // SAFETY: loading runs the library's initializers. `libkrun`'s
            // have no preconditions on the loading process, and the paths
            // tried are the operator's own (`HOTSEAT_LIBKRUN_PATH`) or the
            // system's library directories.
            let library = unsafe { Library::new(path.as_os_str()) }?;
            Ok(Self { library })
        }

        /// Calls `name`, a `libkrun` function of type `F`, through `call`,
        /// and turns a negative return into an error.
        fn call<F: Copy>(&self, name: &str, call: impl FnOnce(F) -> i32) -> Result<i32> {
            // SAFETY: each `F` used below is the exact C signature
            // `libkrun.h` declares for `name`, and the symbol is used only
            // while `self.library` keeps the library loaded.
            let function = unsafe { self.library.get::<F>(name) }
                .map_err(|error| HostError::Driver(format!("libkrun has no {name}: {error}")))?;
            let result = call(*function);
            if result < 0 {
                return Err(HostError::Driver(format!(
                    "{name} failed: {}",
                    std::io::Error::from_raw_os_error(result.saturating_neg())
                )));
            }
            Ok(result)
        }

        /// Configures a VM and enters it. Each call passes exactly the
        /// arguments `libkrun.h` declares; libkrun copies the strings and
        /// arrays it keeps, so they need only outlive the call.
        pub(super) fn enter(&self, vm: &VmConfig<'_>) -> Result<Infallible> {
            // SAFETY: `krun_create_ctx` takes no arguments.
            let ctx = self.call::<CreateCtx>("krun_create_ctx", |f| unsafe { f() })?;
            let ctx = u32::try_from(ctx)
                .map_err(|_| HostError::Driver("krun_create_ctx returned no context".to_owned()))?;
            self.call::<SetVmConfig>("krun_set_vm_config", |f| {
                // SAFETY: a context id and two integers.
                unsafe { f(ctx, vm.vcpus, vm.memory_mb) }
            })?;
            self.call::<SetRoot>("krun_set_root", |f| {
                // SAFETY: `vm.root` is a NUL-terminated string that outlives
                // the call.
                unsafe { f(ctx, vm.root.as_ptr()) }
            })?;
            // Replaces the default vsock device, which impersonates the
            // guest's sockets on the host's network, with one that doesn't.
            self.call::<DisableImplicitVsock>("krun_disable_implicit_vsock", |f| {
                // SAFETY: a context id.
                unsafe { f(ctx) }
            })?;
            self.call::<AddVsock>("krun_add_vsock", |f| {
                // SAFETY: a context id and a flags integer.
                unsafe { f(ctx, NO_TSI_FEATURES) }
            })?;
            self.call::<AddVsockPort2>("krun_add_vsock_port2", |f| {
                // SAFETY: `vm.socket` is a NUL-terminated string that
                // outlives the call.
                unsafe { f(ctx, vm.port, vm.socket.as_ptr(), true) }
            })?;
            let argv = c_array(vm.args);
            let envp = c_array(vm.env);
            self.call::<SetExec>("krun_set_exec", |f| {
                // SAFETY: `vm.exec` is a NUL-terminated string; `argv` and
                // `envp` are NULL-terminated arrays of pointers into
                // `vm.args` and `vm.env`; all outlive the call.
                unsafe { f(ctx, vm.exec.as_ptr(), argv.as_ptr(), envp.as_ptr()) }
            })?;
            // SAFETY: a context id. On success it never returns.
            self.call::<StartEnter>("krun_start_enter", |f| unsafe { f(ctx) })?;
            Err(HostError::Driver(
                "krun_start_enter returned without starting the VM".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// A Seat on `dir` whose VM is a process that waits.
    fn seat(dir: SeatDir) -> KrunSeat {
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawns");
        KrunSeat {
            child: Mutex::new(child),
            transport: GuestTransport::Unix(dir.path().join(SOCKET_NAME)),
            dir,
        }
    }

    /// A Seat directory holding its own copy of a small root file system.
    async fn seat_dir_with_root(template: &Path) -> (SeatDir, PathBuf) {
        let dir = SeatDir::create().expect("creates");
        let root = dir.path().join(ROOTFS_NAME);
        clone_rootfs(template, &root).await.expect("copies");
        (dir, root)
    }

    fn template() -> SeatDir {
        let template = SeatDir::create().expect("creates");
        fs::create_dir(template.path().join("etc")).expect("mkdir");
        fs::write(template.path().join("etc/hostname"), "template").expect("writes");
        template
    }

    #[tokio::test]
    async fn each_seat_writes_only_its_own_root() {
        let template = template();
        let (one, root) = seat_dir_with_root(template.path()).await;
        let (_two, other) = seat_dir_with_root(template.path()).await;
        assert_eq!(
            fs::read_to_string(root.join("etc/hostname")).expect("reads"),
            "template"
        );

        fs::write(root.join("etc/hostname"), "seat").expect("writes");
        fs::write(root.join("etc/new"), "seat").expect("writes");
        fs::remove_dir_all(root.join("etc")).expect("removes");
        for untouched in [template.path(), other.as_path()] {
            assert_eq!(
                fs::read_to_string(untouched.join("etc/hostname")).expect("reads"),
                "template"
            );
            assert!(!untouched.join("etc/new").exists());
        }

        let dir = one.path().to_owned();
        Box::new(seat(one)).destroy().await.expect("destroys");
        assert!(!dir.exists());
        assert!(template.path().join("etc/hostname").is_file());
    }

    #[tokio::test]
    async fn a_seat_dropped_unfinished_leaves_nothing() {
        let template = template();
        let (dir, _root) = seat_dir_with_root(template.path()).await;
        let path = dir.path().to_owned();
        drop(seat(dir));
        assert!(!path.exists());

        // A copy that fails leaves nothing behind either.
        let dir = SeatDir::create().expect("creates");
        let path = dir.path().to_owned();
        let missing = path.join("no-such-template");
        assert!(matches!(
            clone_rootfs(&missing, &path.join(ROOTFS_NAME)).await,
            Err(HostError::Driver(_))
        ));
        assert!(!path.join(ROOTFS_NAME).exists());
        drop(dir);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_seat_whose_vm_already_stopped_is_still_deleted() {
        let template = template();
        let (dir, _root) = seat_dir_with_root(template.path()).await;
        let path = dir.path().to_owned();
        let seat = seat(dir);
        seat.child.lock().await.kill().await.expect("kills");
        Box::new(seat).destroy().await.expect("destroys");
        assert!(!path.exists());
    }
}
