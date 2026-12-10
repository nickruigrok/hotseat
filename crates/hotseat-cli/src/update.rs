//! `hotseat update`: replaces this `hotseat`, and on macOS the libkrun it
//! runs Seats with, with a GitHub release, laid out as `install.sh` lays it
//! out. The archive is checked against the release's `SHA256SUMS.txt`
//! before it is unpacked, its layout is checked before anything is
//! written, and each file goes beside where it belongs before one rename
//! puts it in place.
//!
//! Also the once-a-day check that tells someone at a terminal a newer
//! release is out: from a record in the data directory, or from the
//! redirect GitHub answers `releases/latest` with, so no API and none of
//! its rate limits are involved.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use hotseat_host::driver::default_data_dir;
use tar::EntryType;
use tokio::task::JoinHandle;

use crate::CliError;
use crate::assets::{self, BoundedRead, Cancel, Progress, Scratch, Stopped};

/// Overrides the releases page whose `/latest` names the newest release.
const RELEASES_URL_ENV: &str = "HOTSEAT_RELEASES_URL";
/// Turns the once-a-day check off.
const NO_CHECK_ENV: &str = "HOTSEAT_NO_UPDATE_CHECK";
/// Set by CI services, where nobody reads a notice.
const CI_ENV: &str = "CI";
/// The once-a-day check's record, in the data directory.
const CACHE_FILE: &str = "update-check.json";
/// Lock held while staging and committing an update, in the data directory.
const UPDATE_LOCK: &str = "update.lock";
/// The largest record read.
const MAX_CACHE_LEN: u64 = 4 * 1024;
/// How long a check's answer holds.
const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// How long to wait before retrying after a failed or timed-out check.
const FAILED_RETRY_SECS: u64 = 60 * 60;
/// How long the once-a-day check may take, in all.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a short command waits, once done, for a check still running.
const NOTICE_GRACE: Duration = Duration::from_millis(500);
/// The most a CLI archive may unpack to: 256 MiB.
const MAX_CLI_ARCHIVE_LEN: u64 = 256 << 20;
/// The most entries a CLI archive may hold.
const MAX_CLI_ENTRIES: usize = 64;
/// What to do when an update can't be downloaded.
const FALLBACK: &str = "install it again with install.sh";
/// The binary, at the root of a CLI archive.
const BINARY: &str = "hotseat";
/// The directory of libraries in a CLI archive and in the data directory.
const LIB_DIR: &str = "lib";
/// The licenses of what a CLI archive bundles.
const LICENSES: &str = "THIRD_PARTY_LICENSES.txt";

// ---- Versions ---------------------------------------------------------------------

/// A release's version, `MAJOR.MINOR.PATCH[-PRERELEASE]`, ordered as
/// `SemVer` 2.0.0 orders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<Identifier>,
}

/// One dot-separated part of a prerelease: numbers sort below words.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Numeric(u64),
    Alphanumeric(String),
}

impl Version {
    /// `text`, with or without a leading `v`; `None` unless it is a
    /// version with no leading zeros, empty parts or build metadata.
    fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = core.split('.').map(number);
        let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) = (
            numbers.next(),
            numbers.next(),
            numbers.next(),
            numbers.next(),
        ) else {
            return None;
        };
        let pre = match pre {
            Some(pre) => pre.split('.').map(identifier).collect::<Option<_>>()?,
            None => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Whether this is a development build's version, which no release has.
    fn is_dev(&self) -> bool {
        self.to_string() == assets::DEV_VERSION
    }
}

/// A version number: digits, without a leading zero unless it is `0`.
fn number(text: &str) -> Option<u64> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    text.parse().ok()
}

fn identifier(text: &str) -> Option<Identifier> {
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        number(text).map(Identifier::Numeric)
    } else {
        Some(Identifier::Alphanumeric(text.to_owned()))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A release comes after its prereleases.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (index, part) in self.pre.iter().enumerate() {
            f.write_str(if index == 0 { "-" } else { "." })?;
            match part {
                Identifier::Numeric(number) => write!(f, "{number}")?,
                Identifier::Alphanumeric(word) => f.write_str(word)?,
            }
        }
        Ok(())
    }
}

/// This build's version.
fn this_version() -> Option<Version> {
    Version::parse(env!("CARGO_PKG_VERSION"))
}

/// `--version`'s release tag as `install.sh` takes it: letters, digits,
/// `.`, `_` and `-`, given a leading `v` when it has none.
pub(crate) fn parse_tag(text: &str) -> Result<String, String> {
    let valid = !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !valid {
        return Err("expected a release tag such as v0.1.0".to_owned());
    }
    Ok(if text.starts_with('v') {
        text.to_owned()
    } else {
        format!("v{text}")
    })
}

// ---- The latest release -----------------------------------------------------------

/// Where releases come from, as the environment says.
#[derive(Debug, Clone, Default)]
struct Sources {
    /// `HOTSEAT_RELEASES_URL`: a releases page, its `/latest` redirecting to
    /// the newest release's `/tag/<tag>`, its files under `/download/<tag>`.
    releases: Option<String>,
    /// `HOTSEAT_RELEASE_BASE_URL`: one release's files, as `install.sh`
    /// takes it.
    base: Option<String>,
}

impl Sources {
    fn from_vars(releases: Option<&OsStr>, base: Option<&OsStr>) -> Result<Self, CliError> {
        Ok(Self {
            releases: assets::url_from_env(RELEASES_URL_ENV, releases)?,
            base: assets::url_from_env(assets::BASE_URL_ENV, base)?,
        })
    }

    fn from_env() -> Result<Self, CliError> {
        Self::from_vars(
            std::env::var_os(RELEASES_URL_ENV).as_deref(),
            std::env::var_os(assets::BASE_URL_ENV).as_deref(),
        )
    }

    /// The releases page that names the newest release. A mirror's one
    /// release names none, so with only that, nothing is checked.
    fn releases(&self) -> Result<&str, CliError> {
        match (&self.releases, &self.base) {
            (Some(releases), _) => Ok(releases),
            (None, Some(_)) => Err(CliError::Usage(format!(
                "{} names one release, not the latest; set {RELEASES_URL_ENV} to check for a \
                 newer one, or pass --version",
                assets::BASE_URL_ENV
            ))),
            (None, None) => Ok(assets::RELEASES),
        }
    }
}

/// The release `headers`, what `curl --head` printed for a releases page's
/// `/latest`, redirect to: a `301`/`302`/`303`/`307`/`308` response with a
/// single `Location` header ending in `/tag/v<version>`.
fn latest_in_headers(headers: &[u8]) -> Option<Version> {
    let text = std::str::from_utf8(headers).ok()?;
    let mut status: Option<u16> = None;
    let mut location: Option<&str> = None;
    let mut duplicate = false;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with("HTTP/") {
            status = line
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|code| code.parse::<u16>().ok());
            location = None;
            duplicate = false;
            continue;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("location")
        {
            if location.is_some() {
                duplicate = true;
            } else {
                location = Some(value.trim());
            }
        }
    }
    if duplicate || !matches!(status, Some(301 | 302 | 303 | 307 | 308)) {
        return None;
    }
    let location = location?;
    if location.is_empty()
        || location
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '?' | '#' | '\\'))
    {
        return None;
    }
    let (_, tag) = location.rsplit_once("/tag/")?;
    if !tag.starts_with('v') {
        return None;
    }
    Version::parse(tag)
}

/// The newest release on the releases page `releases`, asked with `curl`'s
/// `extra` options too.
async fn latest(releases: &str, extra: &[&str]) -> Result<Version, CliError> {
    let url = format!("{releases}/latest");
    // The redirect is the answer: it is read, never followed.
    let mut options = vec!["--head", "--no-location", "--max-redirs", "0"];
    options.extend_from_slice(extra);
    let headers = assets::fetch_small(&url, &options, assets::MAX_HEADERS_LEN, FALLBACK).await?;
    latest_in_headers(&headers).ok_or_else(|| {
        CliError::Assets(format!(
            "{url} doesn't redirect to a release such as /tag/v0.1.0; try again later, or \
             {FALLBACK}"
        ))
    })
}

