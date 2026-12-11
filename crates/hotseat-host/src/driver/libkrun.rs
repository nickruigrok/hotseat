//! The libkrun driver: each Seat is a microVM on Hypervisor.framework
//! (macOS) or KVM (Linux), booted by `libkrun`.
//!
//! `krun_start_enter` never returns: it turns the calling process into the
//! VM and exits it when the guest stops. So each Seat runs in its own child
//! process, `hotseat _krun-vm`, which loads `libkrun` at runtime and enters
//! the VM ([`enter_vm`]). One `hotseat serve` then runs many Seats, and
//! destroying a Seat kills and reaps its child and deletes its directory.
//!
//! Every Seat boots the one root file system, which no Seat can change: a
//! `rootfs.squashfs` image, attached read-only as the VM's first disk and
//! mounted as its root, or a directory, shared read-only over virtiofs. A
//! `libkrun` too old to share a directory read-only boots each Seat on its
//! own copy of it instead, copy-on-write where the file system can, in the
//! Seat's directory.
//!
//! A `libkrun` built with block devices (`blk`) gives each Seat a sparse
//! data disk too, for `/home/seat` and the writable layers of the system
//! directories installing packages writes to, so installed packages take no
//! memory: its persistent profile's `home.ext4`, or its own in its
//! directory. The host only makes a blank sparse file; the guest formats a
//! disk that is all zeros on its first boot, so macOS needs no
//! `mkfs.ext4`. A Seat's own disk goes with it, so libkrun never flushes
//! it to the host's drive; a profile's is flushed as the guest asks. A
//! `libkrun` without block devices runs Seats without a data disk, boots no
//! image, and refuses a Seat with a profile.
//!
//! The guest listens on vsock; libkrun bridges that port to a Unix socket in
//! the Seat's directory, which the host dials. The VM gets no network
//! device and no socket impersonation: its only way out is the host vsock
//! port [`EGRESS_VSOCK_PORT`], which libkrun joins to the Seat's egress
//! proxy on another Unix socket in its directory.
//!
//! `libkrun` is loaded with `dlopen`, so `hotseat` builds, and its other
//! drivers run, where it isn't installed. It loads `libkrunfw` by bare name
//! in turn, so each VM process gets the directory `libkrun` came from on its
//! loader's search path ([`library_search_env`]).
//!
//! The VM process never shares the terminal `hotseat` runs in: libkrun puts
//! a terminal on its standard streams into raw mode, which would garble the
//! CLI's output and swallow Ctrl+C. Its streams are pipes instead, logged at
//! `debug` level under the `hotseat_guest` target, or nothing when that
//! level is off there, and it runs in its own process group, so Ctrl+C
//! reaches `hotseat`, which stops the VM itself.

use std::convert::Infallible;
use std::ffi::{CString, OsStr, OsString, c_char};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use hotseat_proto::SeatSpec;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::driver::{
    DriverKind, EGRESS_VSOCK_PORT, GUEST_PATH, GUEST_VSOCK_PORT, GuestTransport, RunningSeat,
    SeatDir, SeatDriver, clone_path, default_data_dir, ensure_blank_disk, remove_all_blocking,
    stop_child,
};
use crate::network::{EgressGuard, EgressProxy, SystemUpstream};
use crate::profiles::{ProfileLease, Profiles};
use crate::{HostError, Result};

/// Overrides where `libkrun` is loaded from.
pub const LIBRARY_ENV: &str = "HOTSEAT_LIBKRUN_PATH";
/// The hidden `hotseat` subcommand that enters one VM.
pub const VM_SUBCOMMAND: &str = "_krun-vm";
/// The socket libkrun bridges the guest's port to, in the Seat's directory.
const SOCKET_NAME: &str = "guest.sock";
/// The egress proxy's socket, in the Seat's directory, which libkrun dials
/// for each guest connection to [`EGRESS_VSOCK_PORT`].
const EGRESS_SOCKET_NAME: &str = "egress.sock";
/// The Seat's own copy of the root file system, in its directory, for a
/// `libkrun` that can't share one read-only.
const ROOTFS_NAME: &str = "rootfs";
/// The Seat's own data disk, in its directory, when it has no profile.
const DATA_DISK_NAME: &str = "data.ext4";
/// The longest line of the VM process's output logged as one event; a
/// longer one is logged in pieces.
const MAX_LOG_LINE: u64 = 4096;

/// The variable the dynamic loader searches for a library loaded by bare
/// name, after the places it always searches.
#[cfg(target_os = "macos")]
const LIBRARY_SEARCH_VAR: &str = "DYLD_FALLBACK_LIBRARY_PATH";
#[cfg(not(target_os = "macos"))]
const LIBRARY_SEARCH_VAR: &str = "LD_LIBRARY_PATH";
/// What the loader searches when [`LIBRARY_SEARCH_VAR`] is unset, which
/// setting it replaces: kept after the library's own directory. Linux's
/// loader searches its defaults either way.
#[cfg(target_os = "macos")]
const LIBRARY_SEARCH_DEFAULTS: &[&str] = &["/usr/local/lib", "/usr/lib"];
#[cfg(not(target_os = "macos"))]
const LIBRARY_SEARCH_DEFAULTS: &[&str] = &[];

/// The file name `libkrun` is bundled under, in a data directory's or an
/// unpacked release's `lib`.
#[cfg(target_os = "macos")]
const LIBRARY_NAME: &str = "libkrun.dylib";
#[cfg(not(target_os = "macos"))]
const LIBRARY_NAME: &str = "libkrun.so.1";

/// Where `libkrun` is looked for on the system, after the bundled copies.
#[cfg(target_os = "macos")]
const SYSTEM_CANDIDATES: &[&str] = &[
    "/usr/local/lib/libkrun.dylib",
    "/opt/homebrew/lib/libkrun.dylib",
    "libkrun.dylib",
];
#[cfg(not(target_os = "macos"))]
const SYSTEM_CANDIDATES: &[&str] = &["libkrun.so.1", "libkrun.so"];

