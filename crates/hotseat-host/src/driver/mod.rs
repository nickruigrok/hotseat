//! The one seam between Hotseat and the sandbox each Seat runs in.
//!
//! Everything above a driver is shared. A driver boots or restores a Seat
//! from its image and hands back a [`RunningSeat`]:
//!
//! - [`DriverKind::Firecracker`]: Linux with KVM, with copy-on-write memory
//!   snapshots for 20–40 ms starts.
//! - [`DriverKind::Libkrun`]: macOS on Hypervisor.framework, for local
//!   development with no daemon to install.
//! - [`DriverKind::Gvisor`]: Linux without KVM, `runsc --platform=systrap`.
//!
//! The helpers every driver shares sit here too: each Seat's private
//! directory ([`SeatDir`]) and copying a root file system into it
//! copy-on-write ([`clone_path`]).

pub mod firecracker;
pub mod gvisor;
pub mod libkrun;

use std::fmt;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use hotseat_proto::{EgressPolicy, SeatSpec};
use tokio::process::{Child, Command};

use crate::network::EgressGuard;
use crate::profiles::ProfileLease;
use crate::tokens::hex;
use crate::{HostError, Result};

/// Where the guest binary sits in every root file system.
pub const GUEST_PATH: &str = "/sbin/hotseat-guest";
/// The vsock port the guest listens on in a microVM.
pub const GUEST_VSOCK_PORT: u32 = 1024;
/// The host vsock port a microVM's guest sends its apps' traffic to, which
/// the driver joins to the Seat's egress proxy.
pub const EGRESS_VSOCK_PORT: u32 = 1080;

/// How `cp` copies a root file system or disk, tried in order: cloned file
/// by file with `clonefile` on APFS, else copied, keeping a sparse disk's
/// holes either way.
#[cfg(target_os = "macos")]
const COPY_ARGS: &[&[&str]] = &[&["-c", "-a"], &["-a"]];
/// How `cp` copies a root file system or disk: reflinked where the file
/// system can (Btrfs, XFS), else copied, keeping a sparse disk's holes
/// (`std::fs::copy` would fill them in on ext4).
#[cfg(not(target_os = "macos"))]
const COPY_ARGS: &[&[&str]] = &[&["-a", "--reflink=auto"]];

/// What the drivers boot Seats from, and where they keep what lasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverConfig {
    /// The Seat root file system: a `rootfs.squashfs` image for
    /// Firecracker, a directory for gVisor, either for libkrun.
    pub rootfs: PathBuf,
    /// The guest kernel Firecracker boots (`image/kernel/build.sh`).
    pub kernel: PathBuf,
    /// Where persistent profiles live (`<data_dir>/profiles`).
    pub data_dir: PathBuf,
    /// The `firecracker` binary.
    pub firecracker_bin: PathBuf,
    /// The `runsc` binary.
    pub runsc_bin: PathBuf,
}

/// Makes the driver of `kind`, booting Seats as `config` says.
///
/// # Errors
///
/// The driver's own error when it can't run here.
pub fn open_driver(kind: DriverKind, config: &DriverConfig) -> Result<Arc<dyn SeatDriver>> {
    Ok(match kind {
        DriverKind::Firecracker => Arc::new(firecracker::FirecrackerDriver::new(
            firecracker::FirecrackerConfig::new(config),
        )?),
        DriverKind::Libkrun => Arc::new(libkrun::LibkrunDriver::new_in(
            &config.rootfs,
            Some(&config.data_dir),
        )?),
        DriverKind::Gvisor => Arc::new(gvisor::GvisorDriver::new(gvisor::GvisorConfig::new(
            config,
        ))?),
    })
}

/// Hotseat's default data directory: `hotseat` in the XDG data directory,
/// `$XDG_DATA_HOME`, else `$HOME/.local/share`.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    // An empty variable is unset, as the XDG Base Directory spec has it.
    std::env::var_os("XDG_DATA_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".local/share"))
        })
        .unwrap_or_default()
        .join("hotseat")
}