/// What a newer release says to someone at a terminal.
fn notice(latest: &Version, current: &Version) -> String {
    format!("hotseat: v{latest} is available (you have v{current}) — run `hotseat update`")
}

// ---- Updating ---------------------------------------------------------------------

/// The release archive `install.sh` picks on `os` and `arch`.
fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

/// What `hotseat update` replaces, and with what.
#[derive(Debug)]
struct Updater {
    current: Version,
    sources: Sources,
    /// The release archive this machine runs, if Hotseat publishes one.
    target: Option<&'static str>,
    /// The `hotseat` to replace.
    binary: PathBuf,
    /// Where libkrun, its licenses and the check's record go.
    data_dir: PathBuf,
}

/// What `hotseat update` did.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    UpToDate(Version),
    Available {
        latest: Version,
        current: Version,
    },
    Updated {
        from: Version,
        /// The release installed: its tag, or where it came from.
        to: String,
        binary: PathBuf,
        /// Where libkrun went, when the release bundles it.
        libraries: Option<PathBuf>,
    },
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpToDate(current) => write!(f, "hotseat: already up to date (v{current})"),
            Self::Available { latest, current } => f.write_str(&notice(latest, current)),
            Self::Updated {
                from,
                to,
                binary,
                libraries,
            } => {
                write!(f, "hotseat: updated v{from} -> {to} ({})", binary.display())?;
                match libraries {
                    Some(dir) => write!(f, "\nhotseat: updated libkrun in {}", dir.display()),
                    None => Ok(()),
                }
            }
        }
    }
}

impl Updater {
    /// Whether `latest` is no newer than this build. A development build
    /// always takes a release.
    fn up_to_date(&self, latest: &Version) -> bool {
        !self.current.is_dev() && self.current >= *latest
    }

    /// Installs the release `version` names, or the latest when newer;
    /// only says whether one is with `check`. `now` dates the check's
    /// record.
    async fn run<W: Write>(
        &self,
        version: Option<&str>,
        check: bool,
        now: u64,
        progress: &mut Progress<W>,
        cancel: &Cancel,
    ) -> Result<Outcome, CliError> {
        if check {
            let latest = assets::or_cancel(latest(self.sources.releases()?, &[]), cancel).await?;
            write_cache(&self.data_dir, now, &latest);
            return Ok(if self.up_to_date(&latest) {
                Outcome::UpToDate(self.current.clone())
            } else {
                Outcome::Available {
                    latest,
                    current: self.current.clone(),
                }
            });
        }
        let target = self.target.ok_or_else(|| {
            CliError::Usage(format!(
                "Hotseat publishes releases for Macs with Apple silicon and for x86_64 and \
                 aarch64 Linux, not {} on {}; build it from source",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        })?;
        let (to, base, checked_latest) = match (version, &self.sources.base) {
            (version, Some(base)) => (
                version.map_or_else(|| format!("the release at {base}"), str::to_owned),
                base.clone(),
                None,
            ),
            (Some(tag), None) => (
                tag.to_owned(),
                format!("{}/download/{tag}", self.sources.releases()?),
                None,
            ),
            (None, None) => {
                let releases = self.sources.releases()?;
                let latest = assets::or_cancel(latest(releases, &[]), cancel).await?;
                if self.up_to_date(&latest) {
                    write_cache(&self.data_dir, now, &latest);
                    return Ok(Outcome::UpToDate(self.current.clone()));
                }
                (
                    format!("v{latest}"),
                    format!("{releases}/download/v{latest}"),
                    Some(latest),
                )
            }
        };
        let libraries = self.install(&base, target, progress, cancel).await?;
        if let Some(latest) = checked_latest {
            write_cache(&self.data_dir, now, &latest);
        }
        Ok(Outcome::Updated {
            from: self.current.clone(),
            to,
            binary: self.binary.clone(),
            libraries: libraries.then(|| self.data_dir.join(LIB_DIR)),
        })
    }

    /// Downloads `hotseat-<target>.tar.gz` from the release at `base`,
    /// checks it and puts what it holds in place. Returns whether it
    /// bundled libraries.
    async fn install<W: Write>(
        &self,
        base: &str,
        target: &str,
        progress: &mut Progress<W>,
        cancel: &Cancel,
    ) -> Result<bool, CliError> {
        let binary_dir = self.binary_dir()?;
        fs::create_dir_all(&self.data_dir)?;
        let _lock = UpdateLock::acquire(&self.data_dir)?;
        let name = format!("hotseat-{target}.tar.gz");
        let sums_url = format!("{base}/{}", assets::CHECKSUMS);
        let sums = assets::or_cancel(
            assets::fetch_small(&sums_url, &[], assets::MAX_CHECKSUMS_LEN, FALLBACK),
            cancel,
        )
        .await?;
        let expected = assets::lookup_checksum(&sums, &name).ok_or_else(|| {
            CliError::Assets(format!(
                "{sums_url} has no single SHA-256 for {name}; nothing was installed"
            ))
        })?;
        let part = assets::download_verified(
            &format!("{base}/{name}"),
            &name,
            expected,
            &self.data_dir,
            FALLBACK,
            progress,
            cancel,
        )
        .await?;
        progress.stage("Installing", &name);
        let binary = self.binary.clone();
        let data_dir = self.data_dir.clone();
        let stop = Arc::clone(&cancel.stop);
        let mut handle = tokio::task::spawn_blocking(move || {
            let staged = stage(&part.path, &binary, &binary_dir, &data_dir, &stop);
            drop(part);
            staged
        });
        let staged = tokio::select! {
            result = &mut handle => result,
            () = cancel.wait() => {
                cancel.stop.store(true, atomic::Ordering::Relaxed);
                // Wait for the unpack to stop and drop its scratch files.
                let _ = handle.await;
                return Err(CliError::Interrupted);
            }
        };
        let staged = staged
            .map_err(|error| CliError::Io(io::Error::other(error)))?
            .map_err(|error| {
                if assets::is_stopped(&error) {
                    CliError::Interrupted
                } else {
                    CliError::Assets(format!(
                        "couldn't install {name}: {error}; nothing was installed"
                    ))
                }
            })?;
        if cancel.stop.load(atomic::Ordering::Relaxed) {
            return Err(CliError::Interrupted);
        }
        let libraries = staged.libraries;
        staged.commit(&self.binary)?;
        Ok(libraries)
    }

    /// The directory `hotseat` is in, once it is clear that it can be
    /// replaced there: before anything is downloaded.
    fn binary_dir(&self) -> Result<PathBuf, CliError> {
        if fs::metadata(&self.binary).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(CliError::Assets(format!(
                "{} is a directory; remove it, or {FALLBACK}",
                self.binary.display()
            )));
        }
        let dir = self
            .binary
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_owned();
        Scratch::file(&dir, BINARY).map_err(|error| {
            CliError::Assets(format!(
                "can't replace {}: {error}; run `hotseat update` as a user who may change {}, \
                 or {FALLBACK}",
                self.binary.display(),
                dir.display()
            ))
        })?;
        Ok(dir)
    }
}

/// Replaces this `hotseat` with the release `version` names, or the latest
/// when newer; only says whether one is with `check`.
///
/// # Errors
///
/// [`CliError::Assets`] when a download fails, doesn't match its SHA-256 or
/// holds what no release does, [`CliError::Usage`] for a bad address or an
/// unsupported machine, and [`CliError::Interrupted`] on Ctrl+C.
pub(crate) async fn update(
    version: Option<String>,
    check: bool,
    data_dir: Option<PathBuf>,
) -> Result<(), CliError> {
    let current = this_version().ok_or_else(|| {
        CliError::Usage(format!(
            "this build's version, {}, is not one a release has",
            env!("CARGO_PKG_VERSION")
        ))
    })?;
    // The file itself, so a link to it stays a link to the new one.
    let binary = std::env::current_exe().and_then(fs::canonicalize)?;
    let updater = Updater {
        current,
        sources: Sources::from_env()?,
        target: release_target(std::env::consts::OS, std::env::consts::ARCH),
        binary,
        data_dir: data_dir.unwrap_or_else(default_data_dir),
    };
    let outcome = assets::with_cancel(|cancel| async move {
        updater
            .run(
                version.as_deref(),
                check,
                unix_now(),
                &mut Progress::stderr(),
                &cancel,
            )
            .await
    })
    .await?;
    println!("{outcome}");
    Ok(())
}

// ---- Unpacking --------------------------------------------------------------------

/// A file a CLI archive may hold.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Item {
    /// `hotseat`.
    Binary,
    /// `lib/<name>`: libkrun and libkrunfw, on macOS.
    Library(String),
    /// `THIRD_PARTY_LICENSES.txt`.
    Licenses,
}

