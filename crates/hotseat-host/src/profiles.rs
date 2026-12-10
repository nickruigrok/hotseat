//! Persistent `/home/seat` profiles, by name, kept on the host under
//! `<data_dir>/profiles/<name>/`, for a Seat whose spec names one.
//!
//! A profile is a directory: the sandbox's own form of the home inside it
//! (a `home/` directory gVisor bind-mounts, or a `home.ext4` disk
//! Firecracker or libkrun attaches, which holds the system directories'
//! writable layers, and so installed packages, too), and the `lock` file that keeps it to one Seat at
//! a time. The lock is an advisory `flock` on that file, held by the
//! [`ProfileLease`]: it holds across processes and is released when the
//! lease drops, or when the host dies, so a crash leaves no stale lock.

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use crate::{HostError, Result};

/// Where profiles live in the host's data directory.
pub const PROFILES_DIR: &str = "profiles";
/// The longest profile name.
pub const MAX_NAME_LEN: usize = 64;
/// The file in a profile whose lock says a Seat uses it.
const LOCK_NAME: &str = "lock";
/// The home a sandbox bind-mounts, in a profile.
const HOME_DIR: &str = "home";
/// The disk a microVM attaches for the home and the system directories'
/// writable layers, in a profile.
const HOME_DISK: &str = "home.ext4";
/// The `seat` user's id in every Seat image (`image/rootfs/build.sh`).
const SEAT_UID: u32 = 1000;

/// Checks a profile name: 1 to [`MAX_NAME_LEN`] ASCII letters, digits,
/// `.`, `_` or `-`, starting with a letter or digit, so it is one path
/// component and never `.`, `..` or hidden.
///
/// # Errors
///
/// [`HostError::InvalidSpec`] for any other name.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(HostError::InvalidSpec(format!(
            "the profile name {name:?} must be 1 to {MAX_NAME_LEN} letters, digits, '.', '_' or \
             '-', starting with a letter or digit"
        )))
    }
}

/// The profiles in one data directory.
#[derive(Debug, Clone)]
pub struct Profiles {
    root: PathBuf,
}

impl Profiles {
    /// The profiles under `<data_dir>/profiles`.
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join(PROFILES_DIR),
        }
    }

    /// Takes the profile `name` for one Seat, creating it the first time.
    ///
    /// # Errors
    ///
    /// [`HostError::InvalidSpec`] for an invalid name,
    /// [`HostError::ProfileInUse`] while another Seat, in this host or
    /// another, holds it, and [`HostError::Io`] when its directory or lock
    /// can't be made.
    pub fn acquire(&self, name: &str) -> Result<ProfileLease> {
        validate_name(name)?;
        let dir = self.root.join(name);
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_NAME))?;
        match lock.try_lock() {
            Ok(()) => Ok(ProfileLease {
                name: name.to_owned(),
                dir,
                lock,
            }),
            Err(TryLockError::WouldBlock) => Err(HostError::ProfileInUse(name.to_owned())),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

/// One Seat's hold on a profile. Dropping it releases the profile.
#[derive(Debug)]
pub struct ProfileLease {
    name: String,
    dir: PathBuf,
    /// Locked while the lease lives.
    lock: File,
}

impl Drop for ProfileLease {
    /// Unlocks explicitly rather than by closing: a child process forked
    /// meanwhile, and not yet replaced by its program, holds a copy of the
    /// lock that closing ours would leave in place.
    fn drop(&mut self) {
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(%error, profile = self.name, "releasing a profile failed");
        }
    }
}

