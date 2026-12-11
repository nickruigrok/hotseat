//! The Firecracker driver: each Seat is a Firecracker microVM on Linux KVM,
//! configured through Firecracker's REST API on a Unix socket.
//!
//! Each Seat gets its own `firecracker` process, run in the Seat's
//! directory, so every path the VM keeps in a snapshot (its vsock socket,
//! its scratch disk) is relative to it and a restore in a fresh directory
//! finds its own. The VM boots the shared root file system read-only, with
//! a second disk for `/home/seat` and the writable layers of the system
//! directories installing packages writes to: the Seat's own sparse scratch
//! disk, or its persistent profile's.
//!
//! The VM has no network device. The host reaches the guest through the
//! vsock socket Firecracker bridges ([`GuestTransport::VsockUds`]); the
//! guest reaches the internet only through the host's egress proxy, which
//! listens where Firecracker sends the guest's connections to host port
//! [`EGRESS_VSOCK_PORT`].
//!
//! Snapshots restore only with `VMGenID`, so no two clones of one snapshot
//! share their kernel's randomness. Firecracker 1.10 and later give every
//! VM a `VMGenID` device and change its id on every snapshot load, on
//! `x86_64` and `aarch64` alike; the guest kernel (`image/kernel`) reseeds its random
//! number generator when it does. The device has no API to configure, so
//! the driver refuses an older Firecracker instead.
//!
//! Every path the driver hands Firecracker outside the Seat's directory is
//! absolute, as Firecracker runs in that directory.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use hotseat_proto::SeatSpec;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::Instant;

use crate::driver::{
    DriverConfig, DriverKind, EGRESS_VSOCK_PORT, GUEST_PATH, GUEST_VSOCK_PORT, GuestTransport,
    RunningSeat, SeatDir, SeatDriver, clone_path, ensure_regular_file_if_exists, new_sparse_disk,
    remove_all_blocking, remove_if_exists, stop_child, utf8,
};
use crate::network::{EgressGuard, EgressProxy, SystemUpstream};
use crate::profiles::{ProfileLease, Profiles};
use crate::{HostError, Result};

/// The `firecracker` binary, found on `PATH`, unless configured.
pub const DEFAULT_BIN: &str = "firecracker";
/// The oldest Firecracker with a `VMGenID` device on every architecture.
const MIN_VERSION: (u64, u64) = (1, 10);
/// The oldest Firecracker whose balloon reports the guest's free pages;
/// an older one refuses the field.
const FREE_PAGE_REPORTING_VERSION: (u64, u64) = (1, 14);
/// Firecracker's API socket, in the Seat's directory.
const API_SOCKET: &str = "firecracker.sock";
/// The VM's vsock socket, relative to the Seat's directory.
const VSOCK_SOCKET: &str = "vsock.sock";
/// The Seat's own `/home/seat` disk, relative to its directory.
const SCRATCH_DISK: &str = "overlay.ext4";
/// The VM's state in a snapshot.
const SNAPSHOT_STATE: &str = "vm.state";
/// The VM's memory in a snapshot.
const SNAPSHOT_MEMORY: &str = "vm.mem";
/// The guest's vsock context id. Each VM has its own vsock device and
/// socket, so every VM can use the first id a guest may have.
const GUEST_CID: u32 = 3;
/// How long Firecracker may take to open its API.
const API_START_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one API call may take; a snapshot of a large VM takes a while.
const API_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait before looking for the API socket again while
/// Firecracker starts, at first; each wait doubles, up to [`API_POLL_MAX`].
const API_POLL_MIN: Duration = Duration::from_millis(2);
/// The longest wait between two looks for the API socket.
const API_POLL_MAX: Duration = Duration::from_millis(25);
/// The largest answer read from the API.
const MAX_API_RESPONSE: usize = 64 * 1024;

/// The kernel command line: the guest is PID 1, listening on vsock, and
/// sends its apps' traffic to the egress proxy at host port
/// [`EGRESS_VSOCK_PORT`]. The kernel prints only what is urgent, as every
/// line on the serial console slows the boot. Firecracker adds
/// `root=/dev/vda ro` for the read-only root drive.
fn boot_args() -> String {
    format!(
        "console=ttyS0 quiet loglevel=1 reboot=k panic=1 pci=off init={GUEST_PATH} -- \
         --vsock-port {GUEST_VSOCK_PORT} --egress-vsock-port {EGRESS_VSOCK_PORT}"
    )
}

/// What the Firecracker driver boots Seats with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirecrackerConfig {
    /// The `firecracker` binary.
    pub firecracker_bin: PathBuf,
    /// The guest kernel, an uncompressed `vmlinux`.
    pub kernel: PathBuf,
    /// The root file system, `rootfs.squashfs`.
    pub rootfs: PathBuf,
    /// Where persistent profiles live.
    pub data_dir: PathBuf,
    /// The `mkfs.ext4` that formats new home disks.
    pub mkfs_bin: PathBuf,
}

impl FirecrackerConfig {
    /// The Firecracker part of `config`.
    #[must_use]
    pub fn new(config: &DriverConfig) -> Self {
        Self {
            firecracker_bin: config.firecracker_bin.clone(),
            kernel: config.kernel.clone(),
            rootfs: config.rootfs.clone(),
            data_dir: config.data_dir.clone(),
            mkfs_bin: PathBuf::from("mkfs.ext4"),
        }
    }
}

/// Runs Seats as Firecracker microVMs.
#[derive(Debug)]
pub struct FirecrackerDriver {
    config: FirecrackerConfig,
    profiles: Profiles,
    /// The major and minor version of `config.firecracker_bin`, once one
    /// of its VMs said, as every later one is the same binary.
    version: OnceLock<(u64, u64)>,
}

impl FirecrackerDriver {
    /// A driver booting `config.kernel` with `config.rootfs`.
    ///
    /// # Errors
    ///
    /// [`HostError::Driver`] when the kernel or the root file system isn't
    /// a file, or [`HostError::Io`] when the data directory has no
    /// absolute path.
    pub fn new(mut config: FirecrackerConfig) -> Result<Self> {
        if !config.kernel.is_file() {
            return Err(HostError::Driver(format!(
                "{} is not a guest kernel; build one with image/kernel/build.sh and pass --kernel",
                config.kernel.display()
            )));
        }
        if !config.rootfs.is_file() {
            return Err(HostError::Driver(format!(
                "{} is not a Seat root file system; build one with image/rootfs/build.sh \
                 --format=squashfs and pass --rootfs",
                config.rootfs.display()
            )));
        }
        config.kernel = config.kernel.canonicalize()?;
        config.rootfs = config.rootfs.canonicalize()?;
        config.data_dir = std::path::absolute(&config.data_dir)?;
        if config.firecracker_bin.components().count() > 1 {
            config.firecracker_bin = std::path::absolute(&config.firecracker_bin)?;
        }
        let profiles = Profiles::new(&config.data_dir);
        Ok(Self {
            config,
            profiles,
            version: OnceLock::new(),
        })
    }