/// What the entry `path` of type `kind` is: `None` for a directory a
/// release has. Anything but a release's files and directories, or a path
/// that leaves the archive, is refused.
fn classify(path: &Path, kind: EntryType) -> io::Result<Option<Item>> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(|| {
                assets::invalid(format!("{} is not a UTF-8 path", path.display()))
            })?),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(assets::invalid(format!(
                    "{} points outside the archive",
                    path.display()
                )));
            }
        }
    }
    match (kind, parts.as_slice()) {
        (EntryType::Directory, [] | [LIB_DIR]) => Ok(None),
        (EntryType::Regular, [BINARY]) => Ok(Some(Item::Binary)),
        (EntryType::Regular, [LICENSES]) => Ok(Some(Item::Licenses)),
        (EntryType::Regular, [LIB_DIR, name]) => Ok(Some(Item::Library((*name).to_owned()))),
        (EntryType::Regular | EntryType::Directory, _) => Err(assets::invalid(format!(
            "{} is no part of a Hotseat release",
            path.display()
        ))),
        (other, _) => Err(assets::invalid(format!(
            "{} is a {other:?} entry; a release holds only files and directories",
            path.display()
        ))),
    }
}

/// Calls `each` with every file in the `.tar.gz` file `archive`, its mode
/// and its contents, stopping when `stop` is set. The decompressed stream
/// is capped at [`MAX_CLI_ARCHIVE_LEN`] bytes and [`MAX_CLI_ENTRIES`]
/// entries.
fn for_each_file(
    archive: &Path,
    stop: &AtomicBool,
    mut each: impl FnMut(Item, u32, &mut dyn Read) -> io::Result<()>,
) -> io::Result<()> {
    let reader = BoundedRead {
        inner: GzDecoder::new(File::open(archive)?),
        remaining: MAX_CLI_ARCHIVE_LEN,
        limit: MAX_CLI_ARCHIVE_LEN,
        stop,
    };
    let mut archive = tar::Archive::new(reader);
    for (index, entry) in archive.entries()?.enumerate() {
        if stop.load(atomic::Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        if index >= MAX_CLI_ENTRIES {
            return Err(assets::invalid(format!(
                "it has more than {MAX_CLI_ENTRIES} entries"
            )));
        }
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        if let Some(item) = classify(&path, kind)? {
            let mode = entry.header().mode()?;
            each(item, mode, &mut entry)?;
        }
    }
    Ok(())
}

/// Exclusive advisory lock on `<data_dir>/update.lock` so concurrent
/// `hotseat update` invocations never interleave libraries and binaries
/// from different releases.
#[derive(Debug)]
struct UpdateLock {
    lock: File,
}

impl UpdateLock {
    fn acquire(data_dir: &Path) -> Result<Self, CliError> {
        let path = data_dir.join(UPDATE_LOCK);
        if fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.file_type().is_symlink() || meta.is_dir())
        {
            return Err(CliError::Assets(format!(
                "{} is not a regular file; remove it, or choose another --data-dir",
                path.display()
            )));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { lock }),
            Err(TryLockError::WouldBlock) => Err(CliError::Assets(
                "another hotseat update is already in progress; wait for it to finish and try \
                 again"
                    .to_owned(),
            )),
            Err(TryLockError::Error(error)) => Err(CliError::Io(error)),
        }
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

/// How to undo one completed replacement if a later move fails.
#[derive(Debug)]
enum Rollback {
    /// Put the backed-up regular file back at `target`.
    RestoreFile { backup: Scratch, target: PathBuf },
    /// Put the original symbolic link back at `target`.
    RestoreSymlink {
        link_target: PathBuf,
        target: PathBuf,
    },
    /// Remove a newly created file that did not exist before the update.
    Remove(PathBuf),
}

impl Rollback {
    fn undo(self) {
        match self {
            Self::RestoreFile { backup, target } => {
                if fs::rename(&backup.path, &target).is_ok() {
                    backup.keep();
                }
            }
            Self::RestoreSymlink {
                link_target,
                target,
            } => {
                let _ = fs::remove_file(&target);
                let _ = symlink(&link_target, &target);
            }
            Self::Remove(target) => {
                let _ = fs::remove_file(&target);
            }
        }
    }
}

/// Captures a rollback entry for `target` before replacing it, without
/// removing `target` from disk.
fn backup_for(target: &Path) -> io::Result<Rollback> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Rollback::Remove(target.to_owned()));
        }
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        return Ok(Rollback::RestoreSymlink {
            link_target: fs::read_link(target)?,
            target: target.to_owned(),
        });
    }
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target.file_name().and_then(OsStr::to_str).unwrap_or(BINARY);
    let backup = if let Ok(backup) = Scratch::hard_link(target, dir, name) {
        backup
    } else {
        let (backup, mut dst) = Scratch::file(dir, &format!("{name}.bak"))?;
        let mut src = File::open(target)?;
        io::copy(&mut src, &mut dst)?;
        dst.set_permissions(meta.permissions())?;
        dst.sync_all()?;
        backup
    };
    Ok(Rollback::RestoreFile {
        backup,
        target: target.to_owned(),
    })
}

/// A release's files, each in a temporary file beside where it goes.
#[derive(Debug)]
struct Staged {
    /// Libraries and licenses, with where each goes.
    files: Vec<(Scratch, PathBuf)>,
    binary: Scratch,
    libraries: bool,
}

impl Staged {
    /// Moves each file into place, `hotseat` last, so it never runs
    /// without the libraries it came with. On any failure, restores every
    /// file already replaced so no mixed installation is left behind.
    fn commit(self, binary: &Path) -> Result<(), CliError> {
        let mut applied: Vec<Rollback> = Vec::with_capacity(self.files.len() + 1);
        let moves = self
            .files
            .into_iter()
            .chain(std::iter::once((self.binary, binary.to_owned())));
        for (part, target) in moves {
            let rollback = match backup_for(&target) {
                Ok(rollback) => rollback,
                Err(error) => {
                    for entry in applied.into_iter().rev() {
                        entry.undo();
                    }
                    return Err(CliError::Assets(format!(
                        "couldn't back up {} before replacing it: {error}",
                        target.display()
                    )));
                }
            };
            if let Err(error) = place(part, &target) {
                for entry in applied.into_iter().rev() {
                    entry.undo();
                }
                return Err(error);
            }
            applied.push(rollback);
        }
        // All moves succeeded: dropping `applied` removes backup hard links.
        Ok(())
    }
}

/// Moves `part` over `target` in one step.
fn place(part: Scratch, target: &Path) -> Result<(), CliError> {
    fs::rename(&part.path, target).map_err(|error| {
        CliError::Assets(format!(
            "couldn't put {} in place: {error}",
            target.display()
        ))
    })?;
    part.keep();
    Ok(())
}

