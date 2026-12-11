//! Downloads the Seat images a driver boots from, the first time it needs
//! them: from this version's GitHub release into its own directory,
//! `releases/v<version>` in the data directory, each checked against the
//! release's `SHA256SUMS.txt` before it is unpacked or put in place. Once
//! a release's images are in, earlier releases' go.
//!
//! Nothing is downloaded for a path someone gave (`--rootfs`, `--kernel`)
//! or one that exists already, nor when the driver can't run here anyway,
//! so its own error comes first. `curl` fetches; this process hashes what
//! it hands over and writes it to a temporary file beside where it goes,
//! which goes again on any failure, as does a half-unpacked root file
//! system.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hotseat_host::driver::libkrun::{self, LibkrunStatus};
use hotseat_host::driver::{GUEST_PATH, kvm_available};
use hotseat_host::{DriverConfig, DriverKind};
use sha2::{Digest, Sha256};
use tar::EntryType;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::{CliError, SandboxArgs, find_program};

/// Overrides where releases are downloaded from: a mirror, or a test server.
pub(crate) const BASE_URL_ENV: &str = "HOTSEAT_RELEASE_BASE_URL";
/// Hotseat's releases on GitHub.
pub(crate) const RELEASES: &str = "https://github.com/nickruigrok/hotseat/releases";
/// The plain-HTTP origins a base URL may name: this machine only.
const LOOPBACK_ORIGINS: [&str; 3] = ["http://127.0.0.1", "http://localhost", "http://[::1]"];
/// The version a development build carries: it has no release of its own.
pub(crate) const DEV_VERSION: &str = "0.0.0";
/// Where, in the data directory, each release's images go.
const RELEASES_DIR: &str = "releases";
/// Suffix of the sibling lock file beside each versioned release directory.
const RELEASE_LOCK_SUFFIX: &str = ".lock";
/// How many times acquiring a release lease retries if a concurrent pruner
/// unlinks the lock file right before we lock it.
const MAX_LOCK_ATTEMPTS: usize = 16;
/// How long to wait before retrying a release lock held by a concurrent pruner.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// The file of SHA-256s a release publishes for its assets.
pub(crate) const CHECKSUMS: &str = "SHA256SUMS.txt";
/// The largest `SHA256SUMS.txt` read: 64 KiB.
pub(crate) const MAX_CHECKSUMS_LEN: u64 = 64 * 1024;
/// The most `curl --head` may print: 64 KiB.
pub(crate) const MAX_HEADERS_LEN: u64 = 64 * 1024;
/// The most `curl` may print on standard error that is kept for a message.
const MAX_CURL_ERROR_LEN: u64 = 4 * 1024;
/// The largest image downloaded: 4 GiB.
const MAX_IMAGE_LEN: u64 = 4 << 30;
/// The most a root file system archive may unpack to: 8 GiB.
const MAX_UNPACKED_LEN: u64 = 8 << 30;
/// The most entries a root file system archive may hold.
const MAX_ENTRIES: usize = 250_000;
/// How often a terminal's progress line is redrawn, at most.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// How wide the progress bar is, in characters.
const BAR_WIDTH: u64 = 24;
const MIB: u64 = 1024 * 1024;
/// How much of a download is read at a time.
const CHUNK_LEN: usize = 64 * 1024;

/// Shared stop signal for downloads and the blocking archive unpacker.
#[derive(Clone)]
pub(crate) struct Cancel {
    pub(crate) stop: Arc<AtomicBool>,
    rx: watch::Receiver<bool>,
}

impl Cancel {
    pub(crate) fn channel() -> (Self, CancelTrigger) {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = watch::channel(false);
        (
            Self {
                stop: Arc::clone(&stop),
                rx,
            },
            CancelTrigger { stop, tx },
        )
    }

    pub(crate) async fn wait(&self) {
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|&stopped| stopped).await;
    }
}

pub(crate) struct CancelTrigger {
    stop: Arc<AtomicBool>,
    tx: watch::Sender<bool>,
}

impl CancelTrigger {
    fn trigger(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(true);
    }
}

/// Aborts the background signal watcher if [`with_cancel`] is dropped early.
struct AbortOnDrop(tokio::task::JoinHandle<io::Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `future` unless `cancel` fires first, in which case `future` is
/// dropped (killing any in-flight `curl`) and [`CliError::Interrupted`] is
/// returned.
pub(crate) async fn or_cancel<T>(
    future: impl Future<Output = Result<T, CliError>>,
    cancel: &Cancel,
) -> Result<T, CliError> {
    tokio::select! {
        result = future => result,
        () = cancel.wait() => Err(CliError::Interrupted),
    }
}

/// A shared hold on one version's managed release directory, keeping
/// concurrent hosts of newer versions from pruning its images while this
/// process downloads into it or boots Seats from it.
///
/// The lock is an advisory `flock` on `<data_dir>/releases/v<version>.lock`,
/// held shared by every download and running host of that version and taken
/// exclusively by [`prune_releases`] before removing an older version's
/// directory. Releasing it on drop (or process exit) leaves no stale lock.
#[derive(Debug)]
pub(crate) struct ReleaseLease {
    lock: File,
}

impl Drop for ReleaseLease {
    /// Unlocks explicitly rather than relying solely on closing: a child
    /// process forked meanwhile, before `exec`, holds a copy of the lock.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

/// Whether `config` uses the managed `<data_dir>/releases/v<version>`
/// directory for at least one asset of `kind`.
fn uses_default_release(kind: DriverKind, sandbox: &SandboxArgs, version: &str) -> bool {
    if version == DEV_VERSION {
        return false;
    }
    match kind {
        DriverKind::Libkrun | DriverKind::Gvisor => sandbox.rootfs.is_none(),
        DriverKind::Firecracker => sandbox.rootfs.is_none() || sandbox.kernel.is_none(),
    }
}

/// Sibling lock file path for a release directory entry named `name` inside
/// `releases`.
fn release_lock_path(releases: &Path, name: &OsStr) -> PathBuf {
    let mut lock_name = OsString::from(name);
    lock_name.push(RELEASE_LOCK_SUFFIX);
    releases.join(lock_name)
}

/// Whether `file` still refers to the non-symlink path on disk at `path`.
fn same_file(file: &File, path: &Path) -> bool {
    let (Ok(open), Ok(on_disk)) = (file.metadata(), fs::symlink_metadata(path)) else {
        return false;
    };
    !on_disk.file_type().is_symlink() && open.dev() == on_disk.dev() && open.ino() == on_disk.ino()
}

/// Attempts once to take a shared [`ReleaseLease`] on `version`'s directory
/// under `<data_dir>/releases`. Returns `Ok(None)` while a concurrent pruner
/// holds the exclusive lock.
fn try_acquire_release_lease(data_dir: &Path, version: &str) -> io::Result<Option<ReleaseLease>> {
    let releases = data_dir.join(RELEASES_DIR);
    fs::create_dir_all(&releases)?;
    let name = format!("v{version}");
    let lock_path = release_lock_path(&releases, OsStr::new(&name));
    for _ in 0..MAX_LOCK_ATTEMPTS {
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symbolic link", lock_path.display()),
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match lock.try_lock_shared() {
            Ok(()) => {
                if same_file(&lock, &lock_path) {
                    return Ok(Some(ReleaseLease { lock }));
                }
                let _ = lock.unlock();
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "couldn't acquire release lock {}",
        lock_path.display()
    )))
}

/// Waits for a shared [`ReleaseLease`] on `version`'s directory, stopping
/// immediately if `cancel` fires while a concurrent pruner holds the lock.
async fn acquire_release_lease(
    data_dir: &Path,
    version: &str,
    cancel: &Cancel,
) -> Result<ReleaseLease, CliError> {
    loop {
        if cancel.stop.load(Ordering::Relaxed) {
            return Err(CliError::Interrupted);
        }
        if let Some(lease) = try_acquire_release_lease(data_dir, version)? {
            return Ok(lease);
        }
        or_cancel(
            async {
                tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
                Ok(())
            },
            cancel,
        )
        .await?;
    }
}

/// Downloads what the `kind` driver boots from and `config` doesn't have
/// yet, unless `sandbox` named it or the driver can't run here anyway.
/// Returns a [`ReleaseLease`] whenever `config` uses this version's managed
/// release directory; the caller keeps it alive until no Seat can boot from
/// those images anymore.
///
/// # Errors
///
/// [`CliError::Assets`] when a download fails or doesn't match its
/// SHA-256, or [`CliError::Interrupted`] on Ctrl+C / `SIGTERM`; nothing is
/// left behind either way.
pub(crate) async fn ensure_assets(
    kind: DriverKind,
    sandbox: &SandboxArgs,
    config: &DriverConfig,
) -> Result<Option<ReleaseLease>, CliError> {
    if !prerequisites_met(kind, config) && !missing(kind, sandbox, config).is_empty() {
        return Ok(None);
    }
    let version = env!("CARGO_PKG_VERSION");
    with_cancel(|cancel| async move {
        let lease = if uses_default_release(kind, sandbox, version) {
            Some(acquire_release_lease(&config.data_dir, version, &cancel).await?)
        } else {
            None
        };
        if missing(kind, sandbox, config).is_empty() {
            if lease.is_some() {
                prune_releases(&config.data_dir, version);
            }
            return Ok(lease);
        }
        if !prerequisites_met(kind, config) {
            return Ok(None);
        }
        let base = release_base_url(std::env::var_os(BASE_URL_ENV).as_deref())?;
        download_missing(
            &base,
            kind,
            sandbox,
            config,
            &mut Progress::stderr(),
            &cancel,
        )
        .await?;
        Ok(lease)
    })
    .await
}

/// Runs `work` with a [`Cancel`] that Ctrl+C or `SIGTERM` fires, and
/// returns [`CliError::Interrupted`] if either came while it ran, whatever
/// `work` returned.
pub(crate) async fn with_cancel<T, F>(work: impl FnOnce(Cancel) -> F) -> Result<T, CliError>
where
    F: Future<Output = Result<T, CliError>>,
{
    let (cancel, trigger) = Cancel::channel();
    let stop = Arc::clone(&cancel.stop);
    let mut watcher = AbortOnDrop(tokio::spawn(async move {
        let signal = crate::shutdown_signal().await;
        trigger.trigger();
        signal
    }));
    let result = work(cancel).await;
    if watcher.0.is_finished() {
        return match (&mut watcher.0).await {
            Ok(Ok(())) => Err(CliError::Interrupted),
            Ok(Err(error)) => Err(CliError::from(error)),
            Err(_) => result,
        };
    }
    if stop.load(Ordering::Relaxed) {
        return Err(CliError::Interrupted);
    }
    result
}

/// Whether `path`, the default for a setting not `given`, is to be
/// downloaded: nothing is there yet, not even a broken link.
pub(crate) fn will_download(given: Option<&Path>, path: &Path) -> bool {
    given.is_none()
        && fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether the `kind` driver's own programs are here, so that what it boots
/// from is worth downloading. When they aren't, opening the driver says so.
fn prerequisites_met(kind: DriverKind, config: &DriverConfig) -> bool {
    match kind {
        DriverKind::Libkrun => matches!(
            libkrun::probe_in(Some(&config.data_dir)),
            LibkrunStatus::Available(_)
        ),
        DriverKind::Firecracker => {
            find_program(&config.firecracker_bin).is_some() && kvm_available()
        }
        DriverKind::Gvisor => find_program(&config.runsc_bin).is_some(),
    }
}

/// What a release publishes for Seats to boot from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asset {
    /// The root file system as a tree, for gVisor, and libkrun on amd64.
    RootfsTree,
    /// The root file system as a squashfs image, for Firecracker, and
    /// libkrun on arm64.
    RootfsImage,
    /// The guest kernel, for Firecracker.
    Kernel,
}

/// The root file system tree's name in an images directory.
const ROOTFS_TREE: &str = "rootfs";
/// The root file system image's name in an images directory.
const ROOTFS_IMAGE: &str = "rootfs.squashfs";

/// The root file system the `kind` driver boots by default on a host of
/// `arch` (as `std::env::consts::ARCH` names it): the squashfs image for
/// Firecracker, and for libkrun where libkrunfw's kernel reads squashfs, as
/// its arm64 kernel does and its amd64 one doesn't; the tree otherwise.
fn rootfs_asset(kind: DriverKind, arch: &str) -> Asset {
    match kind {
        DriverKind::Firecracker => Asset::RootfsImage,
        DriverKind::Libkrun if arch == "aarch64" => Asset::RootfsImage,
        DriverKind::Libkrun | DriverKind::Gvisor => Asset::RootfsTree,
    }
}

/// The root file system the `kind` driver boots by default from `images`
/// ([`default_images_dir`]). Where that is the image, a tree that is there
/// when the image isn't, as `image/rootfs/build.sh --format=dir` leaves in a
/// development build's, boots instead.
pub(crate) fn default_rootfs(kind: DriverKind, images: &Path) -> PathBuf {
    let tree = images.join(ROOTFS_TREE);
    match rootfs_asset(kind, std::env::consts::ARCH) {
        Asset::RootfsImage => {
            let image = images.join(ROOTFS_IMAGE);
            if kind == DriverKind::Libkrun && will_download(None, &image) && tree.is_dir() {
                tree
            } else {
                image
            }
        }
        Asset::RootfsTree | Asset::Kernel => tree,
    }
}

impl Asset {
    /// Its file name in a release, for guests on `arch`.
    fn file_name(self, arch: &str) -> String {
        match self {
            Self::RootfsTree => format!("rootfs-{arch}.tar.zst"),
            Self::RootfsImage => format!("rootfs-{arch}.squashfs"),
            Self::Kernel => format!("vmlinux-{arch}"),
        }
    }

    /// The flag that gives one instead.
    const fn flag(self) -> &'static str {
        match self {
            Self::RootfsTree | Self::RootfsImage => "--rootfs",
            Self::Kernel => "--kernel",
        }
    }

    /// What else to do when it can't be downloaded.
    fn fallback(self) -> String {
        format!("pass {} with one you built", self.flag())
    }
}

/// What the `kind` driver boots from that is to be downloaded, and where
/// each goes.
fn missing<'a>(
    kind: DriverKind,
    sandbox: &SandboxArgs,
    config: &'a DriverConfig,
) -> Vec<(Asset, &'a Path)> {
    let rootfs = will_download(sandbox.rootfs.as_deref(), &config.rootfs);
    let mut wanted = vec![(
        rootfs,
        rootfs_asset(kind, std::env::consts::ARCH),
        config.rootfs.as_path(),
    )];
    if kind == DriverKind::Firecracker {
        let kernel = will_download(sandbox.kernel.as_deref(), &config.kernel);
        wanted.push((kernel, Asset::Kernel, config.kernel.as_path()));
    }
    wanted
        .into_iter()
        .filter(|(wanted, _, _)| *wanted)
        .map(|(_, asset, path)| (asset, path))
        .collect()
}