    /// The Seat's `/home/seat` disk: its profile's, or its own scratch
    /// disk, new or copied from the snapshot it resumes from. The profile is
    /// the one `held` already leases, when it is that profile, and is
    /// leased anew otherwise; `held` stays as it is either way.
    async fn home(
        &self,
        spec: &SeatSpec,
        dir: &SeatDir,
        snapshot: Option<&Path>,
        held: Option<&ProfileLease>,
    ) -> Result<Home> {
        if let Some(profile) = &spec.profile {
            let (disk, lease) = match held {
                Some(held) if held.name() == profile.as_str() => {
                    (held.home_disk(), HomeLease::Held)
                }
                _ => {
                    let lease = self.profiles.acquire(profile.as_str())?;
                    (lease.home_disk(), HomeLease::New(lease))
                }
            };
            restore_profile_backup(&disk)?;
            if !ensure_regular_file_if_exists(&disk)? {
                self.format(&disk, spec.resources.disk_bytes()).await?;
            }
            if snapshot.is_some() {
                stage_profile_backup(&disk).await?;
            }
            return Ok(Home {
                drive: disk,
                scratch: None,
                lease,
            });
        }
        let scratch = dir.path().join(SCRATCH_DISK);
        match snapshot {
            Some(snapshot) => clone_path(&snapshot.join(SCRATCH_DISK), &scratch).await?,
            None => self.format(&scratch, spec.resources.disk_bytes()).await?,
        }
        Ok(Home {
            drive: PathBuf::from(SCRATCH_DISK),
            scratch: Some(scratch),
            lease: HomeLease::None,
        })
    }

    /// Makes a new, empty ext4 data disk of `size_bytes` at `disk`,
    /// readable only by this user, whose root is root's: the guest keeps the
    /// Seat's home and the system directories' writable layers in it.
    /// Formatted beside it and moved in place, so a disk that is there is
    /// always whole.
    async fn format(&self, disk: &Path, size_bytes: u64) -> Result<()> {
        let partial = new_sparse_disk(disk, size_bytes)?;
        let formatted = Command::new(&self.config.mkfs_bin)
            .args([
                "-q",
                "-F",
                "-m",
                "0",
                "-E",
                "root_owner=0:0,lazy_itable_init=1,lazy_journal_init=1",
            ])
            .arg(&partial)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        let failure = match formatted {
            Ok(output) if output.status.success() => {
                std::fs::rename(&partial, disk).map_err(|error| {
                    let _ = std::fs::remove_file(&partial);
                    HostError::from(error)
                })?;
                return Ok(());
            }
            Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            Err(error) => error.to_string(),
        };
        let _ = std::fs::remove_file(&partial);
        Err(HostError::Driver(format!(
            "couldn't format a home disk with {}: {failure}",
            self.config.mkfs_bin.display()
        )))
    }

    /// Starts `firecracker` in `dir` and waits for its API.
    async fn start_vmm(&self, dir: &SeatDir) -> Result<Vmm> {
        let socket = dir.path().join(API_SOCKET);
        let mut child = Command::new(&self.config.firecracker_bin)
            .arg("--api-sock")
            .arg(&socket)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                HostError::Driver(format!(
                    "couldn't start {}: {error}",
                    self.config.firecracker_bin.display()
                ))
            })?;
        let deadline = Instant::now() + API_START_TIMEOUT;
        let mut poll = API_POLL_MIN;
        while UnixStream::connect(&socket).await.is_err() {
            if let Some(status) = child.try_wait()? {
                return Err(HostError::Driver(format!(
                    "firecracker exited ({status}) before its API came up"
                )));
            }
            if Instant::now() >= deadline {
                return Err(HostError::Driver(
                    "firecracker's API didn't come up in time".to_owned(),
                ));
            }
            tokio::time::sleep(poll).await;
            poll = (poll * 2).min(API_POLL_MAX);
        }
        let api = Api { socket };
        // Asked of the first VM only; one refused is asked again, so its
        // error stays the answer.
        let version = if let Some(version) = self.version.get() {
            *version
        } else {
            let version = api.version().await?;
            *self.version.get_or_init(|| version)
        };
        Ok(Vmm {
            child,
            api,
            version,
        })
    }

    /// The Seat's egress proxy, where Firecracker sends the guest's
    /// connections to [`EGRESS_VSOCK_PORT`], at `<vsock socket>_<port>`.
    fn proxy(dir: &SeatDir, egress: &Arc<EgressGuard>) -> Result<EgressProxy> {
        EgressProxy::start(
            &dir.path()
                .join(format!("{VSOCK_SOCKET}_{EGRESS_VSOCK_PORT}")),
            Arc::clone(egress),
            Arc::new(SystemUpstream),
        )
    }
}

/// A Seat's `/home/seat` disk.
#[derive(Debug)]
struct Home {
    /// The disk's path as Firecracker opens it.
    drive: PathBuf,
    /// The Seat's own disk, when it has no profile.
    scratch: Option<PathBuf>,
    /// The profile's lease, when it has one.
    lease: HomeLease,
}

/// Where a Seat's profile lease comes from.
#[derive(Debug)]
enum HomeLease {
    /// The Seat has no profile.
    None,
    /// Leased for this Seat.
    New(ProfileLease),
    /// The lease the paused Seat held, which the restored one takes over
    /// only once it runs.
    Held,
}

/// A started `firecracker` and its API.
#[derive(Debug)]
struct Vmm {
    child: Child,
    api: Api,
    /// Its major and minor version.
    version: (u64, u64),
}

impl Vmm {
    /// The started Seat, holding `held` when its home says so.
    fn into_seat(
        self,
        home: Home,
        held: &mut Option<ProfileLease>,
        proxy: EgressProxy,
        dir: SeatDir,
    ) -> FirecrackerSeat {
        let lease = match home.lease {
            HomeLease::None => None,
            HomeLease::New(lease) => Some(lease),
            HomeLease::Held => held.take(),
        };
        FirecrackerSeat {
            api: self.api,
            child: tokio::sync::Mutex::new(self.child),
            transport: GuestTransport::VsockUds {
                path: dir.path().join(VSOCK_SOCKET),
                port: GUEST_VSOCK_PORT,
            },
            scratch: home.scratch,
            lease: Mutex::new(lease),
            proxy: Mutex::new(Some(proxy)),
            dir,
        }
    }
}