/// Boots Seats in one kind of sandbox.
#[async_trait]
pub trait SeatDriver: Send + Sync {
    /// Which sandbox this driver runs.
    fn kind(&self) -> DriverKind;

    /// Whether [`SeatDriver::restore`] and [`RunningSeat::pause`] work.
    fn supports_snapshots(&self) -> bool;

    /// Whether Seats get a network behind [`EgressPolicy::Allow`] or an
    /// [`EgressPolicy::Allowlist`]; without it every Seat must
    /// [`EgressPolicy::Deny`].
    fn supports_egress(&self) -> bool;

    /// Cold-boots a Seat. A driver with egress gives it a proxy that
    /// follows `egress`, which the host changes live.
    async fn create(
        &self,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
    ) -> Result<Box<dyn RunningSeat>>;

    /// Starts a Seat from the snapshot in `snapshot`, a directory a pause or
    /// a golden snapshot build wrote.
    ///
    /// `lease` is the profile the paused Seat held, if any
    /// ([`RunningSeat::take_profile_lease`]). A driver that restores a Seat
    /// with that profile takes it from `lease` only once the restored Seat
    /// holds it, so the profile is never free in between, and leaves it in
    /// `lease` when the restore fails. Without one, the restored Seat takes
    /// its profile anew.
    async fn restore(
        &self,
        snapshot: &Path,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
        lease: &mut Option<ProfileLease>,
    ) -> Result<Box<dyn RunningSeat>>;
}

/// A Seat a driver started.
#[async_trait]
pub trait RunningSeat: Send + Sync {
    /// Where the guest inside the Seat listens for the host.
    fn transport(&self) -> &GuestTransport;

    /// Hibernates the Seat into the `target` directory and frees its
    /// memory. A paused Seat keeps its profile, if it has one, until it is
    /// resumed or destroyed: its snapshot holds the profile's disk mounted,
    /// so no other Seat may change it meanwhile.
    async fn pause(&self, target: &Path) -> Result<()>;

    /// Gives up the profile the Seat holds, if any, for the Seat restored
    /// from its snapshot to hold on.
    fn take_profile_lease(&self) -> Option<ProfileLease> {
        None
    }

    /// Hands back a profile [`RunningSeat::take_profile_lease`] gave up,
    /// when the Seat it went to never started. A Seat that holds no
    /// profile drops it, releasing it.
    fn put_profile_lease(&self, lease: ProfileLease) {
        drop(lease);
    }

    /// Confirms a resumed Seat is up and keeps any writes made to its
    /// profile disk since restore. Until this runs, a failed or cancelled
    /// resume can roll the profile disk back to the snapshot's state.
    ///
    /// # Errors
    ///
    /// When the pre-resume rollback backup can't be discarded.
    fn commit_resume(&self) -> Result<()> {
        Ok(())
    }

    /// Stops the Seat and deletes its ephemeral disk.
    async fn destroy(self: Box<Self>) -> Result<()>;
}

/// Refuses `egress` a driver can't enforce.
///
/// # Errors
///
/// [`HostError::InvalidSpec`] for any policy but [`EgressPolicy::Deny`] on a
/// driver without egress.
pub(crate) fn check_egress(driver: &dyn SeatDriver, egress: &EgressPolicy) -> Result<()> {
    if *egress != EgressPolicy::Deny && !driver.supports_egress() {
        return Err(HostError::InvalidSpec(format!(
            "the {} driver runs Seats without network access; egress must be deny",
            driver.kind()
        )));
    }
    Ok(())
}

/// How the host reaches the guest inside a Seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestTransport {
    /// virtio-vsock through the host's kernel (`vhost-vsock`).
    Vsock {
        /// The guest's context id.
        cid: u32,
        /// The guest's port.
        port: u32,
    },
    /// virtio-vsock bridged to a Unix socket on the host, as Firecracker
    /// does: the host connects to `path`, sends `CONNECT <port>\n` and
    /// reads `OK <host port>\n` before the guest's own bytes.
    VsockUds {
        /// The VM's vsock socket.
        path: PathBuf,
        /// The guest's port.
        port: u32,
    },
    /// A Unix socket the guest listens on directly: bridged by libkrun, or
    /// bind-mounted into a gVisor sandbox.
    Unix(PathBuf),
}