/// Checks the layout of the CLI archive `archive`, then writes each file
/// it holds beside where it goes: `hotseat` beside `binary`, in
/// `binary_dir`, and the rest in `data_dir`.
fn stage(
    archive: &Path,
    binary: &Path,
    binary_dir: &Path,
    data_dir: &Path,
    stop: &AtomicBool,
) -> io::Result<Staged> {
    // The layout first, so a bad archive writes nothing at all.
    let mut seen = HashSet::new();
    for_each_file(archive, stop, |item, _, _| {
        if seen.insert(item.clone()) {
            Ok(())
        } else {
            Err(assets::invalid(format!("it holds {item:?} twice")))
        }
    })?;
    if !seen.contains(&Item::Binary) {
        return Err(assets::invalid(format!("it has no {BINARY} binary")));
    }
    let lib_dir = data_dir.join(LIB_DIR);
    let libraries = seen.iter().any(|item| matches!(item, Item::Library(_)));
    if libraries {
        if fs::symlink_metadata(&lib_dir).is_ok_and(|metadata| !metadata.is_dir()) {
            return Err(assets::invalid(format!(
                "{} is not a directory; remove it, or choose another --data-dir",
                lib_dir.display()
            )));
        }
        fs::create_dir_all(&lib_dir)?;
    }
    let mut files = Vec::new();
    let mut staged_binary = None;
    for_each_file(archive, stop, |item, mode, contents| {
        let (dir, target, mode) = match &item {
            Item::Binary => (binary_dir, binary.to_owned(), 0o755),
            Item::Library(name) => (
                lib_dir.as_path(),
                lib_dir.join(name),
                (mode & 0o755) | 0o644,
            ),
            Item::Licenses => (data_dir, data_dir.join(LICENSES), 0o644),
        };
        if fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(assets::invalid(format!(
                "{} is a directory; remove it, or choose another --data-dir",
                target.display()
            )));
        }
        let name = target
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(BINARY)
            .to_owned();
        let (part, mut file) = Scratch::file(dir, &name)?;
        io::copy(contents, &mut file)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        if item == Item::Binary {
            staged_binary = Some(part);
        } else {
            files.push((part, target));
        }
        Ok(())
    })?;
    let binary =
        staged_binary.ok_or_else(|| assets::invalid(format!("it has no {BINARY} binary")))?;
    Ok(Staged {
        files,
        binary,
        libraries,
    })
}

// ---- The once-a-day check -----------------------------------------------------------

/// Seconds since the Unix epoch.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// What `<data_dir>/update-check.json` stores: the last successful check's
/// timestamp and answer, and the last attempt's timestamp so offline runs
/// back off instead of retrying on every command.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CacheRecord {
    checked_at: Option<u64>,
    attempted_at: Option<u64>,
    latest: Option<Version>,
}

/// Reads `<data_dir>/update-check.json` when it is a regular JSON file.
fn read_cache(data_dir: &Path) -> Option<CacheRecord> {
    let path = data_dir.join(CACHE_FILE);
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    File::open(&path)
        .ok()?
        .take(MAX_CACHE_LEN)
        .read_to_string(&mut text)
        .ok()?;
    let record: serde_json::Value = serde_json::from_str(&text).ok()?;
    let object = record.as_object()?;
    let checked_at = match object.get("checked_at") {
        Some(value) => Some(value.as_u64()?),
        None => None,
    };
    let attempted_at = match object.get("attempted_at") {
        Some(value) => Some(value.as_u64()?),
        None => None,
    };
    let latest = match object.get("latest") {
        Some(value) => Some(Version::parse(value.as_str()?)?),
        None => None,
    };
    if checked_at.is_none() && attempted_at.is_none() && latest.is_none() {
        return None;
    }
    Some(CacheRecord {
        checked_at,
        attempted_at,
        latest,
    })
}

/// Records in `data_dir` that the latest release was `latest` at `now`.
/// Best effort: a record that can't be written is asked again next time.
fn write_cache(data_dir: &Path, now: u64, latest: &Version) {
    let record = CacheRecord {
        checked_at: Some(now),
        attempted_at: Some(now),
        latest: Some(latest.clone()),
    };
    let _ = try_write_cache(data_dir, &record);
}

/// Records that an update check attempt started at `now`, preserving any
/// previous successful answer so offline or aborted commands back off.
fn write_attempt(data_dir: &Path, now: u64, previous: Option<&CacheRecord>) {
    let record = CacheRecord {
        checked_at: previous.and_then(|record| record.checked_at),
        attempted_at: Some(now),
        latest: previous.and_then(|record| record.latest.clone()),
    };
    let _ = try_write_cache(data_dir, &record);
}

fn try_write_cache(data_dir: &Path, record: &CacheRecord) -> io::Result<()> {
    let path = data_dir.join(CACHE_FILE);
    if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(assets::invalid(format!("{} is not a file", path.display())));
    }
    fs::create_dir_all(data_dir)?;
    let mut map = serde_json::Map::new();
    if let Some(checked_at) = record.checked_at {
        map.insert("checked_at".to_owned(), serde_json::json!(checked_at));
    }
    if let Some(attempted_at) = record.attempted_at {
        map.insert("attempted_at".to_owned(), serde_json::json!(attempted_at));
    }
    if let Some(latest) = &record.latest {
        map.insert("latest".to_owned(), serde_json::json!(format!("v{latest}")));
    }
    let body = serde_json::Value::Object(map).to_string();
    let (part, mut file) = Scratch::file(data_dir, CACHE_FILE)?;
    file.write_all(body.as_bytes())?;
    fs::rename(&part.path, &path)?;
    part.keep();
    Ok(())
}

/// What the environment says about the once-a-day check.
#[derive(Debug, Default)]
struct CheckEnv {
    /// Whether standard error is a terminal, where someone reads a notice.
    tty: bool,
    no_update_check: Option<OsString>,
    ci: Option<OsString>,
    releases_url: Option<OsString>,
    release_base_url: Option<OsString>,
}

impl CheckEnv {
    fn from_process() -> Self {
        Self {
            tty: io::stderr().is_terminal(),
            no_update_check: std::env::var_os(NO_CHECK_ENV),
            ci: std::env::var_os(CI_ENV),
            releases_url: std::env::var_os(RELEASES_URL_ENV),
            release_base_url: std::env::var_os(assets::BASE_URL_ENV),
        }
    }

    /// Whether to check at all: only for someone at a terminal, outside CI,
    /// unless `HOTSEAT_NO_UPDATE_CHECK` is set to anything but `0` or
    /// `false`.
    fn allows_check(&self) -> bool {
        let opted_out = self.no_update_check.as_deref().is_some_and(|value| {
            !value.is_empty()
                && !value.eq_ignore_ascii_case("0")
                && !value.eq_ignore_ascii_case("false")
        });
        let ci = self.ci.as_deref().is_some_and(|value| !value.is_empty());
        self.tty && !opted_out && !ci
    }
}

/// The notice to show when a release newer than `current` is out: from
/// `data_dir`'s record when it is less than a day old at `now`, else from
/// the releases page within [`CHECK_TIMEOUT`]. `None` when there is none,
/// the environment rules a check out, or anything goes wrong.
async fn check_for_update(
    env: &CheckEnv,
    current: &Version,
    data_dir: &Path,
    now: u64,
) -> Option<String> {
    if !env.allows_check() || current.is_dev() {
        return None;
    }
    let cached = read_cache(data_dir);
    if let Some(record) = &cached {
        if let (Some(checked_at), Some(latest)) = (record.checked_at, &record.latest)
            && checked_at <= now
            && now - checked_at < CHECK_INTERVAL_SECS
        {
            return (latest > current).then(|| notice(latest, current));
        }
        if let Some(attempted_at) = record.attempted_at
            && attempted_at <= now
            && now - attempted_at < FAILED_RETRY_SECS
        {
            return record
                .latest
                .as_ref()
                .filter(|latest| *latest > current)
                .map(|latest| notice(latest, current));
        }
    }
    let sources =
        Sources::from_vars(env.releases_url.as_deref(), env.release_base_url.as_deref()).ok()?;
    let releases = sources.releases().ok()?;
    // Record the attempt before calling curl so offline or aborted checks back
    // off instead of stalling every subsequent short command.
    write_attempt(data_dir, now, cached.as_ref());
    let max_time = CHECK_TIMEOUT.as_secs().to_string();
    let latest = tokio::time::timeout(CHECK_TIMEOUT, latest(releases, &["--max-time", &max_time]))
        .await
        .ok()?
        .ok()?;
    write_cache(data_dir, now, &latest);
    (latest > *current).then(|| notice(&latest, current))
}