#[async_trait]
impl SeatDriver for FirecrackerDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Firecracker
    }

    fn supports_snapshots(&self) -> bool {
        true
    }

    fn supports_egress(&self) -> bool {
        true
    }

    async fn create(
        &self,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
    ) -> Result<Box<dyn RunningSeat>> {
        // Deleted with everything in it, and the VM killed, if the Seat
        // doesn't start.
        let dir = SeatDir::create()?;
        let home = self.home(spec, &dir, None, None).await?;
        let proxy = Self::proxy(&dir, egress)?;
        let vmm = self.start_vmm(&dir).await?;
        let api = &vmm.api;
        api.put(
            "/boot-source",
            &json!({
                "kernel_image_path": utf8(&self.config.kernel)?,
                "boot_args": boot_args(),
            }),
        )
        .await?;
        api.put(
            "/machine-config",
            &json!({
                "vcpu_count": spec.resources.vcpus,
                "mem_size_mib": spec.resources.memory_mb,
            }),
        )
        .await?;
        // Memory the guest frees goes back to the host, through its
        // virtio-balloon's free page reporting; the balloon itself stays
        // empty. An older Firecracker boots without one.
        if vmm.version >= FREE_PAGE_REPORTING_VERSION {
            api.put(
                "/balloon",
                &json!({
                    "amount_mib": 0,
                    "deflate_on_oom": true,
                    "stats_polling_interval_s": 0,
                    "free_page_reporting": true,
                }),
            )
            .await?;
        }
        api.put(
            "/drives/rootfs",
            &json!({
                "drive_id": "rootfs",
                "path_on_host": utf8(&self.config.rootfs)?,
                "is_root_device": true,
                "is_read_only": true,
            }),
        )
        .await?;
        api.put(
            "/drives/home",
            &json!({
                "drive_id": "home",
                "path_on_host": utf8(&home.drive)?,
                "is_root_device": false,
                "is_read_only": false,
            }),
        )
        .await?;
        api.put(
            "/vsock",
            &json!({ "guest_cid": GUEST_CID, "uds_path": VSOCK_SOCKET }),
        )
        .await?;
        api.put("/actions", &json!({ "action_type": "InstanceStart" }))
            .await?;
        Ok(Box::new(vmm.into_seat(home, &mut None, proxy, dir)))
    }

    async fn restore(
        &self,
        snapshot: &Path,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
        lease: &mut Option<ProfileLease>,
    ) -> Result<Box<dyn RunningSeat>> {
        let no_snapshot = || {
            HostError::Driver(format!(
                "{} holds no Firecracker snapshot: it needs {SNAPSHOT_STATE} and {SNAPSHOT_MEMORY}",
                snapshot.display()
            ))
        };
        let snapshot = &snapshot.canonicalize().map_err(|_| no_snapshot())?;
        let state = snapshot.join(SNAPSHOT_STATE);
        let memory = snapshot.join(SNAPSHOT_MEMORY);
        if !state.is_file() || !memory.is_file() {
            return Err(no_snapshot());
        }
        // A Seat without a profile kept its own home disk in its snapshot;
        // one with a profile left it in the profile. The VM's state names
        // the one it had, so only the same kind of Seat can restore it.
        let own_home = snapshot.join(SCRATCH_DISK).is_file();
        match (&spec.profile, own_home) {
            (None, false) => {
                return Err(HostError::Driver(format!(
                    "{} is a snapshot of a Seat with a profile; restore it with that profile",
                    snapshot.display()
                )));
            }
            (Some(_), true) => {
                return Err(HostError::Driver(format!(
                    "{} is a snapshot of a Seat with its own home; restore it without a profile",
                    snapshot.display()
                )));
            }
            _ => {}
        }
        let dir = SeatDir::create()?;
        let home = self
            .home(spec, &dir, Some(snapshot), lease.as_ref())
            .await?;
        let proxy = Self::proxy(&dir, egress)?;
        let vmm = self.start_vmm(&dir).await?;
        // The memory file is mapped private, copy-on-write: every clone
        // reads the snapshot's pages and writes only its own. For a
        // profile Seat, `home()` staged a backup of `home.ext4` beside it,
        // so `vm.state` and `vm.mem` stay intact and a failed or cancelled
        // resume rolls the profile disk back before the next attempt.
        vmm.api
            .put(
                "/snapshot/load",
                &json!({
                    "snapshot_path": utf8(&state)?,
                    "mem_backend": {
                        "backend_path": utf8(&memory)?,
                        "backend_type": "File",
                    },
                    "resume_vm": true,
                }),
            )
            .await?;
        Ok(Box::new(vmm.into_seat(home, lease, proxy, dir)))
    }
}

/// One Seat's VM.
#[derive(Debug)]
struct FirecrackerSeat {
    api: Api,
    child: tokio::sync::Mutex<Child>,
    transport: GuestTransport,
    /// The Seat's own home disk, which goes into its snapshot on pause.
    scratch: Option<PathBuf>,
    /// The profile the Seat holds, paused too, until it goes or hands it to
    /// the Seat restored from its snapshot.
    lease: Mutex<Option<ProfileLease>>,
    /// The Seat's egress proxy, while its VM runs.
    proxy: Mutex<Option<EgressProxy>>,
    dir: SeatDir,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A Seat dropped without being destroyed, such as one whose start was
/// cancelled, still goes: its VM is killed, then its profile released, its
/// proxy stopped and its directory deleted, as the fields drop.
impl Drop for FirecrackerSeat {
    fn drop(&mut self) {
        // A VM already stopped has nothing to kill.
        let _ = self.child.get_mut().start_kill();
    }
}

#[async_trait]
impl RunningSeat for FirecrackerSeat {
    fn transport(&self) -> &GuestTransport {
        &self.transport
    }