/// Where the images of `version` go in `data_dir` by default: a directory
/// of their own for a release, so an upgrade never boots an earlier
/// release's, or the data directory itself for a development build, where
/// `image/rootfs/build.sh` and `image/kernel/build.sh` output goes.
pub(crate) fn default_images_dir(data_dir: &Path, version: &str) -> PathBuf {
    if version == DEV_VERSION {
        data_dir.to_owned()
    } else {
        data_dir.join(RELEASES_DIR).join(format!("v{version}"))
    }
}

/// Downloads, from the release at `base`, what [`missing`] names, then
/// deletes unused directories that earlier releases downloaded.
async fn download_missing<W: Write>(
    base: &str,
    kind: DriverKind,
    sandbox: &SandboxArgs,
    config: &DriverConfig,
    progress: &mut Progress<W>,
    cancel: &Cancel,
) -> Result<(), CliError> {
    let wanted = missing(kind, sandbox, config);
    let Some(&(first, _)) = wanted.first() else {
        return Ok(());
    };
    let arch = guest_arch(std::env::consts::ARCH)?;
    let sums_url = format!("{base}/{CHECKSUMS}");
    let sums = or_cancel(
        fetch_small(&sums_url, &[], MAX_CHECKSUMS_LEN, &first.fallback()),
        cancel,
    )
    .await?;
    // Resolve every missing asset's checksum before downloading any of them,
    // so a missing second entry fails fast instead of wasting a download.
    let planned: Vec<(Asset, String, [u8; 32], &Path)> = wanted
        .into_iter()
        .map(|(asset, target)| {
            let name = asset.file_name(arch);
            let expected = lookup_checksum(&sums, &name).ok_or_else(|| {
                CliError::Assets(format!(
                    "{sums_url} has no single SHA-256 for {name}; pass {} with one you built",
                    asset.flag()
                ))
            })?;
            Ok((asset, name, expected, target))
        })
        .collect::<Result<_, CliError>>()?;
    for (asset, name, expected, target) in planned {
        install_asset(base, asset, &name, expected, target, progress, cancel).await?;
    }
    prune_releases(&config.data_dir, env!("CARGO_PKG_VERSION"));
    Ok(())
}

/// Deletes unused directories earlier releases' images went to, all in
/// `<data_dir>/releases` but `version`'s. A directory whose sibling `.lock`
/// is held by a running host or in-flight download is skipped, and removed on
/// a later run once unused. Profiles, snapshots and libkrun stay where they
/// are, in the data directory itself. Best effort: a directory this user
/// can't change fails nothing.
fn prune_releases(data_dir: &Path, version: &str) {
    if version == DEV_VERSION {
        return;
    }
    let keep = format!("v{version}");
    let keep_lock = format!("v{version}{RELEASE_LOCK_SUFFIX}");
    let releases = data_dir.join(RELEASES_DIR);
    let Ok(entries) = fs::read_dir(&releases) else {
        return;
    };
    let mut orphan_locks = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && name != keep.as_str() {
            prune_release_dir(&releases, &name, &entry.path());
        } else if kind.is_file()
            && name != keep_lock.as_str()
            && entry.path().extension() == Some(OsStr::new("lock"))
        {
            orphan_locks.push(entry.path());
        }
    }
    for lock_path in orphan_locks {
        let Some(stem) = lock_path.file_stem() else {
            continue;
        };
        let dir = releases.join(stem);
        if fs::symlink_metadata(&dir).is_ok() {
            continue;
        }
        let Ok(lock) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            if same_file(&lock, &lock_path) && fs::symlink_metadata(&dir).is_err() {
                let _ = fs::remove_file(&lock_path);
            }
            let _ = lock.unlock();
        }
    }
}

/// Removes one stale release directory `dir` if no host or download holds a
/// shared lease on its sibling lock file.
fn prune_release_dir(releases: &Path, name: &OsStr, dir: &Path) {
    let lock_path = release_lock_path(releases, name);
    if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return;
    }
    let Ok(lock) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    else {
        return;
    };
    if lock.try_lock().is_ok() {
        if same_file(&lock, &lock_path) && fs::remove_dir_all(dir).is_ok() {
            let _ = fs::remove_file(&lock_path);
        }
        let _ = lock.unlock();
    }
}

/// Downloads `asset`, the file `name` at `base`, checks it against the
/// SHA-256 `expected` and puts it at `target`, through a temporary file
/// beside it.
async fn install_asset<W: Write>(
    base: &str,
    asset: Asset,
    name: &str,
    expected: [u8; 32],
    target: &Path,
    progress: &mut Progress<W>,
    cancel: &Cancel,
) -> Result<(), CliError> {
    let url = format!("{base}/{name}");
    // Beside `target`, so moving or linking it into place stays on one
    // file system.
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let part = download_verified(
        &url,
        name,
        expected,
        dir,
        &asset.fallback(),
        progress,
        cancel,
    )
    .await?;
    if asset == Asset::RootfsTree {
        progress.stage("Extracting", name);
        let staging = Scratch::dir(dir, name)?;
        let into = target.to_owned();
        let stop = Arc::clone(&cancel.stop);
        let mut handle =
            tokio::task::spawn_blocking(move || install_tree(part, staging, &into, &stop));
        let result = tokio::select! {
            result = &mut handle => result,
            () = cancel.wait() => {
                cancel.stop.store(true, Ordering::Relaxed);
                // Wait for the blocking unpack to stop and drop its Scratch
                // guards so no `.part` or `.staging` files survive exit.
                let _ = handle.await;
                return Err(CliError::Interrupted);
            }
        };
        result
            .map_err(|error| CliError::Io(io::Error::other(error)))?
            .map_err(|error| {
                if is_stopped(&error) {
                    CliError::Interrupted
                } else {
                    CliError::Assets(format!("couldn't unpack {name}: {error}"))
                }
            })?;
    } else {
        install_file(&part, target)?;
    }
    progress.done("Installed", name, target);
    Ok(())
}