/// How to install `libkrun` here.
#[cfg(target_os = "macos")]
pub const INSTALL_GUIDANCE: &str = "install Hotseat with `curl -fsSL \
     https://raw.githubusercontent.com/nickruigrok/hotseat/main/install.sh | sh` (which bundles \
     libkrun), or set HOTSEAT_LIBKRUN_PATH to libkrun.dylib; `hotseat` needs the \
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

/// The paths `libkrun` is loaded from, in order, each once: `env`, the
/// value of [`LIBRARY_ENV`]; the copy in `data_dir` (when given) and in
/// `default_data_dir` (where the installer puts it); the copy beside `exe`,
/// the running `hotseat`, as a release unpacks or an install prefix lays it
/// out; then the system's.
fn candidate_paths(
    env: Option<&OsStr>,
    data_dir: Option<&Path>,
    default_data_dir: &Path,
    exe: Option<&Path>,
) -> Vec<PathBuf> {
    let exe_dir = exe.and_then(Path::parent);
    let bundled = exe_dir.into_iter().flat_map(|dir| {
        [
            dir.join("lib").join(LIBRARY_NAME),
            dir.join("../share/hotseat/lib").join(LIBRARY_NAME),
        ]
    });
    let data_dirs = data_dir
        .into_iter()
        .chain(std::iter::once(default_data_dir))
        .map(|dir| dir.join("lib").join(LIBRARY_NAME));
    let all = env
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(data_dirs)
        .chain(bundled)
        .chain(SYSTEM_CANDIDATES.iter().map(PathBuf::from));
    let mut paths = Vec::new();
    for path in all {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Looks for a `libkrun` that loads, with the default data directory.
#[must_use]
pub fn probe() -> LibkrunStatus {
    probe_in(None)
}

/// Looks for a `libkrun` that loads, the installer's copy in `data_dir`
/// (the default data directory when `None`) included.
#[must_use]
pub fn probe_in(data_dir: Option<&Path>) -> LibkrunStatus {
    match load_in(data_dir) {
        Ok((path, _)) => LibkrunStatus::Available(path),
        Err(tried) => LibkrunStatus::Missing { tried },
    }
}

/// Loads the first `libkrun` of [`candidates_in`] that loads, and says
/// where it came from; every path tried when none does.
fn load_in(data_dir: Option<&Path>) -> std::result::Result<(PathBuf, ffi::Krun), Vec<PathBuf>> {
    let tried = candidates_in(data_dir);
    for path in &tried {
        if let Ok(krun) = ffi::Krun::load(path) {
            return Ok((path.clone(), krun));
        }
    }
    Err(tried)
}

/// [`candidate_paths`] for this process, with `data_dir` ahead of the
/// default data directory when given.
fn candidates_in(data_dir: Option<&Path>) -> Vec<PathBuf> {
    let default_dir = default_data_dir();
    let exe = std::env::current_exe().ok();
    candidate_paths(
        std::env::var_os(LIBRARY_ENV).as_deref(),
        data_dir,
        &default_dir,
        exe.as_deref(),
    )
}

/// The loader search path a VM process needs to find what `library`, a
/// `libkrun` loaded by that path, loads by bare name: `library`'s directory
/// first, then `current`, the variable's value now, or the loader's
/// defaults when it is unset. `None` when `library` is a bare name, which
/// the loader found on its own search path already.
#[must_use]
pub fn library_search_env(library: &Path, current: Option<&OsStr>) -> Option<OsString> {
    let dir = library.parent().filter(|dir| !dir.as_os_str().is_empty())?;
    let current: Vec<PathBuf> = match current.filter(|value| !value.is_empty()) {
        Some(value) => std::env::split_paths(value).collect(),
        None => LIBRARY_SEARCH_DEFAULTS.iter().map(PathBuf::from).collect(),
    };
    let rest = current.into_iter().filter(|entry| entry != dir);
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(rest)).ok()
}

/// How Seats boot the driver's root file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootMode {
    /// A squashfs image every Seat attaches read-only as its first disk.
    Image,
    /// A directory every Seat shares read-only over virtiofs.
    SharedDir,
    /// A directory each Seat boots its own copy of, for a `libkrun` that
    /// can't share one read-only.
    OwnCopy,
}

/// Runs Seats as libkrun microVMs.
#[derive(Debug)]
pub struct LibkrunDriver {
    rootfs: PathBuf,
    root: RootMode,
    helper: PathBuf,
    /// The `libkrun` that loaded, which each VM process loads too.
    library: PathBuf,
    /// Whether that `libkrun` attaches disks (`krun_add_disk`).
    supports_disk: bool,
    profiles: Profiles,
}

impl LibkrunDriver {
    /// A driver booting the root file system at `rootfs`: a squashfs image,
    /// or a directory that holds the guest at [`GUEST_PATH`].
    ///
    /// # Errors
    ///
    /// [`HostError::Driver`] when `libkrun` doesn't load, the root file
    /// system is neither, this `libkrun` can't boot an image, or this
    /// executable can't be found to start VMs with.
    pub fn new(rootfs: &Path) -> Result<Self> {
        Self::new_in(rootfs, None)
    }