/// Starts the once-a-day check for a newer release, its record in
/// `data_dir`. Its notice goes to standard error as soon as it is known;
/// nothing else of it ever shows.
pub(crate) fn spawn_check(data_dir: PathBuf) -> JoinHandle<()> {
    let env = CheckEnv::from_process();
    tokio::spawn(async move {
        let Some(current) = this_version() else {
            return;
        };
        if let Some(notice) = check_for_update(&env, &current, &data_dir, unix_now()).await {
            eprintln!("{notice}");
        }
    })
}

/// Gives a check [`spawn_check`] started a moment more, once the command is
/// done, then stops it: a slow network never holds a command up.
pub(crate) async fn finish_check(mut check: JoinHandle<()>) {
    if tokio::time::timeout(NOTICE_GRACE, &mut check)
        .await
        .is_err()
    {
        check.abort();
        let _ = check.await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Mutex;

    use axum::Router;
    use axum::http::{Method, StatusCode, Uri, header};
    use axum::response::{IntoResponse, Response};

    use super::*;
    use crate::assets::tests::{TempDir, append, names, sha256_hex, tar_gz};

    const TARGET: &str = "aarch64-apple-darwin";
    const ARCHIVE: &str = "hotseat-aarch64-apple-darwin.tar.gz";

    fn version(text: &str) -> Version {
        Version::parse(text).expect("a version")
    }

    /// A releases page on 127.0.0.1: `/latest` redirects to `/tag/<latest>`
    /// and `files` are served by path, every request recorded.
    struct Releases {
        base: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Releases {
        fn requests(&self) -> Vec<String> {
            self.requests.lock().expect("requests").clone()
        }

        /// How many requests asked for a path ending in `suffix`.
        fn hits(&self, suffix: &str) -> usize {
            self.requests()
                .iter()
                .filter(|request| request.ends_with(suffix))
                .count()
        }
    }

    async fn releases(latest: &str, files: Vec<(String, Vec<u8>)>) -> Releases {
        let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(files.into_iter().collect());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let location = format!("/nickruigrok/hotseat/releases/tag/{latest}");
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let files = Arc::clone(&files);
            let log = Arc::clone(&log);
            let location = location.clone();
            async move {
                let path = uri.path().trim_start_matches('/').to_owned();
                log.lock().expect("log").push(format!("{method} /{path}"));
                let response: Response = if path == "latest" {
                    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
                } else if let Some(body) = files.get(&path) {
                    (StatusCode::OK, body.clone()).into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                };
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Releases {
            base: format!("http://{addr}"),
            requests,
        }
    }

    /// A CLI archive as macOS releases ship it.
    fn release_archive() -> Vec<u8> {
        tar_gz(|b| {
            append(b, EntryType::Directory, b"./", b"", 0o755, b"");
            append(
                b,
                EntryType::Regular,
                b"./THIRD_PARTY_LICENSES.txt",
                b"",
                0o644,
                b"GPL",
            );
            append(b, EntryType::Regular, b"./hotseat", b"", 0o755, b"new");
            append(b, EntryType::Directory, b"./lib/", b"", 0o755, b"");
            append(
                b,
                EntryType::Regular,
                b"./lib/libkrun.dylib",
                b"",
                0o755,
                b"krun",
            );
            append(
                b,
                EntryType::Regular,
                b"./lib/libkrunfw.5.dylib",
                b"",
                0o600,
                b"fw",
            );
        })
    }

    /// `archive` and its `SHA256SUMS.txt` under `/download/<tag>`.
    fn published(tag: &str, archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        let sums = format!(
            "{}  hotseat-x86_64-unknown-linux-gnu.tar.gz\n{}  {ARCHIVE}\n",
            sha256_hex(b"other"),
            sha256_hex(archive)
        );
        vec![
            (format!("download/{tag}/{ARCHIVE}"), archive.to_vec()),
            (format!("download/{tag}/SHA256SUMS.txt"), sums.into_bytes()),
        ]
    }

    /// An installed `hotseat` of `current`, in a fresh directory.
    struct Install {
        dir: TempDir,
        updater: Updater,
    }

    fn installed(current: &str, releases: &str) -> Install {
        let dir = TempDir::new();
        fs::create_dir_all(dir.path().join("bin")).expect("mkdir");
        let binary = dir.path().join("bin/hotseat");
        fs::write(&binary, b"old").expect("writes");
        fs::set_permissions(&binary, Permissions::from_mode(0o755)).expect("chmod");
        let updater = Updater {
            current: version(current),
            sources: Sources {
                releases: Some(releases.to_owned()),
                base: None,
            },
            target: Some(TARGET),
            binary,
            data_dir: dir.path().join("data"),
        };
        Install { dir, updater }
    }

    impl Install {
        async fn run(&self, version: Option<&str>, check: bool) -> Result<Outcome, CliError> {
            let (cancel, _trigger) = Cancel::channel();
            self.updater
                .run(
                    version,
                    check,
                    1_000_000,
                    &mut Progress::new(Vec::new(), false),
                    &cancel,
                )
                .await
        }

        fn binary(&self) -> Vec<u8> {
            fs::read(&self.updater.binary).expect("reads")
        }

        /// The binary is as it was, and nothing temporary is left.
        fn assert_untouched(&self) {
            assert_eq!(self.binary(), b"old");
            assert_eq!(names(&self.dir.path().join("bin")), ["hotseat"]);
            // At most the check's record and lock file: no libraries, no scratch files.
            let data = &self.updater.data_dir;
            if data.exists() {
                assert!(
                    names(data)
                        .iter()
                        .all(|name| name == CACHE_FILE || name == UPDATE_LOCK),
                    "{:?}",
                    names(data)
                );
            }
        }
    }

    #[test]
    fn versions_parse_and_order_as_semver() {
        assert_eq!(version("v1.2.3"), version("1.2.3"));
        assert_eq!(version("0.2.0-rc.1").to_string(), "0.2.0-rc.1");
        for bad in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.2.3-",
            "1.2.3-rc..1",
            "1.2.3-rc.01",
            "1.2.3+build",
            "1.2.3-rc_1",
            "x1.2.3",
            "1.2.-3",
            "1..3",
            "99999999999999999999.0.0",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        let ordered = [
            "0.1.9",
            "0.2.0-alpha",
            "0.2.0-alpha.1",
            "0.2.0-alpha.beta",
            "0.2.0-beta",
            "0.2.0-beta.2",
            "0.2.0-beta.11",
            "0.2.0-rc.1",
            "0.2.0",
            "0.2.1",
            "0.10.0",
            "1.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(
                version(pair[0]) < version(pair[1]),
                "{} < {}",
                pair[0],
                pair[1]
            );
        }
        assert!(version("0.0.0").is_dev());
        assert!(!version("0.0.1").is_dev());
    }

    #[test]
    fn tags_take_the_installers_form() {
        assert_eq!(parse_tag("0.2.0").as_deref(), Ok("v0.2.0"));
        assert_eq!(parse_tag("v0.2.0-rc.1").as_deref(), Ok("v0.2.0-rc.1"));
        for bad in ["", "0.2.0/../x", "v0.2.0?x", "v 1", "../v1"] {
            assert!(parse_tag(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_latest_release_is_the_one_latest_redirects_to() {
        let headers = b"HTTP/2 302 \r\ndate: x\r\nLOCATION: https://github.com/o/r/releases/tag/v0.2.0\r\n\r\n";
        assert_eq!(latest_in_headers(headers), Some(version("0.2.0")));
        assert_eq!(
            latest_in_headers(b"HTTP/1.1 302 Found\nlocation: /o/r/releases/tag/v1.0.0-rc.1\n"),
            Some(version("1.0.0-rc.1"))
        );
        // Proxy CONNECT preamble followed by the real redirect response.
        assert_eq!(
            latest_in_headers(
                b"HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 302 \r\nlocation: https://github.com/o/r/releases/tag/v0.3.0\r\n\r\n"
            ),
            Some(version("0.3.0"))
        );
        for bad in [
            &b"HTTP/1.1 200 OK\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nlocation: https://github.com/o/r/releases/tag/v0.2.0\r\n",
            b"location: https://github.com/o/r/releases/tag/v0.2.0\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/v0.2.0\r\nlocation: https://x/releases/tag/v0.3.0\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://evil.example/login?next=/tag/v9.9.9\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://evil.example/#x/tag/v9.9.9\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: /foo\rInjected: /tag/v9.9.9\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/v0.2.0 extra\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x\\releases/tag/v0.2.0\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/0.2.0\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/vnext\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/v0.2.0\r\n",
            b"HTTP/1.1 302 Found\r\nlocation: https://x/releases/tag/v0.2.0/x\r\n",
        ] {
            assert_eq!(
                latest_in_headers(bad),
                None,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn releases_come_from_https_or_this_machine() {
        let sources = |releases: &str| Sources::from_vars(Some(OsStr::new(releases)), None);
        assert!(sources("https://mirror.example/hotseat/releases/").is_ok());
        assert!(sources("http://127.0.0.1:8080/releases").is_ok());
        for bad in [
            "http://example.com/releases",
            "ftp://example.com",
            "https://example.com/releases?x",
            "http://127.0.0.1@evil.example",
            "http://localhost.evil.example",
        ] {
            assert!(matches!(sources(bad), Err(CliError::Usage(_))), "{bad}");
        }
        let defaults = Sources::from_vars(None, Some(OsStr::new(""))).expect("defaults");
        assert_eq!(defaults.releases().expect("default"), assets::RELEASES);
        assert_eq!(release_target("macos", "aarch64"), Some(TARGET));
        assert_eq!(release_target("macos", "x86_64"), None);
        assert_eq!(release_target("windows", "x86_64"), None);
    }

    #[tokio::test]
    async fn update_installs_the_latest_release() {
        let server = releases("v0.2.0", published("v0.2.0", &release_archive())).await;
        let install = installed("0.1.0", &server.base);
        let outcome = install.run(None, false).await.expect("updates");
        let data = install.updater.data_dir.clone();
        assert_eq!(
            outcome,
            Outcome::Updated {
                from: version("0.1.0"),
                to: "v0.2.0".to_owned(),
                binary: install.updater.binary.clone(),
                libraries: Some(data.join("lib")),
            }
        );
        assert!(
            outcome
                .to_string()
                .starts_with("hotseat: updated v0.1.0 -> v0.2.0 (")
        );
        assert_eq!(install.binary(), b"new");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").mode() & 0o777;
        assert_eq!(mode(&install.updater.binary), 0o755);
        assert_eq!(
            names(&data.join("lib")),
            ["libkrun.dylib", "libkrunfw.5.dylib"]
        );
        assert_eq!(
            fs::read(data.join("lib/libkrun.dylib")).expect("reads"),
            b"krun"
        );
        assert_eq!(mode(&data.join("lib/libkrun.dylib")), 0o755);
        assert_eq!(mode(&data.join("lib/libkrunfw.5.dylib")), 0o644);
        assert_eq!(fs::read(data.join(LICENSES)).expect("reads"), b"GPL");
        assert_eq!(mode(&data.join(LICENSES)), 0o644);
        assert_eq!(
            read_cache(&data),
            Some(CacheRecord {
                checked_at: Some(1_000_000),
                attempted_at: Some(1_000_000),
                latest: Some(version("0.2.0")),
            })
        );
        // Nothing temporary is left.
        assert_eq!(names(&install.dir.path().join("bin")), ["hotseat"]);
        assert_eq!(names(&data), [LICENSES, "lib", CACHE_FILE, UPDATE_LOCK]);
        assert_eq!(server.hits("/latest"), 1);
        assert_eq!(server.hits("/download/v0.2.0/SHA256SUMS.txt"), 1);
        assert_eq!(server.hits(&format!("GET /download/v0.2.0/{ARCHIVE}")), 1);

        // A development build takes the latest release whatever it is.
        let install = installed(assets::DEV_VERSION, &server.base);
        install.run(None, false).await.expect("updates");
        assert_eq!(install.binary(), b"new");
    }

    #[tokio::test]
    async fn an_up_to_date_hotseat_downloads_nothing() {
        let server = releases("v0.2.0", published("v0.2.0", &release_archive())).await;
        for current in ["0.2.0", "0.3.0"] {
            let install = installed(current, &server.base);
            let outcome = install.run(None, false).await.expect("checks");
            assert_eq!(outcome, Outcome::UpToDate(version(current)));
            assert_eq!(
                outcome.to_string(),
                format!("hotseat: already up to date (v{current})")
            );
            install.assert_untouched();
        }
        assert_eq!(server.hits(ARCHIVE), 0);
        assert_eq!(server.hits("SHA256SUMS.txt"), 0);
    }

    #[tokio::test]
    async fn check_says_whether_a_newer_release_is_out_and_installs_nothing() {
        let server = releases("v0.2.0", published("v0.2.0", &release_archive())).await;
        let install = installed("0.1.0", &server.base);
        let outcome = install.run(None, true).await.expect("checks");
        assert_eq!(
            outcome.to_string(),
            "hotseat: v0.2.0 is available (you have v0.1.0) — run `hotseat update`"
        );
        install.assert_untouched();
        assert_eq!(
            read_cache(&install.updater.data_dir),
            Some(CacheRecord {
                checked_at: Some(1_000_000),
                attempted_at: Some(1_000_000),
                latest: Some(version("0.2.0")),
            })
        );

        let install = installed("0.2.0", &server.base);
        let outcome = install.run(None, true).await.expect("checks");
        assert_eq!(outcome, Outcome::UpToDate(version("0.2.0")));
        install.assert_untouched();
        assert_eq!(server.requests(), ["HEAD /latest", "HEAD /latest"]);
    }

    #[tokio::test]
    async fn a_version_given_is_installed_even_when_older() {
        let server = releases("v0.2.0", published("v0.1.5", &release_archive())).await;
        let install = installed("0.2.0", &server.base);
        write_cache(&install.updater.data_dir, 900_000, &version("0.2.0"));
        let outcome = install.run(Some("v0.1.5"), false).await.expect("installs");
        assert!(
            outcome
                .to_string()
                .starts_with("hotseat: updated v0.2.0 -> v0.1.5 ("),
            "{outcome}"
        );
        assert_eq!(install.binary(), b"new");
        // Installing a pinned version never overwrites the cached latest release.
        assert_eq!(
            read_cache(&install.updater.data_dir),
            Some(CacheRecord {
                checked_at: Some(900_000),
                attempted_at: Some(900_000),
                latest: Some(version("0.2.0")),
            })
        );
        assert_eq!(server.hits("/latest"), 0);
        assert_eq!(server.hits(&format!("GET /download/v0.1.5/{ARCHIVE}")), 1);
    }

    #[tokio::test]
    async fn a_mirror_installs_its_one_release_and_checks_nothing() {
        let archive = release_archive();
        let server = releases("v0.2.0", published("v0.2.0", &archive)).await;
        let mut install = installed("0.2.0", &server.base);
        install.updater.sources = Sources {
            releases: None,
            base: Some(format!("{}/download/v0.2.0", server.base)),
        };
        let error = install.run(None, true).await.expect_err("no latest");
        assert!(error.to_string().contains(RELEASES_URL_ENV), "{error}");
        let outcome = install.run(None, false).await.expect("installs");
        assert!(
            outcome
                .to_string()
                .contains("-> the release at http://127.0.0.1:"),
            "{outcome}"
        );
        assert_eq!(install.binary(), b"new");
        assert_eq!(server.hits("/latest"), 0);
    }

    #[tokio::test]
    async fn a_bad_download_or_checksum_installs_nothing() {
        let archive = release_archive();
        let sum = sha256_hex(&archive);
        let other = sha256_hex(b"other");
        for (sums, why) in [
            (format!("{other}  {ARCHIVE}\n"), "doesn't match the SHA-256"),
            (format!("{sum}  other.tar.gz\n"), "no single SHA-256"),
            (
                format!("{sum}  {ARCHIVE}\n{sum} *dist/{ARCHIVE}\n"),
                "no single SHA-256",
            ),
            (
                format!("{sum}  {ARCHIVE}\nnot-a-sha256  x\n"),
                "no single SHA-256",
            ),
        ] {
            let mut files = published("v0.2.0", &archive);
            files.retain(|(path, _)| !path.ends_with(assets::CHECKSUMS));
            files.push((
                "download/v0.2.0/SHA256SUMS.txt".to_owned(),
                sums.into_bytes(),
            ));
            let server = releases("v0.2.0", files).await;
            let install = installed("0.1.0", &server.base);
            let error = install.run(None, false).await.expect_err("refused");
            assert!(error.to_string().contains(why), "{why}: {error}");
            install.assert_untouched();
        }

        // No SHA256SUMS.txt at all.
        let mut files = published("v0.2.0", &archive);
        files.retain(|(path, _)| !path.ends_with(assets::CHECKSUMS));
        let server = releases("v0.2.0", files).await;
        let install = installed("0.1.0", &server.base);
        let error = install.run(None, false).await.expect_err("refused");
        assert!(error.to_string().contains("couldn't download"), "{error}");
        install.assert_untouched();
        assert_eq!(server.hits(ARCHIVE), 0);

        // A releases page whose latest is no release.
        let server = releases("vnext", Vec::new()).await;
        let install = installed("0.1.0", &server.base);
        let error = install.run(None, false).await.expect_err("refused");
        assert!(error.to_string().contains("doesn't redirect"), "{error}");
        install.assert_untouched();
    }

    #[tokio::test]
    async fn an_archive_with_anything_but_a_release_installs_nothing() {
        let file = |path: &[u8]| {
            let path = path.to_vec();
            move |b: &mut tar::Builder<Vec<u8>>| {
                append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                append(b, EntryType::Regular, &path, b"", 0o644, b"x");
            }
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "Symlink",
                tar_gz(|b| {
                    append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                    append(
                        b,
                        EntryType::Symlink,
                        b"lib/libkrun.dylib",
                        b"/etc/passwd",
                        0o777,
                        b"",
                    );
                }),
            ),
            (
                "Link",
                tar_gz(|b| {
                    append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                    append(
                        b,
                        EntryType::Link,
                        b"lib/libkrun.dylib",
                        b"hotseat",
                        0o755,
                        b"",
                    );
                }),
            ),
            (
                "Fifo",
                tar_gz(|b| {
                    append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                    append(b, EntryType::Fifo, b"lib/libkrun.dylib", b"", 0o644, b"");
                }),
            ),
            ("outside the archive", tar_gz(file(b"lib/../../evil"))),
            ("outside the archive", tar_gz(file(b"/etc/evil"))),
            ("no part of a Hotseat release", tar_gz(file(b"evil.sh"))),
            (
                "no part of a Hotseat release",
                tar_gz(file(b"lib/nested/libkrun.dylib")),
            ),
            ("no part of a Hotseat release", tar_gz(file(b"bin/hotseat"))),
            ("twice", tar_gz(file(b"./hotseat"))),
            (
                "no hotseat binary",
                tar_gz(|b| {
                    append(b, EntryType::Directory, b"./", b"", 0o755, b"");
                    append(
                        b,
                        EntryType::Regular,
                        b"lib/libkrun.dylib",
                        b"",
                        0o755,
                        b"krun",
                    );
                }),
            ),
            (
                "no part of a Hotseat release",
                tar_gz(|b| {
                    append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                    append(b, EntryType::Directory, b"hotseat.d/", b"", 0o755, b"");
                }),
            ),
            (
                "more than 64 entries",
                tar_gz(|b| {
                    append(b, EntryType::Regular, b"hotseat", b"", 0o755, b"new");
                    for _ in 0..64 {
                        append(b, EntryType::Directory, b"lib/", b"", 0o755, b"");
                    }
                }),
            ),
            ("", b"not gzip at all".to_vec()),
        ];
        for (why, archive) in cases {
            let server = releases("v0.2.0", published("v0.2.0", &archive)).await;
            let install = installed("0.1.0", &server.base);
            let error = install.run(None, false).await.expect_err("refused");
            let message = error.to_string();
            assert!(message.contains("nothing was installed"), "{message}");
            assert!(message.contains(why), "{why}: {message}");
            install.assert_untouched();
        }
    }

    #[tokio::test]
    async fn a_hotseat_that_cant_be_replaced_downloads_nothing() {
        let server = releases("v0.2.0", published("v0.2.0", &release_archive())).await;
        let mut install = installed("0.1.0", &server.base);
        let dir = install.dir.path().join("bin/hotseat.d");
        fs::create_dir(&dir).expect("mkdir");
        install.updater.binary = dir;
        let error = install.run(None, false).await.expect_err("refused");
        assert!(error.to_string().contains("is a directory"), "{error}");
        assert_eq!(server.hits(ARCHIVE), 0);

        // Without a release for this machine, nothing is asked for.
        let mut install = installed("0.1.0", &server.base);
        install.updater.target = None;
        let error = install
            .run(Some("v0.2.0"), false)
            .await
            .expect_err("refused");
        assert!(matches!(error, CliError::Usage(_)), "{error}");
        install.assert_untouched();
        assert_eq!(server.hits(ARCHIVE), 0);

        // A symlink at `<data_dir>/lib` is refused rather than followed.
        let outside = TempDir::new();
        let install = installed("0.1.0", &server.base);
        fs::create_dir_all(&install.updater.data_dir).expect("mkdir data");
        symlink(outside.path(), install.updater.data_dir.join("lib")).expect("links");
        let error = install.run(None, false).await.expect_err("refused");
        assert!(error.to_string().contains("is not a directory"), "{error}");
        assert_eq!(install.binary(), b"old");
        assert_eq!(names(outside.path()), Vec::<String>::new());
    }

    /// A terminal's environment, the check pointed at `releases`.
    fn terminal(releases: &str) -> CheckEnv {
        CheckEnv {
            tty: true,
            releases_url: Some(releases.into()),
            ..CheckEnv::default()
        }
    }

    const NOW: u64 = 10 * CHECK_INTERVAL_SECS;

    #[tokio::test]
    async fn the_daily_check_asks_once_a_day() {
        let server = releases("v0.2.0", Vec::new()).await;
        let data = TempDir::new();
        let current = version("0.1.0");
        let expected = notice(&version("0.2.0"), &current);

        // A record from within the day answers without asking.
        write_cache(
            data.path(),
            NOW - CHECK_INTERVAL_SECS + 1,
            &version("0.2.0"),
        );
        let shown = check_for_update(&terminal(&server.base), &current, data.path(), NOW).await;
        assert_eq!(shown.as_deref(), Some(expected.as_str()));
        assert_eq!(server.requests(), Vec::<String>::new());

        // An older one is asked again, and recorded.
        write_cache(data.path(), NOW - CHECK_INTERVAL_SECS, &version("0.1.0"));
        let shown = check_for_update(&terminal(&server.base), &current, data.path(), NOW).await;
        assert_eq!(shown.as_deref(), Some(expected.as_str()));
        assert_eq!(server.requests(), ["HEAD /latest"]);
        assert_eq!(
            read_cache(data.path()),
            Some(CacheRecord {
                checked_at: Some(NOW),
                attempted_at: Some(NOW),
                latest: Some(version("0.2.0")),
            })
        );
        assert_eq!(names(data.path()), [CACHE_FILE]);

        // So is one from the future, or one that can't be read.
        write_cache(data.path(), NOW + 1, &version("0.1.0"));
        let shown = check_for_update(&terminal(&server.base), &current, data.path(), NOW).await;
        assert_eq!(shown.as_deref(), Some(expected.as_str()));
        fs::write(data.path().join(CACHE_FILE), b"{").expect("writes");
        let shown = check_for_update(&terminal(&server.base), &current, data.path(), NOW).await;
        assert_eq!(shown.as_deref(), Some(expected.as_str()));
        assert_eq!(server.hits("/latest"), 3);

        // Nothing newer, nothing shown.
        let shown =
            check_for_update(&terminal(&server.base), &version("0.2.0"), data.path(), NOW).await;
        assert_eq!(shown, None);

        // A link where the record goes is left alone.
        let link_dir = TempDir::new();
        let target = link_dir.path().join("elsewhere");
        fs::write(&target, b"mine").expect("writes");
        symlink(&target, link_dir.path().join(CACHE_FILE)).expect("links");
        let shown = check_for_update(&terminal(&server.base), &current, link_dir.path(), NOW).await;
        assert_eq!(shown.as_deref(), Some(expected.as_str()));
        assert_eq!(fs::read(&target).expect("reads"), b"mine");
    }

    #[tokio::test]
    async fn the_daily_check_stays_out_of_the_way() {
        let server = releases("v0.2.0", Vec::new()).await;
        let data = TempDir::new();
        let current = version("0.1.0");
        let opted_out = |name: &str, value: &str| {
            let mut env = terminal(&server.base);
            match name {
                NO_CHECK_ENV => env.no_update_check = Some(value.into()),
                _ => env.ci = Some(value.into()),
            }
            env
        };
        for env in [
            CheckEnv {
                tty: false,
                ..terminal(&server.base)
            },
            opted_out(NO_CHECK_ENV, "1"),
            opted_out(NO_CHECK_ENV, "yes"),
            opted_out(CI_ENV, "1"),
            opted_out(CI_ENV, "true"),
        ] {
            assert_eq!(
                check_for_update(&env, &current, data.path(), NOW).await,
                None
            );
        }
        // A development build has no release to compare.
        let env = terminal(&server.base);
        assert_eq!(
            check_for_update(&env, &version("0.0.0"), data.path(), NOW).await,
            None
        );
        assert_eq!(server.requests(), Vec::<String>::new());
        assert_eq!(names(data.path()), Vec::<String>::new());

        // `0`, `false` and empty values leave it on.
        for value in ["0", "FALSE", ""] {
            assert!(opted_out(NO_CHECK_ENV, value).allows_check(), "{value}");
        }
        assert!(opted_out(CI_ENV, "").allows_check());

        // A mirror with no latest or an invalid address shows nothing and
        // records nothing.
        let mirror = CheckEnv {
            tty: true,
            release_base_url: Some(server.base.clone().into()),
            ..CheckEnv::default()
        };
        assert_eq!(
            check_for_update(&mirror, &current, data.path(), NOW).await,
            None
        );
        let not_https = terminal("http://example.com/releases");
        assert_eq!(
            check_for_update(&not_https, &current, data.path(), NOW).await,
            None
        );
        assert_eq!(names(data.path()), Vec::<String>::new());
        assert_eq!(server.requests(), Vec::<String>::new());

        // An offline/unreachable attempt records `attempted_at` so subsequent
        // commands back off for FAILED_RETRY_SECS instead of waiting again.
        let unreachable = terminal("http://127.0.0.1:1");
        assert_eq!(
            check_for_update(&unreachable, &current, data.path(), NOW).await,
            None
        );
        assert_eq!(
            read_cache(data.path()),
            Some(CacheRecord {
                checked_at: None,
                attempted_at: Some(NOW),
                latest: None,
            })
        );
        // Even if the server is reachable right afterwards, backoff skips it.
        assert_eq!(
            check_for_update(
                &terminal(&server.base),
                &current,
                data.path(),
                NOW + FAILED_RETRY_SECS - 1
            )
            .await,
            None
        );
        assert_eq!(server.requests(), Vec::<String>::new());
        // Once the retry window elapses, it tries again and succeeds.
        assert_eq!(
            check_for_update(
                &terminal(&server.base),
                &current,
                data.path(),
                NOW + FAILED_RETRY_SECS
            )
            .await
            .as_deref(),
            Some(notice(&version("0.2.0"), &current).as_str())
        );
        assert_eq!(server.hits("/latest"), 1);
    }

    #[tokio::test]
    async fn concurrent_update_is_rejected_while_lock_is_held() {
        let server = releases("v0.2.0", published("v0.2.0", &release_archive())).await;
        let install = installed("0.1.0", &server.base);
        fs::create_dir_all(&install.updater.data_dir).expect("mkdir data");
        let lock = UpdateLock::acquire(&install.updater.data_dir).expect("acquires lock");
        let error = install.run(None, false).await.expect_err("blocked by lock");
        assert!(error.to_string().contains("already in progress"), "{error}");
        assert_eq!(server.hits(ARCHIVE), 0);
        install.assert_untouched();
        drop(lock);
        // Once released, the update succeeds.
        install
            .run(None, false)
            .await
            .expect("updates after unlock");
        assert_eq!(install.binary(), b"new");
    }

    #[test]
    fn failed_commit_restores_replaced_files_and_removes_new_ones() {
        let dir = TempDir::new();
        let bin_dir = dir.path().join("bin");
        let data_dir = dir.path().join("data");
        let lib_dir = data_dir.join(LIB_DIR);
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&lib_dir).expect("mkdir lib");

        // Pre-existing library and binary; licenses file is newly added.
        let lib_path = lib_dir.join("libkrun.dylib");
        fs::write(&lib_path, b"old-krun").expect("write old lib");
        let licenses_path = data_dir.join(LICENSES);

        // Stage a replacement library, a new licenses file, and a new binary.
        let (library, mut f) = Scratch::file(&lib_dir, "libkrun.dylib").expect("stage lib");
        f.write_all(b"new-krun").expect("write lib");
        drop(f);
        let (license, mut f) = Scratch::file(&data_dir, LICENSES).expect("stage lic");
        f.write_all(b"new-lic").expect("write lic");
        drop(f);
        let (binary, mut f) = Scratch::file(&bin_dir, BINARY).expect("stage bin");
        f.write_all(b"new-bin").expect("write bin");
        drop(f);

        // Point the final binary at a missing subdirectory so backup succeeds
        // and the final `place()` rename fails AFTER `libkrun.dylib` and
        // `THIRD_PARTY_LICENSES.txt` have already been moved into place.
        let missing_bin = bin_dir.join("missing/hotseat");

        let staged = Staged {
            files: vec![
                (library, lib_path.clone()),
                (license, licenses_path.clone()),
            ],
            binary,
            libraries: true,
        };
        let error = staged.commit(&missing_bin).expect_err("commit fails");
        assert!(error.to_string().contains("couldn't put"), "{error}");

        // Prior library restored, newly added licenses file removed, and no
        // backup or staging files left behind.
        assert_eq!(fs::read(&lib_path).expect("read lib"), b"old-krun");
        assert!(!licenses_path.exists(), "new file was rolled back");
        assert_eq!(names(&lib_dir), ["libkrun.dylib"]);
        assert_eq!(names(&data_dir), ["lib"]);
        assert_eq!(names(&bin_dir), Vec::<String>::new());
    }
}