/// Copies the file or directory `template` to `target`, which doesn't
/// exist yet, copy-on-write where the file system can: what one Seat writes
/// to its copy no other sees.
///
/// # Errors
///
/// [`HostError::Driver`] when no way of copying worked; nothing is left at
/// `target` then.
pub(crate) async fn clone_path(template: &Path, target: &Path) -> Result<()> {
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
        remove_any(target)?;
    }
    Err(HostError::Driver(format!(
        "couldn't copy {} for a Seat: {}",
        template.display(),
        String::from_utf8_lossy(&failure).trim()
    )))
}

/// Makes a new sparse file of `size_bytes` beside `disk`, at
/// `<disk>.new`, readable only by this user, for the caller to fill and
/// move into place, so a disk that is there is always whole. A file a crash
/// left there goes first; a link there is removed, never followed.
pub(crate) fn new_sparse_disk(disk: &Path, size_bytes: u64) -> Result<PathBuf> {
    let mut partial = disk.as_os_str().to_owned();
    partial.push(".new");
    let partial = PathBuf::from(partial);
    remove_if_exists(&partial)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    if let Err(error) = file.set_len(size_bytes) {
        drop(file);
        let _ = std::fs::remove_file(&partial);
        return Err(error.into());
    }
    Ok(partial)
}

/// Makes a blank sparse data disk of `size_bytes` at `disk` unless one is
/// there: a microVM guest formats a disk that is all zeros on its first
/// boot, so the host needs no `mkfs.ext4`. A disk that is there, such as a
/// profile's, is kept as it is, at the size it was made with.
///
/// # Errors
///
/// [`HostError::Driver`] when something other than a regular file, such as
/// a link, is at `disk`, and [`HostError::Io`] when it can't be made.
pub(crate) fn ensure_blank_disk(disk: &Path, size_bytes: u64) -> Result<()> {
    if ensure_regular_file_if_exists(disk)? {
        return Ok(());
    }
    let partial = new_sparse_disk(disk, size_bytes)?;
    std::fs::rename(&partial, disk).map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        HostError::from(error)
    })
}

/// Checks that `path`, if it exists, is a regular file (never a symlink or
/// directory), returning whether it exists.
pub(crate) fn ensure_regular_file_if_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(HostError::Driver(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Deletes the file (or link) at `path`; nothing there is no error.
pub(crate) fn remove_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Deletes the directory `path` and everything in it; nothing there is no
/// error.
pub(crate) fn remove_all(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Deletes whatever is at `path`, file or directory; nothing there is no
/// error.
fn remove_any(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => remove_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Deletes the directory `path` off the async worker; nothing there is no
/// error.
pub(crate) async fn remove_all_blocking(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || remove_all(&path))
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)))
}

/// Stops a Seat's process, killing and reaping it unless it already
/// stopped.
pub(crate) async fn stop_child(child: &mut Child) -> io::Result<()> {
    match child.try_wait() {
        Ok(Some(_)) => Ok(()),
        Ok(None) | Err(_) => child.kill().await,
    }
}

/// A path as the UTF-8 string a sandbox's JSON configuration needs.
///
/// # Errors
///
/// [`HostError::Driver`] for a path that isn't UTF-8.
pub(crate) fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| HostError::Driver(format!("{} is not a UTF-8 path", path.display())))
}

/// A fresh directory only this user can read, for one Seat's sockets,
/// disks and root file system, or a manager's snapshots. Deleted, with
/// everything in it, when dropped.
#[derive(Debug)]
pub(crate) struct SeatDir {
    path: PathBuf,
    name: String,
}