/// Downloads `url`, the file `name`, into a temporary file in `dir`,
/// showing `progress`, and checks it against the SHA-256 `expected`. An
/// error says to try again or `fallback`, and leaves nothing behind.
pub(crate) async fn download_verified<W: Write>(
    url: &str,
    name: &str,
    expected: [u8; 32],
    dir: &Path,
    fallback: &str,
    progress: &mut Progress<W>,
    cancel: &Cancel,
) -> Result<Scratch, CliError> {
    // A HEAD request only sizes the progress bar: without it, the download
    // shows how much has come so far.
    let total = match or_cancel(
        fetch_small(
            url,
            &["--head", "--max-time", "10"],
            MAX_HEADERS_LEN,
            fallback,
        ),
        cancel,
    )
    .await
    {
        Ok(headers) => content_length(&headers),
        Err(CliError::Interrupted) => return Err(CliError::Interrupted),
        Err(_) => None,
    };
    let (part, file) = Scratch::file(dir, name)?;
    progress.start(name, total);
    let actual = or_cancel(
        fetch_to_file(url, tokio::fs::File::from_std(file), fallback, progress),
        cancel,
    )
    .await?;
    progress.stage("Verifying", name);
    if actual != expected {
        return Err(CliError::Assets(format!(
            "{name} from {url} doesn't match the SHA-256 published with it; nothing was \
             installed. Try again, or {fallback}"
        )));
    }
    Ok(part)
}

/// Puts the downloaded file `part` at `target` without replacing anything
/// there: a link, so a `target` another `hotseat` put there first stays.
fn install_file(part: &Scratch, target: &Path) -> io::Result<()> {
    match fs::hard_link(&part.path, target) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Unpacks the root file system archive `part` into `staging` and moves it
/// to `target` whole. A `target` another `hotseat` unpacked first stays.
fn install_tree(
    part: Scratch,
    staging: Scratch,
    target: &Path,
    stop: &AtomicBool,
) -> io::Result<()> {
    extract_tar_zst_limited(&part.path, &staging.path, MAX_UNPACKED_LEN, stop)?;
    drop(part);
    if stop.load(Ordering::Relaxed) {
        return Err(io::Error::other(Stopped));
    }
    if !is_rootfs(&staging.path) {
        return Err(invalid(format!("it has no {GUEST_PATH}")));
    }
    match fs::rename(&staging.path, target) {
        Ok(()) => {
            staging.keep();
            Ok(())
        }
        Err(_) if is_rootfs(target) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether `dir` holds the guest a Seat starts.
fn is_rootfs(dir: &Path) -> bool {
    dir.join(GUEST_PATH.trim_start_matches('/')).is_file()
}

// ---- Where from -----------------------------------------------------------------

/// The release to download from: `var`, the value of
/// `HOTSEAT_RELEASE_BASE_URL`, when set, else this version's release, or
/// the latest for a build that has none.
fn release_base_url(var: Option<&OsStr>) -> Result<String, CliError> {
    Ok(url_from_env(BASE_URL_ENV, var)?
        .unwrap_or_else(|| default_base_url(env!("CARGO_PKG_VERSION"))))
}

/// The address `var`, the value of the environment variable `name`, gives,
/// when set: refused unless [`checked_base_url`] takes it.
pub(crate) fn url_from_env(name: &str, var: Option<&OsStr>) -> Result<Option<String>, CliError> {
    let Some(value) = var.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(checked_base_url)
        .map(Some)
        .ok_or_else(|| {
            CliError::Usage(format!(
                "{name} must be an https:// address, or http:// on 127.0.0.1, localhost or \
                 [::1], with no spaces, `?`, `#` or `@`"
            ))
        })
}

/// Where the release of `version` is: the latest for a development build.
fn default_base_url(version: &str) -> String {
    if version == DEV_VERSION {
        format!("{RELEASES}/latest/download")
    } else {
        format!("{RELEASES}/download/v{version}")
    }
}

/// `url` without trailing slashes, when it is a base `curl` may fetch from:
/// HTTPS, or plain HTTP to this machine alone. Nothing that could pass as
/// an option, a query, a fragment or credentials gets through, so no
/// address can hide another host behind a loopback name.
pub(crate) fn checked_base_url(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/');
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '\\'))
    {
        return None;
    }
    let https = url
        .strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['/', ':']));
    let loopback = LOOPBACK_ORIGINS.iter().any(|origin| {
        url.strip_prefix(origin)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
    });
    (https || loopback).then(|| url.to_owned())
}

/// The architecture of the guests a host on `arch` runs, as releases name
/// it.
fn guest_arch(arch: &str) -> Result<&'static str, CliError> {
    match arch {
        "aarch64" => Ok("arm64"),
        "x86_64" => Ok("amd64"),
        other => Err(CliError::Assets(format!(
            "Hotseat publishes Seat images for arm64 and amd64, not {other}; pass --rootfs \
             with one you built"
        ))),
    }
}

// ---- Downloading ----------------------------------------------------------------

/// `curl` set up to fetch `url` to its standard output, with `extra`
/// options: over HTTPS alone, or plain HTTP to this machine, never through
/// a proxy, and giving up on a stalled connection.
fn curl(url: &str, extra: &[&str]) -> Command {
    let mut command = Command::new("curl");
    command.args([
        "--fail",
        "--silent",
        "--show-error",
        "--globoff",
        "--connect-timeout",
        "15",
        "--speed-time",
        "30",
        "--speed-limit",
        "1",
    ]);
    if url.starts_with("https://") {
        command.args([
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
        ]);
    } else {
        command.args([
            "--max-redirs",
            "0",
            "--proto",
            "=http",
            "--noproxy",
            "127.0.0.1,localhost,::1",
        ]);
    }
    command
        .args(extra)
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Starts `command`, `curl` fetching `url`; an error says to install curl
/// or `fallback`.
fn spawn_curl(mut command: Command, url: &str, fallback: &str) -> Result<Child, CliError> {
    command.spawn().map_err(|error| {
        CliError::Assets(format!(
            "couldn't run curl to download {url} ({error}); install curl, or {fallback}"
        ))
    })
}

/// Waits for `curl`, fetching `url`, to finish, and fails as it did,
/// saying to check the connection or `fallback`.
async fn finish_curl(mut child: Child, url: &str, fallback: &str) -> Result<(), CliError> {
    let mut message = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        // Only for the message: a read that fails leaves it shorter.
        let _ = stderr
            .take(MAX_CURL_ERROR_LEN)
            .read_to_end(&mut message)
            .await;
    }
    let status = child.wait().await?;
    if status.success() {
        return Ok(());
    }
    Err(CliError::Assets(format!(
        "couldn't download {url}: {}; check the connection, or {fallback}",
        String::from_utf8_lossy(&message).trim()
    )))
}

/// The standard output of `curl` fetching `url` with `extra` options, at
/// most `limit` bytes of it. An error says what else to do: `fallback`.
pub(crate) async fn fetch_small(
    url: &str,
    extra: &[&str],
    limit: u64,
    fallback: &str,
) -> Result<Vec<u8>, CliError> {
    let mut child = spawn_curl(curl(url, extra), url, fallback)?;
    let mut body = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(limit + 1).read_to_end(&mut body).await?;
    }
    if body.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        child.kill().await?;
        return Err(CliError::Assets(format!(
            "{url} is larger than {limit} bytes"
        )));
    }
    finish_curl(child, url, fallback).await?;
    Ok(body)
}

/// Downloads `url` into `file`, showing `progress`, and returns its
/// SHA-256.
async fn fetch_to_file<W: Write>(
    url: &str,
    mut file: tokio::fs::File,
    fallback: &str,
    progress: &mut Progress<W>,
) -> Result<[u8; 32], CliError> {
    let mut child = spawn_curl(curl(url, &[]), url, fallback)?;
    let Some(mut stdout) = child.stdout.take() else {
        return Err(CliError::Io(io::Error::other(
            "curl's output is not a pipe",
        )));
    };
    let digest = copy_hashed(&mut stdout, &mut file, progress).await;
    if digest.is_err() {
        child.kill().await?;
    }
    let digest = digest?;
    finish_curl(child, url, fallback).await?;
    file.flush().await?;
    Ok(digest)
}

/// Copies `input` to `file`, at most [`MAX_IMAGE_LEN`] bytes of it, and
/// returns its SHA-256.
async fn copy_hashed<W: Write>(
    input: &mut (impl AsyncRead + Unpin),
    file: &mut tokio::fs::File,
    progress: &mut Progress<W>,
) -> Result<[u8; 32], CliError> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; CHUNK_LEN];
    let mut done: u64 = 0;
    loop {
        let read = input.read(&mut buffer).await?;
        let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
            break;
        };
        done += u64::try_from(read).unwrap_or(u64::MAX);
        if done > MAX_IMAGE_LEN {
            return Err(CliError::Assets(format!(
                "the download is larger than {} MiB",
                MAX_IMAGE_LEN / MIB
            )));
        }
        hasher.update(chunk);
        file.write_all(chunk).await?;
        progress.advance(done);
    }
    Ok(hasher.finalize().into())
}

/// The SHA-256 of `name` in `sums`, a `SHA256SUMS.txt` as `sha256sum`
/// writes it: one `<hex>  <file>` or `<hex> *<file>` per line, where only
/// the file's own name counts. `None` unless every line is one of those
/// and exactly one names `name`.
pub(crate) fn lookup_checksum(sums: &[u8], name: &str) -> Option<[u8; 32]> {
    let mut found = None;
    for line in std::str::from_utf8(sums).ok()?.lines() {
        let mut words = line.split_ascii_whitespace();
        let Some(hex) = words.next() else {
            continue;
        };
        let digest = decode_hex(hex)?;
        let file = words.next()?;
        if words.next().is_some() {
            return None;
        }
        let file = file.strip_prefix('*').unwrap_or(file);
        if file.rsplit('/').next() == Some(name) && found.replace(digest).is_some() {
            return None;
        }
    }
    found
}