    async fn pause(&self, target: &Path) -> Result<()> {
        let mut child = self.child.lock().await;
        // Clear any uncommitted pre-resume backup before taking a fresh
        // snapshot so an older backup can never be rolled back over this one.
        if let Some(disk) = lock(&self.lease).as_ref().map(ProfileLease::home_disk) {
            discard_profile_backup(&disk)?;
        }
        prepare_snapshot_dir(target)?;
        let target = &target.canonicalize()?;
        self.api.patch("/vm", &json!({ "state": "Paused" })).await?;
        if let Err(error) = self.snapshot(target).await {
            // Nothing half-written stays, and the Seat runs on as it was.
            if let Err(cleanup) = remove_snapshot_files(target) {
                tracing::warn!(%cleanup, "deleting a failed snapshot failed");
            }
            if let Err(resume) = self.api.patch("/vm", &json!({ "state": "Resumed" })).await {
                tracing::warn!(%resume, "resuming a Seat whose snapshot failed failed");
            }
            return Err(error);
        }
        // The snapshot holds the Seat now: its VM goes, its memory and its
        // proxy. Its profile stays its own until it resumes or goes.
        stop_child(&mut child).await?;
        drop(lock(&self.proxy).take());
        if let Some(scratch) = &self.scratch {
            match std::fs::remove_file(scratch) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(%error, "deleting a paused Seat's disk failed");
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn take_profile_lease(&self) -> Option<ProfileLease> {
        lock(&self.lease).take()
    }

    fn put_profile_lease(&self, lease: ProfileLease) {
        *lock(&self.lease) = Some(lease);
    }

    fn commit_resume(&self) -> Result<()> {
        if let Some(disk) = lock(&self.lease).as_ref().map(ProfileLease::home_disk) {
            discard_profile_backup(&disk)?;
        }
        Ok(())
    }

    async fn destroy(mut self: Box<Self>) -> Result<()> {
        let stopped = stop_child(self.child.get_mut()).await;
        drop(lock(&self.proxy).take());
        // If this Seat owns its profile and an uncommitted resume left a
        // pre-resume backup behind, roll `home.ext4` back before releasing
        // the lease so a failed resume never leaves dirty writes on disk.
        let rolled_back = lock(&self.lease)
            .as_ref()
            .map(|lease| restore_profile_backup(&lease.home_disk()))
            .transpose();
        drop(lock(&self.lease).take());
        // Deleted off the async worker even when the VM couldn't be stopped.
        let removed = remove_all_blocking(self.dir.path().to_path_buf()).await;
        stopped?;
        rolled_back?;
        removed?;
        Ok(())
    }
}

impl FirecrackerSeat {
    /// Writes the paused VM's snapshot into `target`, with its own home
    /// disk, if it has one. The VM must be paused, and is left so.
    async fn snapshot(&self, target: &Path) -> Result<()> {
        let state = target.join(SNAPSHOT_STATE);
        let memory = target.join(SNAPSHOT_MEMORY);
        self.api
            .put(
                "/snapshot/create",
                &json!({
                    "snapshot_type": "Full",
                    "snapshot_path": utf8(&state)?,
                    "mem_file_path": utf8(&memory)?,
                }),
            )
            .await?;
        if !state.is_file() || !memory.is_file() {
            return Err(HostError::Driver(format!(
                "firecracker wrote no snapshot to {}",
                target.display()
            )));
        }
        if let Some(scratch) = &self.scratch {
            save_disk(scratch, &target.join(SCRATCH_DISK)).await?;
        }
        Ok(())
    }
}

/// Makes `target` ready for a snapshot: a directory only this user can
/// read, without the files of an earlier snapshot. Those are unlinked, not
/// overwritten: a Seat restored from them still maps their memory file,
/// and keeps reading the old one this way.
fn prepare_snapshot_dir(target: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(target)?;
    remove_snapshot_files(target)?;
    Ok(())
}

/// Unlinks a snapshot's files from `target`; files not there are no error.
fn remove_snapshot_files(target: &Path) -> std::io::Result<()> {
    for name in [SNAPSHOT_STATE, SNAPSHOT_MEMORY, SCRATCH_DISK] {
        match std::fs::remove_file(target.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Saves the paused VM's disk `from` as `to`, leaving `from` in place for
/// the VM should the pause fail: linked where both are on one file system,
/// which is instant and takes no space, copied otherwise.
async fn save_disk(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    clone_path(from, to).await
}

/// The clean pre-resume copy of a profile's `home.ext4`, kept beside it in
/// the same directory so rollback is a single atomic rename.
fn resume_backup_path(disk: &Path) -> PathBuf {
    let mut path = disk.as_os_str().to_owned();
    path.push(".pre-resume");
    PathBuf::from(path)
}

/// Staging path used while cloning `home.ext4` before atomically publishing
/// [`resume_backup_path`].
fn resume_backup_tmp_path(disk: &Path) -> PathBuf {
    let mut path = disk.as_os_str().to_owned();
    path.push(".pre-resume.tmp");
    PathBuf::from(path)
}

/// Rolls `disk` back to its pre-resume backup if an earlier resume failed
/// or was cancelled before committing, and clears any half-written staging
/// file.
fn restore_profile_backup(disk: &Path) -> Result<()> {
    remove_if_exists(&resume_backup_tmp_path(disk))?;
    let backup = resume_backup_path(disk);
    if !ensure_regular_file_if_exists(&backup)? {
        return Ok(());
    }
    std::fs::rename(&backup, disk)?;
    Ok(())
}

/// Atomically clones `disk` to its pre-resume backup before a restored VM
/// mounts it.
async fn stage_profile_backup(disk: &Path) -> Result<()> {
    if !ensure_regular_file_if_exists(disk)? {
        return Err(HostError::Driver(format!("{} is missing", disk.display())));
    }
    let tmp = resume_backup_tmp_path(disk);
    let backup = resume_backup_path(disk);
    remove_if_exists(&tmp)?;
    if let Err(error) = clone_path(disk, &tmp).await {
        let _ = remove_if_exists(&tmp);
        return Err(error);
    }
    if let Err(error) = ensure_regular_file_if_exists(&tmp)
        .and_then(|_| {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(HostError::from)
        })
        .and_then(|()| std::fs::rename(&tmp, &backup).map_err(HostError::from))
    {
        let _ = remove_if_exists(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Deletes any pre-resume backup once a resumed Seat has booted and taken
/// ownership of `disk`.
fn discard_profile_backup(disk: &Path) -> Result<()> {
    remove_if_exists(&resume_backup_tmp_path(disk))?;
    remove_if_exists(&resume_backup_path(disk))?;
    Ok(())
}

/// Firecracker's REST API on its Unix socket.
#[derive(Debug, Clone)]
struct Api {
    socket: PathBuf,
}

impl Api {
    async fn put(&self, path: &str, body: &Value) -> Result<()> {
        self.call(Method::PUT, path, Some(body)).await.map(drop)
    }

    async fn patch(&self, path: &str, body: &Value) -> Result<()> {
        self.call(Method::PATCH, path, Some(body)).await.map(drop)
    }

    /// Firecracker's major and minor version, refusing one without
    /// `VMGenID`.
    async fn version(&self) -> Result<(u64, u64)> {
        let answer = self.call(Method::GET, "/version", None).await?;
        let version = serde_json::from_slice::<Value>(&answer)
            .ok()
            .and_then(|answer| answer["firecracker_version"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                HostError::Driver("firecracker didn't say which version it is".to_owned())
            })?;
        match parse_version(&version) {
            Some(found) if found >= MIN_VERSION => Ok(found),
            _ => Err(HostError::Driver(format!(
                "firecracker {version} has no VMGenID device, so snapshot clones could share \
                 randomness; install Firecracker {}.{} or newer",
                MIN_VERSION.0, MIN_VERSION.1
            ))),
        }
    }

    /// Sends one request; an answer other than 2xx is an error carrying
    /// Firecracker's own message.
    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Bytes> {
        tokio::time::timeout(API_TIMEOUT, self.exchange(&method, path, body))
            .await
            .map_err(|_| {
                HostError::Driver(format!("firecracker didn't answer {method} {path} in time"))
            })?
    }

    async fn exchange(&self, method: &Method, path: &str, body: Option<&Value>) -> Result<Bytes> {
        let failed = |error: &dyn std::fmt::Display| {
            HostError::Driver(format!("firecracker {method} {path}: {error}"))
        };
        let stream = UnixStream::connect(&self.socket).await?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| failed(&error))?;
        let connection = tokio::spawn(connection);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost")
            .header(header::ACCEPT, "application/json");
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Bytes::from(body.to_string())
            }
            None => Bytes::new(),
        };
        let request = request
            .body(Full::new(body))
            .map_err(|error| failed(&error))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| failed(&error))?;
        let status = response.status();
        let answer = Limited::new(response.into_body(), MAX_API_RESPONSE)
            .collect()
            .await
            .map_err(|error| failed(&error))?
            .to_bytes();
        drop(sender);
        connection.abort();
        if status.is_success() {
            Ok(answer)
        } else {
            Err(failed(&format!(
                "{status}: {}",
                String::from_utf8_lossy(&answer).trim()
            )))
        }
    }
}

/// `1.10.1` or `v1.10.1` as its major and minor version.
fn parse_version(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|char: char| !char.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    use hyper::body::Incoming;
    use hyper::{Response, StatusCode};
    use tokio::net::UnixListener;

    use super::*;
    use crate::network::EgressRules;

    /// One API call the mock Firecracker received.
    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        method: Method,
        path: String,
        body: Value,
    }

    /// A stand-in `firecracker`: a script that records its API socket and
    /// waits, and a REST server this test runs on that socket, answering
    /// as Firecracker does and writing the snapshots it is asked for.
    struct MockFirecracker {
        dir: PathBuf,
        config: FirecrackerConfig,
        calls: Arc<Mutex<Vec<Call>>>,
        sockets: Arc<Mutex<Vec<PathBuf>>>,
        watcher: tokio::task::JoinHandle<()>,
    }

    impl MockFirecracker {
        fn start(version: &'static str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-fc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            let log = dir.join("sockets.log");
            let firecracker = script(
                &dir.join("firecracker"),
                &format!(
                    "[ \"$1\" = --api-sock ] || exit 2\nprintf '%s' $$ > firecracker.pid\n\
                     printf '%s\\n' \"$2\" >> '{}'\nexec sleep 60\n",
                    log.display()
                ),
            );
            let mkfs = script(
                &dir.join("mkfs.ext4"),
                &format!(
                    "printf '%s\\n' \"$*\" >> '{}'\n",
                    dir.join("mkfs.log").display()
                ),
            );
            std::fs::write(dir.join("vmlinux"), "kernel").expect("writes");
            std::fs::write(dir.join("rootfs.squashfs"), "rootfs").expect("writes");
            let calls = Arc::new(Mutex::new(Vec::new()));
            let sockets = Arc::new(Mutex::new(Vec::new()));
            let watcher = tokio::spawn(serve_new_sockets(
                log,
                Arc::clone(&calls),
                Arc::clone(&sockets),
                version,
            ));
            let config = FirecrackerConfig {
                firecracker_bin: firecracker,
                kernel: dir.join("vmlinux"),
                rootfs: dir.join("rootfs.squashfs"),
                data_dir: dir.join("data"),
                mkfs_bin: mkfs,
            };
            Self {
                dir,
                config,
                calls,
                sockets,
                watcher,
            }
        }

        fn driver(&self) -> FirecrackerDriver {
            FirecrackerDriver::new(self.config.clone()).expect("a driver")
        }

        /// The calls since the last time this was asked.
        fn take_calls(&self) -> Vec<Call> {
            std::mem::take(&mut *lock(&self.calls))
        }

        /// What a cold boot without a profile asks Firecracker, in order.
        fn boot_calls(&self) -> Vec<Call> {
            let kernel = self.config.kernel.canonicalize().expect("kernel");
            let rootfs = self.config.rootfs.canonicalize().expect("rootfs");
            vec![
                version_call(),
                call(
                    Method::PUT,
                    "/boot-source",
                    json!({
                        "kernel_image_path": kernel.to_str(),
                        "boot_args": "console=ttyS0 quiet loglevel=1 reboot=k panic=1 \
                                      pci=off init=/sbin/hotseat-guest -- --vsock-port \
                                      1024 --egress-vsock-port 1080",
                    }),
                ),
                call(
                    Method::PUT,
                    "/machine-config",
                    json!({ "vcpu_count": 4, "mem_size_mib": 2048 }),
                ),
                call(
                    Method::PUT,
                    "/drives/rootfs",
                    json!({
                        "drive_id": "rootfs",
                        "path_on_host": rootfs.to_str(),
                        "is_root_device": true,
                        "is_read_only": true,
                    }),
                ),
                call(
                    Method::PUT,
                    "/drives/home",
                    json!({
                        "drive_id": "home",
                        "path_on_host": "overlay.ext4",
                        "is_root_device": false,
                        "is_read_only": false,
                    }),
                ),
                call(
                    Method::PUT,
                    "/vsock",
                    json!({ "guest_cid": 3, "uds_path": "vsock.sock" }),
                ),
                call(
                    Method::PUT,
                    "/actions",
                    json!({ "action_type": "InstanceStart" }),
                ),
            ]
        }

        /// The Seat directories the VMs ran in, in order.
        fn seat_dirs(&self) -> Vec<PathBuf> {
            lock(&self.sockets)
                .iter()
                .map(|socket| socket.parent().expect("a directory").to_owned())
                .collect()
        }
    }

    impl Drop for MockFirecracker {
        fn drop(&mut self) {
            self.watcher.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn script(path: &Path, body: &str) -> PathBuf {
        std::fs::write(path, format!("#!/bin/sh\n{body}")).expect("writes");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.to_owned()
    }

    /// Serves the mock API on every socket the script records.
    async fn serve_new_sockets(
        log: PathBuf,
        calls: Arc<Mutex<Vec<Call>>>,
        sockets: Arc<Mutex<Vec<PathBuf>>>,
        version: &'static str,
    ) {
        let mut served = 0;
        loop {
            let started: Vec<PathBuf> = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(PathBuf::from)
                .collect();
            for socket in started.into_iter().skip(served) {
                served += 1;
                let listener = UnixListener::bind(&socket).expect("binds the API socket");
                lock(&sockets).push(socket);
                tokio::spawn(serve_api(listener, Arc::clone(&calls), version));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn serve_api(
        listener: UnixListener,
        calls: Arc<Mutex<Vec<Call>>>,
        version: &'static str,
    ) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let calls = Arc::clone(&calls);
            let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                let calls = Arc::clone(&calls);
                async move {
                    let method = request.method().clone();
                    let path = request.uri().path().to_owned();
                    let body = request
                        .into_body()
                        .collect()
                        .await
                        .expect("a body")
                        .to_bytes();
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let mut response = Response::new(Full::new(Bytes::new()));
                    *response.status_mut() = StatusCode::NO_CONTENT;
                    if path == "/version" {
                        *response.status_mut() = StatusCode::OK;
                        *response.body_mut() = Full::new(Bytes::from(
                            json!({ "firecracker_version": version }).to_string(),
                        ));
                    }
                    if path == "/snapshot/create" {
                        for file in ["snapshot_path", "mem_file_path"] {
                            std::fs::write(body[file].as_str().expect("a path"), file)
                                .expect("writes the snapshot");
                        }
                    }
                    lock(&calls).push(Call { method, path, body });
                    Ok::<_, Infallible>(response)
                }
            });
            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    }

    fn deny() -> Arc<EgressGuard> {
        Arc::new(EgressGuard::new(EgressRules::deny()))
    }

    fn call(method: Method, path: &str, body: Value) -> Call {
        Call {
            method,
            path: path.to_owned(),
            body,
        }
    }

    fn version_call() -> Call {
        call(Method::GET, "/version", Value::Null)
    }

    #[tokio::test]
    async fn a_seat_boots_pauses_resumes_and_goes() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let seat = driver
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("boots");
        let [dir] = mock.seat_dirs().try_into().expect("one VM");
        assert_eq!(
            seat.transport(),
            &GuestTransport::VsockUds {
                path: dir.join("vsock.sock"),
                port: GUEST_VSOCK_PORT,
            }
        );
        assert!(dir.join("vsock.sock_1080").exists(), "the egress proxy");
        assert!(dir.join("overlay.ext4").is_file());
        assert_eq!(
            std::fs::metadata(dir.join("overlay.ext4"))
                .expect("a disk")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "only the host's user reads the disk"
        );
        assert_eq!(mock.take_calls(), mock.boot_calls());
        let mkfs = std::fs::read_to_string(mock.dir.join("mkfs.log")).expect("formatted");
        assert!(mkfs.contains("-E root_owner=0:0"), "{mkfs}");

        let snapshot = mock.dir.join("snapshot");
        seat.pause(&snapshot).await.expect("pauses");
        let canonical = snapshot.canonicalize().expect("written");
        let state = canonical.join("vm.state");
        let memory = canonical.join("vm.mem");
        assert_eq!(
            mock.take_calls(),
            vec![
                call(Method::PATCH, "/vm", json!({ "state": "Paused" })),
                call(
                    Method::PUT,
                    "/snapshot/create",
                    json!({
                        "snapshot_type": "Full",
                        "snapshot_path": state.to_str(),
                        "mem_file_path": memory.to_str(),
                    })
                ),
            ]
        );
        assert!(
            snapshot.join("overlay.ext4").is_file(),
            "the disk goes with it"
        );
        assert!(!dir.join("overlay.ext4").exists());
        assert!(!vm_alive(&dir), "the VM is gone");
        assert!(
            !dir.join("vsock.sock_1080").exists(),
            "the egress proxy stops"
        );

        let restored = driver
            .restore(&snapshot, &SeatSpec::default(), &deny(), &mut None)
            .await
            .expect("restores");
        let [_, restored_dir] = mock.seat_dirs().try_into().expect("two VMs");
        assert_ne!(restored_dir, dir);
        assert!(restored_dir.join("overlay.ext4").is_file());
        // The driver asked the first VM its version already.
        assert_eq!(
            mock.take_calls(),
            vec![call(
                Method::PUT,
                "/snapshot/load",
                json!({
                    "snapshot_path": state.to_str(),
                    "mem_backend": { "backend_path": memory.to_str(), "backend_type": "File" },
                    "resume_vm": true,
                })
            )]
        );

        seat.destroy().await.expect("destroys the paused Seat");
        restored.destroy().await.expect("destroys");
        assert!(!dir.exists());
        assert!(!restored_dir.exists());
    }

    /// `path` relative to the current directory, by way of `/`.
    fn relative(path: &Path) -> PathBuf {
        let depth = std::env::current_dir()
            .expect("a current directory")
            .components()
            .count()
            - 1;
        let mut relative: PathBuf = std::iter::repeat_n("..", depth).collect();
        relative.push(path.strip_prefix("/").expect("absolute"));
        relative
    }

    /// Every path in the calls' bodies that Firecracker opens outside the
    /// Seat's directory.
    fn host_paths(calls: &[Call]) -> Vec<String> {
        let mut paths = Vec::new();
        for call in calls {
            for pointer in [
                "/kernel_image_path",
                "/snapshot_path",
                "/mem_file_path",
                "/mem_backend/backend_path",
                "/path_on_host",
            ] {
                if let Some(path) = call.body.pointer(pointer).and_then(Value::as_str) {
                    paths.push(path.to_owned());
                }
            }
        }
        paths
    }

    #[tokio::test]
    async fn relative_paths_reach_firecracker_absolute() {
        let mut mock = MockFirecracker::start("1.12.0");
        mock.config.data_dir = relative(&mock.dir.join("data"));
        mock.config.kernel = relative(&mock.config.kernel);
        mock.config.rootfs = relative(&mock.config.rootfs);
        let driver = mock.driver();
        for spec in [
            SeatSpec::default(),
            SeatSpec {
                profile: Some("work".parse().expect("a name")),
                ..SeatSpec::default()
            },
        ] {
            let seat = driver.create(&spec, &deny()).await.expect("boots");
            let snapshot = relative(&mock.dir.join("relative-snapshot"));
            seat.pause(&snapshot).await.expect("pauses");
            let restored = driver
                .restore(&snapshot, &spec, &deny(), &mut seat.take_profile_lease())
                .await
                .expect("restores");
            let calls = mock.take_calls();
            let paths = host_paths(&calls);
            assert!(
                paths.iter().any(|path| path.ends_with("vm.mem")),
                "{calls:?}"
            );
            for path in paths {
                assert!(
                    path == "overlay.ext4" || Path::new(&path).is_absolute(),
                    "{path}"
                );
            }
            restored.destroy().await.expect("destroys");
            seat.destroy().await.expect("destroys");
        }
        assert!(mock.dir.join("data/profiles/work/home.ext4").is_file());
    }

    #[tokio::test]
    async fn a_snapshot_restores_only_as_the_kind_of_seat_it_was() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let profile = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        for (taken, restored) in [
            (SeatSpec::default(), &profile),
            (profile.clone(), &SeatSpec::default()),
        ] {
            let seat = driver.create(&taken, &deny()).await.expect("boots");
            let snapshot = mock.dir.join("snapshot");
            seat.pause(&snapshot).await.expect("pauses");
            let before = mock.seat_dirs().len();
            let refused = driver
                .restore(&snapshot, restored, &deny(), &mut None)
                .await;
            assert!(
                matches!(&refused, Err(HostError::Driver(message)) if message.contains("profile")),
                "{:?}",
                refused.err()
            );
            assert_eq!(mock.seat_dirs().len(), before, "no VM started");
            seat.destroy().await.expect("destroys");
        }
    }

    #[tokio::test]
    async fn a_firecracker_without_vmgenid_is_refused() {
        let mock = MockFirecracker::start("1.9.1");
        let refused = mock.driver().create(&SeatSpec::default(), &deny()).await;
        assert!(
            matches!(&refused, Err(HostError::Driver(message)) if message.contains("VMGenID")),
            "{:?}",
            refused.err()
        );
        let [dir] = mock.seat_dirs().try_into().expect("one VM");
        assert!(!dir.exists(), "nothing is left");
        assert_eq!(mock.take_calls(), vec![version_call()]);
    }

    #[tokio::test]
    async fn a_firecracker_that_reports_free_pages_boots_with_an_empty_balloon() {
        let mock = MockFirecracker::start("1.14.0");
        let seat = mock
            .driver()
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("boots");
        let mut calls = mock.boot_calls();
        calls.insert(
            3,
            call(
                Method::PUT,
                "/balloon",
                json!({
                    "amount_mib": 0,
                    "deflate_on_oom": true,
                    "stats_polling_interval_s": 0,
                    "free_page_reporting": true,
                }),
            ),
        );
        assert_eq!(mock.take_calls(), calls);
        seat.destroy().await.expect("goes");
    }

    /// Whether the profile `name` in `mock`'s data directory is free.
    fn profile_free(mock: &MockFirecracker, name: &str) -> bool {
        match Profiles::new(&mock.config.data_dir).acquire(name) {
            Ok(_) => true,
            Err(HostError::ProfileInUse(_)) => false,
            Err(error) => panic!("{error}"),
        }
    }

    /// Whether the stand-in `firecracker` that ran in `dir` still runs.
    fn vm_alive(dir: &Path) -> bool {
        let pid = std::fs::read_to_string(dir.join("firecracker.pid")).expect("a pid");
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .expect("kill runs")
            .success()
    }

    #[tokio::test]
    async fn a_paused_seat_keeps_its_profile_until_it_resumes_or_goes() {
        let mock = MockFirecracker::start("v1.10.0");
        let driver = mock.driver();
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        let disk = mock.dir.join("data/profiles/work/home.ext4");
        assert!(disk.is_file());
        let home = mock
            .take_calls()
            .into_iter()
            .find(|call| call.path == "/drives/home")
            .expect("a home drive");
        assert_eq!(home.body["path_on_host"], json!(disk.to_str()));
        assert!(matches!(
            driver.create(&spec, &deny()).await.err(),
            Some(HostError::ProfileInUse(name)) if name == "work"
        ));

        // The snapshot holds the disk mounted: no other Seat may change it
        // while the Seat sleeps.
        let snapshot = mock.dir.join("snapshot");
        seat.pause(&snapshot).await.expect("pauses");
        assert!(
            !snapshot.join("overlay.ext4").exists(),
            "the profile stays put"
        );
        assert!(!profile_free(&mock, "work"));
        assert!(matches!(
            driver.create(&spec, &deny()).await.err(),
            Some(HostError::ProfileInUse(_))
        ));

        // The restored Seat takes over the very lease the paused one held.
        let mut lease = seat.take_profile_lease();
        assert!(lease.is_some());
        assert!(!profile_free(&mock, "work"));
        let restored = driver
            .restore(&snapshot, &spec, &deny(), &mut lease)
            .await
            .expect("restores");
        assert!(lease.is_none(), "the restored Seat holds it");
        assert!(!profile_free(&mock, "work"));
        restored.commit_resume().expect("commits resume");
        seat.destroy().await.expect("destroys the paused Seat");
        assert!(!profile_free(&mock, "work"), "still the restored Seat's");
        restored.destroy().await.expect("destroys");
        assert!(profile_free(&mock, "work"));
        assert_eq!(
            std::fs::read_to_string(mock.dir.join("mkfs.log"))
                .expect("formatted")
                .lines()
                .count(),
            1,
            "a profile's disk is formatted once"
        );

        // A paused Seat that goes releases it.
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        seat.pause(&snapshot).await.expect("pauses");
        assert!(!profile_free(&mock, "work"));
        seat.destroy().await.expect("destroys the paused Seat");
        assert!(profile_free(&mock, "work"));
    }

    #[tokio::test]
    async fn a_failed_profile_resume_rolls_back_the_disk_and_stays_resumable() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        let disk = mock.dir.join("data/profiles/work/home.ext4");
        let snapshot = mock.dir.join("snapshot");
        seat.pause(&snapshot).await.expect("pauses");

        // Restoring stages a backup of `home.ext4` beside it, so the snapshot
        // stays recoverable if resume fails, while a retry or destroy rolls
        // back any partial writes from the aborted VM.
        std::fs::write(&disk, b"paused-disk-state").expect("writes paused state");
        let mut lease = seat.take_profile_lease();
        let aborted = driver
            .restore(&snapshot, &spec, &deny(), &mut lease)
            .await
            .expect("restores");
        assert!(snapshot.join(SNAPSHOT_STATE).is_file());
        assert!(snapshot.join(SNAPSHOT_MEMORY).is_file());
        let backup = resume_backup_path(&disk);
        assert!(backup.is_file());
        assert_eq!(
            std::fs::symlink_metadata(&backup)
                .expect("backup metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the pre-resume backup is owner-only"
        );

        // Simulate dirty writes before `boot()` fails or is cancelled.
        std::fs::write(&disk, b"aborted-dirty-writes").expect("simulates dirty writes");
        let mut retry_lease = aborted.take_profile_lease();
        aborted.destroy().await.expect("destroys aborted VM");
        assert!(resume_backup_path(&disk).is_file());

        // Retrying rolls `home.ext4` back before launching the new VM, and
        // `commit_resume()` keeps subsequent live writes.
        let restored = driver
            .restore(&snapshot, &spec, &deny(), &mut retry_lease)
            .await
            .expect("retry restores");
        assert_eq!(
            std::fs::read(&disk).expect("reads rolled-back disk"),
            b"paused-disk-state"
        );
        std::fs::write(&disk, b"committed-live-writes").expect("simulates live writes");
        restored.commit_resume().expect("commits resume");
        assert!(!resume_backup_path(&disk).exists());
        seat.destroy().await.expect("destroys the paused Seat");
        restored.destroy().await.expect("destroys");
        assert_eq!(
            std::fs::read(&disk).expect("reads committed disk"),
            b"committed-live-writes"
        );

        // Destroying a paused Seat after a failed resume also rolls back.
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        seat.pause(&snapshot).await.expect("pauses");
        let mut aborted_lease = seat.take_profile_lease();
        let aborted = driver
            .restore(&snapshot, &spec, &deny(), &mut aborted_lease)
            .await
            .expect("restores");
        std::fs::write(&disk, b"dirty-before-delete").expect("simulates dirty writes");
        seat.put_profile_lease(aborted.take_profile_lease().expect("lease"));
        aborted.destroy().await.expect("destroys aborted VM");
        seat.destroy().await.expect("destroys the paused Seat");
        assert!(!resume_backup_path(&disk).exists());
        assert_eq!(
            std::fs::read(&disk).expect("reads rolled-back disk"),
            b"committed-live-writes"
        );

        // A leftover backup from a host crash is rolled back on the next create.
        std::fs::write(resume_backup_path(&disk), b"crash-safe-state").expect("writes backup");
        std::fs::write(&disk, b"dirty-crash-writes").expect("writes dirty");
        let recovered = driver.create(&spec, &deny()).await.expect("boots");
        assert_eq!(
            std::fs::read(&disk).expect("reads recovered disk"),
            b"crash-safe-state"
        );
        assert!(!resume_backup_path(&disk).exists());
        recovered.destroy().await.expect("destroys");
    }

    #[tokio::test]
    async fn profile_symlinks_are_refused_and_pause_clears_stale_backup_before_pausing() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let outside = mock.dir.join("outside.txt");
        std::fs::write(&outside, b"secret").expect("writes outside");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644))
            .expect("sets outside mode");

        // A symlink at `home.ext4` is refused without changing the target.
        let profile_dir = mock.dir.join("data/profiles/work");
        std::fs::create_dir_all(&profile_dir).expect("mkdir");
        let disk = profile_dir.join("home.ext4");
        std::os::unix::fs::symlink(&outside, &disk).expect("symlink home.ext4");
        assert!(matches!(
            driver.create(&spec, &deny()).await.err(),
            Some(HostError::Driver(message)) if message.contains("regular file")
        ));
        assert_eq!(
            std::fs::metadata(&outside)
                .expect("outside metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        std::fs::remove_file(&disk).expect("removes symlink");

        // A symlink at `home.ext4.pre-resume` is also refused on create.
        let backup = resume_backup_path(&disk);
        std::os::unix::fs::symlink(&outside, &backup).expect("symlink backup");
        assert!(matches!(
            driver.create(&spec, &deny()).await.err(),
            Some(HostError::Driver(message)) if message.contains("regular file")
        ));
        std::fs::remove_file(&backup).expect("removes backup symlink");

        // If `pause()` cannot discard a stale `.pre-resume` (e.g. a directory
        // in its place), it fails before pausing the VM or writing a snapshot.
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        mock.take_calls();
        std::fs::create_dir(&backup).expect("unremovable backup dir");
        let snapshot = mock.dir.join("snapshot");
        assert!(seat.pause(&snapshot).await.is_err());
        assert!(mock.take_calls().is_empty(), "VM was never paused");
        assert!(!snapshot.join(SNAPSHOT_STATE).exists());
        std::fs::remove_dir(&backup).expect("removes dir");

        // A normal stale `.pre-resume` file is cleared before snapshotting.
        std::fs::write(&backup, b"stale").expect("writes stale backup");
        seat.pause(&snapshot).await.expect("pauses cleanly");
        assert!(!backup.exists());
        seat.destroy().await.expect("destroys");
    }

    #[tokio::test]
    async fn a_scratch_snapshot_can_be_restored_more_than_once() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let spec = SeatSpec::default();
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        let snapshot = mock.dir.join("snapshot");
        seat.pause(&snapshot).await.expect("pauses");
        seat.destroy().await.expect("destroys");

        let first = driver
            .restore(&snapshot, &spec, &deny(), &mut None)
            .await
            .expect("first restore");
        assert!(snapshot.join(SNAPSHOT_STATE).is_file());
        assert!(snapshot.join(SNAPSHOT_MEMORY).is_file());
        assert!(snapshot.join(SCRATCH_DISK).is_file());
        let second = driver
            .restore(&snapshot, &spec, &deny(), &mut None)
            .await
            .expect("second restore");
        first.destroy().await.expect("destroys first");
        second.destroy().await.expect("destroys second");
    }

    #[tokio::test]
    async fn a_failed_restore_hands_the_profile_back() {
        let mut mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let seat = driver.create(&spec, &deny()).await.expect("boots");
        let snapshot = mock.dir.join("snapshot");
        seat.pause(&snapshot).await.expect("pauses");

        // Firecracker fails to start, after the home disk is chosen.
        mock.config.firecracker_bin = mock.dir.join("missing-firecracker");
        let broken = mock.driver();
        let mut lease = seat.take_profile_lease();
        let refused = broken.restore(&snapshot, &spec, &deny(), &mut lease).await;
        assert!(
            matches!(refused, Err(HostError::Driver(_))),
            "{:?}",
            refused.err()
        );
        assert!(lease.is_some(), "the lease comes back");
        assert!(
            snapshot.join(SNAPSHOT_STATE).is_file() && snapshot.join(SNAPSHOT_MEMORY).is_file(),
            "the snapshot stays intact when vCPUs never ran"
        );
        assert!(!profile_free(&mock, "work"));
        seat.put_profile_lease(lease.take().expect("a lease"));
        assert!(!profile_free(&mock, "work"));
        seat.destroy().await.expect("destroys");
        assert!(profile_free(&mock, "work"));
    }

    #[tokio::test]
    async fn a_pause_that_cant_save_the_disk_leaves_the_seat_running() {
        let mock = MockFirecracker::start("1.12.0");
        let driver = mock.driver();
        let seat = driver
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("boots");
        let [dir] = mock.seat_dirs().try_into().expect("one VM");
        mock.take_calls();
        // The disk can be neither linked nor copied into the snapshot.
        std::fs::remove_file(dir.join("overlay.ext4")).expect("removes the disk");

        let snapshot = mock.dir.join("snapshot");
        assert!(seat.pause(&snapshot).await.is_err());
        let calls = mock.take_calls();
        assert_eq!(
            calls.first(),
            Some(&call(Method::PATCH, "/vm", json!({ "state": "Paused" })))
        );
        assert_eq!(
            calls.last(),
            Some(&call(Method::PATCH, "/vm", json!({ "state": "Resumed" })))
        );
        assert!(vm_alive(&dir), "the VM runs on");
        assert!(dir.join("vsock.sock_1080").exists(), "and its egress proxy");
        let left: Vec<_> = std::fs::read_dir(&snapshot)
            .expect("the snapshot directory")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(
            left,
            Vec::<std::ffi::OsString>::new(),
            "nothing half-written"
        );
        seat.destroy().await.expect("destroys");
    }

    #[tokio::test]
    async fn a_restore_needs_a_snapshot() {
        let mock = MockFirecracker::start("1.12.0");
        let empty = mock.dir.join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir");
        assert!(matches!(
            mock.driver()
                .restore(&empty, &SeatSpec::default(), &deny(), &mut None)
                .await
                .err(),
            Some(HostError::Driver(_))
        ));
        assert_eq!(mock.seat_dirs(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_kernel_and_root_file_system_are_needed() {
        let config = FirecrackerConfig {
            firecracker_bin: PathBuf::from(DEFAULT_BIN),
            kernel: PathBuf::from("/nonexistent/vmlinux"),
            rootfs: PathBuf::from("/nonexistent/rootfs.squashfs"),
            data_dir: PathBuf::from("/nonexistent"),
            mkfs_bin: PathBuf::from("mkfs.ext4"),
        };
        assert!(matches!(
            FirecrackerDriver::new(config),
            Err(HostError::Driver(message)) if message.contains("--kernel")
        ));
    }

    #[test]
    fn versions_parse_with_or_without_a_v() {
        assert_eq!(parse_version("1.10.1"), Some((1, 10)));
        assert_eq!(parse_version("v1.12.0-dev"), Some((1, 12)));
        assert_eq!(parse_version("1.9"), Some((1, 9)));
        assert_eq!(parse_version("one"), None);
        assert!(parse_version("1.9.9").expect("parses") < MIN_VERSION);
    }
}