impl ProfileLease {
    /// The profile's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The profile's directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The home directory a sandbox bind-mounts at `/home/seat`, created
    /// for the `seat` user the first time.
    ///
    /// # Errors
    ///
    /// When it can't be created, or something other than a directory, such
    /// as a link, is in its place.
    pub fn home_dir(&self) -> Result<PathBuf> {
        let home = self.dir.join(HOME_DIR);
        match DirBuilder::new().mode(0o700).create(&home) {
            Ok(()) => give_to_seat_user(&home),
            // Never followed: a link would mount wherever it points.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&home)?.is_dir() {
                    return Err(HostError::Driver(format!(
                        "{} is not a directory; the profile {:?} can't be mounted",
                        home.display(),
                        self.name
                    )));
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(home)
    }

    /// The disk image a microVM attaches for `/home/seat` and the system
    /// directories' writable layers.
    #[must_use]
    pub fn home_disk(&self) -> PathBuf {
        self.dir.join(HOME_DISK)
    }
}

/// Makes `path` the `seat` user's. Only root can; a host run as another
/// user leaves it its own, and the Seat's user then can't write to it.
fn give_to_seat_user(path: &Path) {
    if let Err(error) = std::os::unix::fs::chown(path, Some(SEAT_UID), Some(SEAT_UID)) {
        tracing::warn!(%error, path = %path.display(), "giving a profile to the seat user failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    struct DataDir(PathBuf);

    impl DataDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-profiles-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }

    impl Drop for DataDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn invalid_names_are_refused() {
        let data = DataDir::new();
        let profiles = Profiles::new(&data.0);
        let long = "a".repeat(MAX_NAME_LEN + 1);
        for name in [
            "", ".", "..", "/", "a/b", "../x", "a\\b", "a\0b", ".hidden", "-x", "_x", "a b", "é",
            &long,
        ] {
            assert!(
                matches!(profiles.acquire(name), Err(HostError::InvalidSpec(_))),
                "{name:?}"
            );
        }
        for name in [
            "work",
            "Work.2",
            "a",
            "finance-prod_1",
            &"a".repeat(MAX_NAME_LEN),
        ] {
            assert!(validate_name(name).is_ok(), "{name:?}");
        }
        // Nothing was created for a refused name.
        assert!(!data.0.join(PROFILES_DIR).join("..").join("x").exists());
    }

    #[test]
    fn a_profile_is_held_by_one_lease_at_a_time() {
        let data = DataDir::new();
        let profiles = Profiles::new(&data.0);
        let lease = profiles.acquire("work").expect("acquires");
        assert_eq!(lease.name(), "work");
        assert!(lease.dir().is_dir());
        assert!(matches!(
            profiles.acquire("work"),
            Err(HostError::ProfileInUse(name)) if name == "work"
        ));
        // Another host on the same data directory is refused too.
        assert!(matches!(
            Profiles::new(&data.0).acquire("work"),
            Err(HostError::ProfileInUse(_))
        ));
        let other = profiles.acquire("other").expect("another profile is free");

        drop(lease);
        let again = profiles.acquire("work").expect("released on drop");
        drop((again, other));
    }

    #[test]
    fn a_profile_keeps_its_home() {
        let data = DataDir::new();
        let profiles = Profiles::new(&data.0);
        let lease = profiles.acquire("work").expect("acquires");
        let home = lease.home_dir().expect("home");
        std::fs::write(home.join("note"), "kept").expect("writes");
        drop(lease);
        let lease = profiles.acquire("work").expect("acquires");
        assert_eq!(
            std::fs::read_to_string(lease.home_dir().expect("home").join("note")).expect("reads"),
            "kept"
        );
        assert_eq!(lease.home_disk(), lease.dir().join("home.ext4"));
    }

    #[test]
    fn a_home_that_is_no_directory_is_refused() {
        let data = DataDir::new();
        let profiles = Profiles::new(&data.0);
        let elsewhere = data.0.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("mkdir");
        let lease = profiles.acquire("linked").expect("acquires");
        std::os::unix::fs::symlink(&elsewhere, lease.dir().join("home")).expect("links");
        assert!(matches!(lease.home_dir(), Err(HostError::Driver(_))));
        let lease = profiles.acquire("file").expect("acquires");
        std::fs::write(lease.dir().join("home"), "not a home").expect("writes");
        assert!(matches!(lease.home_dir(), Err(HostError::Driver(_))));
    }
}