    /// [`LibkrunDriver::new`], loading the installer's `libkrun` from
    /// `data_dir` (the default data directory when `None`) too, and keeping
    /// persistent profiles there.
    ///
    /// # Errors
    ///
    /// As [`LibkrunDriver::new`], or [`HostError::Io`] when the data
    /// directory has no absolute path.
    pub fn new_in(rootfs: &Path, data_dir: Option<&Path>) -> Result<Self> {
        let Ok((library, krun)) = load_in(data_dir) else {
            return Err(HostError::Driver(format!(
                "libkrun is not installed: {INSTALL_GUIDANCE}"
            )));
        };
        let supports_disk = krun.has_disk();
        let root = if rootfs.is_file() {
            if !supports_disk {
                return Err(HostError::Driver(format!(
                    "this libkrun can't boot the root file system image {}: it lacks block \
                     devices (blk); pass --rootfs a directory built with image/rootfs/build.sh \
                     --format=dir",
                    rootfs.display()
                )));
            }
            if !krun.has_root_disk_remount() {
                return Err(HostError::Driver(format!(
                    "this libkrun can't boot the root file system image {}: it lacks \
                     krun_set_root_disk_remount (update libkrun, or pass --rootfs a directory \
                     built with image/rootfs/build.sh --format=dir)",
                    rootfs.display()
                )));
            }
            RootMode::Image
        } else if rootfs.join(GUEST_PATH.trim_start_matches('/')).is_file() {
            if krun.has_read_only_virtiofs() {
                RootMode::SharedDir
            } else {
                RootMode::OwnCopy
            }
        } else {
            return Err(HostError::Driver(format!(
                "{} is not a Seat root file system: neither a squashfs image nor a directory \
                 with {GUEST_PATH}; build one with image/rootfs/build.sh",
                rootfs.display()
            )));
        };
        let rootfs = rootfs.canonicalize()?;
        let helper = std::env::current_exe()?;
        let data_dir = std::path::absolute(data_dir.map_or_else(default_data_dir, Path::to_owned))?;
        Ok(Self {
            rootfs,
            root,
            helper,
            library,
            supports_disk,
            profiles: Profiles::new(&data_dir),
        })
    }

    /// The Seat's data disk, made blank of `size_bytes` the first time: its
    /// profile's, when `lease` holds one, else its own in `dir`. `None` when
    /// this `libkrun` attaches no disks, which a Seat with a profile can't
    /// do without.
    fn data_disk(
        &self,
        lease: Option<&ProfileLease>,
        dir: &SeatDir,
        size_bytes: u64,
    ) -> Result<Option<PathBuf>> {
        if !self.supports_disk {
            return match lease {
                Some(_) => Err(HostError::Driver(
                    "this libkrun lacks block device support (blk); update Hotseat to use \
                     persistent profiles on libkrun"
                        .to_owned(),
                )),
                None => Ok(None),
            };
        }
        let disk = lease.map_or_else(|| dir.path().join(DATA_DISK_NAME), ProfileLease::home_disk);
        ensure_blank_disk(&disk, size_bytes)?;
        Ok(Some(disk))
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

    /// The VM has no network device; its apps reach the Seat's egress
    /// proxy over vsock.
    fn supports_egress(&self) -> bool {
        true
    }

    async fn create(
        &self,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
    ) -> Result<Box<dyn RunningSeat>> {
        // Held for the life of the Seat, and released if it doesn't start.
        let lease = spec
            .profile
            .as_ref()
            .map(|profile| self.profiles.acquire(profile.as_str()))
            .transpose()?;
        // Deleted with everything in it if the Seat doesn't start.
        let dir = SeatDir::create()?;
        let disk = self.data_disk(lease.as_ref(), &dir, spec.resources.disk_bytes())?;
        let root = match self.root {
            RootMode::Image | RootMode::SharedDir => self.rootfs.clone(),
            RootMode::OwnCopy => {
                let root = dir.path().join(ROOTFS_NAME);
                clone_path(&self.rootfs, &root).await?;
                root
            }
        };
        let socket = dir.path().join(SOCKET_NAME);
        let egress_socket = dir.path().join(EGRESS_SOCKET_NAME);
        let proxy =
            EgressProxy::start(&egress_socket, Arc::clone(egress), Arc::new(SystemUpstream))?;
        // What the VM writes to the console, and its errors, are read only
        // when someone would see them.
        let logged = tracing::enabled!(target: "hotseat_guest", tracing::Level::DEBUG);
        let output = || {
            if logged {
                Stdio::piped()
            } else {
                Stdio::null()
            }
        };
        let mut command = Command::new(&self.helper);
        command
            .arg(VM_SUBCOMMAND)
            .arg("--root")
            .arg(&root)
            .arg("--socket")
            .arg(&socket)
            .arg("--egress-socket")
            .arg(&egress_socket)
            .arg("--vcpus")
            .arg(spec.resources.vcpus.to_string())
            .arg("--memory-mb")
            .arg(spec.resources.memory_mb.to_string())
            // The same library this driver probed, not whichever loads
            // first in the VM process.
            .env(LIBRARY_ENV, &self.library)
            .stdin(Stdio::null())
            .stdout(output())
            .stderr(output())
            // Out of the terminal's foreground group: Ctrl+C stops
            // `hotseat`, which stops the VM.
            .process_group(0)
            .kill_on_drop(true);
        if self.root != RootMode::OwnCopy {
            command.arg("--shared-root");
        }
        if let Some(disk) = &disk {
            command.arg("--disk").arg(disk);
            if lease.is_some() {
                command.arg("--persistent-disk");
            }
        }
        let current = std::env::var_os(LIBRARY_SEARCH_VAR);
        if let Some(search) = library_search_env(&self.library, current.as_deref()) {
            command.env(LIBRARY_SEARCH_VAR, search);
        }
        let mut child = command.spawn()?;
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(log_output(stdout));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(log_output(stderr));
        }
        Ok(Box::new(KrunSeat {
            child: Mutex::new(child),
            transport: GuestTransport::Unix(socket),
            proxy: Some(proxy),
            dir,
            _lease: lease,
        }))
    }

    async fn restore(
        &self,
        _snapshot: &Path,
        _spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
        _lease: &mut Option<ProfileLease>,
    ) -> Result<Box<dyn RunningSeat>> {
        Err(HostError::SnapshotsUnsupported(DriverKind::Libkrun))
    }
}

/// Logs what the VM process writes, the guest's console included, a line
/// at a time, until it closes its end.
async fn log_output(output: impl AsyncRead + Unpin) {
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    while let Ok(true) = read_bounded_line(&mut output, &mut line).await {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if !text.is_empty() {
            tracing::debug!(target: "hotseat_guest", "{text}");
        }
    }
}