impl SeatDir {
    /// A new, empty directory under the system's temporary directory, by a
    /// random name no one can take first.
    pub(crate) fn create() -> Result<Self> {
        let mut id = [0; 8];
        getrandom::fill(&mut id).map_err(|error| HostError::Random(error.to_string()))?;
        let name = format!("hotseat-{}", hex(&id));
        let path = std::path::absolute(std::env::temp_dir())?.join(&name);
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path, name })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The directory's own name, `hotseat-` and 16 hex digits: unique, and
    /// safe as an id anywhere.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for SeatDir {
    fn drop(&mut self) {
        if let Err(error) = remove_all(&self.path) {
            tracing::warn!(%error, dir = %self.path.display(), "deleting a Seat's directory failed");
        }
    }
}

/// The sandboxes Hotseat runs Seats in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverKind {
    /// Firecracker microVMs on Linux KVM.
    Firecracker,
    /// libkrun microVMs on macOS Hypervisor.framework.
    Libkrun,
    /// gVisor's `systrap` platform on Linux without KVM.
    Gvisor,
}

impl DriverKind {
    /// Every driver, in the order `--driver` lists them.
    pub const ALL: [Self; 3] = [Self::Firecracker, Self::Libkrun, Self::Gvisor];

    /// The driver's name, as `--driver` takes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Firecracker => "firecracker",
            Self::Libkrun => "libkrun",
            Self::Gvisor => "gvisor",
        }
    }

    /// The best driver for this host: Firecracker on Linux with KVM, gVisor
    /// on Linux without it, libkrun on macOS.
    ///
    /// # Errors
    ///
    /// [`HostError::UnsupportedPlatform`] on any other operating system.
    pub fn detect() -> Result<Self> {
        Self::detect_for(std::env::consts::OS, kvm_available())
    }

    fn detect_for(os: &str, kvm: bool) -> Result<Self> {
        match os {
            "linux" if kvm => Ok(Self::Firecracker),
            "linux" => Ok(Self::Gvisor),
            "macos" => Ok(Self::Libkrun),
            other => Err(HostError::UnsupportedPlatform(other.to_owned())),
        }
    }
}

/// Whether `/dev/kvm` opens for reading and writing, as Firecracker opens
/// it.
#[must_use]
pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

impl FromStr for DriverKind {
    type Err = HostError;

    fn from_str(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name() == name)
            .ok_or_else(|| HostError::UnknownDriver(name.to_owned()))
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_by_platform_and_kvm() {
        assert_eq!(
            DriverKind::detect_for("linux", true).ok(),
            Some(DriverKind::Firecracker)
        );
        assert_eq!(
            DriverKind::detect_for("linux", false).ok(),
            Some(DriverKind::Gvisor)
        );
        assert_eq!(
            DriverKind::detect_for("macos", false).ok(),
            Some(DriverKind::Libkrun)
        );
        assert!(matches!(
            DriverKind::detect_for("windows", true),
            Err(HostError::UnsupportedPlatform(os)) if os == "windows"
        ));
    }

    #[tokio::test]
    async fn a_cloned_disk_is_its_own_and_stays_sparse() {
        use std::os::unix::fs::MetadataExt;

        let dir = SeatDir::create().expect("creates");
        let template = dir.path().join("template.ext4");
        let size = 64 << 20;
        let file = std::fs::File::create(&template).expect("creates");
        file.set_len(size).expect("sizes");
        drop(file);

        let copy = dir.path().join("copy.ext4");
        clone_path(&template, &copy).await.expect("clones");
        let meta = std::fs::metadata(&copy).expect("stat");
        assert_eq!(meta.len(), size);
        assert!(
            meta.blocks() * 512 < 1 << 20,
            "sparse: {} blocks",
            meta.blocks()
        );

        std::fs::write(&copy, b"seat").expect("writes");
        assert_eq!(std::fs::metadata(&template).expect("stat").len(), size);
    }

    #[test]
    fn names_round_trip() {
        for kind in DriverKind::ALL {
            assert_eq!(kind.to_string().parse::<DriverKind>().ok(), Some(kind));
        }
        assert!(matches!(
            "kvm".parse::<DriverKind>(),
            Err(HostError::UnknownDriver(name)) if name == "kvm"
        ));
    }
}