/// The 32 bytes 64 hex digits spell.
fn decode_hex(hex: &str) -> Option<[u8; 32]> {
    let digits = hex.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let mut bytes = [0; 32];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

/// The `Content-Length` of the last response in `headers`, what
/// `curl --head --location` printed.
pub(crate) fn content_length(headers: &[u8]) -> Option<u64> {
    let mut length = None;
    for line in String::from_utf8_lossy(headers).lines() {
        if line.starts_with("HTTP/") {
            // A redirect's length is not the file's.
            length = None;
        } else if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok();
        }
    }
    length.filter(|&length| length > 0)
}

// ---- Unpacking ------------------------------------------------------------------

/// The error an archive that can't be unpacked safely gives.
pub(crate) fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Sentinel carried in `io::Error::other(Stopped)` when unpacking is
/// cancelled. Using `ErrorKind::Other` (never `Interrupted`) ensures
/// `std::io::copy` and `Read::read_to_end` unwind immediately instead of
/// retrying forever as `EINTR`.
#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped by a signal")
    }
}

impl std::error::Error for Stopped {}

/// Whether `error` is a cancellation raised by [`BoundedRead`] or the unpacker.
pub(crate) fn is_stopped(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Stopped>)
}

/// Caps the entire decompressed tar stream (headers, extended headers and
/// payloads alike) and stops promptly when `stop` is set.
pub(crate) struct BoundedRead<'a, R> {
    pub(crate) inner: R,
    pub(crate) remaining: u64,
    pub(crate) limit: u64,
    pub(crate) stop: &'a AtomicBool,
}

impl<R: Read> Read for BoundedRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let cap = usize::try_from(self.remaining.saturating_add(1))
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..cap])?;
        let read_u64 = u64::try_from(read).unwrap_or(u64::MAX);
        if read_u64 > self.remaining {
            return Err(invalid(format!(
                "it unpacks to more than {} bytes",
                self.limit
            )));
        }
        self.remaining -= read_u64;
        Ok(read)
    }
}

/// Unpacks the `.tar.zst` file `archive` into `dest`, an empty directory.
///
/// Nothing lands outside `dest`: every path is relative, without `..`, and
/// never through a link the archive made, so links stay as they are inside
/// it (Debian's `/sbin -> usr/sbin` included). Devices and other special
/// files are refused, and so is an archive whose decompressed stream
/// exceeds `limit` bytes or [`MAX_ENTRIES`] entries. The decoder keeps
/// zstd's default window limit, 128 MiB, whatever a frame asks for.
fn extract_tar_zst_limited(
    archive: &Path,
    dest: &Path,
    limit: u64,
    stop: &AtomicBool,
) -> io::Result<()> {
    let limited = BoundedRead {
        inner: zstd::stream::read::Decoder::new(File::open(archive)?)?,
        remaining: limit,
        limit,
        stop,
    };
    let mut archive = tar::Archive::new(limited);
    for (index, entry) in archive.entries()?.enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        if index >= MAX_ENTRIES {
            return Err(invalid(format!("it has more than {MAX_ENTRIES} entries")));
        }
        unpack_entry(&mut entry?, dest)?;
    }
    Ok(())
}

/// Unpacks one entry into `dest`.
fn unpack_entry<R: Read>(entry: &mut tar::Entry<'_, R>, dest: &Path) -> io::Result<()> {
    let kind = entry.header().entry_type();
    if kind.is_pax_global_extensions() {
        return Ok(());
    }
    let path = entry.path()?.into_owned();
    let relative = inside(dest, &path)?;
    let mode = entry.header().mode()? & 0o777;
    let target = dest.join(&relative);
    if relative.as_os_str().is_empty() {
        // The archive's own root, `./`: `dest` itself. Restore its mode so
        // guest apps can traverse `/` even under a restrictive host umask.
        return if kind.is_dir() {
            fs::set_permissions(dest, Permissions::from_mode(mode | 0o700))
        } else {
            Err(invalid(format!("{} is not a directory", path.display())))
        };
    }
    if let Some(parent) = target.parent() {
        // Every directory on the way is a real one: `inside` checked.
        fs::create_dir_all(parent)?;
    }
    let existing = fs::symlink_metadata(&target).ok();
    match kind {
        EntryType::Directory => {
            match existing {
                Some(metadata) if metadata.is_dir() => {}
                Some(_) => return Err(invalid(format!("{} is not a directory", path.display()))),
                None => fs::create_dir(&target)?,
            }
            fs::set_permissions(&target, Permissions::from_mode(mode | 0o700))
        }
        EntryType::Regular | EntryType::Continuous => {
            replace_file(existing.as_ref(), &target, &path)?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)?;
            io::copy(entry, &mut file)?;
            file.set_permissions(Permissions::from_mode(mode | 0o600))
        }
        EntryType::Symlink => {
            let link = entry
                .link_name()?
                .ok_or_else(|| invalid(format!("{} links to nothing", path.display())))?;
            match existing {
                Some(metadata) if metadata.file_type().is_symlink() => fs::remove_file(&target)?,
                Some(_) => return Err(invalid(format!("{} is there already", path.display()))),
                None => {}
            }
            std::os::unix::fs::symlink(link, &target)
        }
        EntryType::Link => {
            let link = entry
                .link_name()?
                .ok_or_else(|| invalid(format!("{} links to nothing", path.display())))?
                .into_owned();
            let source = dest.join(inside(dest, &link)?);
            let is_file = fs::symlink_metadata(&source).is_ok_and(|metadata| metadata.is_file());
            if !is_file {
                return Err(invalid(format!(
                    "{} links to {}, which is not a file in the archive",
                    path.display(),
                    link.display()
                )));
            }
            replace_file(existing.as_ref(), &target, &path)?;
            fs::hard_link(&source, &target)
        }
        other => Err(invalid(format!(
            "{} is a {other:?} entry, which a root file system has no use for",
            path.display()
        ))),
    }
}

/// Clears the way for a file at `target`, the entry `path`: a file an
/// earlier entry wrote goes; a link or directory there is refused.
fn replace_file(existing: Option<&fs::Metadata>, target: &Path, path: &Path) -> io::Result<()> {
    match existing {
        None => Ok(()),
        Some(metadata) if metadata.is_file() => fs::remove_file(target),
        Some(_) => Err(invalid(format!(
            "{} is a link or directory already",
            path.display()
        ))),
    }
}

/// `path`, an archive's, relative to `dest`: refused when it is absolute,
/// climbs out with `..`, or goes through a link already unpacked there.
fn inside(dest: &Path, path: &Path) -> io::Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let through = dest.join(&relative);
                let is_link = !relative.as_os_str().is_empty()
                    && fs::symlink_metadata(&through)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink());
                if is_link {
                    return Err(invalid(format!(
                        "{} goes through the symlink {}",
                        path.display(),
                        relative.display()
                    )));
                }
                relative.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(invalid(format!(
                    "{} points outside the archive",
                    path.display()
                )));
            }
        }
    }
    Ok(relative)
}

/// A temporary file or directory beside an image, deleted with all
/// it holds when dropped, unless kept.
#[derive(Debug)]
pub(crate) struct Scratch {
    pub(crate) path: PathBuf,
    keep: bool,
}

/// Tells this process's temporary names apart.
static SCRATCH_COUNT: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    /// A name in `dir` for a temporary copy of `name`, hidden and unique
    /// to this process.
    fn name(dir: &Path, name: &str, suffix: &str) -> PathBuf {
        let count = SCRATCH_COUNT.fetch_add(1, Ordering::Relaxed);
        dir.join(format!(".{name}.{}-{count}.{suffix}", std::process::id()))
    }

    /// A new, empty file in `dir`, for downloading `name` into.
    pub(crate) fn file(dir: &Path, name: &str) -> io::Result<(Self, File)> {
        let path = Self::name(dir, name, "part");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)?;
        Ok((Self { path, keep: false }, file))
    }

    /// A new, empty directory in `dir`, for unpacking `name` into.
    fn dir(dir: &Path, name: &str) -> io::Result<Self> {
        let path = Self::name(dir, name, "staging");
        fs::DirBuilder::new().mode(0o755).create(&path)?;
        // `DirBuilder::mode` is masked by the process umask; set `0755`
        // explicitly so guest users can traverse `/` even when the host runs
        // under `umask 077` and the archive omits a `./` entry.
        fs::set_permissions(&path, Permissions::from_mode(0o755))?;
        Ok(Self { path, keep: false })
    }

    /// A hard-linked backup of `source` in `dir`, removed on drop unless kept.
    pub(crate) fn hard_link(source: &Path, dir: &Path, name: &str) -> io::Result<Self> {
        let path = Self::name(dir, name, "bak");
        fs::hard_link(source, &path)?;
        Ok(Self { path, keep: false })
    }

    /// Leaves what is at the path there: it was moved into place.
    pub(crate) fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // Nothing to report it to: a leftover is all that a failure leaves.
        let _ = match fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&self.path),
            Ok(_) => fs::remove_file(&self.path),
            Err(_) => Ok(()),
        };
    }
}

// ---- Progress -------------------------------------------------------------------

/// What a download shows on standard error: a line redrawn in place on a
/// terminal, plain lines otherwise.
#[derive(Debug)]
pub(crate) struct Progress<W: Write> {
    out: W,
    tty: bool,
    name: String,
    total: Option<u64>,
    started: Instant,
    drawn: Option<Instant>,
    /// A terminal line still waits for its newline.
    open: bool,
}

impl Progress<io::Stderr> {
    pub(crate) fn stderr() -> Self {
        let out = io::stderr();
        let tty = out.is_terminal();
        Self::new(out, tty)
    }
}

impl<W: Write> Progress<W> {
    pub(crate) fn new(out: W, tty: bool) -> Self {
        Self {
            out,
            tty,
            name: String::new(),
            total: None,
            started: Instant::now(),
            drawn: None,
            open: false,
        }
    }