/// Reads the next line of `reader` into `line`, at most [`MAX_LOG_LINE`]
/// bytes of it; the rest of a longer line is the next read's. `false` at
/// the end.
async fn read_bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> std::io::Result<bool> {
    line.clear();
    let read = reader.take(MAX_LOG_LINE).read_until(b'\n', line).await?;
    Ok(read > 0)
}

/// One Seat's VM process.
#[derive(Debug)]
struct KrunSeat {
    child: Mutex<Child>,
    transport: GuestTransport,
    /// The Seat's egress proxy, until it is destroyed.
    proxy: Option<EgressProxy>,
    dir: SeatDir,
    /// The profile whose disk the VM writes, held until the Seat goes;
    /// last, so it is released after everything else.
    _lease: Option<ProfileLease>,
}

/// A Seat dropped without being destroyed, such as one whose start was
/// cancelled, still goes: its VM is killed, then its proxy stopped, its
/// directory deleted and its profile released, as the fields drop.
impl Drop for KrunSeat {
    fn drop(&mut self) {
        // Its result needs no check: a VM already stopped has nothing to
        // kill.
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
        // A VM that already stopped has nothing left to kill.
        let stopped = stop_child(self.child.get_mut()).await;
        // Stopped before its directory goes, closing every open tunnel.
        drop(self.proxy.take());
        // Deleted off the async worker even when the VM couldn't be stopped.
        let removed = remove_all_blocking(self.dir.path().to_path_buf()).await;
        stopped?;
        removed?;
        Ok(())
    }
}

/// What `hotseat _krun-vm` boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrunVm {
    /// The root file system: a squashfs image, which the VM only reads, or
    /// a directory.
    pub root: PathBuf,
    /// Whether the root directory is shared with other Seats, so the VM
    /// may only read it.
    pub shared_root: bool,
    /// The Unix socket the guest's vsock port is bridged to.
    pub socket: PathBuf,
    /// The egress proxy's Unix socket, which the guest's connections to
    /// the host's [`EGRESS_VSOCK_PORT`] are bridged to.
    pub egress_socket: PathBuf,
    /// Virtual CPUs.
    pub vcpus: u8,
    /// Memory in MiB.
    pub memory_mb: u32,
    /// The raw disk image attached as the guest's data disk, if any.
    pub disk: Option<PathBuf>,
    /// Whether that disk outlives the Seat, a profile's, so guest flushes
    /// reach the host's OS buffers (`KRUN_SYNC_RELAXED`).
    pub persistent_disk: bool,
}

