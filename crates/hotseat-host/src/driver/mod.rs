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

pub mod libkrun;

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use hotseat_proto::{EgressPolicy, SeatSpec};

use crate::{HostError, Result};

/// Makes the driver of `kind`, booting Seats from the root file system at
/// `rootfs`.
///
/// # Errors
///
/// [`HostError::DriverNotImplemented`] for Firecracker and gVisor, which
/// arrive later, and the driver's own error when it can't run here.
pub fn open_driver(kind: DriverKind, rootfs: &Path) -> Result<Arc<dyn SeatDriver>> {
    match kind {
        DriverKind::Libkrun => Ok(Arc::new(libkrun::LibkrunDriver::new(rootfs)?)),
        DriverKind::Firecracker | DriverKind::Gvisor => Err(HostError::DriverNotImplemented(kind)),
    }
}

/// Boots Seats in one kind of sandbox.
#[async_trait]
pub trait SeatDriver: Send + Sync {
    /// Which sandbox this driver runs.
    fn kind(&self) -> DriverKind;

    /// Whether [`SeatDriver::restore`] and [`RunningSeat::pause`] work.
    fn supports_snapshots(&self) -> bool;

    /// Whether Seats get a network behind an [`EgressPolicy::Allowlist`];
    /// without it every Seat must [`EgressPolicy::Deny`].
    fn supports_egress(&self) -> bool;

    /// Cold-boots a Seat.
    async fn create(&self, spec: &SeatSpec) -> Result<Box<dyn RunningSeat>>;

    /// Starts a Seat from the snapshot in `snapshot`, a directory a pause or
    /// a golden snapshot build wrote.
    async fn restore(&self, snapshot: &Path, spec: &SeatSpec) -> Result<Box<dyn RunningSeat>>;
}

/// A Seat a driver started.
#[async_trait]
pub trait RunningSeat: Send + Sync {
    /// Where the guest inside the Seat listens for the host.
    fn transport(&self) -> &GuestTransport;

    /// Hibernates the Seat into the `target` directory and frees its memory.
    async fn pause(&self, target: &Path) -> Result<()>;

    /// Stops the Seat and deletes its ephemeral disk.
    async fn destroy(self: Box<Self>) -> Result<()>;
}

/// Refuses `egress` a driver can't enforce.
///
/// # Errors
///
/// [`HostError::InvalidSpec`] for an allowlist on a driver without egress.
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
    /// virtio-vsock: Firecracker and libkrun.
    Vsock {
        /// The guest's context id.
        cid: u32,
        /// The guest's port.
        port: u32,
    },
    /// A Unix socket bind-mounted into the sandbox: gVisor.
    Unix(PathBuf),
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

/// Firecracker opens `/dev/kvm` for reading and writing.
fn kvm_available() -> bool {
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