    /// A download of `name`, `total` bytes when known, begins.
    fn start(&mut self, name: &str, total: Option<u64>) {
        name.clone_into(&mut self.name);
        self.total = total;
        self.started = Instant::now();
        self.drawn = None;
        if self.tty {
            self.advance(0);
        } else {
            self.plain(&format!("downloading {name}..."));
        }
    }

    /// `done` bytes have come.
    fn advance(&mut self, done: u64) {
        if !self.tty {
            return;
        }
        let now = Instant::now();
        if self
            .drawn
            .is_some_and(|drawn| now.duration_since(drawn) < PROGRESS_INTERVAL)
        {
            return;
        }
        self.drawn = Some(now);
        let line = progress_line(&self.name, done, self.total, now - self.started);
        self.redraw(&line, false);
    }

    /// The download of `name` goes on to its next step, `verb`.
    pub(crate) fn stage(&mut self, verb: &str, name: &str) {
        if self.tty {
            self.redraw(&format!("{verb} {name}"), false);
        } else {
            self.plain(&format!("{} {name}...", verb.to_ascii_lowercase()));
        }
    }

    /// `name` is at `path`.
    fn done(&mut self, verb: &str, name: &str, path: &Path) {
        if self.tty {
            self.redraw(&format!("{verb} {name} at {}", path.display()), true);
        } else {
            self.plain(&format!(
                "{} {name} at {}",
                verb.to_ascii_lowercase(),
                path.display()
            ));
        }
    }

    fn redraw(&mut self, text: &str, end: bool) {
        let newline = if end { "\n" } else { "" };
        // Progress is a courtesy: a terminal that went away fails nothing.
        let _ = write!(self.out, "\r\x1b[2K{text}{newline}");
        let _ = self.out.flush();
        self.open = !end;
    }

    fn plain(&mut self, text: &str) {
        let _ = writeln!(self.out, "hotseat: {text}");
    }
}

/// A download cut short still ends its terminal line, so what comes next,
/// its error included, starts on a line of its own.
impl<W: Write> Drop for Progress<W> {
    fn drop(&mut self) {
        if self.open {
            let _ = writeln!(self.out);
            let _ = self.out.flush();
        }
    }
}

/// The terminal's line for `done` bytes of `name` in `elapsed`, of `total`
/// when known.
fn progress_line(name: &str, done: u64, total: Option<u64>, elapsed: Duration) -> String {
    let rate = per_second(done, elapsed);
    match total.filter(|&total| total > 0) {
        Some(total) => {
            let done = done.min(total);
            let filled = done * BAR_WIDTH / total;
            let bar = if filled == BAR_WIDTH {
                "=".repeat(width(BAR_WIDTH))
            } else {
                format!(
                    "{}>{}",
                    "=".repeat(width(filled)),
                    " ".repeat(width(BAR_WIDTH - filled - 1))
                )
            };
            format!(
                "Downloading {name}  [{bar}]  {}%  {} / {} MiB  {} MiB/s",
                done * 100 / total,
                mib(done),
                mib(total),
                mib(rate)
            )
        }
        None => format!("Downloading {name}  {} MiB  {} MiB/s", mib(done), mib(rate)),
    }
}

/// `count` as a repeat count.
fn width(count: u64) -> usize {
    usize::try_from(count).unwrap_or(0)
}