/// Turns this process into the VM `vm` describes. Returns only on failure;
/// otherwise the process exits when the guest stops.
///
/// # Errors
///
/// [`HostError::Driver`] when `libkrun` doesn't load or refuses the VM.
pub fn enter_vm(vm: &KrunVm) -> Result<Infallible> {
    // The driver names the library it probed in LIBRARY_ENV, tried first.
    let (_, krun) = load_in(None)
        .map_err(|_| HostError::Driver(format!("libkrun is not installed: {INSTALL_GUIDANCE}")))?;
    let root_path = c_path(&vm.root)?;
    let root = if vm.root.is_file() {
        ffi::Root::Image(&root_path)
    } else {
        ffi::Root::Dir {
            path: &root_path,
            read_only: vm.shared_root,
        }
    };
    let socket = c_path(&vm.socket)?;
    let egress_socket = c_path(&vm.egress_socket)?;
    let disk_path = vm.disk.as_deref().map(c_path).transpose()?;
    let disk = disk_path.as_deref().map(|path| ffi::DataDisk {
        path,
        persistent: vm.persistent_disk,
    });
    let exec = c_string(GUEST_PATH)?;
    let args = [
        c_string("--vsock-port")?,
        c_string(&GUEST_VSOCK_PORT.to_string())?,
        c_string("--egress-vsock-port")?,
        c_string(&EGRESS_VSOCK_PORT.to_string())?,
    ];
    let env = [
        c_string("PATH=/usr/sbin:/usr/bin:/sbin:/bin")?,
        // Tells the guest it runs under libkrun's own init.
        c_string("HOTSEAT_SANDBOX=libkrun")?,
    ];
    krun.enter(&ffi::VmConfig {
        vcpus: vm.vcpus,
        memory_mb: vm.memory_mb,
        root,
        disk,
        socket: &socket,
        port: GUEST_VSOCK_PORT,
        egress_socket: &egress_socket,
        egress_port: EGRESS_VSOCK_PORT,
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
    type SetFreePageReportingMode = unsafe extern "C" fn(u32, u32) -> i32;
    type SetRoot = unsafe extern "C" fn(u32, *const c_char) -> i32;
    type AddVirtiofs3 = unsafe extern "C" fn(u32, *const c_char, *const c_char, u64, bool) -> i32;
    type AddDisk = unsafe extern "C" fn(u32, *const c_char, *const c_char, bool) -> i32;
    type AddDisk3 =
        unsafe extern "C" fn(u32, *const c_char, *const c_char, u32, bool, bool, u32) -> i32;
    type SetRootDiskRemount =
        unsafe extern "C" fn(u32, *const c_char, *const c_char, *const c_char) -> i32;
    type DisableImplicitVsock = unsafe extern "C" fn(u32) -> i32;
    type AddVsock = unsafe extern "C" fn(u32, u32) -> i32;
    type AddVsockPort2 = unsafe extern "C" fn(u32, u32, *const c_char, bool) -> i32;
    type SetExec =
        unsafe extern "C" fn(u32, *const c_char, *const *const c_char, *const *const c_char) -> i32;
    type StartEnter = unsafe extern "C" fn(u32) -> i32;

    /// No transparent socket impersonation: the VM gets no network, and
    /// reaches out only through the egress proxy's vsock port.
    const NO_TSI_FEATURES: u32 = 0;
    /// The data disk's id in the VM.
    const DATA_DISK_ID: &CStr = c"data";
    /// The root image's id in the VM.
    const ROOT_DISK_ID: &CStr = c"root";
    /// The device the root image is, as the first disk attached.
    const ROOT_DEVICE: &CStr = c"/dev/vda";
    /// `KRUN_FS_ROOT_TAG`: the virtiofs tag libkrun boots from.
    const ROOT_TAG: &CStr = c"/dev/root";
    /// Attaches a disk with a format and a sync mode; older `libkrun`s lack
    /// it.
    const ADD_DISK3: &str = "krun_add_disk3";
    /// Shares a directory read-only; older `libkrun`s lack it.
    const ADD_VIRTIOFS3: &str = "krun_add_virtiofs3";
    /// Mounts a disk as the root; older `libkrun`s lack it.
    const SET_ROOT_DISK_REMOUNT: &str = "krun_set_root_disk_remount";
    /// `KRUN_DISK_FORMAT_RAW`: never probed for another format.
    const DISK_FORMAT_RAW: u32 = 0;
    /// `KRUN_SYNC_NONE`: the guest's flushes are ignored, for a disk that
    /// goes with the Seat.
    const SYNC_NONE: u32 = 0;
    /// `KRUN_SYNC_RELAXED`: the guest's flushes reach the host's file
    /// system, though macOS isn't asked to flush its drive.
    const SYNC_RELAXED: u32 = 1;
    /// Sets how the guest's freed memory goes back to the host; older
    /// `libkrun`s lack it.
    const SET_FREE_PAGE_REPORTING_MODE: &str = "krun_set_balloon_free_page_reporting_mode";
    /// `KRUN_FREE_PAGE_REPORTING_MODE_REPLACE`: libkrun replaces the pages
    /// the guest reports free with fresh memory, which, unlike the default
    /// `madvise`, releases on macOS the pages the guest wrote to.
    const FREE_PAGE_REPORTING_MODE_REPLACE: u32 = 1;

    /// The root file system a VM boots.
    pub(super) enum Root<'a> {
        /// A squashfs image, attached read-only as the first disk.
        Image(&'a CStr),
        /// A directory, shared over virtiofs.
        Dir { path: &'a CStr, read_only: bool },
    }

    /// The raw image a VM keeps its data on.
    pub(super) struct DataDisk<'a> {
        pub(super) path: &'a CStr,
        /// Whether it outlives the VM, so its flushes must reach the host.
        pub(super) persistent: bool,
    }

    /// What [`Krun::enter`] boots.
    pub(super) struct VmConfig<'a> {
        pub(super) vcpus: u8,
        pub(super) memory_mb: u32,
        pub(super) root: Root<'a>,
        pub(super) disk: Option<DataDisk<'a>>,
        pub(super) socket: &'a CStr,
        pub(super) port: u32,
        pub(super) egress_socket: &'a CStr,
        pub(super) egress_port: u32,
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
            // tried are the operator's own (`HOTSEAT_LIBKRUN_PATH`), the
            // copy installed with `hotseat` (its data directory, or beside
            // the executable), or the system's library directories.
            let library = unsafe { Library::new(path.as_os_str()) }?;
            Ok(Self { library })
        }

        /// Whether this `libkrun` attaches disks: built with `blk`, it has
        /// `krun_add_disk`.
        pub(super) fn has_disk(&self) -> bool {
            self.has::<AddDisk>("krun_add_disk")
        }

        /// Whether this `libkrun` mounts a disk as the root.
        pub(super) fn has_root_disk_remount(&self) -> bool {
            self.has::<SetRootDiskRemount>(SET_ROOT_DISK_REMOUNT)
        }

        /// Whether this `libkrun` shares a directory read-only.
        pub(super) fn has_read_only_virtiofs(&self) -> bool {
            self.has::<AddVirtiofs3>(ADD_VIRTIOFS3)
        }

        /// Attaches the raw image `path` as the disk `id`, flushed to the
        /// host as `sync` says where this `libkrun` can say so: one without
        /// `krun_add_disk3` honours every flush.
        fn add_disk(
            &self,
            ctx: u32,
            id: &CStr,
            path: &CStr,
            read_only: bool,
            sync: u32,
        ) -> Result<()> {
            if self.has::<AddDisk3>(ADD_DISK3) {
                self.call::<AddDisk3>(ADD_DISK3, |f| {
                    // SAFETY: `id` and `path` are NUL-terminated strings
                    // that outlive the call; the rest are integers.
                    unsafe {
                        f(
                            ctx,
                            id.as_ptr(),
                            path.as_ptr(),
                            DISK_FORMAT_RAW,
                            read_only,
                            false,
                            sync,
                        )
                    }
                })?;
            } else {
                self.call::<AddDisk>("krun_add_disk", |f| {
                    // SAFETY: `id` and `path` are NUL-terminated strings
                    // that outlive the call.
                    unsafe { f(ctx, id.as_ptr(), path.as_ptr(), read_only) }
                })?;
            }
            Ok(())
        }

        /// Whether this `libkrun` has `name`, a function of type `F`.
        fn has<F>(&self, name: &str) -> bool {
            // SAFETY: only looks the symbol up, by the exact C signature
            // `libkrun.h` declares for it; nothing is called.
            unsafe { self.library.get::<F>(name) }.is_ok()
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
            // Memory the guest frees goes back to the host, through its
            // virtio-balloon's free page reporting. A `libkrun` without the
            // call, or one built for a TEE, which refuses it, boots as is.
            if self.has::<SetFreePageReportingMode>(SET_FREE_PAGE_REPORTING_MODE)
                && let Err(error) = self.call::<SetFreePageReportingMode>(
                    SET_FREE_PAGE_REPORTING_MODE,
                    // SAFETY: a context id and a mode integer.
                    |f| unsafe { f(ctx, FREE_PAGE_REPORTING_MODE_REPLACE) },
                )
            {
                tracing::warn!(%error, "freed guest memory stays with the VM");
            }
            match vm.root {
                // The first disk, so `/dev/vda`, read-only and never
                // flushed; libkrun boots its init from a virtiofs root of
                // its own, then switches to it.
                Root::Image(image) => {
                    self.add_disk(ctx, ROOT_DISK_ID, image, true, SYNC_NONE)?;
                    self.call::<SetRootDiskRemount>(SET_ROOT_DISK_REMOUNT, |f| {
                        // SAFETY: three NUL-terminated strings that outlive
                        // the call.
                        unsafe {
                            f(
                                ctx,
                                ROOT_DEVICE.as_ptr(),
                                c"squashfs".as_ptr(),
                                c"ro".as_ptr(),
                            )
                        }
                    })?;
                }
                // Shared with other Seats: read-only, or not at all.
                Root::Dir {
                    path,
                    read_only: true,
                } => {
                    self.call::<AddVirtiofs3>(ADD_VIRTIOFS3, |f| {
                        // SAFETY: `ROOT_TAG` and `path` are NUL-terminated
                        // strings that outlive the call; no DAX window.
                        unsafe { f(ctx, ROOT_TAG.as_ptr(), path.as_ptr(), 0, true) }
                    })?;
                }
                Root::Dir {
                    path,
                    read_only: false,
                } => {
                    self.call::<SetRoot>("krun_set_root", |f| {
                        // SAFETY: `path` is a NUL-terminated string that
                        // outlives the call.
                        unsafe { f(ctx, path.as_ptr()) }
                    })?;
                }
            }
            // Written to; after the root image, so `/dev/vdb` beside one.
            if let Some(disk) = &vm.disk {
                let sync = if disk.persistent {
                    SYNC_RELAXED
                } else {
                    SYNC_NONE
                };
                self.add_disk(ctx, DATA_DISK_ID, disk.path, false, sync)?;
            }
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
            // The host dials the guest's port; libkrun listens for it on
            // `vm.socket`.
            self.call::<AddVsockPort2>("krun_add_vsock_port2", |f| {
                // SAFETY: `vm.socket` is a NUL-terminated string that
                // outlives the call.
                unsafe { f(ctx, vm.port, vm.socket.as_ptr(), true) }
            })?;
            // The guest dials the host's egress port; libkrun connects each
            // such connection to the proxy listening on `vm.egress_socket`.
            self.call::<AddVsockPort2>("krun_add_vsock_port2", |f| {
                // SAFETY: `vm.egress_socket` is a NUL-terminated string that
                // outlives the call.
                unsafe { f(ctx, vm.egress_port, vm.egress_socket.as_ptr(), false) }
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

    use hotseat_proto::Resources;
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixStream;

    use super::*;
    use crate::network::EgressRules;

    /// A Seat on `dir` whose VM is a process that waits, with its egress
    /// proxy running.
    fn seat(dir: SeatDir) -> KrunSeat {
        seat_holding(dir, None)
    }

    /// [`seat`], holding `lease`.
    fn seat_holding(dir: SeatDir, lease: Option<ProfileLease>) -> KrunSeat {
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawns");
        let proxy = EgressProxy::start(
            &dir.path().join(EGRESS_SOCKET_NAME),
            Arc::new(EgressGuard::new(EgressRules::deny())),
            Arc::new(SystemUpstream),
        )
        .expect("starts");
        KrunSeat {
            child: Mutex::new(child),
            transport: GuestTransport::Unix(dir.path().join(SOCKET_NAME)),
            proxy: Some(proxy),
            dir,
            _lease: lease,
        }
    }

    /// Whether the proxy at `path` answers a request: it refuses it, as
    /// the Seat's policy denies everything.
    async fn proxy_answers(path: &Path) -> bool {
        let Ok(mut client) = UnixStream::connect(path).await else {
            return false;
        };
        if client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n")
            .await
            .is_err()
        {
            return false;
        }
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer).await;
        answer.starts_with(b"HTTP/1.1 403")
    }

    /// A Seat directory holding its own copy of a small root file system.
    async fn seat_dir_with_root(template: &Path) -> (SeatDir, PathBuf) {
        let dir = SeatDir::create().expect("creates");
        let root = dir.path().join(ROOTFS_NAME);
        clone_path(template, &root).await.expect("copies");
        (dir, root)
    }

    fn template() -> SeatDir {
        let template = SeatDir::create().expect("creates");
        fs::create_dir(template.path().join("etc")).expect("mkdir");
        fs::write(template.path().join("etc/hostname"), "template").expect("writes");
        template
    }

    #[test]
    fn libkrun_is_looked_for_in_order_each_path_once() {
        let custom_data = Path::new("/tmp/seat-data");
        let default_data = Path::new("/data/hotseat");
        let exe = Path::new("/opt/hotseat/bin/hotseat");
        let paths = candidate_paths(
            Some(OsStr::new("/custom/libkrun")),
            Some(custom_data),
            default_data,
            Some(exe),
        );
        let bundled: Vec<PathBuf> = vec![
            PathBuf::from("/custom/libkrun"),
            custom_data.join("lib").join(LIBRARY_NAME),
            default_data.join("lib").join(LIBRARY_NAME),
            Path::new("/opt/hotseat/bin/lib").join(LIBRARY_NAME),
            Path::new("/opt/hotseat/bin/../share/hotseat/lib").join(LIBRARY_NAME),
        ];
        let system: Vec<PathBuf> = SYSTEM_CANDIDATES.iter().map(PathBuf::from).collect();
        assert_eq!(paths, [bundled, system.clone()].concat());

        // An empty override is none; a path given twice is tried once, first.
        let twice = default_data.join("lib").join(LIBRARY_NAME);
        let paths = candidate_paths(
            Some(twice.as_os_str()),
            Some(default_data),
            default_data,
            None,
        );
        assert_eq!(paths, [vec![twice], system.clone()].concat());
        let paths = candidate_paths(Some(OsStr::new("")), None, default_data, None);
        assert_eq!(
            paths,
            [vec![default_data.join("lib").join(LIBRARY_NAME)], system].concat()
        );
    }

    #[test]
    fn the_libraries_directory_leads_the_loaders_search_path() {
        let library = Path::new("/opt/lib/libkrun.so");
        let join = |entries: &[&str]| std::env::join_paths(entries).expect("joins");
        // Unset or empty: the directory, then the loader's own defaults.
        let defaults: Vec<&str> = std::iter::once("/opt/lib")
            .chain(LIBRARY_SEARCH_DEFAULTS.iter().copied())
            .collect();
        for unset in [None, Some(OsStr::new(""))] {
            assert_eq!(library_search_env(library, unset), Some(join(&defaults)));
        }
        // What is there stays, after it.
        assert_eq!(
            library_search_env(library, Some(OsStr::new("/a:/b"))),
            Some(join(&["/opt/lib", "/a", "/b"]))
        );
        // Never twice, wherever it was.
        assert_eq!(
            library_search_env(library, Some(OsStr::new("/a:/opt/lib:/b"))),
            Some(join(&["/opt/lib", "/a", "/b"]))
        );
        assert_eq!(
            library_search_env(library, Some(OsStr::new("/opt/lib"))),
            Some(join(&["/opt/lib"]))
        );
        // A bare name was found on the loader's own path: nothing to add.
        assert_eq!(library_search_env(Path::new("libkrun.so.1"), None), None);
    }

    #[tokio::test]
    async fn output_is_read_a_bounded_line_at_a_time() {
        let long = "x".repeat(usize::try_from(MAX_LOG_LINE).expect("fits") + 10);
        let input = format!("first\n{long}\nlast");
        let mut reader = BufReader::new(input.as_bytes());
        let mut lines = Vec::new();
        let mut line = Vec::new();
        while read_bounded_line(&mut reader, &mut line)
            .await
            .expect("reads")
        {
            lines.push(String::from_utf8(line.clone()).expect("utf-8"));
        }
        let lengths: Vec<usize> = lines.iter().map(String::len).collect();
        assert_eq!(lines.first().map(String::as_str), Some("first\n"));
        assert_eq!(
            lengths,
            [6, usize::try_from(MAX_LOG_LINE).expect("fits"), 11, 4]
        );
        assert_eq!(lines.last().map(String::as_str), Some("last"));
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
        let seat = seat(one);
        let egress = dir.join(EGRESS_SOCKET_NAME);
        assert!(proxy_answers(&egress).await, "the egress proxy serves");
        Box::new(seat).destroy().await.expect("destroys");
        assert!(!egress.exists(), "the egress proxy stops");
        assert!(!dir.exists());
        assert!(template.path().join("etc/hostname").is_file());
    }

    #[tokio::test]
    async fn a_seat_dropped_unfinished_leaves_nothing() {
        let template = template();
        let (dir, _root) = seat_dir_with_root(template.path()).await;
        let path = dir.path().to_owned();
        let seat = seat(dir);
        assert!(proxy_answers(&path.join(EGRESS_SOCKET_NAME)).await);
        drop(seat);
        assert!(!path.exists());

        // A copy that fails leaves nothing behind either.
        let dir = SeatDir::create().expect("creates");
        let path = dir.path().to_owned();
        let missing = path.join("no-such-template");
        assert!(matches!(
            clone_path(&missing, &path.join(ROOTFS_NAME)).await,
            Err(HostError::Driver(_))
        ));
        assert!(!path.join(ROOTFS_NAME).exists());
        drop(dir);
        assert!(!path.exists());
    }

    /// A driver keeping profiles in `data`, with or without disks, that
    /// never gets as far as starting a VM in these tests.
    fn driver(data: &Path, supports_disk: bool) -> LibkrunDriver {
        LibkrunDriver {
            rootfs: PathBuf::from("/nonexistent-rootfs"),
            root: RootMode::SharedDir,
            helper: PathBuf::from("/nonexistent-helper"),
            library: PathBuf::from("/nonexistent-libkrun"),
            supports_disk,
            profiles: Profiles::new(data),
        }
    }

    fn profile_spec(name: &str) -> SeatSpec {
        SeatSpec {
            profile: Some(name.parse().expect("a name")),
            ..SeatSpec::default()
        }
    }

    #[test]
    fn a_new_data_disk_is_blank_sparse_and_private() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = SeatDir::create().expect("creates");
        let disk = dir.path().join(DATA_DISK_NAME);
        let size = Resources::default().disk_bytes();
        ensure_blank_disk(&disk, size).expect("makes");
        let meta = fs::symlink_metadata(&disk).expect("stat");
        assert!(meta.is_file());
        assert_eq!(meta.len(), size);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(
            meta.blocks() * 512 < 1 << 20,
            "sparse: {} blocks",
            meta.blocks()
        );
        assert!(!dir.path().join("data.ext4.new").exists());

        // A disk that is there is kept as it is, whatever size is asked.
        fs::write(&disk, b"formatted").expect("writes");
        ensure_blank_disk(&disk, size * 2).expect("keeps");
        assert_eq!(fs::read(&disk).expect("reads"), b"formatted");
    }

    #[test]
    fn a_data_disk_is_never_made_through_a_link() {
        let dir = SeatDir::create().expect("creates");
        let target = dir.path().join("target");
        fs::write(&target, b"elsewhere").expect("writes");

        let disk = dir.path().join(DATA_DISK_NAME);
        std::os::unix::fs::symlink(&target, &disk).expect("links");
        assert!(matches!(
            ensure_blank_disk(&disk, 1 << 20),
            Err(HostError::Driver(_))
        ));
        assert_eq!(fs::read(&target).expect("reads"), b"elsewhere");

        // A link a crash or someone left in place of the partial disk is
        // removed, never written through.
        let other = dir.path().join("other.ext4");
        std::os::unix::fs::symlink(&target, dir.path().join("other.ext4.new")).expect("links");
        ensure_blank_disk(&other, 1 << 20).expect("makes");
        assert_eq!(fs::read(&target).expect("reads"), b"elsewhere");
        assert_eq!(fs::metadata(&other).expect("stat").len(), 1 << 20);
    }

    #[test]
    fn a_seat_gets_its_profiles_disk_or_its_own() {
        let data = SeatDir::create().expect("creates");
        let driver = driver(data.path(), true);
        let lease = driver.profiles.acquire("work").expect("acquires");
        let dir = SeatDir::create().expect("creates");
        let small = 256 << 20;
        let disk = driver.data_disk(Some(&lease), &dir, small).expect("a disk");
        assert_eq!(disk, Some(lease.home_disk()));
        assert_eq!(fs::metadata(lease.home_disk()).expect("stat").len(), small);
        assert_eq!(
            driver.data_disk(None, &dir, small * 2).expect("a disk"),
            Some(dir.path().join(DATA_DISK_NAME))
        );
        assert_eq!(
            fs::metadata(dir.path().join(DATA_DISK_NAME))
                .expect("stat")
                .len(),
            small * 2
        );

        // A profile's disk keeps the size it was made with.
        driver
            .data_disk(Some(&lease), &dir, small * 4)
            .expect("a disk");
        assert_eq!(fs::metadata(lease.home_disk()).expect("stat").len(), small);

        // Without block devices a Seat has no disk, and a profile can't be
        // kept.
        let old = self::driver(data.path(), false);
        assert_eq!(old.data_disk(None, &dir, small).expect("none"), None);
        assert!(matches!(
            old.data_disk(Some(&lease), &dir, small),
            Err(HostError::Driver(message)) if message.contains("blk")
        ));
    }

    #[tokio::test]
    async fn a_seat_holds_its_profile_and_a_failed_start_releases_it() {
        let data = SeatDir::create().expect("creates");
        let egress = Arc::new(EgressGuard::new(EgressRules::deny()));
        let driver = driver(data.path(), false);

        // A libkrun without disks refuses the profile, and lets it go.
        assert!(matches!(
            driver.create(&profile_spec("work"), &egress).await,
            Err(HostError::Driver(message)) if message.contains("blk")
        ));
        let held = driver.profiles.acquire("work").expect("released");

        // A profile another Seat holds is refused before anything starts.
        assert!(matches!(
            driver.create(&profile_spec("work"), &egress).await,
            Err(HostError::ProfileInUse(name)) if name == "work"
        ));

        // A Seat holds its profile until it goes.
        let seat = seat_holding(SeatDir::create().expect("creates"), Some(held));
        assert!(matches!(
            driver.profiles.acquire("work"),
            Err(HostError::ProfileInUse(_))
        ));
        Box::new(seat).destroy().await.expect("destroys");
        drop(
            driver
                .profiles
                .acquire("work")
                .expect("released on destroy"),
        );
    }

    /// The arguments a stand-in VM process, which records them in `log`
    /// and waits, was started with.
    async fn vm_args(log: &Path) -> Vec<String> {
        for _ in 0..500 {
            if let Ok(args) = fs::read_to_string(log) {
                return args.lines().map(str::to_owned).collect();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the VM process didn't start");
    }

    #[tokio::test]
    async fn seats_share_the_root_unless_libkrun_cant_keep_it_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let data = SeatDir::create().expect("creates");
        let template = template();
        let log = data.path().join("args.log");
        let helper = data.path().join("helper");
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.tmp'\nmv '{0}.tmp' '{0}'\nexec sleep 60\n",
                log.display()
            ),
        )
        .expect("writes");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).expect("chmod");
        let squashfs = data.path().join("rootfs.squashfs");
        fs::write(&squashfs, b"hsqs").expect("writes squashfs");
        let egress = Arc::new(EgressGuard::new(EgressRules::deny()));
        let profile = profile_spec("work");
        for (root, rootfs, spec) in [
            (RootMode::Image, squashfs.clone(), &SeatSpec::default()),
            (
                RootMode::SharedDir,
                template.path().to_owned(),
                &SeatSpec::default(),
            ),
            (RootMode::SharedDir, template.path().to_owned(), &profile),
            (
                RootMode::OwnCopy,
                template.path().to_owned(),
                &SeatSpec::default(),
            ),
        ] {
            let driver = LibkrunDriver {
                rootfs: rootfs.clone(),
                root,
                helper: helper.clone(),
                library: PathBuf::from("/nonexistent-libkrun"),
                supports_disk: true,
                profiles: Profiles::new(data.path()),
            };
            let seat = driver.create(spec, &egress).await.expect("starts");
            let GuestTransport::Unix(socket) = seat.transport().clone() else {
                panic!("a Unix socket");
            };
            let dir = socket.parent().expect("the Seat's directory").to_owned();
            let args = vm_args(&log).await;
            let arg = |name: &str| {
                args.iter()
                    .position(|arg| arg == name)
                    .and_then(|at| args.get(at + 1))
                    .map(PathBuf::from)
            };
            let own = dir.join(ROOTFS_NAME);
            if root == RootMode::OwnCopy {
                assert_eq!(arg("--root"), Some(own.clone()), "{args:?}");
                assert!(own.join("etc/hostname").is_file(), "its own copy");
            } else {
                assert_eq!(arg("--root"), Some(rootfs), "{args:?}");
                assert!(!own.exists(), "no copy");
            }
            let shared = args.iter().any(|arg| arg == "--shared-root");
            assert_eq!(shared, root != RootMode::OwnCopy, "{args:?}");
            // Only a profile's disk outlives the Seat.
            let persistent = args.iter().any(|arg| arg == "--persistent-disk");
            assert_eq!(persistent, spec.profile.is_some(), "{args:?}");
            let disk = arg("--disk").expect("a data disk");
            if spec.profile.is_some() {
                assert_eq!(disk, data.path().join("profiles/work/home.ext4"));
            } else {
                assert_eq!(disk, dir.join(DATA_DISK_NAME));
            }
            seat.destroy().await.expect("destroys");
            fs::remove_file(&log).expect("removes the log");
        }
        assert_eq!(
            fs::read_to_string(template.path().join("etc/hostname")).expect("reads"),
            "template"
        );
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