/// `bytes` in MiB, to one decimal.
fn mib(bytes: u64) -> String {
    let tenths = u128::from(bytes) * 10 / u128::from(MIB);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// `bytes` in `elapsed`, per second.
fn per_second(bytes: u64, elapsed: Duration) -> u64 {
    let millis = elapsed.as_millis();
    if millis == 0 {
        return 0;
    }
    u64::try_from(u128::from(bytes) * 1000 / millis).unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use axum::Router;
    use axum::http::{StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use tar::Header;

    use super::*;

    /// A directory under the system's temporary directory, deleted when
    /// dropped.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static COUNT: AtomicU64 = AtomicU64::new(0);
            let count = COUNT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("hotseat-assets-{}-{count}", std::process::id()));
            fs::create_dir_all(&path).expect("mkdir");
            Self(path.canonicalize().expect("canonical"))
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A release server on 127.0.0.1 serving `files` by name, counting the
    /// requests it gets.
    struct Release {
        base: String,
        hits: Arc<AtomicUsize>,
    }

    async fn release(files: Vec<(String, Vec<u8>)>) -> Release {
        let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(files.into_iter().collect());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let app = Router::new().fallback(move |uri: Uri| {
            let files = Arc::clone(&files);
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let response: Response = match files.get(uri.path().trim_start_matches('/')) {
                    Some(body) => (StatusCode::OK, body.clone()).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                };
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Release {
            base: format!("http://{addr}"),
            hits,
        }
    }

    pub(crate) fn sha256_hex(data: &[u8]) -> String {
        Sha256::digest(data)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    /// `name`, and the release's `SHA256SUMS.txt` as `sha256sum` writes it,
    /// listing another asset too.
    fn published(name: &str, data: Vec<u8>) -> Vec<(String, Vec<u8>)> {
        let sums = format!(
            "{}  vmlinux-riscv64\n{}  {name}\n",
            sha256_hex(b"another"),
            sha256_hex(&data)
        );
        vec![
            (name.to_owned(), data),
            (CHECKSUMS.to_owned(), sums.into_bytes()),
        ]
    }

    /// `files` with `sums` as their `SHA256SUMS.txt` instead.
    fn with_sums(mut files: Vec<(String, Vec<u8>)>, sums: &str) -> Vec<(String, Vec<u8>)> {
        files.retain(|(name, _)| name != CHECKSUMS);
        files.push((CHECKSUMS.to_owned(), sums.as_bytes().to_vec()));
        files
    }

    /// Where this version's images go in `data_dir`.
    fn images(data_dir: &Path) -> PathBuf {
        default_images_dir(data_dir, env!("CARGO_PKG_VERSION"))
    }

    fn arch() -> &'static str {
        guest_arch(std::env::consts::ARCH).expect("a released architecture")
    }

    fn sandbox(data_dir: &Path) -> SandboxArgs {
        SandboxArgs {
            rootfs: None,
            kernel: None,
            data_dir: Some(data_dir.to_owned()),
            firecracker_bin: PathBuf::from("firecracker"),
            runsc_bin: PathBuf::from("runsc"),
        }
    }

    pub(crate) fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("lists")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    async fn fetch(base: &str, kind: DriverKind, sandbox: &SandboxArgs) -> Result<(), CliError> {
        let mut progress = Progress::new(Vec::new(), false);
        let (cancel, _trigger) = Cancel::channel();
        download_missing(
            base,
            kind,
            sandbox,
            &sandbox.config(kind),
            &mut progress,
            &cancel,
        )
        .await
    }

    /// A header for `path` and `link`, written as given, unchecked: with a
    /// GNU long name or link before it when one doesn't fit.
    pub(crate) fn append(
        builder: &mut tar::Builder<Vec<u8>>,
        kind: EntryType,
        path: &[u8],
        link: &[u8],
        mode: u32,
        data: &[u8],
    ) {
        for (long, value) in [
            (EntryType::GNULongName, path),
            (EntryType::GNULongLink, link),
        ] {
            if value.len() >= 100 {
                let mut header = Header::new_gnu();
                header.as_old_mut().name[..13].copy_from_slice(b"././@LongLink");
                header.set_entry_type(long);
                header.set_mode(0o644);
                header.set_size(u64::try_from(value.len() + 1).expect("fits"));
                header.set_cksum();
                let mut name = value.to_vec();
                name.push(0);
                builder.append(&header, name.as_slice()).expect("appends");
            }
        }
        let mut header = Header::new_gnu();
        let name = &path[..path.len().min(99)];
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        let target = &link[..link.len().min(99)];
        header.as_old_mut().linkname[..target.len()].copy_from_slice(target);
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(u64::try_from(data.len()).expect("fits"));
        header.set_cksum();
        builder.append(&header, data).expect("appends");
    }

    pub(crate) fn tar(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        build(&mut builder);
        builder.into_inner().expect("finishes")
    }

    /// A Seat root file system archive, as a release publishes it.
    fn tar_zst(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        zstd::encode_all(tar(build).as_slice(), 1).expect("compresses")
    }

    /// A CLI archive, as a release publishes it.
    pub(crate) fn tar_gz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar(build)).expect("compresses");
        gz.finish().expect("finishes")
    }

    /// A root file system laid out as Debian 13's: `/sbin` links into
    /// `/usr`, where the guest is.
    fn merged_usr(builder: &mut tar::Builder<Vec<u8>>) {
        append(builder, EntryType::Directory, b"./", b"", 0o755, b"");
        append(builder, EntryType::Directory, b"./etc/", b"", 0o755, b"");
        append(
            builder,
            EntryType::Regular,
            b"./etc/hostname",
            b"",
            0o644,
            b"seat\n",
        );
        append(
            builder,
            EntryType::Symlink,
            b"./sbin",
            b"usr/sbin",
            0o777,
            b"",
        );
        append(builder, EntryType::Directory, b"./usr/", b"", 0o755, b"");
        append(
            builder,
            EntryType::Directory,
            b"./usr/sbin/",
            b"",
            0o755,
            b"",
        );
        append(
            builder,
            EntryType::Regular,
            b"./usr/sbin/hotseat-guest",
            b"",
            0o755,
            b"guest",
        );
        append(
            builder,
            EntryType::Directory,
            b"./usr/bin/",
            b"",
            0o755,
            b"",
        );
        append(
            builder,
            EntryType::Link,
            b"./usr/bin/guest",
            b"./usr/sbin/hotseat-guest",
            0o755,
            b"",
        );
    }

    #[tokio::test]
    async fn a_root_file_system_tree_is_downloaded_checked_and_unpacked() {
        let data = TempDir::new();
        let name = format!("rootfs-{}.tar.zst", arch());
        let server = release(published(&name, tar_zst(merged_usr))).await;
        // libkrun boots the tree only where its kernel reads no squashfs.
        let trees = [DriverKind::Libkrun, DriverKind::Gvisor]
            .into_iter()
            .filter(|&kind| rootfs_asset(kind, std::env::consts::ARCH) == Asset::RootfsTree);
        for kind in trees {
            let sandbox = sandbox(&data.path().join(kind.name()));
            fetch(&server.base, kind, &sandbox).await.expect("installs");
            let rootfs = sandbox.config(kind).rootfs;
            assert_eq!(
                fs::metadata(&rootfs).expect("root dir").mode() & 0o777,
                0o755
            );
            assert!(
                fs::symlink_metadata(rootfs.join("sbin"))
                    .expect("sbin")
                    .is_symlink()
            );
            let guest = fs::metadata(rootfs.join("sbin/hotseat-guest")).expect("guest");
            assert_eq!(guest.mode() & 0o777, 0o755);
            assert_eq!(
                fs::read(rootfs.join("sbin/hotseat-guest")).expect("reads"),
                b"guest"
            );
            let link = fs::metadata(rootfs.join("usr/bin/guest")).expect("link");
            assert_eq!(link.ino(), guest.ino());
            assert_eq!(
                fs::read_to_string(rootfs.join("etc/hostname")).expect("reads"),
                "seat\n"
            );
            // Nothing temporary is left.
            assert_eq!(names(&images(&sandbox.config(kind).data_dir)), ["rootfs"]);
        }

        // Even if the destination starts as 0700 (as under `umask 077`),
        // unpacking restores a traversable root mode from `./`.
        let restricted = TempDir::new();
        let archive = restricted.path().join("rootfs.tar.zst");
        fs::write(&archive, tar_zst(merged_usr)).expect("writes");
        let dest = restricted.path().join("dest");
        fs::create_dir(&dest).expect("mkdir");
        fs::set_permissions(&dest, Permissions::from_mode(0o700)).expect("chmod 0700");
        extract_tar_zst_limited(&archive, &dest, MAX_UNPACKED_LEN, &AtomicBool::new(false))
            .expect("unpacks");
        assert_eq!(fs::metadata(&dest).expect("dest").mode() & 0o777, 0o755);
    }

    #[tokio::test]
    async fn libkrun_downloads_the_squashfs_image_without_a_kernel_on_arm64() {
        if rootfs_asset(DriverKind::Libkrun, std::env::consts::ARCH) != Asset::RootfsImage {
            return;
        }
        let data = TempDir::new();
        let name = format!("rootfs-{}.squashfs", arch());
        let server = release(published(&name, b"hsqs-image".to_vec())).await;
        let sandbox = sandbox(data.path());
        fetch(&server.base, DriverKind::Libkrun, &sandbox)
            .await
            .expect("installs squashfs");
        let rootfs = sandbox.config(DriverKind::Libkrun).rootfs;
        assert_eq!(fs::read(&rootfs).expect("reads"), b"hsqs-image");
        assert_eq!(
            names(&images(&sandbox.config(DriverKind::Libkrun).data_dir)),
            ["rootfs.squashfs"]
        );
    }

    #[test]
    fn libkrun_boots_the_image_where_its_kernel_reads_squashfs() {
        assert_eq!(
            rootfs_asset(DriverKind::Libkrun, "aarch64"),
            Asset::RootfsImage
        );
        assert_eq!(
            rootfs_asset(DriverKind::Libkrun, "x86_64"),
            Asset::RootfsTree
        );
        for arch in ["aarch64", "x86_64"] {
            assert_eq!(
                rootfs_asset(DriverKind::Firecracker, arch),
                Asset::RootfsImage
            );
            assert_eq!(rootfs_asset(DriverKind::Gvisor, arch), Asset::RootfsTree);
        }

        let data = TempDir::new();
        let image = data.path().join("rootfs.squashfs");
        let tree = data.path().join("rootfs");
        assert_eq!(default_rootfs(DriverKind::Gvisor, data.path()), tree);
        assert_eq!(default_rootfs(DriverKind::Firecracker, data.path()), image);
        if rootfs_asset(DriverKind::Libkrun, std::env::consts::ARCH) == Asset::RootfsTree {
            assert_eq!(default_rootfs(DriverKind::Libkrun, data.path()), tree);
            return;
        }
        assert_eq!(default_rootfs(DriverKind::Libkrun, data.path()), image);
        // A tree there boots when the image isn't, for libkrun alone.
        fs::create_dir(&tree).expect("mkdir");
        assert_eq!(default_rootfs(DriverKind::Libkrun, data.path()), tree);
        assert_eq!(default_rootfs(DriverKind::Firecracker, data.path()), image);
        fs::write(&image, b"squashfs").expect("writes");
        assert_eq!(default_rootfs(DriverKind::Libkrun, data.path()), image);
    }

    #[tokio::test]
    async fn firecracker_gets_its_image_and_kernel() {
        let data = TempDir::new();
        let image = format!("rootfs-{}.squashfs", arch());
        let kernel = format!("vmlinux-{}", arch());
        // Plain, in `sha256sum --binary`'s form with a directory, and in
        // capitals, beside the rest of the release.
        let sums = format!(
            "{}  {image}\r\n\n{} *dist/{kernel}\n{}  rootfs-{}.tar.zst\n",
            sha256_hex(b"squashfs"),
            sha256_hex(b"kernel").to_uppercase(),
            sha256_hex(b"tree"),
            arch()
        );
        let server = release(vec![
            (image.clone(), b"squashfs".to_vec()),
            (kernel.clone(), b"kernel".to_vec()),
            (CHECKSUMS.to_owned(), sums.into_bytes()),
        ])
        .await;
        let sandbox = sandbox(data.path());
        fetch(&server.base, DriverKind::Firecracker, &sandbox)
            .await
            .expect("installs");
        let config = sandbox.config(DriverKind::Firecracker);
        assert_eq!(fs::read(&config.rootfs).expect("rootfs"), b"squashfs");
        assert_eq!(fs::read(&config.kernel).expect("kernel"), b"kernel");
        assert_eq!(names(&images(data.path())), ["rootfs.squashfs", "vmlinux"]);
        // One SHA256SUMS.txt for both, then each file.
        assert_eq!(server.hits.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_release_downloads_into_its_own_directory_and_drops_earlier_ones() {
        let data = TempDir::new();
        let version = env!("CARGO_PKG_VERSION");
        let older = data.path().join("releases/v0.0.1");
        fs::create_dir_all(older.join("rootfs/sbin")).expect("mkdir");
        fs::write(older.join("rootfs/sbin/hotseat-guest"), "old").expect("writes");
        fs::write(older.join("vmlinux"), "old").expect("writes");
        // A symlink pointing outside releases/ and a stray file stay untouched.
        let outside = TempDir::new();
        fs::write(outside.path().join("keep"), "outside").expect("writes");
        std::os::unix::fs::symlink(outside.path(), data.path().join("releases/link"))
            .expect("symlink");
        fs::write(data.path().join("releases/note"), "keep").expect("writes");
        for kept in ["profiles/work/home", "snapshots/base", "lib"] {
            fs::create_dir_all(data.path().join(kept)).expect("mkdir");
        }
        fs::write(data.path().join("profiles/work/home/notes"), "mine").expect("writes");
        fs::write(data.path().join("lib/libkrun.dylib"), "krun").expect("writes");

        // Development builds (`0.0.0`) never prune earlier release directories.
        prune_releases(data.path(), DEV_VERSION);
        assert!(older.is_dir());

        let name = format!("rootfs-{}.tar.zst", arch());
        let server = release(published(&name, tar_zst(merged_usr))).await;
        let sandbox = sandbox(data.path());
        fetch(&server.base, DriverKind::Gvisor, &sandbox)
            .await
            .expect("installs");

        let config = sandbox.config(DriverKind::Gvisor);
        let ours = data.path().join(format!("releases/v{version}"));
        assert_eq!(config.rootfs, ours.join("rootfs"));
        assert_eq!(config.data_dir, data.path());
        assert!(is_rootfs(&config.rootfs));
        assert_eq!(
            names(&data.path().join("releases")),
            ["link", "note", &format!("v{version}")]
        );
        assert_eq!(
            fs::read(outside.path().join("keep")).expect("outside untouched"),
            b"outside"
        );
        assert_eq!(
            names(data.path()),
            ["lib", "profiles", "releases", "snapshots"]
        );
        assert_eq!(
            fs::read(data.path().join("profiles/work/home/notes")).expect("reads"),
            b"mine"
        );
        assert_eq!(
            fs::read(data.path().join("lib/libkrun.dylib")).expect("reads"),
            b"krun"
        );
        assert_eq!(names(&data.path().join("snapshots")), ["base"]);
    }

    #[tokio::test]
    async fn pruning_keeps_releases_held_by_a_running_host_until_released() {
        let data = TempDir::new();
        let older = data.path().join("releases/v0.0.1");
        fs::create_dir_all(older.join("rootfs/sbin")).expect("mkdir");
        fs::write(older.join("rootfs/sbin/hotseat-guest"), "old").expect("writes");
        let newer = data.path().join("releases/v0.1.0");
        fs::create_dir_all(&newer).expect("mkdir");
        let (cancel, _trigger) = Cancel::channel();

        // Two concurrent hosts of the same version both acquire shared leases.
        let lease_a = acquire_release_lease(data.path(), "0.0.1", &cancel)
            .await
            .expect("first lease");
        let lease_b = acquire_release_lease(data.path(), "0.0.1", &cancel)
            .await
            .expect("second lease");

        // Pruning for a newer version skips the in-use directory and its lock.
        prune_releases(data.path(), "0.1.0");
        assert_eq!(
            fs::read(older.join("rootfs/sbin/hotseat-guest")).expect("still present"),
            b"old"
        );

        // Dropping only one of two hosts still keeps the directory protected.
        drop(lease_a);
        prune_releases(data.path(), "0.1.0");
        assert!(older.is_dir());

        // Once every host of v0.0.1 exits, pruning removes both the directory
        // and its lock file, while keeping v0.1.0 intact.
        drop(lease_b);
        prune_releases(data.path(), "0.1.0");
        assert!(!older.exists());
        assert!(!data.path().join("releases/v0.0.1.lock").exists());
        assert!(newer.is_dir());

        // An orphan lock file with no directory is removed only when unlocked.
        let orphan_lease = acquire_release_lease(data.path(), "0.0.2", &cancel)
            .await
            .expect("orphan lease");
        prune_releases(data.path(), "0.1.0");
        assert!(data.path().join("releases/v0.0.2.lock").is_file());
        drop(orphan_lease);
        prune_releases(data.path(), "0.1.0");
        assert!(!data.path().join("releases/v0.0.2.lock").exists());

        // A symlink in place of a lock file is refused and left untouched.
        let target = data.path().join("outside");
        fs::write(&target, "keep").expect("writes");
        let bad_dir = data.path().join("releases/v0.0.3");
        fs::create_dir_all(&bad_dir).expect("mkdir");
        let bad_lock = data.path().join("releases/v0.0.3.lock");
        std::os::unix::fs::symlink(&target, &bad_lock).expect("symlink");
        assert!(
            acquire_release_lease(data.path(), "0.0.3", &cancel)
                .await
                .is_err()
        );
        prune_releases(data.path(), "0.1.0");
        assert!(bad_dir.is_dir());
        assert_eq!(fs::read(&target).expect("outside untouched"), b"keep");

        // Cancelling while a pruner holds the exclusive lock stops immediately.
        let raced_lock = data.path().join("releases/v0.0.4.lock");
        let pruner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&raced_lock)
            .expect("opens lock");
        pruner.lock().expect("exclusive lock");
        let (stop_cancel, stop_trigger) = Cancel::channel();
        let data_dir = data.path().to_path_buf();
        let cancelled =
            tokio::spawn(
                async move { acquire_release_lease(&data_dir, "0.0.4", &stop_cancel).await },
            );
        tokio::time::sleep(Duration::from_millis(10)).await;
        stop_trigger.trigger();
        let err = cancelled.await.expect("joins").expect_err("interrupted");
        assert!(matches!(err, CliError::Interrupted), "{err}");

        // A waiter waiting on a lock that a pruner unlinks before releasing
        // retries cleanly onto a fresh lock file.
        let data_dir = data.path().to_path_buf();
        let retry_cancel = cancel.clone();
        let waiter =
            tokio::spawn(
                async move { acquire_release_lease(&data_dir, "0.0.4", &retry_cancel).await },
            );
        tokio::time::sleep(Duration::from_millis(10)).await;
        fs::remove_file(&raced_lock).expect("unlinks while locked");
        pruner.unlock().expect("unlocks");
        let lease = waiter.await.expect("joins").expect("retried lease");
        assert!(same_file(&lease.lock, &raced_lock));
    }

    #[tokio::test]
    async fn a_download_that_doesnt_match_its_sha256_leaves_nothing() {
        let data = TempDir::new();
        let name = format!("rootfs-{}.tar.zst", arch());
        let archive = tar_zst(merged_usr);
        let sum = sha256_hex(&archive);
        let files = with_sums(
            published(&name, archive.clone()),
            &format!("{}  {name}\n", sha256_hex(b"something else")),
        );
        let server = release(files).await;
        let error = fetch(&server.base, DriverKind::Gvisor, &sandbox(data.path()))
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("SHA-256"), "{error}");
        assert_eq!(names(&images(data.path())), Vec::<String>::new());
        fs::remove_dir_all(data.path().join("releases")).expect("cleans up");

        // Nor does a SHA256SUMS.txt without the file, with it twice, with a
        // line that is no checksum, or none at all.
        for sums in [
            format!("{sum}  other.tar.zst\n"),
            format!("{sum}  {name}\n{sum}  dist/{name}\n"),
            format!("{sum}  {name}\nnot-a-sha256  other.tar.zst\n"),
            format!("{sum}  {name}\n{sum}  other.tar.zst trailing\n"),
            format!("{sum}\n"),
        ] {
            let server = release(with_sums(published(&name, archive.clone()), &sums)).await;
            let error = fetch(&server.base, DriverKind::Gvisor, &sandbox(data.path()))
                .await
                .expect_err("refused");
            assert!(
                error.to_string().contains("no single SHA-256"),
                "{sums}: {error}"
            );
            assert_eq!(names(data.path()), Vec::<String>::new(), "{sums}");
        }
        let server = release(Vec::new()).await;
        let error = fetch(&server.base, DriverKind::Gvisor, &sandbox(data.path()))
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("couldn't download"), "{error}");
        assert_eq!(names(data.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_archive_never_writes_outside_its_root() {
        let outside = TempDir::new();
        fs::write(outside.path().join("secret"), "keep").expect("writes");
        let out = outside.path().as_os_str().as_encoded_bytes().to_vec();
        let absolute = [out.as_slice(), b"/escape"].concat();
        let through = [out.as_slice(), b"/secret"].concat();
        let guest = |builder: &mut tar::Builder<Vec<u8>>| {
            append(builder, EntryType::Directory, b"sbin/", b"", 0o755, b"");
            append(
                builder,
                EntryType::Regular,
                b"sbin/hotseat-guest",
                b"",
                0o755,
                b"g",
            );
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "points outside",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Regular, b"../escape", b"", 0o644, b"x");
                }),
            ),
            (
                "points outside",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Regular, &absolute, b"", 0o644, b"x");
                }),
            ),
            (
                "goes through the symlink",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Symlink, b"evil", &out, 0o777, b"");
                    append(b, EntryType::Regular, b"evil/pwn", b"", 0o644, b"x");
                }),
            ),
            (
                "points outside",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Link, b"pwn", b"../../secret", 0o644, b"");
                }),
            ),
            (
                "points outside",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Link, b"pwn", &through, 0o644, b"");
                }),
            ),
            (
                "goes through the symlink",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Symlink, b"evil", &out, 0o777, b"");
                    append(b, EntryType::Link, b"pwn", b"evil/secret", 0o644, b"");
                }),
            ),
            (
                "Fifo entry",
                tar_zst(|b| {
                    guest(b);
                    append(b, EntryType::Fifo, b"fifo", b"", 0o644, b"");
                }),
            ),
        ];
        let name = format!("rootfs-{}.tar.zst", arch());
        for (why, archive) in cases {
            let data = TempDir::new();
            let server = release(published(&name, archive)).await;
            let error = fetch(&server.base, DriverKind::Gvisor, &sandbox(data.path()))
                .await
                .expect_err("refused");
            assert!(error.to_string().contains(why), "{why}: {error}");
            let images = images(data.path());
            assert!(names(&images).is_empty(), "{why}: {:?}", names(&images));
            assert_eq!(names(outside.path()), ["secret"], "{why}");
            assert_eq!(
                fs::metadata(outside.path().join("secret"))
                    .expect("secret")
                    .nlink(),
                1
            );
        }
    }

    #[tokio::test]
    async fn what_was_given_or_is_there_is_never_downloaded() {
        let data = TempDir::new();
        let server = release(Vec::new()).await;
        // Given, even where nothing is.
        let mut given = sandbox(data.path());
        given.rootfs = Some(data.path().join("mine"));
        given.kernel = Some(data.path().join("my-kernel"));
        for kind in DriverKind::ALL {
            fetch(&server.base, kind, &given)
                .await
                .expect("nothing to do");
        }
        // There already, even when it is no root file system.
        let default = sandbox(data.path());
        let images = images(data.path());
        fs::create_dir_all(images.join("rootfs")).expect("mkdir");
        fs::write(images.join("rootfs.squashfs"), "mine").expect("writes");
        fs::write(images.join("vmlinux"), "my kernel").expect("writes");
        for kind in DriverKind::ALL {
            fetch(&server.base, kind, &default)
                .await
                .expect("nothing to do");
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
        assert_eq!(names(&images), ["rootfs", "rootfs.squashfs", "vmlinux"]);
        assert_eq!(
            fs::read(images.join("rootfs.squashfs")).expect("reads"),
            b"mine"
        );
        assert_eq!(names(&images.join("rootfs")), Vec::<String>::new());
    }

    #[test]
    fn release_addresses_are_https_or_this_machine() {
        let ok = |url: &str| release_base_url(Some(OsStr::new(url))).ok();
        assert_eq!(
            ok("https://mirror.example/hotseat/").as_deref(),
            Some("https://mirror.example/hotseat")
        );
        for loopback in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://localhost/releases",
            "http://[::1]:9/x",
        ] {
            assert_eq!(ok(loopback).as_deref(), Some(loopback));
        }
        for refused in [
            "http://example.com",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com/",
            "http://localhost:80@example.com",
            "file:///etc/passwd",
            "https://",
            "https:///foo",
            "https://:443",
            "https://example.com/a b",
            "https://example.com/?a",
            "https://example.com/#a",
            "https://example.com/\n",
            "-https://example.com",
            "--output=/tmp/x",
        ] {
            assert!(ok(refused).is_none(), "{refused}");
        }
        // Unset or empty: this version's release, or the latest for a
        // development build.
        assert_eq!(
            release_base_url(None).ok(),
            Some(default_base_url(env!("CARGO_PKG_VERSION")))
        );
        assert!(ok("").is_some());
        assert_eq!(
            default_base_url("0.0.0"),
            "https://github.com/nickruigrok/hotseat/releases/latest/download"
        );
        assert_eq!(
            default_base_url("1.2.3"),
            "https://github.com/nickruigrok/hotseat/releases/download/v1.2.3"
        );
    }

    #[test]
    fn guests_are_arm64_or_amd64() {
        assert_eq!(guest_arch("aarch64").ok(), Some("arm64"));
        assert_eq!(guest_arch("x86_64").ok(), Some("amd64"));
        assert!(guest_arch("riscv64").is_err());
    }

    #[test]
    fn the_last_responses_length_sizes_the_download() {
        let headers = b"HTTP/2 302\r\ncontent-length: 0\r\nlocation: https://x\r\n\r\n\
            HTTP/2 200\r\nContent-Length: 376\r\n\r\n";
        assert_eq!(content_length(headers), Some(376));
        let no_length = b"HTTP/1.1 302\r\nContent-Length: 12\r\n\r\nHTTP/1.1 200\r\n\r\n";
        assert_eq!(content_length(no_length), None);
    }

    #[test]
    fn a_terminal_gets_one_line_redrawn_and_a_pipe_plain_lines() {
        let line = progress_line(
            "rootfs.tar.zst",
            42 * MIB,
            Some(100 * MIB),
            Duration::from_secs(2),
        );
        assert_eq!(
            line,
            "Downloading rootfs.tar.zst  [==========>             ]  42%  42.0 / 100.0 MiB  21.0 MiB/s"
        );
        let full = progress_line("a", 3 * MIB, Some(3 * MIB), Duration::from_secs(1));
        assert!(
            full.contains(&format!("[{}]  100%", "=".repeat(24))),
            "{full}"
        );
        assert_eq!(
            progress_line("a", MIB + MIB / 2, None, Duration::ZERO),
            "Downloading a  1.5 MiB  0.0 MiB/s"
        );

        let mut tty = Progress::new(Vec::new(), true);
        tty.start("a", Some(10));
        tty.advance(5);
        tty.stage("Verifying", "a");
        tty.done("Installed", "a", Path::new("/data/a"));
        let shown = String::from_utf8(tty.out.clone()).expect("UTF-8");
        assert!(shown.starts_with("\r\x1b[2KDownloading a  ["), "{shown:?}");
        assert!(
            shown.ends_with("\r\x1b[2KInstalled a at /data/a\n"),
            "{shown:?}"
        );
        assert_eq!(shown.matches('\n').count(), 1, "{shown:?}");

        // A line cut short still ends, so an error after it starts afresh.
        let mut cut = Vec::new();
        Progress::new(&mut cut, true).start("a", None);
        let cut = String::from_utf8(cut).expect("UTF-8");
        assert!(
            cut.starts_with("\r\x1b[2KDownloading a  0.0 MiB"),
            "{cut:?}"
        );
        assert!(
            cut.ends_with('\n') && cut.matches('\n').count() == 1,
            "{cut:?}"
        );

        let mut pipe = Progress::new(Vec::new(), false);
        pipe.start("a", Some(10));
        pipe.advance(5);
        pipe.stage("Verifying", "a");
        pipe.done("Installed", "a", Path::new("/data/a"));
        let shown = String::from_utf8(pipe.out.clone()).expect("UTF-8");
        assert_eq!(
            shown,
            "hotseat: downloading a...\nhotseat: verifying a...\nhotseat: installed a at /data/a\n"
        );
        assert!(!shown.contains(['\r', '\x1b']));
    }

    /// The release target `install.sh` picks on this machine, if it has one.
    fn release_target() -> Option<&'static str> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => Some("aarch64-apple-darwin"),
            ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
            ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
            _ => None,
        }
    }

    async fn run_installer(base: &str, home: &Path) -> std::process::Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
        Command::new("sh")
            .arg(script)
            .env("HOME", home)
            .env("HOTSEAT_INSTALL_DIR", home.join("bin"))
            .env("HOTSEAT_DATA_DIR", home.join("data"))
            .env("HOTSEAT_RELEASE_BASE_URL", base)
            .env_remove("HOTSEAT_VERSION")
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::null())
            .output()
            .await
            .expect("runs sh")
    }

    fn installer_archive() -> Vec<u8> {
        tar_gz(|b| {
            append(
                b,
                EntryType::Regular,
                b"hotseat",
                b"",
                0o755,
                b"#!/bin/sh\n",
            );
            append(b, EntryType::Directory, b"lib/", b"", 0o755, b"");
            append(
                b,
                EntryType::Regular,
                b"lib/libkrun.dylib",
                b"",
                0o644,
                b"krun",
            );
            append(
                b,
                EntryType::Regular,
                b"lib/libkrunfw.5.dylib",
                b"",
                0o644,
                b"fw",
            );
            append(
                b,
                EntryType::Regular,
                b"THIRD_PARTY_LICENSES.txt",
                b"",
                0o644,
                b"GPL",
            );
        })
    }

    #[tokio::test]
    async fn the_installer_puts_hotseat_and_its_libraries_in_place() {
        let Some(target) = release_target() else {
            return;
        };
        let archive = installer_archive();
        let name = format!("hotseat-{target}.tar.gz");
        let server = release(published(&name, archive.clone())).await;
        let home = TempDir::new();
        let output = run_installer(&server.base, home.path()).await;
        assert!(output.status.success(), "{output:?}");
        let binary = fs::metadata(home.path().join("bin/hotseat")).expect("installed");
        assert_eq!(binary.mode() & 0o777, 0o755);
        let data = home.path().join("data");
        assert_eq!(
            names(&data.join("lib")),
            ["libkrun.dylib", "libkrunfw.5.dylib"]
        );
        assert_eq!(
            fs::read(data.join("lib/libkrun.dylib")).expect("reads"),
            b"krun"
        );
        assert_eq!(
            fs::read(data.join("THIRD_PARTY_LICENSES.txt")).expect("reads"),
            b"GPL"
        );
        assert_eq!(names(&home.path().join("bin")), ["hotseat"]);

        // CRLF, uppercase hex, `*dist/<name>` binary notation, and a missing
        // trailing newline are all accepted.
        let sum = sha256_hex(&archive);
        let other = sha256_hex(b"other");
        let crlf_sums = format!(
            "{other}  other.tar.gz\r\n{} *dist/{name}",
            sum.to_ascii_uppercase()
        );
        let server = release(with_sums(published(&name, archive), &crlf_sums)).await;
        let home = TempDir::new();
        let output = run_installer(&server.base, home.path()).await;
        assert!(output.status.success(), "{output:?}");
        assert!(home.path().join("bin/hotseat").is_file());
    }

    #[tokio::test]
    async fn the_installer_refuses_bad_checksums_and_directory_destinations() {
        let Some(target) = release_target() else {
            return;
        };
        let archive = installer_archive();
        let name = format!("hotseat-{target}.tar.gz");
        let sum = sha256_hex(&archive);
        let other = sha256_hex(b"other");

        // A tampered download installs nothing.
        let files = with_sums(
            published(&name, archive.clone()),
            &format!("{other}  {name}\n"),
        );
        let server = release(files).await;
        let home = TempDir::new();
        let output = run_installer(&server.base, home.path()).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("SHA-256"),
            "{output:?}"
        );
        assert!(names(home.path()).is_empty(), "{:?}", names(home.path()));

        // A SHA256SUMS.txt without the archive, with it twice, with a CR
        // prefix or embedded CR, or with a line that is no checksum is refused.
        for bad_sums in [
            format!("{sum}  other.tar.gz\n"),
            format!("{sum}  {name}\n{sum} *dist/{name}\n"),
            format!("{sum}  {name}\nnot-a-sha256  other.tar.gz\n"),
            format!("{sum}  {name}\n{sum}  other.tar.gz trailing\n"),
            format!("{sum}\n"),
            format!("{sum}  {name}\n\rnot-a-sha256  other.tar.gz\n"),
            format!("{sum}  {name}\r\n\r{other}  {name}\n"),
            format!("{sum}  {name}\n\rgarbage"),
        ] {
            let server = release(with_sums(published(&name, archive.clone()), &bad_sums)).await;
            let home = TempDir::new();
            let output = run_installer(&server.base, home.path()).await;
            assert!(!output.status.success(), "{output:?}");
            assert!(names(home.path()).is_empty(), "{:?}", names(home.path()));
        }

        // An existing directory at the destination is refused without leaving
        // hidden temporary files behind.
        let server = release(published(&name, archive)).await;
        let home = TempDir::new();
        fs::create_dir_all(home.path().join("bin/hotseat")).expect("mkdir");
        let output = run_installer(&server.base, home.path()).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("is a directory"),
            "{output:?}"
        );
        assert_eq!(names(&home.path().join("bin")), ["hotseat"]);
        assert_eq!(
            names(&home.path().join("bin/hotseat")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn oversized_streams_and_stopped_unpacks_fail_cleanly() {
        struct FlipAfterOne<'a> {
            sent: bool,
            stop: &'a AtomicBool,
        }
        impl Read for FlipAfterOne<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.sent {
                    self.stop.store(true, Ordering::Relaxed);
                }
                self.sent = true;
                let n = buf.len().min(64);
                buf[..n].fill(b'y');
                Ok(n)
            }
        }

        // An oversized non-regular extended header (XGlobalHeader) must hit
        // the stream cap before the archive finishes.
        let bomb = tar_zst(|b| {
            let payload = vec![b'a'; 8192];
            append(
                b,
                EntryType::XGlobalHeader,
                b"pax_global_header",
                b"",
                0o644,
                &payload,
            );
            merged_usr(b);
        });
        let data = TempDir::new();
        let archive = data.path().join("bomb.tar.zst");
        fs::write(&archive, &bomb).expect("writes");
        let dest = data.path().join("dest");
        fs::create_dir(&dest).expect("mkdir");
        let stop = AtomicBool::new(false);
        let error = extract_tar_zst_limited(&archive, &dest, 2048, &stop).expect_err("too large");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("2048 bytes"), "{error}");

        // A cancelled unpack stops immediately and cleans up its Scratch dirs,
        // and cancellation inside `std::io::copy` unwinds instead of retrying
        // as `EINTR`.
        stop.store(true, Ordering::Relaxed);
        let mut bounded = BoundedRead {
            inner: io::repeat(b'x'),
            remaining: 1024,
            limit: 1024,
            stop: &stop,
        };
        let copy_error = io::copy(&mut bounded, &mut io::sink()).expect_err("stops io::copy");
        assert!(is_stopped(&copy_error), "{copy_error}");

        // Also test flipping `stop` mid-stream inside `io::copy`.
        let mid_stop = AtomicBool::new(false);
        let mut mid = BoundedRead {
            inner: FlipAfterOne {
                sent: false,
                stop: &mid_stop,
            },
            remaining: 1024,
            limit: 1024,
            stop: &mid_stop,
        };
        let mid_error = io::copy(&mut mid, &mut io::sink()).expect_err("stops mid-copy");
        assert!(is_stopped(&mid_error), "{mid_error}");

        let (part, mut file) = Scratch::file(data.path(), "rootfs.tar.zst").expect("part");
        file.write_all(&tar_zst(merged_usr)).expect("writes");
        drop(file);
        let staging = Scratch::dir(data.path(), "rootfs.tar.zst").expect("staging");
        let target = data.path().join("rootfs");
        let error = install_tree(part, staging, &target, &stop).expect_err("stopped");
        assert!(is_stopped(&error), "{error}");
        assert!(!target.exists());
        assert_eq!(names(data.path()), ["bomb.tar.zst", "dest"]);
    }
}
